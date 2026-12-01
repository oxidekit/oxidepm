//! Approval requests shared by the socket and the adapter host API.

use oxidepm_core::approval::valid_handler;
use serde::{de, Deserialize, Deserializer, Serialize};

pub const SUBJECT_MAX_CHARS: usize = 256;
pub const PURPOSE_MAX_CHARS: usize = 512;
pub const DECISION_NOTE_MAX_CHARS: usize = 256;
pub const PAYLOAD_MAX_CHARS: usize = 1024;

/// A request for approval. `handler` and `payload` need a daemon of this release or newer; they
/// are left out of the frame when unset so an older daemon still accepts the request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "RawApprovalInput")]
pub struct ApprovalInput {
    pub kind: String,
    pub subject: String,
    pub subject_sha256: Option<String>,
    pub purpose: String,
    pub ttl_secs: Option<u64>,
    /// The adapter that will act on the request once it is approved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handler: Option<String>,
    /// Opaque text for the handler, at most [`PAYLOAD_MAX_CHARS`] characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawApprovalInput {
    #[serde(deserialize_with = "kind")]
    kind: String,
    #[serde(deserialize_with = "bounded_text::<_, SUBJECT_MAX_CHARS>")]
    subject: String,
    #[serde(default, deserialize_with = "digest")]
    subject_sha256: Option<String>,
    #[serde(deserialize_with = "bounded_text::<_, PURPOSE_MAX_CHARS>")]
    purpose: String,
    #[serde(default)]
    ttl_secs: Option<u64>,
    #[serde(default, deserialize_with = "handler")]
    handler: Option<String>,
    #[serde(default, deserialize_with = "payload")]
    payload: Option<String>,
}

impl TryFrom<RawApprovalInput> for ApprovalInput {
    type Error = String;

    fn try_from(raw: RawApprovalInput) -> Result<Self, String> {
        if raw.payload.is_some() && raw.handler.is_none() {
            return Err("an approval payload needs a handler".into());
        }
        Ok(Self {
            kind: raw.kind,
            subject: raw.subject,
            subject_sha256: raw.subject_sha256,
            purpose: raw.purpose,
            ttl_secs: raw.ttl_secs,
            handler: raw.handler,
            payload: raw.payload,
        })
    }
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

fn handler<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let name = Option::<String>::deserialize(d)?;
    if name.as_deref().is_some_and(|n| !valid_handler(n)) {
        return Err(de::Error::custom("invalid approval handler"));
    }
    Ok(name)
}

fn payload<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let text = Option::<String>::deserialize(d)?;
    if text
        .as_deref()
        .is_some_and(|t| t.chars().nth(PAYLOAD_MAX_CHARS).is_some())
    {
        return Err(de::Error::custom(format!(
            "approval payload exceeds {PAYLOAD_MAX_CHARS} characters"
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

    use super::{PAYLOAD_MAX_CHARS, PURPOSE_MAX_CHARS, SUBJECT_MAX_CHARS};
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

    fn handled() -> Value {
        let mut frame = create();
        frame["handler"] = json!("ledger");
        frame["payload"] = json!(r#"{"move":"row-7"}"#);
        frame
    }

    #[test]
    fn a_request_with_handler_names_the_fields_only_when_set() {
        let request: Request = serde_json::from_value(handled()).unwrap();
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            concat!(
                r#"{"type":"approval.request","kind":"repo.publish","subject":"release-notes","#,
                r#""subject_sha256":null,"purpose":"Publish the release notes","ttl_secs":null,"#,
                r#""handler":"ledger","payload":"{\"move\":\"row-7\"}"}"#
            )
        );
        let mut only_handler = create();
        only_handler["handler"] = json!("ledger");
        let request: Request = serde_json::from_value(only_handler).unwrap();
        let text = serde_json::to_string(&request).unwrap();
        assert!(
            text.ends_with(r#""ttl_secs":null,"handler":"ledger"}"#),
            "{text}"
        );
        assert!(!text.contains("payload"));
        let list: Request =
            serde_json::from_value(json!({"type":"approval.list","handled_by_me":true})).unwrap();
        assert_eq!(
            serde_json::to_string(&list).unwrap(),
            r#"{"type":"approval.list","state":null,"offset":0,"handled_by_me":true}"#
        );
    }

    #[test]
    fn handler_and_payload_are_bounded_and_belong_together() {
        assert!(serde_json::from_value::<Request>(handled()).is_ok());
        let mut at_limit = handled();
        at_limit["payload"] = json!("é".repeat(PAYLOAD_MAX_CHARS));
        assert!(serde_json::from_value::<Request>(at_limit).is_ok());
        let mut over = handled();
        over["payload"] = json!("é".repeat(PAYLOAD_MAX_CHARS + 1));
        assert!(serde_json::from_value::<Request>(over).is_err());
        for bad in [
            "",
            "-ledger",
            "_ledger",
            "Ledger",
            "led ger",
            "led.ger",
            &"a".repeat(65),
        ] {
            let mut frame = handled();
            frame["handler"] = json!(bad);
            assert!(serde_json::from_value::<Request>(frame).is_err(), "{bad}");
        }
        let mut orphan = create();
        orphan["payload"] = json!("text");
        assert!(serde_json::from_value::<Request>(orphan).is_err());
        let mut nulls = create();
        nulls["handler"] = Value::Null;
        nulls["payload"] = Value::Null;
        assert!(serde_json::from_value::<Request>(nulls).is_ok());
    }

    #[test]
    fn frames_with_unknown_fields_are_still_refused() {
        for (base, field) in [
            (handled(), "handlers"),
            (handled(), "payload_sha256"),
            (create(), "owner"),
        ] {
            let mut frame = base;
            frame[field] = json!("x");
            assert!(serde_json::from_value::<Request>(frame).is_err(), "{field}");
        }
        let mut list = json!({"type":"approval.list","handled_by_me":false});
        assert!(serde_json::from_value::<Request>(list.clone()).is_ok());
        list["handled_by_me"] = json!("yes");
        assert!(serde_json::from_value::<Request>(list).is_err());
    }

    #[test]
    fn a_request_without_handler_or_payload_serialises_unchanged() {
        let request: Request = serde_json::from_value(create()).unwrap();
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            r#"{"type":"approval.request","kind":"repo.publish","subject":"release-notes","subject_sha256":null,"purpose":"Publish the release notes","ttl_secs":null}"#
        );
        let list: Request = serde_json::from_value(json!({"type":"approval.list"})).unwrap();
        assert_eq!(
            serde_json::to_string(&list).unwrap(),
            r#"{"type":"approval.list","state":null,"offset":0}"#
        );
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
            handled(),
            json!({"type":"approval.list","state":"pending","offset":2,"handled_by_me":true}),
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
            (create(), "handler"),
            (handled(), "payload"),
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
                        ("handler", Value::String(s)) => {
                            (1..=64).contains(&len)
                                && !s.starts_with('_')
                                && s.bytes().all(|b| b"a9_".contains(&b))
                        }
                        ("payload", Value::String(_)) => len <= PAYLOAD_MAX_CHARS,
                        ("subject_sha256", Value::String(s)) => {
                            len == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
                        }
                        ("offset", Value::Number(n)) => n.as_u64().unwrap() <= u32::MAX.into(),
                        ("ttl_secs", Value::Number(_)) => true,
                        (
                            "subject_sha256" | "ttl_secs" | "state" | "decision_note" | "handler"
                            | "payload",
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
