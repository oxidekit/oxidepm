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

    use super::{PURPOSE_MAX_CHARS, SUBJECT_MAX_CHARS};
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

    #[test]
    fn approval_frames_decode_with_seeded_unicode_and_field_mutations() {
        let fields = [
            (create(), "subject"),
            (create(), "purpose"),
            (create(), "kind"),
            (create(), "subject_sha256"),
            (create(), "ttl_secs"),
            (json!({"type":"approval.list"}), "offset"),
            (json!({"type":"approval.list"}), "state"),
            (json!({"type":"approval.show"}), "id"),
            (json!({"type":"approval.decide","decision":"approve"}), "id"),
            (json!({"type":"approval.decide","id":"some-id"}), "decision"),
            (
                json!({"type":"approval.decide","id":"some-id","decision":"deny"}),
                "decision_note",
            ),
            (json!({"type":"approval.cancel"}), "id"),
            (
                json!({"type":"approval.consume","id":"some-id","kind":"repo.publish","subject":"notes"}),
                "kind",
            ),
        ];
        let alphabet = [
            'a', '9', '.', '_', '*', 'é', '文', '\0', '\u{9d}', '\u{202e}', '\u{2069}',
        ];
        let mut seed = 0x7b02_98aa_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as usize
        };
        for (base, field) in fields {
            for len in [
                0, 1, 31, 32, 33, 63, 64, 65, 255, 256, 257, 511, 512, 513, 2048,
            ] {
                let input: String = (0..len)
                    .map(|_| alphabet[next() % alphabet.len()])
                    .collect();
                for value in [
                    json!(input),
                    json!(next()),
                    json!([input, "*"]),
                    Value::Null,
                ] {
                    let expected = match (field, &value) {
                        ("subject" | "purpose", Value::String(_)) => {
                            len <= if field == "subject" {
                                SUBJECT_MAX_CHARS
                            } else {
                                PURPOSE_MAX_CHARS
                            }
                        }
                        ("id" | "decision_note", Value::String(_)) => true,
                        ("kind", Value::String(s)) => {
                            (1..=32).contains(&len) && s.bytes().all(|b| b"a9._".contains(&b))
                        }
                        ("subject_sha256", Value::String(s)) => {
                            len == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
                        }
                        ("offset", Value::Number(n)) => n.as_u64().unwrap() <= u32::MAX.into(),
                        ("ttl_secs", Value::Number(_)) => true,
                        (
                            "subject_sha256" | "ttl_secs" | "state" | "decision_note",
                            Value::Null,
                        ) => true,
                        _ => false,
                    };
                    let mut request = base.clone();
                    request[field] = value;
                    let frame = json!({"protocol":2,"request_id":"test","request":request});
                    assert_eq!(
                        matches!(classify_line(&frame.to_string()), Incoming::Request(_)),
                        expected,
                        "{field} at length {len}"
                    );
                }
            }
        }
    }
}
