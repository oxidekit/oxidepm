//! Hash links between complete audit lines in a file series.

use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};

/// The previous hash for the first record in a new series.
pub const GENESIS: &str = "00000000000000000000000000000000";

/// Appended to an interrupted write before the writer resumes appending records.
pub const TORN_WRITE_SUFFIX: &[u8] = b"\t[interrupted audit write]\n";

/// The first 32 lowercase hex digits of the SHA-256 of a line, excluding its newline.
pub fn link(line: &[u8]) -> String {
    let mut hex = format!("{:x}", Sha256::digest(line));
    hex.truncate(GENESIS.len());
    hex
}

#[derive(Deserialize)]
struct ChainFields<'a> {
    #[serde(borrow, default, deserialize_with = "read_hash")]
    prev: Option<&'a str>,
}

fn read_hash<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<&'de str>, D::Error> {
    <&str>::deserialize(deserializer).map(Some)
}

fn chain_fields(line: &str) -> Option<ChainFields<'_>> {
    if !line.trim_start().starts_with('{') {
        return None;
    }
    serde_json::from_str(line).ok()
}

/// The top-level previous hash stored as a plain JSON string, if present.
pub fn prev_of(line: &str) -> Option<&str> {
    chain_fields(line)?.prev
}

/// The one-based position of the first broken link in complete lines ordered oldest first.
/// A retained first line supplies its own anchor. Unchained records may precede the chain.
pub fn first_break(lines: &[&str]) -> Option<usize> {
    let mut previous: Option<&str> = None;
    let mut chained = false;
    for (index, &line) in lines.iter().enumerate() {
        let Some(fields) = chain_fields(line) else {
            return Some(index + 1);
        };
        if let Some(prev) = fields.prev {
            if prev.len() != GENESIS.len()
                || !prev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                || previous.is_some_and(|line| link(line.as_bytes()) != prev)
            {
                return Some(index + 1);
            }
            chained = true;
        } else if chained {
            return Some(index + 1);
        }
        previous = Some(line);
    }
    None
}

#[derive(Debug)]
pub struct Location {
    pub file: String,
    pub line: usize,
    pub seq: Option<u64>,
}

#[derive(Debug)]
pub struct Break {
    pub at: Location,
    pub reason: &'static str,
}

#[derive(Debug)]
pub struct TornWrite {
    pub file: String,
    pub line: usize,
    pub recovered: bool,
}

/// The retained records and the first problem found in the series, if any.
#[derive(Debug, Default)]
pub struct Verdict {
    pub lines: usize,
    pub first_ts: Option<String>,
    pub last_ts: Option<String>,
    pub head: Option<String>,
    pub last_record: Option<Location>,
    pub broken: Option<Break>,
    pub window_starts_after_rotation: bool,
    pub torn_writes: Vec<TornWrite>,
}

fn recovery_continues(next: &[u8], previous: Option<(u64, &str)>) -> bool {
    let Some(next) = next.strip_suffix(b"\n") else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(next) else {
        return false;
    };
    let (Some(seq), Some(prev)) = (value["seq"].as_u64(), value["prev"].as_str()) else {
        return false;
    };
    match previous {
        Some((previous_seq, previous_hash)) => {
            previous_seq.checked_add(1) == Some(seq) && prev == previous_hash
        }
        // The interrupted write can be the first retained line. In that case the next
        // complete line supplies the anchor, and the chain check validates its hash format.
        None => (seq == 1 && prev == GENESIS) || (seq > 1 && prev != GENESIS),
    }
}

struct PendingTorn {
    file: String,
    line: usize,
    complete: bool,
    marked: bool,
}

/// Streaming O(1)-memory verifier for an audit file series ordered oldest first.
pub struct ChainVerifier {
    verdict: Verdict,
    previous: Option<(String, usize, u64)>,
    previous_hash: Option<String>,
    chained: bool,
    pending_torn: Option<PendingTorn>,
    previous_was_torn: bool,
    expect_head: Option<String>,
    checkpoint_match: Option<(String, usize, usize)>,
}

impl ChainVerifier {
    pub fn new(expect_head: Option<&str>) -> Self {
        Self {
            verdict: Verdict::default(),
            previous: None,
            previous_hash: None,
            chained: false,
            pending_torn: None,
            previous_was_torn: false,
            expect_head: expect_head.map(str::to_ascii_lowercase),
            checkpoint_match: None,
        }
    }

    fn report(&mut self, file: &str, line: usize, seq: Option<u64>, reason: &'static str) {
        self.verdict.broken.get_or_insert_with(|| Break {
            at: Location {
                file: file.to_owned(),
                line,
                seq,
            },
            reason,
        });
    }

    fn resolve_pending_torn(&mut self, next_file: &str, next_bytes: Option<&[u8]>) {
        let Some(torn) = self.pending_torn.take() else {
            return;
        };
        if !torn.complete && torn.file == next_file {
            self.report(
                &torn.file,
                torn.line,
                None,
                "missing newline inside audit file",
            );
        } else if torn.marked {
            let anchor = self
                .previous
                .as_ref()
                .zip(self.previous_hash.as_deref())
                .map(|((_, _, seq), hash)| (*seq, hash));
            let continues = next_bytes.is_some_and(|b| recovery_continues(b, anchor));
            if !continues {
                self.report(
                    &torn.file,
                    torn.line,
                    None,
                    "torn write recovery does not continue the chain",
                );
            } else {
                self.verdict.torn_writes.push(TornWrite {
                    file: torn.file,
                    line: torn.line,
                    recovered: true,
                });
            }
        } else {
            self.verdict.torn_writes.push(TornWrite {
                file: torn.file,
                line: torn.line,
                recovered: false,
            });
        }
    }

    /// Record a line that exceeded the reader's maximum line cap without buffering it.
    pub fn push_oversized(&mut self, file: &str, line: usize) {
        self.resolve_pending_torn(file, None);
        self.previous_was_torn = false;
        self.report(file, line, None, "line exceeds maximum length");
    }

    /// Feed the next raw line (retaining its trailing LF if present).
    pub fn push(&mut self, file: &str, line: usize, bytes: &[u8]) {
        self.resolve_pending_torn(file, Some(bytes));

        let complete = bytes.strip_suffix(b"\n");
        let marked = bytes.ends_with(TORN_WRITE_SUFFIX);
        if complete.is_none() || marked {
            if self.previous_was_torn {
                self.report(file, line, None, "consecutive torn writes");
            } else {
                self.pending_torn = Some(PendingTorn {
                    file: file.to_owned(),
                    line,
                    complete: complete.is_some(),
                    marked,
                });
            }
            self.previous_was_torn = true;
            return;
        }
        self.previous_was_torn = false;

        let Some((text, value)) = complete.and_then(|bytes| {
            let text = std::str::from_utf8(bytes).ok()?;
            let value = serde_json::from_str::<serde_json::Value>(text).ok()?;
            Some((text, value))
        }) else {
            self.report(file, line, None, "invalid JSON");
            return;
        };
        let Some(seq) = value["seq"].as_u64() else {
            self.report(file, line, None, "invalid or missing sequence number");
            return;
        };
        if let Some((_, _, previous_seq)) = &self.previous {
            if u64::checked_add(*previous_seq, 1) != Some(seq) {
                self.report(file, line, Some(seq), "sequence gap");
            }
        }

        // Validate hash-chain link in the same streaming pass.
        match chain_fields(text) {
            Some(fields) => {
                if let Some(prev) = fields.prev {
                    if prev.len() != GENESIS.len()
                        || !prev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                        || self
                            .previous_hash
                            .as_deref()
                            .is_some_and(|expected| expected != prev)
                    {
                        self.report(file, line, Some(seq), "previous hash does not match");
                    }
                    self.chained = true;
                } else if self.chained {
                    self.report(file, line, Some(seq), "previous hash does not match");
                }
            }
            None => {
                self.report(file, line, Some(seq), "previous hash does not match");
            }
        }

        let hash = link(text.as_bytes());
        let ts = value["ts"].as_str().map(str::to_owned);
        if self.verdict.lines == 0 {
            self.verdict.first_ts.clone_from(&ts);
            self.verdict.window_starts_after_rotation = value["prev"]
                .as_str()
                .map_or(seq > 1, |prev| prev != GENESIS);
        }
        if self
            .expect_head
            .as_deref()
            .is_some_and(|prefix| hash.starts_with(prefix))
        {
            self.checkpoint_match = Some((file.to_owned(), line, self.verdict.lines));
        }
        self.verdict.last_ts = ts;
        self.verdict.lines += 1;
        self.previous = Some((file.to_owned(), line, seq));
        self.previous_hash = Some(hash);
    }

    /// Finalize verification at EOF, returning the verdict and optional matched checkpoint
    /// `(file, line, following_records)`.
    pub fn finish(mut self) -> (Verdict, Option<(String, usize, usize)>) {
        if let Some(torn) = self.pending_torn.take() {
            self.verdict.torn_writes.push(TornWrite {
                file: torn.file,
                line: torn.line,
                recovered: false,
            });
        }
        self.verdict.head = self.previous_hash;
        self.verdict.last_record = self.previous.map(|(file, line, seq)| Location {
            file,
            line,
            seq: Some(seq),
        });
        let checkpoint = if self.verdict.broken.is_none() {
            self.checkpoint_match.map(|(file, line, index)| {
                let following = self.verdict.lines.saturating_sub(index + 1);
                (file, line, following)
            })
        } else {
            None
        };
        (self.verdict, checkpoint)
    }
}

/// Check raw audit lines ordered by file age and line number, retaining their LF if present.
pub fn verify(lines: &[(String, usize, impl AsRef<[u8]>)]) -> Verdict {
    let mut verifier = ChainVerifier::new(None);
    for (file, line, bytes) in lines {
        verifier.push(file, *line, bytes.as_ref());
    }
    verifier.finish().0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_matches_the_sha256_prefix() {
        assert_eq!(link(b"abc"), "ba7816bf8f01cfea414140de5dae2223");
    }

    #[test]
    fn prev_of_reads_the_top_level_hash() {
        assert_eq!(
            prev_of(r#"{ "text": "hello", "prev": "abc" }"#),
            Some("abc")
        );
        assert_eq!(prev_of(r#"{"text":"hello"}"#), None);
    }

    #[test]
    fn prev_of_ignores_hash_keys_inside_other_fields() {
        let line = r#"{"text":"mentions \"prev\":\"abc\"", "nested":{"prev":"abc"}}"#;
        assert_eq!(prev_of(line), None);
    }

    #[test]
    fn a_chain_can_follow_legacy_history_or_start_with_a_retained_anchor() {
        let old = r#"{"seq":4}"#;
        let first = format!(r#"{{"seq":5,"prev":"{}"}}"#, link(old.as_bytes()));
        assert_eq!(first_break(&[old]), None);
        assert_eq!(first_break(&[old, &first]), None);
        assert_eq!(first_break(&[&first]), None);
        assert_eq!(first_break(&[r#"{"seq":3}"#, &first]), Some(2));
    }

    #[test]
    fn a_chained_record_needs_a_valid_hash() {
        let first = format!(r#"{{"seq":1,"prev":"{GENESIS}"}}"#);
        for line in [r#"{"seq":2}"#, r#"{"prev":null}"#, r#"{"prev":"short"}"#] {
            assert_eq!(first_break(&[&first, line]), Some(2));
        }
    }
}
