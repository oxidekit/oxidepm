//! Stored approval requests and their states.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const DEFAULT_TTL_SECS: u64 = 600;
pub const HARD_MAX_TTL_SECS: u64 = 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalState {
    Pending,
    Approved,
    Denied,
    Expired,
    Cancelled,
    Consumed,
}

impl ApprovalState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
            Self::Consumed => "consumed",
        }
    }

    pub fn from_wire(state: &str) -> Option<Self> {
        match state {
            "pending" => Some(Self::Pending),
            "approved" => Some(Self::Approved),
            "denied" => Some(Self::Denied),
            "expired" => Some(Self::Expired),
            "cancelled" => Some(Self::Cancelled),
            "consumed" => Some(Self::Consumed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub id: String,
    pub requester: String,
    pub requester_via: String,
    pub kind: String,
    pub subject: String,
    pub subject_sha256: Option<String>,
    pub purpose: String,
    pub state: ApprovalState,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub decider: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
    pub decision_note: Option<String>,
    pub consumed_at: Option<DateTime<Utc>>,
    /// The adapter that acts on the request once it is approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler: Option<String>,
    /// Opaque text for the handler. The digest of it is the subject digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<String>,
}

/// Keep descriptive text on one line and strip directional formatting.
pub fn sanitize_text(text: &str) -> String {
    text.chars()
        .filter(|&ch| {
            !ch.is_control()
                && !matches!(
                    ch,
                    '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
        .collect()
}

/// The lower-case hex SHA-256 of a payload, as stored in `subject_sha256` and written to the audit log.
pub fn payload_digest(payload: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(payload.as_bytes()))
}

/// An adapter name as it is written in an approval request: 1-64 characters of a-z, 0-9, `_`
/// and `-`, not starting with `-` or `_`.
pub fn valid_handler(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && !matches!(bytes[0], b'-' | b'_')
        && bytes
            .iter()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

pub fn valid_id(id: &str) -> bool {
    id.strip_prefix("apr_").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

#[cfg(test)]
mod tests {
    use super::valid_handler;

    #[test]
    fn handler_names_follow_the_adapter_name_syntax() {
        for good in ["ledger", "a", "my-adapter_2", &"a".repeat(64)] {
            assert!(valid_handler(good), "{good}");
        }
        for bad in ["", "-a", "_a", "Ledger", "a b", "a.b", "é", &"a".repeat(65)] {
            assert!(!valid_handler(bad), "{bad}");
        }
    }
}
