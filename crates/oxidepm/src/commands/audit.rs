//! `oxidepm audit`: read the audit log.
//!
//! The files are read directly, like `logs` does, so the command works with the daemon down.
//! Every string that came from an actor goes through the terminal sanitizer before it is printed.

use anyhow::{bail, Result};
use oxidepm_core::audit_chain::TornWrite;
use oxidepm_core::audit_read::{self, AuditReadError, Checkpoint, Filter};
use oxidepm_core::constants::{AUDIT_LOG_FILE, AUDIT_SECURITY_FILE};
use oxidepm_core::Paths;
use oxidepm_time::{SignedDuration, Timestamp};
use serde_json::{json, Value};
use std::path::Path;

use crate::cli::{parse_duration, AuditArgs};
use crate::output::{is_json_mode, print_info, sanitize_terminal};
use crate::style::{self, Role, Theme};

pub enum AuditExit {
    Success = 0,
    Broken = 3,
    CheckpointOutsideWindow = 4,
}

/// The time `--since` means: a length of time ago (`30m`) or an RFC 3339 time.
pub fn parse_since(text: &str, now: Timestamp) -> Result<Timestamp> {
    if let Ok(t) = Timestamp::parse_rfc3339(text.trim()) {
        return Ok(t);
    }
    match parse_duration(text) {
        Ok(secs) => i64::try_from(secs)
            .ok()
            .and_then(|s| now.checked_sub(SignedDuration::from_secs(s)))
            .ok_or_else(|| anyhow::anyhow!("--since duration '{text}' is out of range")),
        Err(_) => bail!("--since wants a length of time such as 30m, 2h or 1d, or an RFC 3339 time, not '{text}'"),
    }
}

fn format_read_error(error: AuditReadError, for_verify: bool) -> anyhow::Error {
    match error {
        AuditReadError::Io { path, source } => anyhow::anyhow!(
            "cannot read {}: {source}",
            sanitize_terminal(&path.to_string_lossy())
        ),
        AuditReadError::NotRegular { path } => anyhow::anyhow!(
            "{} is not a regular audit file",
            sanitize_terminal(&path.to_string_lossy())
        ),
        AuditReadError::Rotated => {
            if for_verify {
                anyhow::anyhow!("audit files rotated during verification; try again")
            } else {
                anyhow::anyhow!("audit files rotated during the read; try again")
            }
        }
        AuditReadError::BadExpectHead => {
            anyhow::anyhow!("--expect-head requires 12 to 32 hex digits")
        }
    }
}

fn verify_series(dir: &Path, file: &str, expected: Option<&str>) -> Result<AuditExit> {
    let report = audit_read::verify_series(dir, file, expected)
        .map_err(|err| format_read_error(err, true))?;
    let verdict = report.verdict;
    let checkpoint = report.checkpoint;
    let checkpoint_outside_window = report.checkpoint_outside_window;

    let first_ts = verdict.first_ts.as_deref().map(sanitize_terminal);
    let last_ts = verdict.last_ts.as_deref().map(sanitize_terminal);
    let head = verdict.head.as_deref().map(sanitize_terminal);
    let ok = verdict.broken.is_none();
    let json_mode = is_json_mode();
    if json_mode {
        let broken = verdict.broken.as_ref().map(|broken| {
            json!({
                "file": sanitize_terminal(&broken.at.file),
                "line": broken.at.line,
                "seq": broken.at.seq,
                "reason": sanitize_terminal(broken.reason),
            })
        });
        println!(
            "{}",
            json!({
                "file": sanitize_terminal(file),
                "ok": ok,
                "lines": verdict.lines,
                "first_ts": first_ts,
                "last_ts": last_ts,
                "head": head,
                "break": broken,
            })
        );
    } else if let Some(broken) = &verdict.broken {
        let file = sanitize_terminal(&broken.at.file);
        let reason = sanitize_terminal(broken.reason);
        if broken.at.line == 0 {
            println!("audit chain BROKEN in {file}: {reason} (series is empty)");
        } else {
            println!(
                "audit chain BROKEN at line {} of {file}: {reason}",
                broken.at.line
            );
        }
    } else if let Some(head) = head {
        println!(
            "audit chain ok: {} lines from {} to {}, head {}",
            verdict.lines,
            first_ts.as_deref().unwrap_or("unknown"),
            last_ts.as_deref().unwrap_or("unknown"),
            &head[..12],
        );
    } else {
        println!("audit chain ok: 0 lines");
    }
    if verdict.window_starts_after_rotation {
        let warning =
            "window starts after rotation; earlier lines were rotated away and are not covered";
        if json_mode {
            eprintln!("{warning}");
        } else {
            println!("{warning}");
        }
    }
    for TornWrite {
        file,
        line,
        recovered,
    } in verdict.torn_writes
    {
        let file = sanitize_terminal(&file);
        if recovered {
            eprintln!("recovered torn write at {file}:{line}");
        } else {
            eprintln!("{file}:{line}: torn last line skipped");
        }
    }
    if let Some(Checkpoint {
        file,
        line,
        following,
    }) = checkpoint
    {
        let file = sanitize_terminal(&file);
        let records = if following == 1 {
            "record follows"
        } else {
            "records follow"
        };
        let message = format!("checkpoint found at line {line} of {file} ({following} {records})");
        if json_mode {
            eprintln!("{message}");
        } else {
            println!("{message}");
        }
    }
    if checkpoint_outside_window {
        eprintln!("warning: checkpoint not in the retained window");
        Ok(AuditExit::CheckpointOutsideWindow)
    } else if ok {
        Ok(AuditExit::Success)
    } else {
        Ok(AuditExit::Broken)
    }
}

/// One line of text for a record. Everything an actor could have written is sanitized.
pub fn format_line(line: &Value) -> String {
    let text = |v: &Value| sanitize_terminal(v.as_str().unwrap_or(""));
    let ts = text(&line["ts"]);
    let seq = line["seq"].as_u64().unwrap_or(0);
    let head = format!("{ts} #{seq:<6}");
    let actor = if line["actor"].is_object() {
        format!(
            "{}:{}",
            text(&line["actor"]["class"]),
            text(&line["actor"]["label"])
        )
    } else {
        String::new()
    };
    let target = if let Some(targets) = line["targets"].as_array() {
        let names: Vec<String> = targets.iter().map(|t| text(&t["name"])).collect();
        let more = line["targets_more"]
            .as_u64()
            .map(|n| format!(" (+{n} more)"))
            .unwrap_or_default();
        format!("{}{}", names.join(","), more)
    } else {
        text(&line["selector"])
    };
    match line["phase"].as_str().unwrap_or("") {
        "decision" => {
            let verdict = match line["decision"].as_str() {
                Some("deny") => format!(
                    "DENIED {}: {}",
                    text(&line["deny"]["code"]),
                    text(&line["deny"]["why"])
                ),
                _ => "allow".to_string(),
            };
            let mut out = format!(
                "{head} {actor} {} [{}] {verdict}",
                text(&line["op"]),
                text(&line["tier"])
            );
            if !target.is_empty() {
                out.push_str(&format!(" {target}"));
            }
            if let Some(count) = line["count"].as_u64() {
                out.push_str(&format!(
                    " x{count} ({} .. {})",
                    text(&line["first"]),
                    text(&line["last"])
                ));
            }
            if line["dry_run"].as_bool() == Some(true) {
                out.push_str(" (dry run)");
            }
            if let Some(program) = line["program"].as_str() {
                out.push_str(&format!(
                    " program={} argc={}",
                    sanitize_terminal(program),
                    line["argc"].as_u64().unwrap_or(0)
                ));
            }
            out
        }
        "result" => {
            let ok = if line["ok"].as_bool() == Some(true) {
                "ok"
            } else {
                "FAILED"
            };
            let code = line["code"]
                .as_str()
                .map(|c| format!(" {}", sanitize_terminal(c)))
                .unwrap_or_default();
            format!(
                "{head} result {} {ok}{code} changed={} failed={} {}ms",
                text(&line["req"]),
                line["changed"].as_u64().unwrap_or(0),
                line["failed"].as_u64().unwrap_or(0),
                line["ms"].as_u64().unwrap_or(0)
            )
        }
        "rate_limited" => format!(
            "{head} {actor} rate limited x{} ({} .. {})",
            line["count"].as_u64().unwrap_or(0),
            text(&line["first"]),
            text(&line["last"])
        ),
        "note" if line["reap"].is_object() => {
            let list = if line["reap"]["list"].as_bool() == Some(true) {
                " --list"
            } else {
                ""
            };
            format!(
                "{head} {actor} {}{list} {target} ({}) PIDs {}",
                text(&line["op"]),
                text(&line["reap"]["method"]),
                line["reap"]["pids"]
            )
        }
        "note" => {
            let name = text(&line["adapter"]["name"]);
            let dropped = line["dropped"]
                .as_u64()
                .map(|n| format!(" {n} line(s) could not be written"))
                .unwrap_or_default();
            format!("{head} note {name} {}{dropped}", text(&line["text"]))
        }
        "adapter" => format!(
            "{head} adapter {} {} {} {}",
            text(&line["adapter"]["name"]),
            text(&line["adapter"]["event"]),
            text(&line["adapter"]["version"]),
            text(&line["adapter"]["sha12"])
        ),
        "plan" => format!(
            "{head} plan {} program={} argc={}",
            text(&line["req"]),
            text(&line["program"]),
            line["argc"].as_u64().unwrap_or(0)
        ),
        other => format!("{head} {}", sanitize_terminal(other)),
    }
}

pub fn execute(args: AuditArgs) -> Result<AuditExit> {
    let paths = Paths::from_env()?;
    let file = if args.security {
        AUDIT_SECURITY_FILE
    } else {
        AUDIT_LOG_FILE
    };
    if args.verify {
        return verify_series(&paths.audit_dir(), file, args.expect_head.as_deref());
    }

    let filter = Filter {
        app: None,
        actor: args.actor.filter(|a| !a.is_empty()),
        op: args.op.filter(|o| !o.is_empty()),
        since: args
            .since
            .as_deref()
            .map(|s| parse_since(s, Timestamp::now()))
            .transpose()?,
    };
    let shown = audit_read::tail(&paths.audit_dir(), file, &filter, args.tail, usize::MAX)
        .map_err(|err| format_read_error(err, false))?
        .lines;

    if is_json_mode() {
        // one object per line; JSON escapes control characters, so this is safe on a terminal
        for line in &shown {
            println!("{}", serde_json::to_string(line)?);
        }
        return Ok(AuditExit::Success);
    }
    if shown.is_empty() {
        print_info(&format!(
            "No audit records in {}",
            paths.audit_dir().join(file).display()
        ));
        return Ok(AuditExit::Success);
    }
    let theme = style::out();
    for line in &shown {
        println!("{}", paint_line(&theme, line, &format_line(line)));
    }
    Ok(AuditExit::Success)
}

/// A formatted record as a terminal shows it: the time and sequence number recede, and a denial,
/// a failure or a rate limit takes the colour of what happened. The words are never changed.
fn paint_line(theme: &Theme, line: &Value, text: &str) -> String {
    let role = match line["phase"].as_str().unwrap_or("") {
        "decision" if line["decision"].as_str() == Some("deny") => Some(Role::Bad),
        "result" if line["ok"].as_bool() != Some(true) => Some(Role::Bad),
        "rate_limited" => Some(Role::Warn),
        _ => None,
    };
    // the head is "<time> #<seq>", the sequence number padded to six columns
    let head = text
        .find(" #")
        .map(|at| (at + 8).min(text.len()))
        .filter(|at| text.is_char_boundary(*at))
        .unwrap_or(0);
    let (head, rest) = text.split_at(head);
    let rest = match role {
        Some(role) => theme.paint(role, rest),
        None => rest.to_string(),
    };
    format!("{}{rest}", theme.paint(Role::Dim, head))
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxidepm_core::audit_read::select;
    use serde_json::json;

    #[test]
    fn since_takes_a_length_of_time_or_a_time() {
        let now = Timestamp::parse_rfc3339("2026-11-02T12:00:00Z").unwrap();
        assert_eq!(
            parse_since("30m", now).unwrap().rfc3339_plus00(),
            "2026-11-02T11:30:00+00:00"
        );
        assert_eq!(
            parse_since("1d", now).unwrap().rfc3339_plus00(),
            "2026-11-01T12:00:00+00:00"
        );
        assert_eq!(
            parse_since("2026-11-02T08:00:00Z", now)
                .unwrap()
                .rfc3339_plus00(),
            "2026-11-02T08:00:00+00:00"
        );
        assert!(parse_since("yesterday", now).is_err());
    }

    #[test]
    fn a_terminal_sets_off_denials_and_a_pipe_gets_the_line_as_it_is() {
        let denied = json!({"seq":7,"ts":"2026-11-02T10:00:00.000Z","phase":"decision","req":"r1","op":"stop","tier":"caution","decision":"deny","deny":{"code":"E_POLICY_DENIED","why":"protected"},"actor":{"class":"ai","label":"a"}});
        let allowed = json!({"seq":8,"ts":"2026-11-02T10:00:01.000Z","phase":"decision","req":"r2","op":"status","tier":"safe","decision":"allow","actor":{"class":"ai","label":"a"}});
        let text = format_line(&denied);
        assert_eq!(paint_line(&Theme::PLAIN, &denied, &text), text);
        let terminal = Theme::detect(&|_| None, true);
        assert_eq!(
            paint_line(&terminal, &denied, &text),
            "\x1b[2m2026-11-02T10:00:00.000Z #7     \x1b[0m\x1b[31m ai:a stop [caution] DENIED E_POLICY_DENIED: protected\x1b[0m"
        );
        let text = format_line(&allowed);
        assert_eq!(
            paint_line(&terminal, &allowed, &text),
            "\x1b[2m2026-11-02T10:00:01.000Z #8     \x1b[0m ai:a status [safe] allow"
        );
    }

    #[test]
    fn a_filter_keeps_the_result_of_a_request_it_keeps() {
        let lines = vec![
            json!({"seq":1,"ts":"2026-11-02T10:00:00.000Z","phase":"decision","req":"r1","op":"stop","actor":{"class":"ai","label":"a"}}),
            json!({"seq":2,"ts":"2026-11-02T10:00:00.100Z","phase":"result","req":"r1","ok":true}),
            json!({"seq":3,"ts":"2026-11-02T10:00:01.000Z","phase":"decision","req":"r2","op":"stop","actor":{"class":"human","label":"cli"}}),
            json!({"seq":4,"ts":"2026-11-02T10:00:01.100Z","phase":"result","req":"r2","ok":true}),
        ];
        let filter = Filter {
            actor: Some("ai".into()),
            ..Filter::default()
        };
        let kept = select(lines.clone(), &filter, 10);
        let seqs: Vec<u64> = kept.iter().map(|l| l["seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, [1, 2]);
        let kept = select(lines.clone(), &Filter::default(), 3);
        let seqs: Vec<u64> = kept.iter().map(|l| l["seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, [2, 3, 4], "the newest three");
        let filter = Filter {
            actor: Some("human:cli".into()),
            op: Some("stop".into()),
            ..Filter::default()
        };
        assert_eq!(select(lines, &filter, 10).len(), 2);
    }
}

#[cfg(test)]
mod since_tests {
    use super::*;

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../oxidepm-core/tests/fixtures/timestamp_cases.rs"
        ));
    }

    fn at(secs: i64, nanos: u32) -> Timestamp {
        Timestamp::from_unix(secs, nanos).unwrap()
    }

    fn parts(time: Timestamp) -> (i64, u32) {
        (time.unix_seconds(), time.subsec_nanos())
    }

    /// 2026-12-10T12:34:56.5Z
    fn now() -> Timestamp {
        at(1_796_906_096, 500_000_000)
    }

    #[test]
    fn since_reads_a_time_with_the_strict_rfc3339_profile() {
        cases::check_timestamp_reader(cases::Profile::Strict, |text| {
            // a text that is not a time falls through to the length reader, which refuses all
            // of these (none is only digits and unit letters)
            let read = parse_since(text, now()).ok().map(parts);
            if text.trim() != text {
                // `--since` trims the text first; the profile itself refuses surrounding space
                assert_eq!(
                    read,
                    parse_since(text.trim(), now()).ok().map(parts),
                    "{text:?}"
                );
                return None;
            }
            read
        });
    }

    #[test]
    fn since_trims_the_text_before_reading_a_time() {
        for text in [
            " 2026-12-10T12:34:56Z",
            "2026-12-10T12:34:56Z\n",
            "\t2026-12-10T12:34:56Z ",
        ] {
            assert_eq!(
                parse_since(text, now()).map(parts).ok(),
                Some((1_796_906_096, 0)),
                "{text:?}"
            );
        }
    }

    #[test]
    fn since_reads_a_length_of_time_back_from_now() {
        for (text, want) in [
            ("90", (1_796_906_006, 500_000_000)),
            ("1s", (1_796_906_095, 500_000_000)),
            ("30m", (1_796_904_296, 500_000_000)),
            ("2h", (1_796_898_896, 500_000_000)),
            ("1d", (1_796_819_696, 500_000_000)),
            ("1d2h", (1_796_812_496, 500_000_000)),
        ] {
            assert_eq!(
                parse_since(text, now()).map(parts).ok(),
                Some(want),
                "{text}"
            );
        }
        assert!(parse_since("0s", now()).is_err());
        assert!(parse_since("1w", now()).is_err());
        assert!(parse_since("", now()).is_err());
    }
}
