//! `oxidepm audit`: read the audit log.
//!
//! The files are read directly, like `logs` does, so the command works with the daemon down.
//! Every string that came from an actor goes through the terminal sanitizer before it is printed.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, Utc};
use oxidepm_core::audit_chain::{self, Break, Location};
use oxidepm_core::constants::{AUDIT_LOG_FILE, AUDIT_SECURITY_FILE};
use oxidepm_core::Paths;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use crate::cli::{parse_duration, AuditArgs};
use crate::output::{is_json_mode, print_info, sanitize_terminal};
use crate::style::{self, Role, Theme};

/// Files kept per log by the daemon, the live one included.
const MAX_FILES: usize = 10;

pub enum AuditExit {
    Success = 0,
    Broken = 3,
    CheckpointOutsideWindow = 4,
}

/// What a line must match to be shown.
#[derive(Debug, Default)]
pub struct Filter {
    /// `class:label`, `class` or `label`.
    pub actor: Option<String>,
    pub op: Option<String>,
    pub since: Option<DateTime<Utc>>,
}

impl Filter {
    /// Does a decision line match the actor and operation filters?
    fn matches_request(&self, line: &Value) -> bool {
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
        self.actor.is_none() && self.op.is_none()
    }

    fn since_ok(&self, line: &Value) -> bool {
        let Some(since) = self.since else { return true };
        line["ts"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .is_some_and(|t| t >= since)
    }
}

/// The time `--since` means: a length of time ago (`30m`) or an RFC 3339 time.
pub fn parse_since(text: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(text.trim()) {
        return Ok(t.with_timezone(&Utc));
    }
    match parse_duration(text) {
        Ok(secs) => Ok(now - Duration::seconds(secs.min(i64::MAX as u64 / 2000) as i64)),
        Err(_) => bail!("--since wants a length of time such as 30m, 2h or 1d, or an RFC 3339 time, not '{text}'"),
    }
}

fn series_names(file: &str) -> impl Iterator<Item = String> + '_ {
    let (stem, ext) = file.rsplit_once('.').unwrap_or((file, ""));
    (1..MAX_FILES)
        .rev()
        .map(move |i| format!("{stem}.{i}.{ext}"))
        .chain(std::iter::once(file.to_owned()))
}

/// Every parsable line of the series of `file` (`audit.jsonl`, `audit.1.jsonl`, ...), oldest
/// first. A line that does not parse (a torn last line) is skipped.
pub fn read_series(dir: &Path, file: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for name in series_names(file) {
        if let Ok(text) = std::fs::read_to_string(dir.join(name)) {
            out.extend(
                text.lines()
                    .filter_map(|l| serde_json::from_str::<Value>(l).ok()),
            );
        }
    }
    out
}

fn absent_if_missing<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

type RawLine = (String, usize, String);

/// Read retained files oldest first, keeping their line numbers and exact UTF-8 text.
fn read_series_raw(dir: &Path, file: &str) -> Result<Vec<RawLine>> {
    let paths: Vec<_> = series_names(file).map(|name| dir.join(name)).collect();
    for _ in 0..3 {
        let mut opened = Vec::new();
        for path in &paths {
            let file = absent_if_missing(
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                    .open(path),
            )
            .with_context(|| {
                format!("cannot open {}", sanitize_terminal(&path.to_string_lossy()))
            })?;
            opened.push(file);
        }
        // Keep these descriptors even if the daemon rotates after this check. Retry if a
        // rotation moved a file between opens and left the descriptors in a mixed order.
        let mut stable = true;
        for (path, file) in paths.iter().zip(&opened) {
            let current = absent_if_missing(path.symlink_metadata()).with_context(|| {
                format!(
                    "cannot check {}",
                    sanitize_terminal(&path.to_string_lossy())
                )
            })?;
            let original = file
                .as_ref()
                .map(File::metadata)
                .transpose()
                .with_context(|| {
                    format!(
                        "cannot check {}",
                        sanitize_terminal(&path.to_string_lossy())
                    )
                })?;
            if original.as_ref().is_some_and(|meta| !meta.is_file()) {
                bail!(
                    "{} is not a regular audit file",
                    sanitize_terminal(&path.to_string_lossy())
                );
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
        let mut lines = Vec::new();
        for ((name, path), file) in series_names(file).zip(&paths).zip(opened) {
            let Some(file) = file else { continue };
            for (index, bytes) in BufReader::new(file).split(b'\n').enumerate() {
                let bytes = bytes.with_context(|| {
                    format!("cannot read {}", sanitize_terminal(&path.to_string_lossy()))
                })?;
                // Invalid UTF-8 cannot be an audit record. Leave a bad line at its original
                // position so an interrupted character at EOF can be reported as a torn write.
                lines.push((
                    name.clone(),
                    index + 1,
                    String::from_utf8(bytes).unwrap_or_default(),
                ));
            }
        }
        return Ok(lines);
    }
    bail!("audit files rotated during verification; try again")
}

/// Search a verified window from newest to oldest, counting only complete records.
fn find_checkpoint<'a>(
    lines: &'a [RawLine],
    torn_last_lines: &[(String, usize)],
    prefix: &str,
) -> Option<(&'a str, usize, usize)> {
    let mut torn = torn_last_lines.iter().rev().peekable();
    let complete = lines.iter().rev().filter(|(file, line, _)| {
        if torn
            .peek()
            .is_some_and(|(torn_file, torn_line)| file == torn_file && line == torn_line)
        {
            torn.next();
            return false;
        }
        true
    });
    complete
        .enumerate()
        .find_map(|(following, (file, line, text))| {
            audit_chain::link(text.as_bytes())
                .starts_with(prefix)
                .then_some((file.as_str(), *line, following))
        })
}

fn verify_series(dir: &Path, file: &str, expected: Option<&str>) -> Result<AuditExit> {
    if expected.is_some_and(|head| {
        !(12..=audit_chain::GENESIS.len()).contains(&head.len())
            || !head.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) {
        bail!("--expect-head requires 12 to 32 hex digits");
    }
    let lines = read_series_raw(dir, file)?;
    let mut verdict = audit_chain::verify(&lines);
    let checkpoint = expected
        .filter(|_| verdict.broken.is_none())
        .and_then(|head| {
            find_checkpoint(&lines, &verdict.torn_last_lines, &head.to_ascii_lowercase())
        });
    let checkpoint_missing = expected.is_some() && verdict.broken.is_none() && checkpoint.is_none();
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

    let first_ts = verdict.first_ts.as_deref().map(sanitize_terminal);
    let last_ts = verdict.last_ts.as_deref().map(sanitize_terminal);
    let head = verdict.head.as_deref().map(sanitize_terminal);
    let ok = verdict.broken.is_none();
    let json_mode = is_json_mode();
    if json_mode {
        let broken = verdict.broken.as_ref().map(|broken| {
            json!({
                "file": sanitize_terminal(&broken.at.file),
                "line": broken.at.line,
                "seq": broken.at.seq,
                "reason": sanitize_terminal(broken.reason),
            })
        });
        println!(
            "{}",
            json!({
                "file": sanitize_terminal(file),
                "ok": ok,
                "lines": verdict.lines,
                "first_ts": first_ts,
                "last_ts": last_ts,
                "head": head,
                "break": broken,
            })
        );
    } else if let Some(broken) = &verdict.broken {
        let file = sanitize_terminal(&broken.at.file);
        let reason = sanitize_terminal(broken.reason);
        if broken.at.line == 0 {
            println!("audit chain BROKEN in {file}: {reason} (series is empty)");
        } else {
            println!(
                "audit chain BROKEN at line {} of {file}: {reason}",
                broken.at.line
            );
        }
    } else if let Some(head) = head {
        println!(
            "audit chain ok: {} lines from {} to {}, head {}",
            verdict.lines,
            first_ts.as_deref().unwrap_or("unknown"),
            last_ts.as_deref().unwrap_or("unknown"),
            &head[..12],
        );
    } else {
        println!("audit chain ok: 0 lines");
    }
    if verdict.window_starts_after_rotation {
        let warning =
            "window starts after rotation; earlier lines were rotated away and are not covered";
        if json_mode {
            eprintln!("{warning}");
        } else {
            println!("{warning}");
        }
    }
    for (file, line) in verdict.torn_last_lines {
        eprintln!(
            "{}:{line}: torn last line skipped",
            sanitize_terminal(&file)
        );
    }
    if let Some((file, line, following)) = checkpoint {
        let file = sanitize_terminal(file);
        let records = if following == 1 {
            "record follows"
        } else {
            "records follow"
        };
        let message = format!("checkpoint found at line {line} of {file} ({following} {records})");
        if json_mode {
            eprintln!("{message}");
        } else {
            println!("{message}");
        }
    }
    if checkpoint_outside_window {
        eprintln!("warning: checkpoint not in the retained window");
        Ok(AuditExit::CheckpointOutsideWindow)
    } else if ok {
        Ok(AuditExit::Success)
    } else {
        Ok(AuditExit::Broken)
    }
}

/// The lines to show: those that pass the filters, the result lines of the requests that do, and
/// at most the newest `tail`.
pub fn select(lines: Vec<Value>, filter: &Filter, tail: usize) -> Vec<Value> {
    let wanted: HashSet<String> = if filter.is_open() {
        HashSet::new()
    } else {
        lines
            .iter()
            .filter(|l| l["actor"].is_object() && filter.matches_request(l))
            .filter_map(|l| l["req"].as_str().map(str::to_string))
            .collect()
    };
    let mut kept: Vec<Value> = lines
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
        .collect();
    if kept.len() > tail {
        kept.drain(..kept.len() - tail);
    }
    kept
}

/// One line of text for a record. Everything an actor could have written is sanitized.
pub fn format_line(line: &Value) -> String {
    let text = |v: &Value| sanitize_terminal(v.as_str().unwrap_or(""));
    let ts = text(&line["ts"]);
    let seq = line["seq"].as_u64().unwrap_or(0);
    let head = format!("{ts} #{seq:<6}");
    let actor = if line["actor"].is_object() {
        format!(
            "{}:{}",
            text(&line["actor"]["class"]),
            text(&line["actor"]["label"])
        )
    } else {
        String::new()
    };
    let target = if let Some(targets) = line["targets"].as_array() {
        let names: Vec<String> = targets.iter().map(|t| text(&t["name"])).collect();
        let more = line["targets_more"]
            .as_u64()
            .map(|n| format!(" (+{n} more)"))
            .unwrap_or_default();
        format!("{}{}", names.join(","), more)
    } else {
        text(&line["selector"])
    };
    match line["phase"].as_str().unwrap_or("") {
        "decision" => {
            let verdict = match line["decision"].as_str() {
                Some("deny") => format!(
                    "DENIED {}: {}",
                    text(&line["deny"]["code"]),
                    text(&line["deny"]["why"])
                ),
                _ => "allow".to_string(),
            };
            let mut out = format!(
                "{head} {actor} {} [{}] {verdict}",
                text(&line["op"]),
                text(&line["tier"])
            );
            if !target.is_empty() {
                out.push_str(&format!(" {target}"));
            }
            if let Some(count) = line["count"].as_u64() {
                out.push_str(&format!(
                    " x{count} ({} .. {})",
                    text(&line["first"]),
                    text(&line["last"])
                ));
            }
            if line["dry_run"].as_bool() == Some(true) {
                out.push_str(" (dry run)");
            }
            if let Some(program) = line["program"].as_str() {
                out.push_str(&format!(
                    " program={} argc={}",
                    sanitize_terminal(program),
                    line["argc"].as_u64().unwrap_or(0)
                ));
            }
            out
        }
        "result" => {
            let ok = if line["ok"].as_bool() == Some(true) {
                "ok"
            } else {
                "FAILED"
            };
            let code = line["code"]
                .as_str()
                .map(|c| format!(" {}", sanitize_terminal(c)))
                .unwrap_or_default();
            format!(
                "{head} result {} {ok}{code} changed={} failed={} {}ms",
                text(&line["req"]),
                line["changed"].as_u64().unwrap_or(0),
                line["failed"].as_u64().unwrap_or(0),
                line["ms"].as_u64().unwrap_or(0)
            )
        }
        "rate_limited" => format!(
            "{head} {actor} rate limited x{} ({} .. {})",
            line["count"].as_u64().unwrap_or(0),
            text(&line["first"]),
            text(&line["last"])
        ),
        "note" if line["reap"].is_object() => {
            let list = if line["reap"]["list"].as_bool() == Some(true) {
                " --list"
            } else {
                ""
            };
            format!(
                "{head} {actor} {}{list} {target} ({}) PIDs {}",
                text(&line["op"]),
                text(&line["reap"]["method"]),
                line["reap"]["pids"]
            )
        }
        "note" => {
            let name = text(&line["adapter"]["name"]);
            let dropped = line["dropped"]
                .as_u64()
                .map(|n| format!(" {n} line(s) could not be written"))
                .unwrap_or_default();
            format!("{head} note {name} {}{dropped}", text(&line["text"]))
        }
        "adapter" => format!(
            "{head} adapter {} {} {} {}",
            text(&line["adapter"]["name"]),
            text(&line["adapter"]["event"]),
            text(&line["adapter"]["version"]),
            text(&line["adapter"]["sha12"])
        ),
        "plan" => format!(
            "{head} plan {} program={} argc={}",
            text(&line["req"]),
            text(&line["program"]),
            line["argc"].as_u64().unwrap_or(0)
        ),
        other => format!("{head} {}", sanitize_terminal(other)),
    }
}

pub fn execute(args: AuditArgs) -> Result<AuditExit> {
    let paths = Paths::from_env()?;
    let file = if args.security {
        AUDIT_SECURITY_FILE
    } else {
        AUDIT_LOG_FILE
    };
    if args.verify {
        return verify_series(&paths.audit_dir(), file, args.expect_head.as_deref());
    }

    let filter = Filter {
        actor: args.actor.filter(|a| !a.is_empty()),
        op: args.op.filter(|o| !o.is_empty()),
        since: args
            .since
            .as_deref()
            .map(|s| parse_since(s, Utc::now()))
            .transpose()?,
    };
    let lines = read_series(&paths.audit_dir(), file);
    let shown = select(lines, &filter, args.tail);

    if is_json_mode() {
        // one object per line; JSON escapes control characters, so this is safe on a terminal
        for line in &shown {
            println!("{}", serde_json::to_string(line)?);
        }
        return Ok(AuditExit::Success);
    }
    if shown.is_empty() {
        print_info(&format!(
            "No audit records in {}",
            paths.audit_dir().join(file).display()
        ));
        return Ok(AuditExit::Success);
    }
    let theme = style::out();
    for line in &shown {
        println!("{}", paint_line(&theme, line, &format_line(line)));
    }
    Ok(AuditExit::Success)
}

/// A formatted record as a terminal shows it: the time and sequence number recede, and a denial,
/// a failure or a rate limit takes the colour of what happened. The words are never changed.
fn paint_line(theme: &Theme, line: &Value, text: &str) -> String {
    let role = match line["phase"].as_str().unwrap_or("") {
        "decision" if line["decision"].as_str() == Some("deny") => Some(Role::Bad),
        "result" if line["ok"].as_bool() != Some(true) => Some(Role::Bad),
        "rate_limited" => Some(Role::Warn),
        _ => None,
    };
    // the head is "<time> #<seq>", the sequence number padded to six columns
    let head = text
        .find(" #")
        .map(|at| (at + 8).min(text.len()))
        .filter(|at| text.is_char_boundary(*at))
        .unwrap_or(0);
    let (head, rest) = text.split_at(head);
    let rest = match role {
        Some(role) => theme.paint(role, rest),
        None => rest.to_string(),
    };
    format!("{}{rest}", theme.paint(Role::Dim, head))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn since_takes_a_length_of_time_or_a_time() {
        let now = DateTime::parse_from_rfc3339("2026-11-02T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            parse_since("30m", now).unwrap().to_rfc3339(),
            "2026-11-02T11:30:00+00:00"
        );
        assert_eq!(
            parse_since("1d", now).unwrap().to_rfc3339(),
            "2026-11-01T12:00:00+00:00"
        );
        assert_eq!(
            parse_since("2026-11-02T08:00:00Z", now)
                .unwrap()
                .to_rfc3339(),
            "2026-11-02T08:00:00+00:00"
        );
        assert!(parse_since("yesterday", now).is_err());
    }

    #[test]
    fn a_terminal_sets_off_denials_and_a_pipe_gets_the_line_as_it_is() {
        let denied = json!({"seq":7,"ts":"2026-11-02T10:00:00.000Z","phase":"decision","req":"r1","op":"stop","tier":"caution","decision":"deny","deny":{"code":"E_POLICY_DENIED","why":"protected"},"actor":{"class":"ai","label":"a"}});
        let allowed = json!({"seq":8,"ts":"2026-11-02T10:00:01.000Z","phase":"decision","req":"r2","op":"status","tier":"safe","decision":"allow","actor":{"class":"ai","label":"a"}});
        let text = format_line(&denied);
        assert_eq!(paint_line(&Theme::PLAIN, &denied, &text), text);
        let terminal = Theme::detect(&|_| None, true);
        assert_eq!(
            paint_line(&terminal, &denied, &text),
            "\x1b[2m2026-11-02T10:00:00.000Z #7     \x1b[0m\x1b[31m ai:a stop [caution] DENIED E_POLICY_DENIED: protected\x1b[0m"
        );
        let text = format_line(&allowed);
        assert_eq!(
            paint_line(&terminal, &allowed, &text),
            "\x1b[2m2026-11-02T10:00:01.000Z #8     \x1b[0m ai:a status [safe] allow"
        );
    }

    #[test]
    fn a_filter_keeps_the_result_of_a_request_it_keeps() {
        let lines = vec![
            json!({"seq":1,"ts":"2026-11-02T10:00:00.000Z","phase":"decision","req":"r1","op":"stop","actor":{"class":"ai","label":"a"}}),
            json!({"seq":2,"ts":"2026-11-02T10:00:00.100Z","phase":"result","req":"r1","ok":true}),
            json!({"seq":3,"ts":"2026-11-02T10:00:01.000Z","phase":"decision","req":"r2","op":"stop","actor":{"class":"human","label":"cli"}}),
            json!({"seq":4,"ts":"2026-11-02T10:00:01.100Z","phase":"result","req":"r2","ok":true}),
        ];
        let filter = Filter {
            actor: Some("ai".into()),
            ..Filter::default()
        };
        let kept = select(lines.clone(), &filter, 10);
        let seqs: Vec<u64> = kept.iter().map(|l| l["seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, [1, 2]);
        let kept = select(lines.clone(), &Filter::default(), 3);
        let seqs: Vec<u64> = kept.iter().map(|l| l["seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, [2, 3, 4], "the newest three");
        let filter = Filter {
            actor: Some("human:cli".into()),
            op: Some("stop".into()),
            ..Filter::default()
        };
        assert_eq!(select(lines, &filter, 10).len(), 2);
    }
}
