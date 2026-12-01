//! Hash links between complete audit lines in a file series.

use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};

/// The previous hash for the first record in a new series.
pub const GENESIS: &str = "00000000000000000000000000000000";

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
    pub torn_last_lines: Vec<(String, usize)>,
}

/// Check raw audit lines ordered by file age and line number. The text excludes LF.
pub fn verify(lines: &[(String, usize, String)]) -> Verdict {
    let mut verdict = Verdict::default();
    let mut records = Vec::new();
    let mut sources = Vec::new();
    let mut previous = None;
    let mut first_problem = None;

    for (index, (file, line, text)) in lines.iter().enumerate() {
        let at = |seq| Location {
            file: file.clone(),
            line: *line,
            seq,
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            if lines.get(index + 1).is_none_or(|next| next.0 != *file) {
                verdict.torn_last_lines.push((file.clone(), *line));
                continue;
            }
            first_problem.get_or_insert_with(|| {
                (
                    index,
                    Break {
                        at: at(None),
                        reason: "invalid JSON",
                    },
                )
            });
            continue;
        };
        let Some(seq) = value["seq"].as_u64() else {
            first_problem.get_or_insert_with(|| {
                (
                    index,
                    Break {
                        at: at(None),
                        reason: "invalid or missing sequence number",
                    },
                )
            });
            continue;
        };
        if let Some((previous_file, _, previous_seq)) = previous {
            if previous_file == file && u64::checked_add(previous_seq, 1) != Some(seq) {
                first_problem.get_or_insert_with(|| {
                    (
                        index,
                        Break {
                            at: at(Some(seq)),
                            reason: "sequence gap",
                        },
                    )
                });
            }
        }

        let ts = value["ts"].as_str().map(str::to_owned);
        if records.is_empty() {
            verdict.first_ts.clone_from(&ts);
            verdict.window_starts_after_rotation = value["prev"]
                .as_str()
                .map_or(seq > 1, |prev| prev != GENESIS);
        }
        verdict.last_ts = ts;
        previous = Some((file, *line, seq));
        records.push(text.as_str());
        sources.push((index, seq));
    }

    if let Some(position) = first_break(&records) {
        let (index, seq) = sources[position - 1];
        if first_problem
            .as_ref()
            .is_none_or(|(earlier, _)| index < *earlier)
        {
            let (file, line, _) = &lines[index];
            first_problem = Some((
                index,
                Break {
                    at: Location {
                        file: file.clone(),
                        line: *line,
                        seq: Some(seq),
                    },
                    reason: "previous hash does not match",
                },
            ));
        }
    }

    verdict.lines = records.len();
    verdict.head = records.last().map(|text| link(text.as_bytes()));
    verdict.last_record = previous.map(|(file, line, seq)| Location {
        file: file.clone(),
        line,
        seq: Some(seq),
    });
    verdict.broken = first_problem.map(|(_, broken)| broken);
    verdict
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
