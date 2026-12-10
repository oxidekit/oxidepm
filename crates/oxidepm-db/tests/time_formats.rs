//! The exact text of every stored time, and the texts each stored time is read back from.

use chrono::{DateTime, Utc};
use oxidepm_core::approval::{Approval, ApprovalState};
use oxidepm_core::{AppSpec, Runtime};
use oxidepm_db::{AppRecord, Database, Desired, NewHold};
use sqlx::Row;
use tempfile::TempDir;

#[allow(dead_code)]
mod cases {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../oxidepm-core/tests/fixtures/timestamp_cases.rs"
    ));
}

use cases::{check_timestamp_reader, Profile};

type Time = DateTime<Utc>;

fn at(secs: i64, nanos: u32) -> Time {
    DateTime::from_timestamp(secs, nanos).unwrap()
}

fn parts(time: Time) -> (i64, u32) {
    (time.timestamp(), time.timestamp_subsec_nanos())
}

/// 2026-12-10T12:34:56Z
const BASE: i64 = 1_796_906_096;

/// (instant, AutoSi with `Z`, nanoseconds with `Z`, AutoSi with `+00:00`)
const STORED: &[((i64, u32), &str, &str, &str)] = &[
    (
        (BASE, 0),
        "2026-12-10T12:34:56Z",
        "2026-12-10T12:34:56.000000000Z",
        "2026-12-10T12:34:56+00:00",
    ),
    (
        (BASE, 1_000),
        "2026-12-10T12:34:56.000001Z",
        "2026-12-10T12:34:56.000001000Z",
        "2026-12-10T12:34:56.000001+00:00",
    ),
    (
        (BASE, 100_000),
        "2026-12-10T12:34:56.000100Z",
        "2026-12-10T12:34:56.000100000Z",
        "2026-12-10T12:34:56.000100+00:00",
    ),
    (
        (BASE, 120_000_000),
        "2026-12-10T12:34:56.120Z",
        "2026-12-10T12:34:56.120000000Z",
        "2026-12-10T12:34:56.120+00:00",
    ),
    (
        (BASE, 123_400_000),
        "2026-12-10T12:34:56.123400Z",
        "2026-12-10T12:34:56.123400000Z",
        "2026-12-10T12:34:56.123400+00:00",
    ),
    (
        (BASE, 123_456_780),
        "2026-12-10T12:34:56.123456780Z",
        "2026-12-10T12:34:56.123456780Z",
        "2026-12-10T12:34:56.123456780+00:00",
    ),
    (
        (BASE, 123_456_789),
        "2026-12-10T12:34:56.123456789Z",
        "2026-12-10T12:34:56.123456789Z",
        "2026-12-10T12:34:56.123456789+00:00",
    ),
    (
        (BASE, 999_999_999),
        "2026-12-10T12:34:56.999999999Z",
        "2026-12-10T12:34:56.999999999Z",
        "2026-12-10T12:34:56.999999999+00:00",
    ),
    (
        (0, 0),
        "1970-01-01T00:00:00Z",
        "1970-01-01T00:00:00.000000000Z",
        "1970-01-01T00:00:00+00:00",
    ),
    (
        (4_102_444_799, 500_000_000),
        "2099-12-31T23:59:59.500Z",
        "2099-12-31T23:59:59.500000000Z",
        "2099-12-31T23:59:59.500+00:00",
    ),
];

async fn open() -> (Database, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::new(&dir.path().join("state.db")).await.unwrap();
    (db, dir)
}

fn spec(name: &str, created_at: Time) -> AppSpec {
    let mut spec = AppSpec::new(name.into(), Runtime::CMD, "true".into(), "/".into());
    spec.created_at = created_at;
    spec
}

fn approval(index: u32, created_at: Time) -> Approval {
    Approval {
        id: format!("apr_{index:032x}"),
        requester: "ai:publisher".into(),
        requester_via: "agent".into(),
        kind: "repo.publish".into(),
        subject: "release-notes".into(),
        subject_sha256: None,
        purpose: "Publish the release notes".into(),
        state: ApprovalState::Pending,
        created_at,
        expires_at: created_at,
        decider: None,
        decided_at: None,
        decision_note: None,
        consumed_at: None,
        handler: None,
        payload: None,
    }
}

async fn texts(db: &Database, sql: &str, id: i64) -> Vec<Option<String>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .bind(id)
        .fetch_one(db.pool())
        .await
        .unwrap();
    (0..row.len()).map(|i| row.get(i)).collect()
}

async fn set_text(db: &Database, sql: &str, text: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .bind(text)
        .execute(db.pool())
        .await
        .unwrap();
}

/// `YYYY-MM-DDTHH:MM:SS`, then no fraction or 3, 6 or 9 digits, then `Z`.
fn is_auto_z(text: &str) -> bool {
    let bytes = text.as_bytes();
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    if bytes.len() < 20 || !text.is_ascii() || !text.ends_with('Z') {
        return false;
    }
    let fraction = &bytes[19..bytes.len() - 1];
    digits(0..4)
        && bytes[4] == b'-'
        && digits(5..7)
        && bytes[7] == b'-'
        && digits(8..10)
        && bytes[10] == b'T'
        && digits(11..13)
        && bytes[13] == b':'
        && digits(14..16)
        && bytes[16] == b':'
        && digits(17..19)
        && (fraction.is_empty()
            || (matches!(fraction.len(), 4 | 7 | 10)
                && fraction[0] == b'.'
                && fraction[1..].iter().all(u8::is_ascii_digit)))
}

#[tokio::test]
async fn app_rows_store_created_at_as_rfc3339_with_z_and_the_shortest_si_fraction() {
    let (db, _dir) = open().await;
    for (index, ((secs, nanos), auto, _, _)) in STORED.iter().enumerate() {
        let name = format!("app-{index}");
        let id = db
            .apps()
            .insert_with(&spec(&name, at(*secs, *nanos)), None, Desired::Running)
            .await
            .unwrap();
        let row = texts(
            &db,
            "SELECT created_at, updated_at, spec_json FROM apps WHERE id = ?",
            i64::from(id),
        )
        .await;
        assert_eq!(row[0].as_deref(), Some(*auto));
        let updated = row[1].clone().unwrap();
        assert!(is_auto_z(&updated), "{updated}");
        let json: serde_json::Value = serde_json::from_str(row[2].as_deref().unwrap()).unwrap();
        assert_eq!(json["created_at"], *auto);
        let Some(AppRecord::Ok { spec, .. }) = db.apps().record_by_id(id).await.unwrap() else {
            panic!("app {id} did not read back");
        };
        assert_eq!(parts(spec.created_at), (*secs, *nanos));
    }
}

#[tokio::test]
async fn app_created_at_is_read_with_the_strict_rfc3339_profile() {
    let (db, _dir) = open().await;
    let id = db
        .apps()
        .insert_with(&spec("reader", at(BASE, 0)), None, Desired::Running)
        .await
        .unwrap();
    let mut results = Vec::new();
    for text in all_texts() {
        set_text(&db, "UPDATE apps SET created_at = ?", text).await;
        let read = match db.apps().record_by_id(id).await.unwrap() {
            Some(AppRecord::Ok { spec, .. }) => Some(parts(spec.created_at)),
            Some(AppRecord::Broken { .. }) => None,
            None => panic!("app {id} is gone"),
        };
        results.push((text, read));
    }
    check_timestamp_reader(Profile::Strict, |text| lookup(&results, text));
    for historic in [
        "2026-12-10T12:34:56Z",
        "2026-12-10T12:34:56.123400Z",
        "2026-12-10T12:34:56.123400+00:00",
        "2026-12-10T12:34:56.123400000Z",
    ] {
        assert!(lookup(&results, historic).is_some(), "{historic}");
    }
}

#[tokio::test]
async fn approval_rows_store_every_time_with_nine_fraction_digits() {
    let (db, _dir) = open().await;
    for (index, ((secs, nanos), _, stamped, _)) in STORED.iter().enumerate() {
        let row = approval(index as u32, at(*secs, *nanos));
        db.approvals().create(&row, "publisher").await.unwrap();
        let stored = sqlx::query("SELECT created_at, expires_at FROM approvals WHERE id = ?")
            .bind(&row.id)
            .fetch_one(db.pool())
            .await
            .unwrap();
        for column in ["created_at", "expires_at"] {
            let text: String = stored.get(column);
            assert_eq!(text, *stamped);
            assert_eq!(text.len(), 30);
        }
        let read = db.approvals().get(&row.id).await.unwrap().unwrap();
        assert_eq!(read, row);
        // pending rows are limited per requester: settle this one before the next
        sqlx::query("UPDATE approvals SET state = 'expired' WHERE id = ?")
            .bind(&row.id)
            .execute(db.pool())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn approval_decisions_are_stored_with_nine_fraction_digits() {
    let (db, _dir) = open().await;
    let row = approval(1, at(BASE, 0));
    db.approvals().create(&row, "publisher").await.unwrap();
    let mut approved = row.clone();
    approved.state = ApprovalState::Approved;
    approved.decider = Some("human:operator".into());
    approved.decided_at = Some(at(BASE, 120_000_000));
    approved.decision_note = Some("Checked".into());
    db.approvals()
        .transition(&approved, ApprovalState::Pending, || true)
        .await
        .unwrap();
    let mut consumed = approved.clone();
    consumed.state = ApprovalState::Consumed;
    consumed.consumed_at = Some(at(BASE, 123_400_000));
    db.approvals()
        .transition(&consumed, ApprovalState::Approved, || true)
        .await
        .unwrap();
    let stored = sqlx::query("SELECT decided_at, consumed_at FROM approvals WHERE id = ?")
        .bind(&row.id)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(
        stored.get::<String, _>("decided_at"),
        "2026-12-10T12:34:56.120000000Z"
    );
    assert_eq!(
        stored.get::<String, _>("consumed_at"),
        "2026-12-10T12:34:56.123400000Z"
    );
    assert_eq!(
        db.approvals().get(&row.id).await.unwrap().unwrap(),
        consumed
    );
}

#[tokio::test]
async fn approvals_are_listed_newest_first_by_their_stored_text() {
    let (db, _dir) = open().await;
    let order = [
        (BASE, 100_000_000),
        (BASE, 99_999_999),
        (BASE + 1, 0),
        (BASE, 999_999_999),
        (BASE, 1),
        (BASE, 0),
        (BASE, 10),
    ];
    for (index, (secs, nanos)) in order.iter().enumerate() {
        let mut row = approval(index as u32, at(*secs, *nanos));
        row.requester = format!("ai:publisher-{index}");
        db.approvals()
            .create(&row, &format!("publisher-{index}"))
            .await
            .unwrap();
    }
    let listed: Vec<(i64, u32)> = db
        .approvals()
        .list(None, None, 0)
        .await
        .unwrap()
        .iter()
        .map(|row| parts(row.created_at))
        .collect();
    let mut newest_first = order.to_vec();
    newest_first.sort_by(|a, b| b.cmp(a));
    assert_eq!(listed, newest_first);
}

#[tokio::test]
async fn approval_times_are_read_with_the_relaxed_rfc3339_profile() {
    let (db, _dir) = open().await;
    let row = approval(1, at(BASE, 0));
    db.approvals().create(&row, "publisher").await.unwrap();
    let mut results = Vec::new();
    for text in all_texts() {
        set_text(&db, "UPDATE approvals SET created_at = ?", text).await;
        let read = db
            .approvals()
            .get(&row.id)
            .await
            .ok()
            .map(|row| parts(row.unwrap().created_at));
        results.push((text, read));
    }
    check_timestamp_reader(Profile::Relaxed, |text| lookup(&results, text));
}

async fn worker(db: &Database) -> u32 {
    db.apps()
        .insert_with(&spec("worker", at(BASE, 0)), None, Desired::Running)
        .await
        .unwrap()
}

fn hold(expires: Option<Time>, set_at: Time) -> NewHold {
    NewHold {
        reason: "Maintenance".into(),
        expires,
        setter: "human:operator".into(),
        set_at,
        gate_crash_restarts: true,
    }
}

#[tokio::test]
async fn hold_rows_store_times_as_rfc3339_with_plus_zero_offset() {
    let (db, _dir) = open().await;
    let id = worker(&db).await;
    for ((secs, nanos), _, _, plus00) in STORED {
        let value = hold(Some(at(*secs, *nanos)), at(*secs, *nanos));
        db.holds().set(id, value.clone()).await.unwrap();
        let row = texts(
            &db,
            "SELECT expires, set_at FROM app_holds WHERE app_id = ?",
            i64::from(id),
        )
        .await;
        assert_eq!(row[0].as_deref(), Some(*plus00));
        assert_eq!(row[1].as_deref(), Some(*plus00));
        let listed = db.holds().list().await.unwrap();
        assert_eq!(listed[0].value, value);
    }
    db.holds().set(id, hold(None, at(BASE, 0))).await.unwrap();
    let row = texts(
        &db,
        "SELECT expires, set_at FROM app_holds WHERE app_id = ?",
        i64::from(id),
    )
    .await;
    assert_eq!(row[0], None);
    assert_eq!(row[1].as_deref(), Some("2026-12-10T12:34:56+00:00"));
}

#[tokio::test]
async fn hold_times_are_read_with_the_relaxed_rfc3339_profile() {
    let (db, _dir) = open().await;
    let id = worker(&db).await;
    db.holds()
        .set(id, hold(Some(at(BASE, 0)), at(BASE, 0)))
        .await
        .unwrap();
    for column in ["expires", "set_at"] {
        let mut results = Vec::new();
        for text in all_texts() {
            set_text(&db, &format!("UPDATE app_holds SET {column} = ?"), text).await;
            let read = db.holds().list().await.ok().map(|rows| {
                let value = &rows[0].value;
                parts(match column {
                    "expires" => value.expires.unwrap(),
                    _ => value.set_at,
                })
            });
            results.push((text, read));
        }
        set_text(
            &db,
            &format!("UPDATE app_holds SET {column} = ?"),
            "2026-12-10T12:34:56+00:00",
        )
        .await;
        check_timestamp_reader(Profile::Relaxed, |text| lookup(&results, text));
    }
}

fn all_texts() -> impl Iterator<Item = &'static str> {
    cases::TIMESTAMP_CASES
        .iter()
        .chain(cases::LEAP_SECOND_CASES)
        .chain(cases::FAR_CASES)
        .map(|case| case.0)
}

fn lookup(results: &[(&str, Option<(i64, u32)>)], text: &str) -> Option<(i64, u32)> {
    results
        .iter()
        .find(|(t, _)| *t == text)
        .unwrap_or_else(|| panic!("{text:?} was not tried"))
        .1
}
