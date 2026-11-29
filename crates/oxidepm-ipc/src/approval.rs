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

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use crate::server::{classify_line, Incoming};
    use crate::Request;

    fn create() -> Value {
        json!({
            "type": "approval.request",
            "kind": "repo.publish",
            "subject": "release-notes",
            "purpose": "Publish the release notes"
        })
    }

    #[test]
    fn request_frames_decode_with_bounded_fields() {
        assert!(serde_json::from_value::<Request>(create()).is_ok());
        for (field, value) in [
            ("kind", json!("a".repeat(33))),
            ("kind", json!("repo/PUBLISH")),
            ("subject", json!("é".repeat(257))),
            ("purpose", json!("é".repeat(513))),
            ("subject_sha256", json!("x".repeat(64))),
            ("subject_sha256", json!("a".repeat(63))),
            ("requester", json!("human:operator")),
            ("uses", json!(2)),
        ] {
            let mut frame = create();
            frame[field] = value;
            assert!(serde_json::from_value::<Request>(frame).is_err(), "{field}");
        }
    }

    #[test]
    fn approval_frames_decode_without_panicking_on_mutations() {
        let id = "apr_0123456789abcdef0123456789abcdef";
        for request in [
            create(),
            json!({"type":"approval.list","state":"pending","offset":2}),
            json!({"type":"approval.show","id":id}),
            json!({"type":"approval.decide","id":id,"decision":"deny"}),
            json!({"type":"approval.cancel","id":id}),
            json!({"type":"approval.consume","id":id,"kind":"repo.publish","subject":"release-notes"}),
        ] {
            let envelope = json!({"protocol":2,"request_id":"test","request":request}).to_string();
            assert!(matches!(classify_line(&envelope), Incoming::Request(_)));
            for n in 0..envelope.len() {
                assert!(matches!(
                    classify_line(&envelope[..n]),
                    Incoming::Reject { .. }
                ));
                let mut changed = envelope.clone().into_bytes();
                changed[n] = b'~';
                let changed = String::from_utf8(changed).unwrap();
                let _ = classify_line(&changed);
            }
        }
    }
}
