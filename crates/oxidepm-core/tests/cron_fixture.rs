//! Golden fixture test for `oxidepm_core::cron::normalize_cron`.
//!
//! Checks accept/reject verdicts and the next five UTC fire times across
//! boundary start instants against the recorded fixture file.

use std::collections::BTreeSet;
use std::path::PathBuf;

use oxidepm_core::cron::normalize_cron;
use oxidepm_core::error::Error;
use oxidepm_time::{Precision, Timestamp};

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cron_golden.txt")
}

fn unescape_field(s: &str) -> String {
    let s = s
        .strip_prefix('|')
        .and_then(|s| s.strip_suffix('|'))
        .expect("pipe-delimited expression in cron fixture");
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next().expect("dangling escape in cron fixture") {
                '\\' => out.push('\\'),
                't' => out.push('\t'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                other => panic!("unknown escape \\{other} in cron fixture"),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn next_five(expr: &str, start_rfc3339: &str) -> Result<Vec<String>, Error> {
    let schedule = normalize_cron(expr)?;
    let start = Timestamp::parse_rfc3339(start_rfc3339).expect("valid start instant");
    let fires = schedule
        .after(start)
        .take(5)
        .map(|ts| ts.rfc3339(Precision::Secs))
        .collect();
    Ok(fires)
}

#[test]
fn cron_schedule_matches_golden_fixture() {
    let text = std::fs::read_to_string(fixture_path()).expect("read cron golden fixture");
    let mut expressions = BTreeSet::new();
    let mut accepted_rows = 0usize;
    let mut rejected_rows = 0usize;
    let mut total_fires = 0usize;

    for (line_no, line) in text.lines().enumerate() {
        let parts: Vec<&str> = line.split('\t').collect();
        match parts.as_slice() {
            ["R", raw_expr] => {
                let expr = unescape_field(raw_expr);
                expressions.insert(expr.clone());
                rejected_rows += 1;
                let err = normalize_cron(&expr).expect_err(&format!(
                    "line {}: expected {expr:?} to be rejected",
                    line_no + 1
                ));
                assert!(
                    matches!(err, Error::InvalidSpec(_)),
                    "line {}: expected InvalidSpec for {expr:?}, got {err:?}",
                    line_no + 1
                );
                let prefix = format!("invalid cron expression '{expr}': ");
                assert!(
                    err.to_string().contains(&prefix),
                    "line {}: error {:?} missing prefix {:?}",
                    line_no + 1,
                    err.to_string(),
                    prefix
                );
            }
            ["A", raw_expr, start, raw_fires] => {
                let expr = unescape_field(raw_expr);
                expressions.insert(expr.clone());
                accepted_rows += 1;
                let expected: Vec<String> = if *raw_fires == "none" {
                    Vec::new()
                } else {
                    raw_fires.split(',').map(str::to_string).collect()
                };
                total_fires += expected.len();
                let actual = next_five(&expr, start).unwrap_or_else(|e| {
                    panic!(
                        "line {}: expected {expr:?} to be accepted (start {start}), got {e}",
                        line_no + 1
                    )
                });
                assert_eq!(
                    actual,
                    expected,
                    "line {}: fire times mismatch for {expr:?} after {start}",
                    line_no + 1
                );
            }
            _ => panic!("line {}: malformed fixture row: {line:?}", line_no + 1),
        }
    }

    assert!(
        expressions.len() >= 2000,
        "expected >= 2000 distinct expressions in fixture, found {}",
        expressions.len()
    );
    assert!(accepted_rows > 0 && rejected_rows > 0 && total_fires > 0);
}
