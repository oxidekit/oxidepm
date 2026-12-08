//! The golden frames of protocol 1. The host tests, the fixture adapter and the SDK read these
//! same files, so a change to one is a protocol change.

use std::path::PathBuf;

use oxidepm_adapter_proto::frame::{parse_frame, Frame};
use oxidepm_adapter_proto::messages::*;
use oxidepm_adapter_proto::reader::{FrameReader, Read};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

/// The typed object inside the frame must serialise back to exactly the params of the file.
fn typed<T: Serialize + DeserializeOwned>(frame: &Frame, original: &Value) {
    let value: T = frame.decode().expect("typed decode");
    let again = serde_json::to_value(&value).unwrap();
    let key = if frame.method().is_some() {
        "params"
    } else {
        "result"
    };
    assert_eq!(&again, original.get(key).unwrap(), "typed roundtrip");
}

fn check(name: &str, frame: &Frame, original: &Value) {
    match name {
        "initialize.request" => typed::<InitializeParams>(frame, original),
        "initialize.response" => typed::<InitializeResult>(frame, original),
        "initialized.notification" | "ping.request" | "ping.response" | "shutdown.request" => {
            assert_eq!(
                original.get("params").or(original.get("result")).unwrap(),
                &serde_json::json!({})
            );
        }
        "runtime.prepare.request" => typed::<PrepareParams>(frame, original),
        "runtime.prepare.response" => typed::<PrepareResult>(frame, original),
        "runtime.plan.request" => typed::<PlanParams>(frame, original),
        "runtime.plan.response" => typed::<PlanResult>(frame, original),
        "command.invoke.request" => typed::<InvokeParams>(frame, original),
        "command.invoke.response" => typed::<InvokeResult>(frame, original),
        "event.notification" => typed::<EventParams>(frame, original),
        "event.log.notification" => {
            let event: EventParams = frame.decode().expect("event envelope");
            assert_eq!(
                (event.family.as_str(), event.kind.as_str()),
                ("log", "lines")
            );
            assert!(event.options.is_none());
            let batch: LogBatchData =
                serde_json::from_value(Value::Object(event.data)).expect("log batch data");
            assert_eq!(event.seq, batch.lines[0].seq);
            assert!(batch.lines[0].untrusted);
            assert_eq!(
                serde_json::to_value(batch).unwrap(),
                original["params"]["data"]
            );
        }
        "cancel.notification" => typed::<CancelParams>(frame, original),
        "host.request.request"
        | "host.request.set_hold.request"
        | "host.request.clear_hold.request"
        | "host.request.approval_list.request"
        | "host.request.approval_request.request" => typed::<HostRequestParams>(frame, original),
        "host.request.response"
        | "host.request.set_hold.response"
        | "host.request.clear_hold.response"
        | "host.request.approval_list.response"
        | "host.request.approval_request.response" => typed::<HostRequestResult>(frame, original),
        "host.audit_note.request" => typed::<AuditNoteParams>(frame, original),
        "invoke.output.notification" => typed::<InvokeOutputParams>(frame, original),
        "provider.secret.request" => typed::<ProviderSecretParams>(frame, original),
        "provider.secret.response" => typed::<ProviderSecretResult>(frame, original),
        "error.unsupported_protocol"
        | "error.permission_denied"
        | "error.secret_denied"
        | "error.secret_unknown" => {
            assert!(matches!(frame, Frame::Error { .. }));
        }
        other => panic!("golden file {other} has no entry in the test table"),
    }
}

#[test]
fn golden_frames_roundtrip() {
    let mut seen = 0;
    let mut files: Vec<_> = std::fs::read_dir(dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    for path in files {
        let name = path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_suffix(".json")
            .unwrap()
            .to_string();
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.ends_with(b"\n") && bytes.iter().filter(|&&b| b == b'\n').count() == 1,
            "{name}: one line"
        );
        let line = &bytes[..bytes.len() - 1];
        let original: Value = serde_json::from_slice(line).unwrap();

        let frame = parse_frame(line).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(frame.to_value(), original, "{name}: frame to value");
        let encoded = frame.encode();
        assert_eq!(
            parse_frame(&encoded[..encoded.len() - 1]).unwrap(),
            frame,
            "{name}: encode and parse"
        );
        check(&name, &frame, &original);

        // The same bytes come out of the bounded reader as that frame.
        let mut reader = FrameReader::new(std::io::Cursor::new(bytes), 256 * 1024);
        assert_eq!(
            reader.read_frame().unwrap(),
            Read::Frame(frame),
            "{name}: reader"
        );
        assert_eq!(reader.read_frame().unwrap(), Read::Eof);
        seen += 1;
    }
    assert_eq!(
        seen, 33,
        "a golden file was added or removed; update the table above"
    );
}

#[test]
fn admission_preserves_legacy_grants_and_fingerprints() {
    use oxidepm_adapter_proto::manifest::Manifest;

    let fixture = include_bytes!("golden/initialize.request.json");
    let frame = parse_frame(&fixture[..fixture.len() - 1]).unwrap();
    typed::<InitializeParams>(&frame, &serde_json::from_slice(fixture).unwrap());

    let value = serde_json::json!({
        "schema": 1, "name": "notifier", "kind": "service", "version": "0.1.0",
        "summary": "Send notifications", "protocol": [1], "exec": "notifier", "min_daemon": "0.4.0",
        "permissions": {"host": {"level": "read", "scope": "opted-in"}}
    });
    let legacy: Manifest = serde_json::from_value(value.clone()).unwrap();
    let hash = "a".repeat(64);
    let legacy_fingerprint = legacy.fingerprint(&hash);
    assert_eq!(legacy_fingerprint, "6c250bd853c11744");
    assert!(!legacy.permissions.host.admission);
    assert!(
        serde_json::to_value(&legacy).unwrap()["permissions"]["host"]
            .get("admission")
            .is_none()
    );

    let mut explicit = value;
    explicit["permissions"]["host"]["admission"] = false.into();
    let no_admission: Manifest = serde_json::from_value(explicit.clone()).unwrap();
    assert_eq!(no_admission.fingerprint(&hash), legacy_fingerprint);
    explicit["permissions"]["host"]["admission"] = true.into();
    let admission: Manifest = serde_json::from_value(explicit).unwrap();
    assert_ne!(admission.fingerprint(&hash), legacy_fingerprint);
    assert!(admission
        .grows_over(&legacy)
        .iter()
        .any(|g| g.field == "host.admission"));
    assert!(!admission.permissions.is_pure_class());
}

#[test]
fn live_logs_grow_permissions_and_require_explicit_consent() {
    use oxidepm_adapter_proto::Manifest;

    let mut value = serde_json::json!({
        "schema": 1, "name": "notifier", "kind": "service", "version": "0.1.0",
        "summary": "Send notifications", "protocol": [1], "exec": "notifier", "min_daemon": "0.4.0",
        "permissions": {"host": {"level": "read", "scope": "opted-in"}}
    });
    let old: Manifest = serde_json::from_value(value.clone()).unwrap();
    let hash = "a".repeat(64);
    assert_eq!(old.fingerprint(&hash), "6c250bd853c11744");
    assert!(old.permissions.is_pure_class());

    value["permissions"]["events"] = serde_json::json!(["log"]);
    let new: Manifest = serde_json::from_value(value).unwrap();
    assert!(!new.permissions.is_pure_class());
    assert!(new
        .permissions
        .broad_items()
        .iter()
        .any(|item| item.contains("live app logs")));
    assert!(new
        .grows_over(&old)
        .iter()
        .any(|item| item.field == "events"));
    assert_ne!(new.fingerprint(&hash), old.fingerprint(&hash));
}

#[test]
fn live_log_batch_uses_protocol_one_wire_values() {
    let data = serde_json::json!({
        "lines": [{
            "stream": "stderr",
            "seq": 17,
            "ts": "2026-01-16T12:00:00.001Z",
            "level": "warn",
            "line": "[WARN] missing cache entry",
            "untrusted": true
        }]
    });
    let batch: LogBatchData = serde_json::from_value(data.clone()).unwrap();
    assert_eq!(batch.lines[0].stream, LogStream::Stderr);
    assert_eq!(batch.lines[0].level, LogLevel::Warn);
    assert_eq!(serde_json::to_value(batch).unwrap(), data);
    assert_eq!(oxidepm_adapter_proto::SUPPORTED_PROTOCOLS, &[1]);
}

#[test]
fn provider_secret_result_debug_is_redacted() {
    let result = ProviderSecretResult {
        value: "sensitive-marker-value".to_string(),
    };
    let rendered = format!("{result:?}");
    assert!(!rendered.contains("sensitive-marker-value"), "{rendered}");
    assert!(rendered.contains("<redacted>"), "{rendered}");
    assert_eq!(
        oxidepm_adapter_proto::codes::name_for_rpc_code(
            oxidepm_adapter_proto::codes::rpc::SECRET_DENIED
        ),
        Some(oxidepm_adapter_proto::codes::E_SECRET_DENIED)
    );
    assert_eq!(
        oxidepm_adapter_proto::codes::name_for_rpc_code(
            oxidepm_adapter_proto::codes::rpc::SECRET_UNKNOWN
        ),
        Some(oxidepm_adapter_proto::codes::E_SECRET_UNKNOWN)
    );
}
