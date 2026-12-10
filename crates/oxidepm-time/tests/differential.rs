//! Compares every written form and every reader with chrono, which wrote and read these texts
//! before. Runs only with the `chrono-compat` feature.
#![cfg(feature = "chrono-compat")]

use chrono::{DateTime, NaiveDate, SecondsFormat, TimeZone, Utc};
use oxidepm_time::{Date, Precision, Timestamp};

const START: i64 = 0; // 1970-01-01T00:00:00Z
const END: i64 = 4_102_444_800; // 2100-01-01T00:00:00Z
const RANDOM_INSTANTS: usize = 200_000;

/// A small fixed generator so every run checks the same instants.
struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

const EDGE_NANOS: &[u32] = &[
    0,
    1,
    9,
    10,
    999,
    1_000,
    1_001,
    100_000,
    999_999,
    1_000_000,
    1_000_001,
    100_000_000,
    120_000_000,
    123_400_000,
    123_456_000,
    123_456_780,
    500_000_000,
    999_000_000,
    999_999_000,
    999_999_999,
];

fn nanos_of(rng: &mut SplitMix) -> u32 {
    match rng.below(5) {
        0 => EDGE_NANOS[rng.below(EDGE_NANOS.len() as u64) as usize],
        1 => rng.below(1_000) as u32 * 1_000_000,
        2 => rng.below(1_000_000) as u32 * 1_000,
        3 => 0,
        _ => rng.below(1_000_000_000) as u32,
    }
}

fn instants() -> Vec<(i64, u32)> {
    let mut rng = SplitMix(0x6f78_6964_6570_6d01);
    let mut out = Vec::with_capacity(RANDOM_INSTANTS + 4096);
    for _ in 0..RANDOM_INSTANTS {
        let secs = START + rng.below((END - START) as u64) as i64;
        out.push((secs, nanos_of(&mut rng)));
    }
    let mut edges = vec![START, END - 1];
    for year in [1972, 2000, 2024, 2036, 2096] {
        let feb29 = Utc
            .with_ymd_and_hms(year, 2, 29, 0, 0, 0)
            .unwrap()
            .timestamp();
        edges.extend([feb29 - 1, feb29, feb29 + 86_399, feb29 + 86_400]);
    }
    for year in 1970..2100 {
        let new_year = Utc
            .with_ymd_and_hms(year, 1, 1, 0, 0, 0)
            .unwrap()
            .timestamp();
        edges.extend([new_year - 1, new_year]);
    }
    edges.push(i32::MAX as i64);
    edges.push(i32::MAX as i64 + 1);
    for secs in edges {
        for &nanos in EDGE_NANOS {
            out.push((secs, nanos));
        }
    }
    out
}

const PATTERNS: &[&str] = &[
    "%Y-%m-%dT%H:%M:%SZ",
    "%Y-%m-%d %H:%M:%S%.3f",
    "%Y-%m-%d %H:%M UTC",
    "%Y%m%d-%H%M%S",
    "%Y-%m-%d",
    "%H:%M:%S%.6f %%",
    "%Y-%m-%dT%H:%M:%S%.9fZ",
];

#[test]
fn every_written_form_matches_chrono_for_random_and_edge_instants() {
    let all = instants();
    assert!(all.len() >= RANDOM_INSTANTS);
    for (secs, nanos) in all {
        let ours = Timestamp::from_unix(secs, nanos).unwrap();
        let theirs = Utc.timestamp_opt(secs, nanos).unwrap();
        let context = || format!("{secs}.{nanos:09}");
        assert_eq!(
            ours.rfc3339(Precision::Auto),
            theirs.to_rfc3339_opts(SecondsFormat::AutoSi, true),
            "{}",
            context()
        );
        for (p, f) in [
            (Precision::Secs, SecondsFormat::Secs),
            (Precision::Millis, SecondsFormat::Millis),
            (Precision::Micros, SecondsFormat::Micros),
            (Precision::Nanos, SecondsFormat::Nanos),
        ] {
            assert_eq!(
                ours.rfc3339(p),
                theirs.to_rfc3339_opts(f, true),
                "{}",
                context()
            );
        }
        assert_eq!(ours.rfc3339_plus00(), theirs.to_rfc3339(), "{}", context());
        assert_eq!(
            ours.format_secs_z(),
            theirs.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            "{}",
            context()
        );
        for pattern in PATTERNS {
            assert_eq!(
                ours.strftime(pattern),
                theirs.format(pattern).to_string(),
                "{pattern} {}",
                context()
            );
        }
        assert_eq!(ours.display_utc(), theirs.to_string(), "{}", context());
        assert_eq!(format!("{ours:?}"), format!("{theirs:?}"), "{}", context());
        assert_eq!(
            serde_json::to_string(&ours).unwrap(),
            serde_json::to_string(&theirs).unwrap(),
            "{}",
            context()
        );
        assert_eq!(ours.unix_seconds(), theirs.timestamp());
        assert_eq!(ours.unix_millis(), theirs.timestamp_millis());
        assert_eq!(ours.subsec_nanos(), theirs.timestamp_subsec_nanos());
        let date = ours.date();
        assert_eq!(NaiveDate::from(date), theirs.date_naive());
        assert_eq!(date.to_string(), theirs.date_naive().to_string());
        assert_eq!(format!("{date:?}"), format!("{:?}", theirs.date_naive()));
        assert_eq!(
            serde_json::to_string(&date).unwrap(),
            serde_json::to_string(&theirs.date_naive()).unwrap()
        );
        assert_eq!(DateTime::<Utc>::from(ours), theirs);
        assert_eq!(Timestamp::try_from(theirs).unwrap(), ours);
    }
}

#[test]
fn instants_before_1970_and_far_years_match_chrono() {
    let mut rng = SplitMix(0x7072_652d_3139_3730);
    let low = Timestamp::MIN.unix_seconds() + 1;
    let high = Timestamp::MAX.unix_seconds();
    for _ in 0..20_000 {
        let secs = low + rng.below((high - low) as u64) as i64;
        let nanos = nanos_of(&mut rng);
        let ours = Timestamp::from_unix(secs, nanos).unwrap();
        let theirs = Utc.timestamp_opt(secs, nanos).unwrap();
        assert_eq!(
            ours.rfc3339(Precision::Auto),
            theirs.to_rfc3339_opts(SecondsFormat::AutoSi, true)
        );
        assert_eq!(ours.rfc3339_plus00(), theirs.to_rfc3339());
        assert_eq!(ours.display_utc(), theirs.to_string());
        assert_eq!(
            ours.strftime("%Y%m%d-%H%M%S%.3f"),
            theirs.format("%Y%m%d-%H%M%S%.3f").to_string()
        );
        assert_eq!(ours.unix_millis(), theirs.timestamp_millis());
        assert_eq!(ours.date().to_string(), theirs.date_naive().to_string());
    }
}

#[test]
fn ordering_and_arithmetic_match_chrono() {
    let all = instants();
    let mut rng = SplitMix(0x006f_7264_6572);
    for pair in all.chunks(2).take(50_000) {
        let [(a_s, a_n), (b_s, b_n)] = [pair[0], pair[pair.len() - 1]];
        let (a, b) = (
            Timestamp::from_unix(a_s, a_n).unwrap(),
            Timestamp::from_unix(b_s, b_n).unwrap(),
        );
        let (ca, cb) = (
            Utc.timestamp_opt(a_s, a_n).unwrap(),
            Utc.timestamp_opt(b_s, b_n).unwrap(),
        );
        assert_eq!(a.cmp(&b), ca.cmp(&cb));
        let ours = b - a;
        let theirs = cb - ca;
        assert_eq!(ours.as_secs(), theirs.num_seconds());
        assert_eq!(ours.subsec_nanos(), theirs.subsec_nanos());
        let step = rng.below(10_000_000_000) as i64 - 5_000_000_000;
        let moved = a + oxidepm_time::SignedDuration::from_millis(step);
        let chrono_moved = ca + chrono::Duration::milliseconds(step);
        assert_eq!(DateTime::<Utc>::from(moved), chrono_moved);
        let days = rng.below(40_000);
        let date = a.date();
        assert_eq!(
            date.checked_add_days(days).map(NaiveDate::from),
            ca.date_naive().checked_add_days(chrono::Days::new(days))
        );
        assert_eq!(
            date.checked_sub_days(days).map(NaiveDate::from),
            ca.date_naive().checked_sub_days(chrono::Days::new(days))
        );
        assert_eq!(
            date.at_midnight_utc().map(DateTime::<Utc>::from),
            Some(ca.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc())
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Readers.

/// What each reader gave for one text: the instant, or the reason it refused.
type Read = Result<(i64, u32), String>;

fn chrono_strict(text: &str) -> Read {
    DateTime::parse_from_rfc3339(text)
        .map(|t| (t.timestamp(), t.timestamp_subsec_nanos()))
        .map_err(|e| e.to_string())
}

fn chrono_relaxed(text: &str) -> Read {
    text.parse::<DateTime<Utc>>()
        .map(|t| (t.timestamp(), t.timestamp_subsec_nanos()))
        .map_err(|e| e.to_string())
}

fn ours(read: fn(&str) -> Result<Timestamp, oxidepm_time::ParseError>, text: &str) -> Read {
    read(text)
        .map(|t| (t.unix_seconds(), t.subsec_nanos()))
        .map_err(|e| e.to_string())
}

/// Whether chrono's answer for this text is one this crate is allowed to give differently: a
/// leap second (held as the last nanosecond of second 59) or an instant outside the range.
fn allowed_difference(theirs: &Read, mine: &Read) -> bool {
    match (theirs, mine) {
        (Ok((secs, nanos)), Ok((my_secs, my_nanos))) => {
            *nanos >= 1_000_000_000 && my_secs == secs && *my_nanos == 999_999_999
        }
        (Ok((secs, _)), Err(reason)) => {
            reason == "input is out of range"
                && (*secs > Timestamp::MAX.unix_seconds() || *secs < Timestamp::MIN.unix_seconds())
        }
        _ => false,
    }
}

fn compare(
    name: &str,
    texts: &[String],
    chrono: fn(&str) -> Read,
    mine: fn(&str) -> Result<Timestamp, oxidepm_time::ParseError>,
) -> (usize, usize, usize) {
    let (mut accepted, mut refused, mut allowed) = (0, 0, 0);
    let mut failures = Vec::new();
    for text in texts {
        let theirs = chrono(text);
        let got = ours(mine, text);
        if theirs == got {
            if got.is_ok() {
                accepted += 1;
            } else {
                refused += 1;
            }
        } else if allowed_difference(&theirs, &got) {
            allowed += 1;
        } else {
            failures.push(format!("{name} {text:?}: chrono {theirs:?}, ours {got:?}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} texts differ:\n{}",
        failures.len(),
        texts.len(),
        failures[..failures.len().min(40)].join("\n")
    );
    (accepted, refused, allowed)
}

const SEEDS: &[&str] = &[
    "2026-12-10T12:34:56Z",
    "2026-12-10T12:34:56.123400Z",
    "2026-12-10T12:34:56.123456789+00:00",
    "2026-12-10t12:34:56z",
    "2026-12-10 12:34:56-07:00",
    "2026-12-10T12:34:56.1234567891+05:30",
    "2026-12-10T23:59:60Z",
    "2026-12-10T23:59:60.5+01:00",
    "1970-01-01T00:00:00Z",
    "1969-12-31T23:59:59.999999999Z",
    "2000-02-29T00:00:00Z",
    "2100-02-28T23:59:59Z",
    "9999-12-30T22:00:00.999999999Z",
    "9999-12-31T23:59:59Z",
    "0000-01-01T00:00:00Z",
    "2026-12-10T12:34:56\u{2212}03:00",
    "2026-12-10 12:34:56 UTC",
    "2026-12-10 12:34:56 utc",
    "2026-12-10T12:34:56+0530",
    "2026-12-10T12:34:56 +05 30",
    "2026-12-10 12:34:56.5 +05:30 ",
    " 2026-12-10T12:34:56Z",
    "+2026-12-10T12:34:56Z",
    "-0001-12-31T00:00:00Z",
    "+12026-12-10T12:34:56Z",
    "2026-1-5T1:2:3Z",
    "2026 - 12 - 10 T 12 : 34 : 56 Z",
    "2026-12-10T12:34:56+99:59",
    "2026-12-10T12:34:56-23:59",
    "2026-12-10T12:34:56.Z",
    "2026-12-10T12:34Z",
];

/// Edits applied to every seed to probe the edges of each reader.
fn mutations(seed: &str) -> Vec<String> {
    let mut out = vec![seed.to_string()];
    let swaps: &[(&str, &str)] = &[
        ("T", " "),
        ("T", "t"),
        ("T", "_"),
        ("T", "  "),
        ("Z", "z"),
        ("Z", "+00:00"),
        ("Z", "-00:00"),
        ("Z", "+0000"),
        ("Z", " UTC"),
        ("Z", "UTC"),
        ("Z", " Z"),
        ("Z", ""),
        ("Z", "+00"),
        ("Z", "+00:"),
        ("Z", "+24:00"),
        ("Z", "+23:59"),
        ("Z", "-23:60"),
        ("Z", "\u{2212}01:00"),
        ("Z", "GMT"),
        ("+00:00", "Z"),
        ("+00:00", "+00 00"),
        ("+00:00", "+00::00"),
        ("-07:00", "-0700"),
        ("-07:00", "-07"),
        (":", "::"),
        (":", " : "),
        (":", ""),
        ("-", "/"),
        ("-", " - "),
        ("-", "--"),
        ("-12-", "-13-"),
        ("-12-", "-00-"),
        ("-12-", "-2-"),
        ("-10", "-31"),
        ("-10", "-32"),
        ("-10", "-1"),
        ("-10T", "-10TT"),
        ("12:", "24:"),
        ("12:", "23:"),
        ("12:", "2:"),
        (":34", ":60"),
        (":34", ":4"),
        (":56", ":60"),
        (":56", ":61"),
        (":56", ":6"),
        (":59", ":60"),
        (".", ","),
        (".", ".."),
        (".123400", ".1234001234"),
        (".123400", ""),
        (".123400", "."),
        ("2026", "02026"),
        ("2026", "+2026"),
        ("2026", "-2026"),
        ("2026", "26"),
        ("2026", "+12026"),
        ("2026", "-12026"),
        ("2026", "9999"),
        ("2026", "+9999"),
        ("2026", "-9999"),
    ];
    for (from, to) in swaps {
        if seed.contains(from) {
            out.push(seed.replacen(from, to, 1));
        }
    }
    for fraction in [
        "",
        ".",
        ".1",
        ".12",
        ".123",
        ".1234",
        ".12345678",
        ".123456789",
        ".9999999999",
        ".000000000001",
    ] {
        for at in [":56", ":59", ":00", ":60"] {
            if let Some(i) = seed.find(&format!("{at}Z")) {
                let mut s = seed.to_string();
                s.insert_str(i + at.len(), fraction);
                out.push(s);
            }
        }
    }
    for suffix in [
        " ", "  ", "\t", "\n", "x", "Z", " UTC", "\u{a0}", "\u{3000}", "0",
    ] {
        out.push(format!("{seed}{suffix}"));
    }
    for prefix in [" ", "\t", "x", "+", "-", "0"] {
        out.push(format!("{prefix}{seed}"));
    }
    for cut in 0..seed.len() {
        if seed.is_char_boundary(cut) {
            out.push(seed[..cut].to_string());
        }
    }
    let bytes: Vec<char> = seed.chars().collect();
    for i in 0..bytes.len() {
        let mut deleted = bytes.clone();
        deleted.remove(i);
        out.push(deleted.into_iter().collect());
        for replace in ['0', '9', ' ', ':', '-', 'T', '+'] {
            let mut changed = bytes.clone();
            changed[i] = replace;
            out.push(changed.into_iter().collect());
        }
    }
    out
}

fn corpus() -> Vec<String> {
    let mut texts: Vec<String> = SEEDS.iter().flat_map(|s| mutations(s)).collect();
    for (secs, nanos) in instants().into_iter().step_by(97).take(2_000) {
        let t = Utc.timestamp_opt(secs, nanos).unwrap();
        texts.push(t.to_rfc3339_opts(SecondsFormat::AutoSi, true));
        texts.push(t.to_rfc3339());
        texts.push(t.to_string());
        let offset = chrono::FixedOffset::east_opt((secs % 86_399) as i32 - 43_199).unwrap();
        texts.push(
            t.with_timezone(&offset)
                .to_rfc3339_opts(SecondsFormat::Nanos, false),
        );
    }
    texts.sort();
    texts.dedup();
    texts
}

#[test]
fn the_strict_reader_matches_chrono_on_a_corpus_and_its_mutations() {
    let texts = corpus();
    let (accepted, refused, allowed) =
        compare("strict", &texts, chrono_strict, Timestamp::parse_rfc3339);
    println!("strict: {} texts, {accepted} accepted alike, {refused} refused alike, {allowed} allowed differences", texts.len());
    assert!(
        accepted > 5_000 && refused > 5_000 && allowed < 200,
        "{accepted} {refused} {allowed}"
    );
}

#[test]
fn the_relaxed_reader_matches_chrono_on_a_corpus_and_its_mutations() {
    let texts = corpus();
    let (accepted, refused, allowed) =
        compare("relaxed", &texts, chrono_relaxed, Timestamp::parse_relaxed);
    println!("relaxed: {} texts, {accepted} accepted alike, {refused} refused alike, {allowed} allowed differences", texts.len());
    assert!(
        accepted > 8_000 && refused > 4_000 && allowed < 500,
        "{accepted} {refused} {allowed}"
    );
    let serde = |text: &str| -> Read {
        serde_json::from_value::<DateTime<Utc>>(serde_json::json!(text))
            .map(|t| (t.timestamp(), t.timestamp_subsec_nanos()))
            .map_err(|e| e.to_string())
    };
    for text in texts.iter().step_by(7) {
        let theirs = serde(text);
        let mine = serde_json::from_value::<Timestamp>(serde_json::json!(text))
            .map(|t| (t.unix_seconds(), t.subsec_nanos()))
            .map_err(|e| e.to_string());
        if theirs != mine {
            assert!(
                allowed_difference(&theirs, &mine),
                "{text:?}: chrono {theirs:?}, ours {mine:?}"
            );
        }
    }
}

fn date_corpus() -> Vec<String> {
    let seeds = [
        "2026-12-10",
        "2000-02-29",
        "2026-02-29",
        "2026-1-5",
        "+2026-12-10",
        "-0001-12-31",
        "+12026-12-10",
        "9999-12-31",
        "-9999-01-01",
        "0000-01-01",
        "2026 - 12 - 10",
        "02026-12-10",
    ];
    let mut texts = Vec::new();
    for seed in seeds {
        texts.push(seed.to_string());
        for suffix in [" ", "  ", "\t", "x", "T", "T00:00:00", "-", "\u{a0}"] {
            texts.push(format!("{seed}{suffix}"));
        }
        for prefix in [" ", "+", "-", "0"] {
            texts.push(format!("{prefix}{seed}"));
        }
        for cut in 0..seed.len() {
            texts.push(seed[..cut].to_string());
        }
        let chars: Vec<char> = seed.chars().collect();
        for i in 0..chars.len() {
            let mut deleted = chars.clone();
            deleted.remove(i);
            texts.push(deleted.into_iter().collect());
            for replace in ['0', '1', '9', ' ', '-', '/', '+'] {
                let mut changed = chars.clone();
                changed[i] = replace;
                texts.push(changed.into_iter().collect());
                let mut inserted = chars.clone();
                inserted.insert(i, replace);
                texts.push(inserted.into_iter().collect());
            }
        }
    }
    let mut rng = SplitMix(0x6461_7465);
    for _ in 0..5_000 {
        let day = NaiveDate::from_num_days_from_ce_opt(rng.below(3_652_059) as i32 + 1).unwrap();
        texts.push(day.to_string());
        texts.push(day.format("%Y-%-m-%-d").to_string());
    }
    texts.sort();
    texts.dedup();
    texts
}

fn date_read(result: Result<Date, oxidepm_time::ParseError>) -> Result<(i32, u32, u32), String> {
    result
        .map(|d| (d.year(), d.month(), d.day()))
        .map_err(|e| e.to_string())
}

fn naive_read(result: chrono::ParseResult<NaiveDate>) -> Result<(i32, u32, u32), String> {
    use chrono::Datelike;
    result
        .map(|d| (d.year(), d.month(), d.day()))
        .map_err(|e| e.to_string())
}

/// A date chrono accepts outside this crate's years -9999..=9999, refused here as out of range.
fn date_allowed(
    theirs: &Result<(i32, u32, u32), String>,
    mine: &Result<(i32, u32, u32), String>,
) -> bool {
    let out_of_range = mine
        .as_ref()
        .err()
        .is_some_and(|e| e == "input is out of range");
    matches!(theirs, Ok((year, _, _)) if out_of_range && !(-9999..=9999).contains(year))
}

#[test]
fn the_date_readers_match_chrono_on_a_corpus_and_its_mutations() {
    let texts = date_corpus();
    let (mut alike, mut allowed) = (0, 0);
    for text in &texts {
        for (name, theirs, mine) in [
            (
                "parse",
                naive_read(text.parse::<NaiveDate>()),
                date_read(Date::parse_ymd(text)),
            ),
            (
                "pattern",
                naive_read(NaiveDate::parse_from_str(text, "%Y-%m-%d")),
                date_read(Date::parse_ymd_pattern(text)),
            ),
            (
                "serde",
                serde_json::from_value::<NaiveDate>(serde_json::json!(text))
                    .map(|d| {
                        use chrono::Datelike;
                        (d.year(), d.month(), d.day())
                    })
                    .map_err(|e| e.to_string()),
                serde_json::from_value::<Date>(serde_json::json!(text))
                    .map(|d| (d.year(), d.month(), d.day()))
                    .map_err(|e| e.to_string()),
            ),
        ] {
            if theirs == mine {
                alike += 1;
            } else {
                allowed += 1;
                assert!(
                    date_allowed(&theirs, &mine),
                    "{name} {text:?}: chrono {theirs:?}, ours {mine:?}"
                );
            }
        }
    }
    println!(
        "dates: {} texts, {alike} answers alike, {allowed} allowed differences",
        texts.len()
    );
    assert!(allowed < 500, "{allowed}");
}
