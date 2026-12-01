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
