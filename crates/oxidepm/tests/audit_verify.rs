//! Verify audit files without starting a daemon.

mod common;

use common::TestHome;
use oxidepm_core::audit_chain::{link, GENESIS};
use serde_json::{json, Value};
use std::process::Output;

const MAIN: &str = "audit.jsonl";
const SECURITY: &str = "audit-security.jsonl";
const TS: &str = "2026-11-02T09:00:00.000Z";

fn record(seq: u64, prev: &str) -> String {
    json!({"seq": seq, "prev": prev, "ts": TS, "text": "original"}).to_string()
}

fn chain() -> [String; 3] {
    let first = record(1, GENESIS);
    let second = record(2, &link(first.as_bytes()));
    let third = record(3, &link(second.as_bytes()));
    [first, second, third]
}

fn write(home: &TestHome, file: &str, contents: impl AsRef<[u8]>) {
    let dir = home.oxidepm_dir().join("audit");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(file), contents).unwrap();
}

fn verify(home: &TestHome, flags: &[&str]) -> Output {
    home.cmd()
        .args(["audit", "--verify"])
        .args(flags)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> &str {
    std::str::from_utf8(&output.stdout).unwrap()
}

fn stderr(output: &Output) -> &str {
    std::str::from_utf8(&output.stderr).unwrap()
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
}

#[test]
fn a_clean_series_verifies() {
    let home = TestHome::new();
    let lines = chain();
    write(&home, MAIN, lines.join("\n") + "\n");
    let output = verify(&home, &[]);
    assert_exit(&output, 0);
    assert_eq!(
        stdout(&output),
        format!(
            "audit chain ok: 3 lines from {TS} to {TS}, head {}\n",
            &link(lines[2].as_bytes())[..12]
        )
    );
    assert!(stderr(&output).is_empty());
}

#[test]
fn an_edited_line_is_reported_with_its_file_and_line() {
    let home = TestHome::new();
    let [first, second, third] = chain();
    write(
        &home,
        "audit.1.jsonl",
        format!(
            "{first}\n{}\n{third}\n",
            second.replace("original", "edited")
        ),
    );
    let output = verify(&home, &[]);
    assert_exit(&output, 3);
    assert_eq!(
        stdout(&output),
        "audit chain BROKEN at line 3 of audit.1.jsonl: previous hash does not match\n"
    );
}

#[test]
fn a_removed_line_is_reported() {
    let home = TestHome::new();
    let [first, _, third] = chain();
    write(&home, MAIN, format!("{first}\n{third}\n"));
    let output = verify(&home, &[]);
    assert_exit(&output, 3);
    assert!(stdout(&output).starts_with("audit chain BROKEN at line 2 of audit.jsonl:"));

    // A sequence gap is visible even in legacy records without hash links.
    write(&home, MAIN, "{\"seq\":1}\n{\"seq\":3}\n");
    let output = verify(&home, &[]);
    assert_exit(&output, 3);
    assert!(stdout(&output).contains("sequence gap"));
}

#[test]
fn a_reordered_pair_is_reported() {
    let home = TestHome::new();
    let [first, second, third] = chain();
    write(&home, MAIN, format!("{first}\n{third}\n{second}\n"));
    let output = verify(&home, &[]);
    assert_exit(&output, 3);
    assert!(stdout(&output).starts_with("audit chain BROKEN at line 2 of audit.jsonl:"));
}

#[test]
fn a_torn_last_line_is_a_warning_not_a_break() {
    let home = TestHome::new();
    let [first, second, third] = chain();
    let mut older = format!("{first}\n{{\"seq\":2,\"text\":\"").into_bytes();
    older.push(0xe2); // an unfinished UTF-8 character
    write(&home, "audit.1.jsonl", older);
    write(&home, MAIN, format!("{second}\n{third}\n{{\"seq\":"));
    let output = verify(&home, &["--json"]);
    assert_exit(&output, 0);
    assert!(stderr(&output).contains("audit.1.jsonl:2: torn last line skipped"));
    assert!(stderr(&output).contains("audit.jsonl:3: torn last line skipped"));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["lines"], 3);
    assert_eq!(value["head"], link(third.as_bytes()));
}

#[test]
fn malformed_json_in_the_middle_is_reported() {
    let home = TestHome::new();
    let [first, second, _] = chain();
    write(&home, MAIN, format!("{first}\n{{\"seq\":\n{second}\n"));
    let output = verify(&home, &[]);
    assert_exit(&output, 3);
    assert_eq!(
        stdout(&output),
        "audit chain BROKEN at line 2 of audit.jsonl: invalid JSON\n"
    );
}

#[test]
fn a_series_across_rotated_files_verifies_and_says_where_the_window_starts() {
    let home = TestHome::new();
    let [_, second, third] = chain();
    write(&home, "audit-security.1.jsonl", format!("{second}\n"));
    write(&home, SECURITY, format!("{third}\n"));
    write(&home, MAIN, "{\"seq\":0}\nbad\n{\"seq\":1}\n");
    write(
        &home,
        "audit-security.10.jsonl",
        "outside the retained series",
    );
    let output = verify(&home, &["--security"]);
    assert_exit(&output, 0);
    assert!(stdout(&output).starts_with("audit chain ok: 2 lines"));
    assert!(stdout(&output).contains(
        "window starts after rotation; earlier lines were rotated away and are not covered"
    ));
}

#[test]
fn an_old_series_without_hashes_verifies_from_its_first_hashed_line() {
    let home = TestHome::new();
    let old = format!(r#"{{ "seq": 1, "ts": "{TS}" }}"#);
    write(&home, MAIN, format!("{old}\r\n"));
    assert_exit(&verify(&home, &[]), 0);

    // CR is part of the stored line. Only LF separates records.
    let first_hashed = record(2, &link(format!("{old}\r").as_bytes()));
    write(&home, MAIN, format!("{old}\r\n{first_hashed}\n"));
    let output = verify(&home, &[]);
    assert_exit(&output, 0);
    assert!(stdout(&output).starts_with("audit chain ok: 2 lines"));
}

#[test]
fn expect_head_matches_and_mismatches() {
    let home = TestHome::new();
    let lines = chain();
    write(&home, MAIN, lines.join("\n") + "\n");
    let head = link(lines[2].as_bytes());
    for prefix in [head.to_uppercase(), head[..12].to_string()] {
        assert_exit(&verify(&home, &["--expect-head", &prefix]), 0);
    }
    let earlier = link(lines[1].as_bytes());
    let output = verify(&home, &["--expect-head", &earlier]);
    assert_exit(&output, 3);
    assert_eq!(
        stdout(&output),
        "audit chain BROKEN at line 3 of audit.jsonl: expected head does not match\n"
    );
    assert_exit(&verify(&home, &["--expect-head", &head[..11]]), 1);
    let output = home
        .cmd()
        .args(["audit", "--expect-head", &head])
        .output()
        .unwrap();
    assert_exit(&output, 2);
}

#[test]
fn json_output_has_the_documented_keys() {
    let home = TestHome::new();
    let [first, second, _] = chain();
    write(&home, MAIN, format!("{first}\n{second}\n"));
    let output = verify(&home, &["--json"]);
    assert_exit(&output, 0);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        value,
        json!({
            "file": MAIN, "ok": true, "lines": 2, "first_ts": TS, "last_ts": TS,
            "head": link(second.as_bytes()), "break": null
        })
    );
    let edited = first.replace("original", "edited");
    write(&home, MAIN, format!("{edited}\n{second}\n"));
    let output = verify(&home, &["--json"]);
    assert_exit(&output, 3);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["ok"], false);
    assert_eq!(
        value["break"],
        json!({"file":MAIN, "line":2, "seq":2, "reason":"previous hash does not match"})
    );
}

#[test]
fn timestamps_are_sanitized_in_text_and_json() {
    let home = TestHome::new();
    let first = json!({"seq": 1, "prev": GENESIS, "ts": "t\u{1b}\n"}).to_string();
    write(&home, MAIN, format!("{first}\n"));
    let output = verify(&home, &[]);
    assert_exit(&output, 0);
    assert!(stdout(&output).contains("from t�� to t��"));
    let output = verify(&home, &["--json"]);
    assert_exit(&output, 0);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["first_ts"], "t��");
}

#[test]
fn exit_codes() {
    let home = TestHome::new();
    assert_exit(&verify(&home, &[]), 0);
    write(&home, MAIN, "bad\n{\"seq\":1}\n");
    assert_exit(&verify(&home, &[]), 3);

    let path = home.oxidepm_dir().join("audit").join(MAIN);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let output = verify(&home, &[]);
    assert_exit(&output, 1);
    assert!(stderr(&output).contains(MAIN));
}
