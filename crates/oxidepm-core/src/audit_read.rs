//! Reading, filtering and verifying retained audit log series.
//!
//! Shared by the daemon (over IPC) and the CLI (reading files directly when the daemon is down).

use oxidepm_time::Timestamp;
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::audit_chain::{self, Break, ChainVerifier, Location, TornWrite, Verdict};
use crate::constants::AUDIT_MAX_FILES;

/// Maximum bytes buffered for a single audit line when streaming files.
const MAX_LINE_BYTES: usize = 64 * 1024;
/// Maximum recent matching request IDs remembered for pairing `result` lines during streaming `tail`.
const MAX_WANTED_REQS: usize = 8192;

/// One raw line from an audit file series: `(file_name, one_based_line_number, bytes_with_lf)`.
pub type RawLine = (String, usize, Vec<u8>);

/// Errors that can happen while reading or verifying an audit log series.
#[derive(Debug, thiserror::Error)]
pub enum AuditReadError {
    #[error("cannot read {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{} is not a regular audit file", path.display())]
    NotRegular { path: PathBuf },
    #[error("audit files rotated during the read; try again")]
    Rotated,
    #[error("expect_head requires 12 to 32 hex digits")]
    BadExpectHead,
}

/// What a line must match to be kept by [`select`] or [`tail`].
#[derive(Debug, Default, Clone)]
pub struct Filter {
    /// Exact app name: matches `targets[].name` or `selector`.
    pub app: Option<String>,
    /// `class:label`, `class` or `label`.
    pub actor: Option<String>,
    pub op: Option<String>,
    pub since: Option<Timestamp>,
}

impl Filter {
    /// Does a decision line match the app, actor and operation filters?
    fn matches_request(&self, line: &Value) -> bool {
        if let Some(app) = &self.app {
            let in_targets = line["targets"].as_array().is_some_and(|targets| {
                targets
                    .iter()
                    .any(|t| t["name"].as_str() == Some(app.as_str()))
            });
            let in_selector = line["selector"].as_str() == Some(app.as_str());
            if !in_targets && !in_selector {
                return false;
            }
        }
        if let Some(op) = &self.op {
            if line["op"].as_str() != Some(op.as_str()) {
                return false;
            }
        }
        if let Some(wanted) = &self.actor {
            let class = line["actor"]["class"].as_str().unwrap_or("");
            let label = line["actor"]["label"].as_str().unwrap_or("");
            let hit = match wanted.split_once(':') {
                Some((c, l)) => c == class && l == label,
                None => wanted == class || wanted == label,
            };
            if !hit {
                return false;
            }
        }
        true
    }

    fn is_open(&self) -> bool {
        self.app.is_none() && self.actor.is_none() && self.op.is_none()
    }

    fn since_ok(&self, line: &Value) -> bool {
        let Some(since) = self.since else { return true };
        line["ts"]
            .as_str()
            .and_then(|t| Timestamp::parse_rfc3339(t).ok())
            .is_some_and(|t| t >= since)
    }
}

/// Bounded tail result returned by [`tail`].
#[derive(Debug, Clone)]
pub struct TailReport {
    pub lines: Vec<Value>,
    /// Number of records matching the filter before the count and byte limits were applied.
    pub matched: u64,
    /// True when either `limit` or `max_bytes` removed at least one matching record.
    pub truncated: bool,
}

/// A matched checkpoint inside a verified audit series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub file: String,
    pub line: usize,
    pub following: usize,
}

/// Result of verifying an audit log series with [`verify_series`].
#[derive(Debug)]
pub struct VerifyReport {
    pub files_checked: u32,
    pub verdict: Verdict,
    pub checkpoint: Option<Checkpoint>,
    pub checkpoint_outside_window: bool,
}

/// The retained file names for `file` (`audit.9.jsonl`, ..., `audit.1.jsonl`, `audit.jsonl`),
/// ordered oldest first.
pub fn series_names(file: &str) -> impl Iterator<Item = String> + '_ {
    let split = file.rsplit_once('.');
    (1..AUDIT_MAX_FILES)
        .rev()
        .map(move |i| match split {
            Some((stem, ext)) => format!("{stem}.{i}.{ext}"),
            None => format!("{file}.{i}"),
        })
        .chain(std::iter::once(file.to_owned()))
}

fn absent_if_missing<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

enum LineRead {
    Eof,
    Line(Vec<u8>),
    Oversized,
}

/// Read up to `cap` bytes of the next LF-delimited line without unbounded memory allocation.
/// If a line exceeds `cap`, the remainder up to the next LF (or EOF) is discarded in bounded chunks.
fn read_line_bounded(reader: &mut BufReader<File>, cap: usize) -> io::Result<LineRead> {
    let mut out = Vec::new();
    let mut oversized = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(if oversized {
                LineRead::Oversized
            } else if out.is_empty() {
                LineRead::Eof
            } else {
                LineRead::Line(out)
            });
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if !oversized {
                if out.len() + take > cap {
                    oversized = true;
                    out.clear();
                } else {
                    out.extend_from_slice(&buf[..take]);
                }
            }
            reader.consume(take);
            return Ok(if oversized {
                LineRead::Oversized
            } else {
                LineRead::Line(out)
            });
        }
        let len = buf.len();
        if !oversized {
            if out.len() + len > cap {
                oversized = true;
                out.clear();
            } else {
                out.extend_from_slice(buf);
            }
        }
        reader.consume(len);
    }
}

type OpenedSeries = (Vec<(String, PathBuf, File)>, u32);

/// Open the retained series files oldest first, retrying if a rotation moved files mid-open.
fn open_series_stable(
    dir: &Path,
    file: &str,
    mut after_open: impl FnMut(&[PathBuf]),
) -> Result<OpenedSeries, AuditReadError> {
    let paths: Vec<PathBuf> = series_names(file).map(|name| dir.join(name)).collect();
    for _ in 0..3 {
        let mut opened = Vec::with_capacity(paths.len());
        for path in &paths {
            let opened_file = match absent_if_missing(
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                    .open(path),
            ) {
                Ok(file) => file,
                Err(source)
                    if source.raw_os_error() == Some(libc::ELOOP)
                        && path
                            .symlink_metadata()
                            .is_ok_and(|meta| meta.file_type().is_symlink()) =>
                {
                    return Err(AuditReadError::NotRegular { path: path.clone() });
                }
                Err(source) => {
                    return Err(AuditReadError::Io {
                        path: path.clone(),
                        source,
                    });
                }
            };
            opened.push(opened_file);
        }
        after_open(&paths);
        // Keep these descriptors even if the daemon rotates after this check. Retry if a
        // rotation moved a file between opens and left the descriptors in a mixed order.
        let mut stable = true;
        for (path, file) in paths.iter().zip(&opened) {
            let current = absent_if_missing(path.symlink_metadata()).map_err(|source| {
                AuditReadError::Io {
                    path: path.clone(),
                    source,
                }
            })?;
            let original = file
                .as_ref()
                .map(File::metadata)
                .transpose()
                .map_err(|source| AuditReadError::Io {
                    path: path.clone(),
                    source,
                })?;
            if original.as_ref().is_some_and(|meta| !meta.is_file()) {
                return Err(AuditReadError::NotRegular { path: path.clone() });
            }
            let identity = |meta: std::fs::Metadata| (meta.dev(), meta.ino());
            if original.map(identity) != current.map(identity) {
                stable = false;
                break;
            }
        }
        if !stable {
            continue;
        }
        let mut files = Vec::new();
        for ((name, path), file) in series_names(file).zip(paths).zip(opened) {
            if let Some(file) = file {
                files.push((name, path, file));
            }
        }
        let files_checked = files.len() as u32;
        return Ok((files, files_checked));
    }
    Err(AuditReadError::Rotated)
}

/// Read retained files oldest first, keeping their line numbers and exact bytes.
pub fn read_series_raw(dir: &Path, file: &str) -> Result<Vec<RawLine>, AuditReadError> {
    read_series_raw_inner(dir, file, |_| {}).map(|(lines, _)| lines)
}

fn read_series_raw_inner(
    dir: &Path,
    file: &str,
    after_open: impl FnMut(&[PathBuf]),
) -> Result<(Vec<RawLine>, u32), AuditReadError> {
    let (files, files_checked) = open_series_stable(dir, file, after_open)?;
    let mut lines = Vec::new();
    for (name, path, file) in files {
        let mut reader = BufReader::new(file);
        for line in 1.. {
            match read_line_bounded(&mut reader, MAX_LINE_BYTES).map_err(|source| {
                AuditReadError::Io {
                    path: path.clone(),
                    source,
                }
            })? {
                LineRead::Eof => break,
                LineRead::Line(bytes) => lines.push((name.clone(), line, bytes)),
                LineRead::Oversized => lines.push((name.clone(), line, Vec::new())),
            }
        }
    }
    Ok((lines, files_checked))
}

/// Filter lines, keeping matching requests and their paired result lines.
fn filter_lines(lines: Vec<Value>, filter: &Filter) -> Vec<Value> {
    let wanted: HashSet<String> = if filter.is_open() {
        HashSet::new()
    } else {
        lines
            .iter()
            .filter(|l| l["actor"].is_object() && filter.matches_request(l))
            .filter_map(|l| l["req"].as_str().map(str::to_string))
            .collect()
    };
    lines
        .into_iter()
        .filter(|l| {
            if !filter.since_ok(l) {
                return false;
            }
            if filter.is_open() {
                return true;
            }
            // a line of a request that matched (its result), or a decision that matches itself
            if l["actor"].is_object() {
                return filter.matches_request(l);
            }
            l["req"].as_str().is_some_and(|r| wanted.contains(r))
        })
        .collect()
}

/// The lines to show: those that pass the filters, the result lines of the requests that do, and
/// at most the newest `tail`.
pub fn select(lines: Vec<Value>, filter: &Filter, tail: usize) -> Vec<Value> {
    let mut kept = filter_lines(lines, filter);
    if kept.len() > tail {
        kept.drain(..kept.len() - tail);
    }
    kept
}

/// Stream the series line by line, apply `filter`, and keep the newest records within both
/// `limit` and `max_bytes` (each record counted as its compact JSON length plus one byte for LF).
pub fn tail(
    dir: &Path,
    file: &str,
    filter: &Filter,
    limit: usize,
    max_bytes: usize,
) -> Result<TailReport, AuditReadError> {
    let (files, _) = open_series_stable(dir, file, |_| {})?;
    let mut ring: VecDeque<(Value, usize)> = VecDeque::new();
    let mut ring_bytes = 0usize;
    let mut matched = 0u64;
    let mut truncated = false;
    let mut wanted_set: HashSet<String> = HashSet::new();
    let mut wanted_order: VecDeque<String> = VecDeque::new();
    let open_filter = filter.is_open();

    for (_, path, file) in files {
        let mut reader = BufReader::new(file);
        loop {
            let bytes = match read_line_bounded(&mut reader, MAX_LINE_BYTES).map_err(|source| {
                AuditReadError::Io {
                    path: path.clone(),
                    source,
                }
            })? {
                LineRead::Eof => break,
                LineRead::Oversized => continue,
                LineRead::Line(bytes) => bytes,
            };
            let Some(complete) = bytes.strip_suffix(b"\n") else {
                continue;
            };
            let Ok(value) = serde_json::from_slice::<Value>(complete) else {
                continue;
            };
            let keep = if open_filter {
                filter.since_ok(&value)
            } else if value["actor"].is_object() {
                if filter.matches_request(&value) {
                    if let Some(req) = value["req"].as_str() {
                        if wanted_set.insert(req.to_owned()) {
                            wanted_order.push_back(req.to_owned());
                            if wanted_order.len() > MAX_WANTED_REQS {
                                if let Some(evicted) = wanted_order.pop_front() {
                                    wanted_set.remove(&evicted);
                                }
                            }
                        }
                    }
                    filter.since_ok(&value)
                } else {
                    false
                }
            } else {
                value["req"]
                    .as_str()
                    .is_some_and(|r| wanted_set.contains(r))
                    && filter.since_ok(&value)
            };
            if !keep {
                continue;
            }
            matched += 1;
            let size = serde_json::to_string(&value).map_or(0, |s| s.len() + 1);
            if limit == 0 || size > max_bytes {
                ring.clear();
                ring_bytes = 0;
                truncated = true;
                continue;
            }
            ring.push_back((value, size));
            ring_bytes = ring_bytes.saturating_add(size);
            while ring.len() > limit || ring_bytes > max_bytes {
                if let Some((_, dropped_size)) = ring.pop_front() {
                    ring_bytes = ring_bytes.saturating_sub(dropped_size);
                    truncated = true;
                } else {
                    break;
                }
            }
        }
    }

    Ok(TailReport {
        lines: ring.into_iter().map(|(value, _)| value).collect(),
        matched,
        truncated,
    })
}

/// Search a verified window from newest to oldest, counting only complete records.
pub fn find_checkpoint<'a>(
    lines: &'a [RawLine],
    torn_writes: &[TornWrite],
    prefix: &str,
) -> Option<(&'a str, usize, usize)> {
    let mut torn = torn_writes.iter().rev().peekable();
    let complete = lines.iter().rev().filter(|(file, line, _)| {
        if torn
            .peek()
            .is_some_and(|torn| *file == torn.file && *line == torn.line)
        {
            torn.next();
            return false;
        }
        true
    });
    complete
        .enumerate()
        .find_map(|(following, (file, line, bytes))| {
            audit_chain::link(bytes.strip_suffix(b"\n")?)
                .starts_with(prefix)
                .then_some((file.as_str(), *line, following))
        })
}

/// Verify the retained audit series in O(1) memory, checking an optional checkpoint hash prefix (12..=32 hex).
pub fn verify_series(
    dir: &Path,
    file: &str,
    expect_head: Option<&str>,
) -> Result<VerifyReport, AuditReadError> {
    if expect_head.is_some_and(|head| {
        !(12..=audit_chain::GENESIS.len()).contains(&head.len())
            || !head.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) {
        return Err(AuditReadError::BadExpectHead);
    }
    let (files, files_checked) = open_series_stable(dir, file, |_| {})?;
    let mut verifier = ChainVerifier::new(expect_head);
    for (name, path, f) in files {
        let mut reader = BufReader::new(f);
        for line_no in 1.. {
            match read_line_bounded(&mut reader, MAX_LINE_BYTES).map_err(|source| {
                AuditReadError::Io {
                    path: path.clone(),
                    source,
                }
            })? {
                LineRead::Eof => break,
                LineRead::Oversized => verifier.push_oversized(&name, line_no),
                LineRead::Line(bytes) => verifier.push(&name, line_no, &bytes),
            }
        }
    }
    let (mut verdict, matched) = verifier.finish();
    let checkpoint = matched.map(|(file, line, following)| Checkpoint {
        file,
        line,
        following,
    });
    let checkpoint_missing =
        expect_head.is_some() && verdict.broken.is_none() && checkpoint.is_none();
    let checkpoint_outside_window = checkpoint_missing && verdict.window_starts_after_rotation;
    if checkpoint_missing && !checkpoint_outside_window {
        verdict.broken = Some(Break {
            at: verdict.last_record.take().unwrap_or_else(|| Location {
                file: file.to_owned(),
                line: 0,
                seq: None,
            }),
            reason: "expected head does not match",
        });
    }
    Ok(VerifyReport {
        files_checked,
        verdict,
        checkpoint,
        checkpoint_outside_window,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit_chain::{link, GENESIS};
    use serde_json::json;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    const MAIN: &str = "audit.jsonl";
    const TS: &str = "2026-11-02T10:00:00.000Z";

    fn chained(seq: u64, prev: &str, text: &str) -> String {
        json!({"seq": seq, "prev": prev, "ts": TS, "text": text}).to_string()
    }

    #[test]
    fn series_order_reads_rotated_files_oldest_first() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("audit.2.jsonl"),
            format!("{}\n", json!({"seq": 1, "ts": TS})),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("audit.1.jsonl"),
            format!("{}\n", json!({"seq": 2, "ts": TS})),
        )
        .unwrap();
        std::fs::write(
            dir.path().join(MAIN),
            format!("{}\n", json!({"seq": 3, "ts": TS})),
        )
        .unwrap();
        // Outside AUDIT_MAX_FILES (10 -> 1..=9 plus live)
        std::fs::write(
            dir.path().join("audit.10.jsonl"),
            format!("{}\n", json!({"seq": 0, "ts": TS})),
        )
        .unwrap();

        let report = tail(dir.path(), MAIN, &Filter::default(), 50, usize::MAX).unwrap();
        let seqs: Vec<u64> = report
            .lines
            .iter()
            .map(|l| l["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, [1, 2, 3]);
        assert_eq!(report.matched, 3);
        assert!(!report.truncated);
    }

    #[test]
    fn select_keeps_matching_requests_and_their_results_including_app_filter() {
        let lines = vec![
            json!({"seq":1,"ts":"2026-11-02T10:00:00.000Z","phase":"decision","req":"r1","op":"stop","selector":"web","actor":{"class":"ai","label":"a"}}),
            json!({"seq":2,"ts":"2026-11-02T10:00:00.100Z","phase":"result","req":"r1","ok":true}),
            json!({"seq":3,"ts":"2026-11-02T10:00:01.000Z","phase":"decision","req":"r2","op":"restart","targets":[{"id":2,"name":"api"}],"actor":{"class":"human","label":"cli"}}),
            json!({"seq":4,"ts":"2026-11-02T10:00:01.100Z","phase":"result","req":"r2","ok":true}),
        ];

        let by_selector = Filter {
            app: Some("web".into()),
            ..Filter::default()
        };
        let seqs: Vec<u64> = select(lines.clone(), &by_selector, 10)
            .iter()
            .map(|l| l["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, [1, 2]);

        let by_target = Filter {
            app: Some("api".into()),
            ..Filter::default()
        };
        let seqs: Vec<u64> = select(lines.clone(), &by_target, 10)
            .iter()
            .map(|l| l["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, [3, 4]);

        let by_actor = Filter {
            actor: Some("ai".into()),
            ..Filter::default()
        };
        let seqs: Vec<u64> = select(lines.clone(), &by_actor, 10)
            .iter()
            .map(|l| l["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, [1, 2]);

        let by_human_stop = Filter {
            actor: Some("human:cli".into()),
            op: Some("restart".into()),
            ..Filter::default()
        };
        assert_eq!(select(lines, &by_human_stop, 10).len(), 2);
    }

    #[test]
    fn tail_byte_cut_keeps_the_newest_and_reports_matched_and_truncated() {
        let dir = tempdir().unwrap();
        let mut content = String::new();
        let mut line_sizes = Vec::new();
        for seq in 1..=10u64 {
            let line = json!({
                "seq": seq,
                "ts": TS,
                "text": format!("{seq:02}-{}", "x".repeat(60)),
            })
            .to_string();
            line_sizes.push(line.len() + 1);
            content.push_str(&line);
            content.push('\n');
        }
        std::fs::write(dir.path().join(MAIN), &content).unwrap();

        // Allow room for exactly the newest 3 records.
        let budget: usize = line_sizes[7..].iter().sum();
        let report = tail(dir.path(), MAIN, &Filter::default(), 50, budget).unwrap();
        let seqs: Vec<u64> = report
            .lines
            .iter()
            .map(|l| l["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, [8, 9, 10]);
        assert_eq!(report.matched, 10);
        assert!(report.truncated);

        // Count limit also sets truncated and preserves matched count.
        let count_cut = tail(dir.path(), MAIN, &Filter::default(), 4, usize::MAX).unwrap();
        let seqs: Vec<u64> = count_cut
            .lines
            .iter()
            .map(|l| l["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, [7, 8, 9, 10]);
        assert_eq!(count_cut.matched, 10);
        assert!(count_cut.truncated);
    }

    #[test]
    fn verify_series_checks_checkpoints_inside_and_outside_window() {
        let dir = tempdir().unwrap();
        let first = chained(1, GENESIS, "one");
        let second = chained(2, &link(first.as_bytes()), "two");
        let third = chained(3, &link(second.as_bytes()), "three");

        std::fs::write(
            dir.path().join(MAIN),
            format!("{first}\n{second}\n{third}\n"),
        )
        .unwrap();
        let cp = link(second.as_bytes());
        let ok = verify_series(dir.path(), MAIN, Some(&cp[..12])).unwrap();
        assert_eq!(ok.files_checked, 1);
        assert!(ok.verdict.broken.is_none());
        assert!(!ok.checkpoint_outside_window);
        assert_eq!(
            ok.checkpoint,
            Some(Checkpoint {
                file: MAIN.into(),
                line: 2,
                following: 1,
            })
        );

        // Missing checkpoint when window starts at genesis -> broken.
        let missing = verify_series(dir.path(), MAIN, Some(GENESIS)).unwrap();
        assert!(!missing.checkpoint_outside_window);
        assert_eq!(
            missing.verdict.broken.as_ref().map(|b| b.reason),
            Some("expected head does not match")
        );

        // Window starting after rotation -> checkpoint_outside_window, ok unchanged.
        std::fs::write(dir.path().join("audit.1.jsonl"), format!("{second}\n")).unwrap();
        std::fs::write(dir.path().join(MAIN), format!("{third}\n")).unwrap();
        let rotated_out = verify_series(dir.path(), MAIN, Some(&link(first.as_bytes()))).unwrap();
        assert_eq!(rotated_out.files_checked, 2);
        assert!(rotated_out.verdict.broken.is_none());
        assert!(rotated_out.checkpoint.is_none());
        assert!(rotated_out.checkpoint_outside_window);

        // Invalid expect_head length or characters.
        assert!(matches!(
            verify_series(dir.path(), MAIN, Some("abcd")),
            Err(AuditReadError::BadExpectHead)
        ));
        assert!(matches!(
            verify_series(dir.path(), MAIN, Some("zzzzzzzzzzzz")),
            Err(AuditReadError::BadExpectHead)
        ));
    }

    #[test]
    fn rotation_race_returns_rotated_after_three_retries() {
        let dir = tempdir().unwrap();
        let live = dir.path().join(MAIN);
        std::fs::write(&live, format!("{}\n", chained(1, GENESIS, "one"))).unwrap();
        let mut swaps = 0usize;
        let err = read_series_raw_inner(dir.path(), MAIN, |_| {
            swaps += 1;
            let replacement = dir.path().join(format!("swap-{swaps}.jsonl"));
            std::fs::write(&replacement, format!("{}\n", chained(1, GENESIS, "one"))).unwrap();
            std::fs::rename(&replacement, &live).unwrap();
        })
        .unwrap_err();
        assert_eq!(swaps, 3);
        assert!(matches!(err, AuditReadError::Rotated));
    }

    #[test]
    fn symlinked_and_non_regular_series_files_are_refused() {
        let dir = tempdir().unwrap();
        let real = dir.path().join("real.jsonl");
        std::fs::write(&real, format!("{}\n", chained(1, GENESIS, "one"))).unwrap();
        symlink(&real, dir.path().join(MAIN)).unwrap();
        assert!(matches!(
            read_series_raw(dir.path(), MAIN),
            Err(AuditReadError::NotRegular { .. })
        ));

        std::fs::remove_file(dir.path().join(MAIN)).unwrap();
        std::fs::create_dir(dir.path().join(MAIN)).unwrap();
        assert!(matches!(
            read_series_raw(dir.path(), MAIN),
            Err(AuditReadError::NotRegular { .. })
        ));
    }

    #[test]
    fn verify_series_detects_cross_file_sequence_gaps_and_oversized_lines() {
        let dir = tempdir().unwrap();
        let first = chained(1, GENESIS, "one");
        // Sequence jumps from 1 in audit.1.jsonl to 3 in audit.jsonl even with a valid prev hash.
        let jumped = chained(3, &link(first.as_bytes()), "three");
        std::fs::write(dir.path().join("audit.1.jsonl"), format!("{first}\n")).unwrap();
        std::fs::write(dir.path().join(MAIN), format!("{jumped}\n")).unwrap();

        let report = verify_series(dir.path(), MAIN, None).unwrap();
        let broken = report
            .verdict
            .broken
            .expect("cross-file sequence gap must fail");
        assert_eq!(broken.at.file, MAIN);
        assert_eq!(broken.at.line, 1);
        assert_eq!(broken.at.seq, Some(3));
        assert_eq!(broken.reason, "sequence gap");

        // Oversized line (> 64 KiB) fails verification without unbounded allocation and is skipped by tail.
        let dir2 = tempdir().unwrap();
        let huge = format!(
            "{{\"seq\":1,\"prev\":\"{GENESIS}\",\"ts\":\"{TS}\",\"text\":\"{}\"}}\n",
            "x".repeat(MAX_LINE_BYTES + 1024)
        );
        std::fs::write(dir2.path().join(MAIN), &huge).unwrap();
        let report2 = verify_series(dir2.path(), MAIN, None).unwrap();
        assert_eq!(
            report2.verdict.broken.as_ref().map(|b| b.reason),
            Some("line exceeds maximum length")
        );
        let tail_report = tail(dir2.path(), MAIN, &Filter::default(), 10, usize::MAX).unwrap();
        assert!(tail_report.lines.is_empty());
    }
}

#[cfg(test)]
mod timestamp_tests {
    use super::*;
    use serde_json::json;

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/timestamp_cases.rs"
        ));
    }

    fn at(secs: i64, nanos: u32) -> Timestamp {
        Timestamp::from_unix(secs, nanos).unwrap()
    }

    #[test]
    fn the_since_filter_reads_line_times_with_the_strict_rfc3339_profile() {
        cases::check_timestamp_filter(cases::Profile::Strict, |text, (secs, nanos)| {
            let Some(since) = Timestamp::from_unix(secs, nanos) else {
                return false;
            };
            let filter = Filter {
                since: Some(since),
                ..Filter::default()
            };
            filter.since_ok(&json!({ "ts": text }))
        });
    }

    #[test]
    fn the_since_filter_keeps_lines_written_at_or_after_the_instant() {
        let filter = Filter {
            since: Some(at(1_796_906_096, 123_000_000)),
            ..Filter::default()
        };
        for (ts, kept) in [
            ("2026-12-10T12:34:56.122Z", false),
            ("2026-12-10T12:34:56.123Z", true),
            ("2026-12-10T12:34:56.124Z", true),
            ("2026-12-10T05:34:56.123-07:00", true),
            ("2026-12-10T13:34:56.122+01:00", false),
        ] {
            assert_eq!(filter.since_ok(&json!({ "ts": ts })), kept, "{ts}");
        }
        assert!(!filter.since_ok(&json!({ "ts": 1_796_906_097 })));
        assert!(!filter.since_ok(&json!({})));
        assert!(Filter::default().since_ok(&json!({})));
    }
}
