//! Golden fixture test for `oxidepm_core::cron::normalize_cron`.
//!
//! Records accept/reject verdicts and the next five UTC fire times for a large
//! corpus of cron expressions across boundary start instants, then checks the
//! scheduler against the recorded file.

use std::collections::BTreeSet;
use std::path::PathBuf;

use chrono::{DateTime, SecondsFormat, Utc};
use oxidepm_core::cron::normalize_cron;
use oxidepm_core::error::Error;

const STARTS: [&str; 7] = [
    "2026-12-10T12:34:56.5Z",
    "2026-12-31T23:59:59Z",
    "2027-02-28T23:59:59Z",
    "2028-02-28T12:00:00Z",
    "2028-02-29T23:59:59.999999999Z",
    "2099-12-31T23:59:58Z",
    "2100-12-31T23:59:59Z",
];

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cron_golden.txt")
}

fn escape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

fn unescape_field(s: &str) -> String {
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
    let start: DateTime<Utc> = DateTime::parse_from_rfc3339(start_rfc3339)
        .expect("valid start instant")
        .with_timezone(&Utc);
    let fires = schedule
        .after(&start)
        .take(5)
        .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Secs, true))
        .collect();
    Ok(fires)
}

fn build_corpus() -> Vec<String> {
    let mut set = BTreeSet::new();
    let mut add = |s: &str| {
        set.insert(s.to_string());
    };

    // Existing unit tests and README/examples expressions.
    for expr in [
        "0 4 * * *",
        "0 3 * * *",
        "0 4 * * 1-5",
        "0 4 * * MON-5",
        "0 4 * * 1-FRI",
        "0 4 * * 1",
        "0 4 * * 0",
        "0 4 * * 7",
        "0 4 * * 1,3",
        "0 4 * * 5-7",
        "0 4 * * 1-5/2",
        "0 4 * * MON",
        "0 4 * * */2",
        "*/10 * * * * *",
        "0 0 4 * * 1",
        "0 0 4 * * * 2099",
        "nonsense",
        "",
        "   ",
        "\t",
        "* * * *",
        "0 4 * * 8",
        "0 4 * * 5-1",
        "0 4 * * 1/2",
        "0 4 * * -1",
        "0 4 * * 1-",
        "0 4 * * */x",
        "61 4 * * *",
        "0 25 * * *",
        "0 4 * * * * * *",
        "0 0 4 * * * 2099 2100",
        "@daily",
        "@hourly",
        "@weekly",
        "@monthly",
        "@yearly",
        "@reboot",
        "@dailyBla",
        " @daily ",
        "*",
        "* *",
        "* * *",
        "* * * * * * * *",
        "* * * * * *foo *",
        "* * * * * * * foo",
        "  0   4\t*\n*\r*  ",
        "0\u{00A0}4 * * *",
        "  0  0  4  *  *  *  ",
        "\t0\t0\t4\t*\t*\t*\t2028\t",
    ] {
        add(expr);
    }

    // Read every restart_cron example from README.md and examples/.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let re = regex::Regex::new(r#"restart_cron\s*=\s*"([^"]*)""#).unwrap();
    let mut doc_files = vec![root.join("README.md")];
    if let Ok(entries) = std::fs::read_dir(root.join("examples")) {
        for entry in entries.flatten() {
            doc_files.push(entry.path());
        }
    }
    for file in doc_files {
        if let Ok(text) = std::fs::read_to_string(&file) {
            for cap in re.captures_iter(&text) {
                add(&cap[1]);
            }
        }
    }

    // Per-field tokens for 5-field expressions.
    let min_tokens = [
        "*",
        "0",
        "1",
        "5",
        "30",
        "59",
        "60",
        "61",
        "00",
        "05",
        "007",
        "0-59",
        "0-60",
        "10-20",
        "20-10",
        "5-5",
        "*/1",
        "*/5",
        "*/15",
        "*/59",
        "*/60",
        "*/61",
        "*/0",
        "*/x",
        "0/15",
        "5/15",
        "59/1",
        "59/59",
        "59/60",
        "60/1",
        "10-20/3",
        "10-20/0",
        "10-20/59",
        "10-20/60",
        "0,15,30,45",
        "0-5,55-59/2",
        "1,2,3/5",
        "1,2,3/60",
        "?",
        "?/2",
        "MON",
        "JAN",
        ",1",
        "1,",
        "1,,2",
        ",,",
        "1-",
        "-1",
        "1/",
        "/2",
        "1-2-3",
        "1/2/3",
        "10-12/*",
        "10-12/10-12",
        "99999999999",
        "0-99999999999",
        "*/99999999999",
    ];
    for t in min_tokens {
        add(&format!("{t} 4 * * *"));
    }

    let hour_tokens = [
        "*",
        "0",
        "1",
        "12",
        "23",
        "24",
        "25",
        "00",
        "04",
        "0-23",
        "0-24",
        "9-17",
        "17-9",
        "8-8",
        "*/1",
        "*/4",
        "*/12",
        "*/23",
        "*/24",
        "*/25",
        "*/0",
        "*/x",
        "0/6",
        "2/6",
        "23/1",
        "23/23",
        "23/24",
        "24/1",
        "8-20/3",
        "8-20/0",
        "8-20/23",
        "8-20/24",
        "0,6,12,18",
        "0-3,20-23/2",
        "?",
        "?/2",
        "MON",
        "JAN",
        ",1",
        "1,",
        "1,,2",
        "1-",
        "-1",
        "1/",
        "/2",
        "10-12/*",
        "99999999999",
    ];
    for t in hour_tokens {
        add(&format!("0 {t} * * *"));
    }

    let dom_tokens = [
        "*",
        "?",
        "?/1",
        "?/2",
        "?/31",
        "?/32",
        "?/0",
        "?,1",
        "1,?",
        "?,?",
        "0",
        "1",
        "15",
        "28",
        "29",
        "30",
        "31",
        "32",
        "01",
        "001",
        "1-31",
        "1-32",
        "0-5",
        "1-15",
        "15-1",
        "10-10",
        "*/1",
        "*/5",
        "*/15",
        "*/31",
        "*/32",
        "*/0",
        "*/x",
        "1/7",
        "15/10",
        "31/1",
        "31/31",
        "31/32",
        "0/5",
        "32/1",
        "1-15/3",
        "1-15/0",
        "1-15/31",
        "1-15/32",
        "1,15,31",
        "1-3,28-31/2",
        "?-5",
        "1-?",
        "?-?",
        "MON",
        "JAN",
        ",1",
        "1,",
        "1,,2",
        "1-",
        "-1",
        "1/",
        "/2",
        "10-12/*",
        "99999999999",
    ];
    for t in dom_tokens {
        add(&format!("0 4 {t} * *"));
    }

    let month_tokens = [
        "*",
        "0",
        "1",
        "2",
        "6",
        "12",
        "13",
        "01",
        "012",
        "1-12",
        "1-13",
        "0-12",
        "3-9",
        "9-3",
        "6-6",
        "*/1",
        "*/3",
        "*/12",
        "*/13",
        "*/0",
        "*/x",
        "1/3",
        "2/4",
        "12/1",
        "12/12",
        "12/13",
        "0/2",
        "13/1",
        "1-12/3",
        "1-12/0",
        "1-12/12",
        "1-12/13",
        "1,6,12",
        "?",
        "?/2",
        "jan",
        "JAN",
        "Jan",
        "january",
        "JANUARY",
        "January",
        "feb",
        "FEB",
        "february",
        "FEBRUARY",
        "February",
        "mar",
        "MAR",
        "march",
        "MARCH",
        "apr",
        "APR",
        "april",
        "APRIL",
        "may",
        "MAY",
        "May",
        "jun",
        "JUN",
        "june",
        "JUNE",
        "jul",
        "JUL",
        "july",
        "JULY",
        "aug",
        "AUG",
        "august",
        "AUGUST",
        "sep",
        "SEP",
        "september",
        "SEPTEMBER",
        "oct",
        "OCT",
        "october",
        "OCTOBER",
        "nov",
        "NOV",
        "november",
        "NOVEMBER",
        "dec",
        "DEC",
        "december",
        "DECEMBER",
        "sept",
        "SEPT",
        "foo",
        "MON",
        "1-DEC",
        "JAN-12",
        "JAN-MAR",
        "jan-dec",
        "February-November",
        "FEB-NOV/2",
        "jan-dec/3",
        "jan-dec/12",
        "jan-dec/13",
        "jan-dec/0",
        "DEC-JAN",
        "MAY-MAY",
        "FEB/2",
        "JAN/3",
        "JAN,JUN,DEC",
        "jan-jun/2,oct-dec",
        "JAN,6,DEC",
        "JAN-FOO",
        "FOO-DEC",
        "FEB-NOV/*",
        ",1",
        "1,",
        "1,,2",
        "1-",
        "-1",
        "1/",
        "/2",
        "99999999999",
    ];
    for t in month_tokens {
        add(&format!("0 4 * {t} *"));
    }

    let dow5_tokens = [
        "*",
        "*/1",
        "*/2",
        "*/7",
        "*/8",
        "*/0",
        "*/x",
        "*/",
        "?",
        "?/2",
        "?,1",
        "1,?",
        "0",
        "1",
        "2",
        "3",
        "4",
        "5",
        "6",
        "7",
        "8",
        "00",
        "01",
        "07",
        "0-0",
        "0-6",
        "0-7",
        "0-8",
        "1-5",
        "1-6",
        "1-7",
        "1-8",
        "5-7",
        "6-7",
        "7-7",
        "5-1",
        "7-1",
        "7-0",
        "6-0",
        "0-6/2",
        "0-7/2",
        "1-5/2",
        "1-7/2",
        "5-7/2",
        "1-5/0",
        "1-5/7",
        "1-5/8",
        "0-7/1",
        "0/2",
        "1/2",
        "5/2",
        "7/1",
        "0,3,6",
        "1,3,5,7",
        "0,7",
        "0,1,2,3,4,5,6",
        "sun",
        "SUN",
        "Sun",
        "sunday",
        "SUNDAY",
        "Sunday",
        "mon",
        "MON",
        "monday",
        "MONDAY",
        "tue",
        "TUE",
        "tues",
        "TUES",
        "Tues",
        "tuesday",
        "TUESDAY",
        "wed",
        "WED",
        "wednesday",
        "WEDNESDAY",
        "thu",
        "THU",
        "thurs",
        "THURS",
        "Thurs",
        "thursday",
        "THURSDAY",
        "fri",
        "FRI",
        "friday",
        "FRIDAY",
        "sat",
        "SAT",
        "saturday",
        "SATURDAY",
        "tuesd",
        "turtle",
        "JAN",
        "bear-owl",
        "MON-TURTLE",
        "SUN-SAT",
        "sun-sat",
        "SUN-SAT/2",
        "MON-FRI",
        "mon-fri",
        "MON-FRI/2",
        "MON-FRI/7",
        "MON-FRI/8",
        "MON-FRI/0",
        "TUES-THURS",
        "tues-thurs/2",
        "FRI-SUN",
        "MON-SUN",
        "SAT-SUN",
        "MON-MON",
        "SUN-SUN",
        "MON/2",
        "Tues/2",
        "MON,WED,FRI",
        "SUN,TUES-THURS/2,SAT",
        "MON-5",
        "1-FRI",
        "0-FRI",
        "MON-7",
        "5-SUN",
        "5-sun",
        "5-SUNDAY",
        "SUN-5",
        "0-SUN",
        "7-SUN",
        "1-FRI/2",
        "MON-5/2",
        "5-SUN/2",
        "FRI-1",
        "6-MON",
        "MON-8",
        "8-MON",
        "MON-0",
        "1-tues",
        "thurs-7",
        "0-tues",
        "tues-7",
        "tues-0",
        "3-THURS",
        "*,1",
        "1,*",
        "MON,1",
        "1,MON",
        "MON-FRI,0",
        "*/2,MON",
        "MON-5,SAT",
        "0-2,FRI-SAT",
        ",1",
        "1,",
        "1,,2",
        "1-",
        "-1",
        "1/",
        "/2",
        "99999999999",
    ];
    for t in dow5_tokens {
        add(&format!("0 4 * * {t}"));
    }

    // Per-field tokens for 6-field and 7-field Quartz expressions.
    let sec_tokens = [
        "*",
        "0",
        "1",
        "30",
        "59",
        "60",
        "00",
        "05",
        "0-59",
        "0-60",
        "0-40",
        "10-20",
        "20-10",
        "0-5,58",
        "0,20,40",
        "*/1",
        "*/10",
        "*/59",
        "*/60",
        "*/61",
        "*/0",
        "5/15",
        "59/1",
        "59/59",
        "59/60",
        "10-20/2",
        "1-5/59",
        "1-5/61",
        "1,2,3/5",
        "1,2,3/60",
        "?",
        "?/2",
        "MON",
        ",1",
        "1,",
        "1,,2",
        "1-",
        "-1",
        "10-12/*",
        "10-12/10-12",
        "99999999999",
    ];
    for t in sec_tokens {
        add(&format!("{t} * * * * *"));
    }

    for t in min_tokens {
        add(&format!("0 {t} * * * *"));
    }
    for t in hour_tokens {
        add(&format!("0 0 {t} * * *"));
    }
    for t in dom_tokens {
        add(&format!("0 0 0 {t} * *"));
    }
    for t in month_tokens {
        add(&format!("0 0 0 * {t} *"));
    }

    let dow6_tokens = [
        "*",
        "?",
        "?/1",
        "?/2",
        "?/7",
        "?/8",
        "?/0",
        "?,1",
        "1,?",
        "?,?",
        "0",
        "1",
        "2",
        "3",
        "4",
        "5",
        "6",
        "7",
        "8",
        "01",
        "07",
        "1-7",
        "1-8",
        "0-7",
        "2-6",
        "1-5",
        "5-1",
        "7-1",
        "1-1",
        "7-7",
        "*/1",
        "*/2",
        "*/7",
        "*/8",
        "*/0",
        "1/2",
        "2/2",
        "7/1",
        "7/7",
        "7/8",
        "0/2",
        "8/1",
        "2-6/2",
        "1-7/2",
        "1-7/7",
        "1-7/8",
        "1-7/0",
        "1,4,7",
        "sun",
        "SUN",
        "sunday",
        "mon",
        "MON",
        "monday",
        "tue",
        "tues",
        "TUES",
        "tuesday",
        "wed",
        "WED",
        "wednesday",
        "thu",
        "thurs",
        "THURS",
        "thursday",
        "fri",
        "FRI",
        "friday",
        "sat",
        "SAT",
        "saturday",
        "turtle",
        "JAN",
        "SUN-SAT",
        "SUN-SAT/2",
        "MON-FRI",
        "MON-FRI/2",
        "MON-FRI/7",
        "MON-FRI/8",
        "MON-FRI/0",
        "TUES-THURS",
        "tues-thurs/2",
        "FRI-SUN",
        "MON-SUN",
        "SAT-SUN",
        "SUN-SUN",
        "MON-MON",
        "MON/2",
        "Tues/2",
        "MON,WED,FRI",
        "MON,3,SAT",
        "MON-5",
        "1-FRI",
        "3-THURS",
        "BEAR-OWL",
        "MON,TURTLE",
        ",1",
        "1,",
        "1,,2",
        "1-",
        "-1",
        "1/",
        "/2",
        "99999999999",
    ];
    for t in dow6_tokens {
        add(&format!("0 0 0 * * {t}"));
    }

    let year_tokens = [
        "*",
        "1969",
        "1970",
        "1971",
        "2026",
        "2027",
        "2028",
        "2029",
        "2030",
        "2099",
        "2100",
        "2101",
        "0",
        "9999",
        "1970-2100",
        "1969-2100",
        "1970-2101",
        "2026-2030",
        "2030-2026",
        "2028-2028",
        "2100-2100",
        "*/1",
        "*/4",
        "*/10",
        "*/100",
        "*/2100",
        "*/2101",
        "*/0",
        "1970/10",
        "2026/4",
        "2026/2100",
        "2026/2101",
        "2100/1",
        "1969/5",
        "2101/1",
        "2020-2040/5",
        "2020-2040/10",
        "2020-2040/2100",
        "2020-2040/2101",
        "2020-2040/2200",
        "2020-2040/0",
        "2026,2028,2100",
        "2026-2028,2099-2100",
        "?",
        "?/2",
        "JAN",
        "MON",
        ",2026",
        "2026,",
        "2026,,2028",
        "2026-",
        "-2026",
        "2026/",
        "/2",
        "99999999999",
    ];
    for t in year_tokens {
        add(&format!("0 0 0 1 1 * {t}"));
        add(&format!("0 0 0 1 1 ? {t}"));
    }

    // Calendar edge cases: leap days, non-existent dates, month-ends, dom+dow AND semantics.
    let edge_doms = [
        "1",
        "13",
        "28",
        "29",
        "30",
        "31",
        "28-31",
        "1,15,29,31",
        "*",
        "?",
    ];
    let edge_months = [
        "1",
        "2",
        "3",
        "4",
        "6",
        "9",
        "11",
        "12",
        "2,4,6,9,11",
        "FEB",
        "DEC",
        "*",
    ];
    let edge_dows = [
        "*",
        "?",
        "1",
        "2",
        "6",
        "7",
        "MON",
        "FRI",
        "SUN",
        "MON-FRI",
        "TUES-THURS",
    ];
    let edge_years = [
        "*",
        "2026",
        "2027",
        "2028",
        "2029",
        "2099",
        "2100",
        "2026-2032/2",
    ];
    for dom in edge_doms {
        for month in edge_months {
            for dow in edge_dows {
                add(&format!("0 0 0 {dom} {month} {dow}"));
            }
        }
    }
    for dom in ["28", "29", "30", "31", "1"] {
        for month in ["1", "2", "4", "12"] {
            for dow in ["*", "?", "1", "3", "6"] {
                for year in edge_years {
                    add(&format!("59 59 23 {dom} {month} {dow} {year}"));
                }
            }
        }
    }

    // Sub-second, rollover, and multi-field step combinations.
    let sub_secs = ["0", "59", "*/15", "5/20", "0,30,59"];
    let sub_mins = ["0", "59", "*/20", "34", "35-59/10"];
    let sub_hours = ["0", "12", "23", "*/8", "12-23/5"];
    for s in sub_secs {
        for m in sub_mins {
            for h in sub_hours {
                add(&format!("{s} {m} {h} * * *"));
            }
        }
    }

    // Additional 5-field combinations mixing dow translation with months and doms.
    let five_doms = ["*", "1", "13", "29", "31", "1-7"];
    let five_months = ["*", "2", "FEB", "DEC", "JAN-MAR/2", "1,12"];
    let five_dows = [
        "*",
        "0",
        "7",
        "1-5",
        "5-7",
        "MON-5",
        "5-SUN",
        "1-5/2",
        "*/2",
        "TUES-THURS",
    ];
    for dom in five_doms {
        for month in five_months {
            for dow in five_dows {
                add(&format!("30 4 {dom} {month} {dow}"));
            }
        }
    }

    set.into_iter().collect()
}

#[test]
#[ignore = "run manually to regenerate tests/fixtures/cron_golden.txt"]
fn generate_cron_golden_fixture() {
    use std::io::Write;

    let corpus = build_corpus();
    assert!(
        corpus.len() >= 2000,
        "corpus must have at least 2000 expressions, got {}",
        corpus.len()
    );

    let path = fixture_path();
    let mut file = std::fs::File::create(&path).expect("create cron golden fixture");
    let mut accepted = 0usize;
    let mut rejected = 0usize;
    let mut fire_rows = 0usize;

    for expr in &corpus {
        let esc = escape_field(expr);
        match normalize_cron(expr) {
            Err(Error::InvalidSpec(_)) => {
                rejected += 1;
                writeln!(file, "R\t{esc}").unwrap();
            }
            Err(other) => panic!("unexpected error variant for {expr:?}: {other}"),
            Ok(_) => {
                accepted += 1;
                let mut exact_fire_start: Option<String> = None;
                for (idx, start) in STARTS.iter().enumerate() {
                    let fires = next_five(expr, start).expect("accepted expression");
                    if idx == 0 {
                        if let Some(first) = fires.first() {
                            exact_fire_start = Some(first.clone());
                        }
                    }
                    fire_rows += 1;
                    writeln!(file, "A\t{esc}\t{start}\t{}", fires.join(",")).unwrap();
                }
                if let Some(exact) = exact_fire_start {
                    let fires = next_five(expr, &exact).expect("accepted expression");
                    fire_rows += 1;
                    writeln!(file, "A\t{esc}\t{exact}\t{}", fires.join(",")).unwrap();
                }
            }
        }
    }

    eprintln!(
        "generated {}: total={} accepted={} rejected={} fire_rows={}",
        path.display(),
        corpus.len(),
        accepted,
        rejected,
        fire_rows
    );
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
                let expected: Vec<String> = if raw_fires.is_empty() {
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
