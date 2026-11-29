//! Approval requests shared by the socket and the adapter host API.

use serde::{de, Deserialize, Deserializer, Serialize};

pub const SUBJECT_MAX_CHARS: usize = 256;
pub const PURPOSE_MAX_CHARS: usize = 512;
pub const DECISION_NOTE_MAX_CHARS: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalInput {
    #[serde(deserialize_with = "kind")]
    pub kind: String,
    #[serde(deserialize_with = "bounded_text::<_, SUBJECT_MAX_CHARS>")]
    pub subject: String,
    #[serde(default, deserialize_with = "digest")]
    pub subject_sha256: Option<String>,
    #[serde(deserialize_with = "bounded_text::<_, PURPOSE_MAX_CHARS>")]
    pub purpose: String,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalBinding {
    pub id: String,
    #[serde(deserialize_with = "kind")]
    pub kind: String,
    #[serde(deserialize_with = "bounded_text::<_, SUBJECT_MAX_CHARS>")]
    pub subject: String,
    #[serde(default, deserialize_with = "digest")]
    pub subject_sha256: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Deny,
}

fn bounded_text<'de, D: Deserializer<'de>, const MAX: usize>(d: D) -> Result<String, D::Error> {
    let text = String::deserialize(d)?;
    if text.chars().nth(MAX).is_some() {
        return Err(de::Error::custom(format!(
            "approval text exceeds {MAX} characters"
        )));
    }
    Ok(text)
}

fn kind<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let text = String::deserialize(d)?;
    if text.is_empty()
        || text.len() > 32
        || !text
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
    {
        return Err(de::Error::custom("invalid approval kind"));
    }
    Ok(text)
}

fn digest<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let mut value = Option::<String>::deserialize(d)?;
    if let Some(hex) = &mut value {
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(de::Error::custom(
                "approval subject_sha256 must be 64 hex digits",
            ));
        }
        hex.make_ascii_lowercase();
    }
    Ok(value)
}
