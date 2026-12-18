//! Cron expression handling for `restart_cron`.
//!
//! Accepts both the classic 5-field crontab form (`min hour dom month dow`,
//! Sunday = 0 or 7, Monday = 1) and the 6- or 7-field Quartz form (seconds
//! first, optional year 1970..=2100, Sunday = 1). All times are UTC.

use std::collections::BTreeSet;

use oxidepm_time::{Date, Timestamp};

use crate::error::{Error, Result};

const DAY_NAMES: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

const YEAR_MIN: u16 = 1970;
const YEAR_MAX: u16 = 2100;
const YEAR_WORDS: usize = 3; // 192 bits hold 1970..=2100 (131 years).

/// A parsed UTC cron schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    seconds: u64,
    minutes: u64,
    hours: u32,
    days_of_month: u32,
    months: u16,
    days_of_week: u8,
    years: [u64; YEAR_WORDS],
}

/// Iterator over upcoming UTC firing times of a [`Schedule`].
#[derive(Debug, Clone)]
pub struct ScheduleIter<'a> {
    schedule: &'a Schedule,
    cursor: Option<Timestamp>,
}

impl Iterator for ScheduleIter<'_> {
    type Item = Timestamp;

    fn next(&mut self) -> Option<Timestamp> {
        let after = self.cursor?;
        let next = self.schedule.next_after(after);
        self.cursor = next;
        next
    }
}

impl Schedule {
    /// The next UTC firing instant strictly after `after`, on a whole second.
    ///
    /// Returns `None` if no matching instant exists up through year 2100.
    pub fn next_after(&self, after: Timestamp) -> Option<Timestamp> {
        let start_sec = after.unix_seconds().checked_add(1)?;
        let start_ts = Timestamp::from_unix(start_sec, 0)?;
        let start_date = start_ts.date();
        let sy = start_date.year();
        if sy > i32::from(YEAR_MAX) {
            return None;
        }
        let (sy, sm, sd, sh, smin, ssec) = if sy < i32::from(YEAR_MIN) {
            (i32::from(YEAR_MIN), 1u8, 1u8, 0u8, 0u8, 0u8)
        } else {
            let day_secs = start_sec.rem_euclid(86_400);
            (
                sy,
                start_date.month() as u8,
                start_date.day() as u8,
                (day_secs / 3600) as u8,
                ((day_secs % 3600) / 60) as u8,
                (day_secs % 60) as u8,
            )
        };

        let mut year = sy as u16;
        while let Some(y) = self.next_year(year) {
            let same_year = i32::from(y) == sy;
            let mut month = if same_year { sm } else { 1 };
            while let Some(m) = next_bit_u16(self.months, month, 12) {
                let same_month = same_year && m == sm;
                let mut day = if same_month { sd } else { 1 };
                while let Some(d) = next_bit_u32(self.days_of_month, day, 31) {
                    let Some(date) = Date::from_ymd(i32::from(y), u32::from(m), u32::from(d))
                    else {
                        break;
                    };
                    let midnight = date.at_midnight_utc()?;
                    let dow = quartz_weekday(midnight);
                    if (self.days_of_week & (1u8 << dow)) == 0 {
                        day = d + 1;
                        continue;
                    }

                    let same_day = same_month && d == sd;
                    let mut hour = if same_day { sh } else { 0 };
                    while let Some(h) = next_bit_u32(self.hours, hour, 23) {
                        let same_hour = same_day && h == sh;
                        let mut minute = if same_hour { smin } else { 0 };
                        while let Some(min) = next_bit_u64(self.minutes, minute, 59) {
                            let same_min = same_hour && min == smin;
                            let sec_start = if same_min { ssec } else { 0 };
                            if let Some(sec) = next_bit_u64(self.seconds, sec_start, 59) {
                                let ts_secs = midnight.unix_seconds()
                                    + i64::from(h) * 3600
                                    + i64::from(min) * 60
                                    + i64::from(sec);
                                return Timestamp::from_unix(ts_secs, 0);
                            }
                            minute = min + 1;
                        }
                        hour = h + 1;
                    }
                    day = d + 1;
                }
                month = m + 1;
            }
            if y == YEAR_MAX {
                break;
            }
            year = y + 1;
        }
        None
    }

    /// Iterate over upcoming UTC firing instants strictly after `start`.
    pub fn after(&self, start: Timestamp) -> ScheduleIter<'_> {
        ScheduleIter {
            schedule: self,
            cursor: Some(start),
        }
    }

    /// Iterate over upcoming UTC firing instants strictly after `Timestamp::now()`.
    pub fn upcoming(&self) -> ScheduleIter<'_> {
        self.after(Timestamp::now())
    }

    fn next_year(&self, min_year: u16) -> Option<u16> {
        if min_year > YEAR_MAX {
            return None;
        }
        let mut idx = usize::from(min_year.saturating_sub(YEAR_MIN));
        let max_idx = usize::from(YEAR_MAX - YEAR_MIN);
        while idx <= max_idx {
            let word = idx / 64;
            let bit = idx % 64;
            let masked = self.years[word] >> bit;
            if masked != 0 {
                let offset = idx + masked.trailing_zeros() as usize;
                if offset <= max_idx {
                    return Some(YEAR_MIN + offset as u16);
                }
                return None;
            }
            idx = (word + 1) * 64;
        }
        None
    }
}

/// Quartz day-of-week for a UTC midnight timestamp: Sunday = 1 .. Saturday = 7.
fn quartz_weekday(midnight: Timestamp) -> u8 {
    // 1970-01-01 was Thursday (Quartz weekday 5).
    let days = midnight.unix_seconds().div_euclid(86_400);
    ((days + 4).rem_euclid(7) + 1) as u8
}

fn next_bit_u64(mask: u64, start: u8, max: u8) -> Option<u8> {
    if start > max {
        return None;
    }
    let shifted = mask >> start;
    if shifted == 0 {
        return None;
    }
    let val = start + shifted.trailing_zeros() as u8;
    (val <= max).then_some(val)
}

fn next_bit_u32(mask: u32, start: u8, max: u8) -> Option<u8> {
    if start > max {
        return None;
    }
    let shifted = mask >> start;
    if shifted == 0 {
        return None;
    }
    let val = start + shifted.trailing_zeros() as u8;
    (val <= max).then_some(val)
}

fn next_bit_u16(mask: u16, start: u8, max: u8) -> Option<u8> {
    if start > max {
        return None;
    }
    let shifted = mask >> start;
    if shifted == 0 {
        return None;
    }
    let val = start + shifted.trailing_zeros() as u8;
    (val <= max).then_some(val)
}

/// Parse a cron expression.
///
/// - 5 fields (`min hour dom month dow`): `0` (seconds) is prepended and the
///   day-of-week field is translated from standard numbering (0 or 7 =
///   Sunday, 1 = Monday) to day names.
/// - 6 or 7 fields: parsed as seconds-first Quartz (Sunday = 1, optional year
///   1970..=2100).
/// - anything else is an error.
pub fn normalize_cron(expr: &str) -> Result<Schedule> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    match fields.len() {
        5 => {
            let dow = translate_dow(fields[4]).map_err(|why| bad(expr, &why))?;
            parse_quartz(
                expr, "0", fields[0], fields[1], fields[2], fields[3], &dow, None,
            )
        }
        6 => parse_quartz(
            expr, fields[0], fields[1], fields[2], fields[3], fields[4], fields[5], None,
        ),
        7 => parse_quartz(
            expr,
            fields[0],
            fields[1],
            fields[2],
            fields[3],
            fields[4],
            fields[5],
            Some(fields[6]),
        ),
        n => Err(bad(
            expr,
            &format!("expected 5, 6 or 7 fields, found {}", n),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_quartz(
    expr: &str,
    sec: &str,
    min: &str,
    hour: &str,
    dom: &str,
    month: &str,
    dow: &str,
    year: Option<&str>,
) -> Result<Schedule> {
    let seconds = parse_u64_field(sec, 0, 59, false, None).map_err(|w| bad(expr, &w))?;
    let minutes = parse_u64_field(min, 0, 59, false, None).map_err(|w| bad(expr, &w))?;
    let hours = parse_u64_field(hour, 0, 23, false, None).map_err(|w| bad(expr, &w))? as u32;
    let days_of_month = parse_u64_field(dom, 1, 31, true, None).map_err(|w| bad(expr, &w))? as u32;
    let months = parse_u64_field(month, 1, 12, false, Some(month_ordinal))
        .map_err(|w| bad(expr, &w))? as u16;
    let days_of_week = parse_u64_field(dow, 1, 7, true, Some(quartz_dow_ordinal))
        .map_err(|w| bad(expr, &w))? as u8;
    let years = match year {
        Some(y) => parse_years_field(y).map_err(|w| bad(expr, &w))?,
        None => all_years(),
    };

    Ok(Schedule {
        seconds,
        minutes,
        hours,
        days_of_month,
        months,
        days_of_week,
        years,
    })
}

fn all_years() -> [u64; YEAR_WORDS] {
    let mut words = [0u64; YEAR_WORDS];
    for y in YEAR_MIN..=YEAR_MAX {
        let idx = usize::from(y - YEAR_MIN);
        words[idx / 64] |= 1u64 << (idx % 64);
    }
    words
}

type NameLookup = fn(&str) -> Option<u32>;

fn parse_u64_field(
    field: &str,
    min: u32,
    max: u32,
    allow_any: bool,
    name_lookup: Option<NameLookup>,
) -> std::result::Result<u64, String> {
    let mut mask = 0u64;
    parse_field_into(field, min, max, allow_any, name_lookup, |v| {
        mask |= 1u64 << v;
    })?;
    Ok(mask)
}

fn parse_years_field(field: &str) -> std::result::Result<[u64; YEAR_WORDS], String> {
    let mut words = [0u64; YEAR_WORDS];
    parse_field_into(
        field,
        u32::from(YEAR_MIN),
        u32::from(YEAR_MAX),
        false,
        None,
        |v| {
            let idx = (v - u32::from(YEAR_MIN)) as usize;
            words[idx / 64] |= 1u64 << (idx % 64);
        },
    )?;
    Ok(words)
}

fn parse_field_into(
    field: &str,
    min: u32,
    max: u32,
    allow_any: bool,
    name_lookup: Option<NameLookup>,
    mut set: impl FnMut(u32),
) -> std::result::Result<(), String> {
    if field.is_empty() {
        return Err("empty field".to_string());
    }
    for item in field.split(',') {
        if item.is_empty() {
            return Err(format!("empty list entry in '{field}'"));
        }
        if let Some((lhs, rhs)) = item.split_once('/') {
            let step = parse_u32(rhs).ok_or_else(|| format!("invalid step '{rhs}'"))?;
            if step == 0 || step > max {
                return Err(format!("step must be between 1 and {max}, got {step}"));
            }
            let (lo, hi) = parse_period_base(lhs, min, max, allow_any, name_lookup)?;
            let mut v = lo;
            while v <= hi {
                set(v);
                match v.checked_add(step) {
                    Some(next) => v = next,
                    None => break,
                }
            }
        } else if item == "*" || (allow_any && item == "?") {
            for v in min..=max {
                set(v);
            }
        } else if let Some((a, b)) = item.split_once('-') {
            let (lo, hi) = parse_range_bounds(a, b, min, max, name_lookup)?;
            for v in lo..=hi {
                set(v);
            }
        } else if let Some(n) = parse_u32(item) {
            if n < min || n > max {
                return Err(format!("value {n} out of range {min}..={max}"));
            }
            set(n);
        } else if is_ascii_alpha(item) {
            let lookup = name_lookup.ok_or_else(|| format!("names not allowed: '{item}'"))?;
            let n = lookup(item).ok_or_else(|| format!("unknown name '{item}'"))?;
            set(n);
        } else {
            return Err(format!("unexpected token '{item}'"));
        }
    }
    Ok(())
}

fn parse_period_base(
    lhs: &str,
    min: u32,
    max: u32,
    allow_any: bool,
    name_lookup: Option<NameLookup>,
) -> std::result::Result<(u32, u32), String> {
    if lhs == "*" || (allow_any && lhs == "?") {
        return Ok((min, max));
    }
    if let Some((a, b)) = lhs.split_once('-') {
        return parse_range_bounds(a, b, min, max, name_lookup);
    }
    if let Some(n) = parse_u32(lhs) {
        if n < min || n > max {
            return Err(format!("value {n} out of range {min}..={max}"));
        }
        return Ok((n, max));
    }
    Err(format!("invalid step base '{lhs}'"))
}

fn parse_range_bounds(
    a: &str,
    b: &str,
    min: u32,
    max: u32,
    name_lookup: Option<NameLookup>,
) -> std::result::Result<(u32, u32), String> {
    let (lo, hi) = if let (Some(x), Some(y)) = (parse_u32(a), parse_u32(b)) {
        (x, y)
    } else if is_ascii_alpha(a) && is_ascii_alpha(b) {
        let lookup = name_lookup.ok_or_else(|| format!("names not allowed in range '{a}-{b}'"))?;
        let x = lookup(a).ok_or_else(|| format!("unknown name '{a}'"))?;
        let y = lookup(b).ok_or_else(|| format!("unknown name '{b}'"))?;
        (x, y)
    } else {
        return Err(format!("invalid range '{a}-{b}'"));
    };
    if lo < min || hi > max || lo > hi {
        return Err(format!("range {lo}-{hi} out of bounds {min}..={max}"));
    }
    Ok((lo, hi))
}

fn is_ascii_alpha(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic())
}

fn parse_u32(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn month_ordinal(name: &str) -> Option<u32> {
    match name.to_ascii_lowercase().as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

fn quartz_dow_ordinal(name: &str) -> Option<u32> {
    match name.to_ascii_lowercase().as_str() {
        "sun" | "sunday" => Some(1),
        "mon" | "monday" => Some(2),
        "tue" | "tues" | "tuesday" => Some(3),
        "wed" | "wednesday" => Some(4),
        "thu" | "thurs" | "thursday" => Some(5),
        "fri" | "friday" => Some(6),
        "sat" | "saturday" => Some(7),
        _ => None,
    }
}

fn bad(expr: &str, why: &str) -> Error {
    Error::InvalidSpec(format!("invalid cron expression '{}': {}", expr, why))
}

/// Translate a standard-numbered day-of-week field to day names.
/// Shapes that are not understood are rejected rather than guessed.
fn translate_dow(field: &str) -> std::result::Result<String, String> {
    let mut pieces: Vec<String> = Vec::new();
    let mut days: BTreeSet<usize> = BTreeSet::new();

    for elem in field.split(',') {
        if elem == "*" {
            pieces.push("*".to_string());
        } else if let Some(step) = elem.strip_prefix("*/") {
            if step.is_empty() || !step.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("unsupported day-of-week '{}'", elem));
            }
            pieces.push(elem.to_string());
        } else if elem.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
            && !has_mixed_range(elem)
        {
            // Names and name ranges are validated by the schedule parser.
            pieces.push(elem.to_string());
        } else {
            expand_range(elem, &mut days)
                .ok_or_else(|| format!("unsupported day-of-week '{}'", elem))?;
        }
    }

    pieces.extend(days.into_iter().map(|d| DAY_NAMES[d].to_string()));
    Ok(pieces.join(","))
}

fn has_mixed_range(elem: &str) -> bool {
    let range = elem.split('/').next().unwrap_or("");
    range
        .split_once('-')
        .is_some_and(|(lo, hi)| parse_num(lo).is_some() != parse_num(hi).is_some())
}

/// A single number or a range with an optional step. Numbers use crontab's 0..=7.
fn expand_range(elem: &str, days: &mut BTreeSet<usize>) -> Option<()> {
    let (range, step) = match elem.split_once('/') {
        Some((r, s)) => (r, Some(parse_num(s)?)),
        None => (elem, None),
    };
    let (lo, hi) = match range.split_once('-') {
        Some((a, b)) => {
            let lo = weekday_number(a)?;
            let mut hi = weekday_number(b)?;
            if hi == 0 && lo > 0 && parse_num(b).is_none() {
                hi = 7; // a named Sunday at the end of a range
            }
            (lo, hi)
        }
        None if step.is_none() => {
            let n = parse_num(range)?;
            (n, n)
        }
        None => return None,
    };
    let step = step.unwrap_or(1);
    if lo > hi || hi > 7 || step == 0 {
        return None;
    }
    days.extend((lo..=hi).step_by(step).map(|d| d % 7));
    Some(())
}

fn weekday_number(s: &str) -> Option<usize> {
    if let Some(day) = parse_num(s) {
        return Some(day);
    }
    let q = quartz_dow_ordinal(s)?;
    Some((q - 1) as usize)
}

fn parse_num(s: &str) -> Option<usize> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Day of week from Timestamp: 0 = Sunday .. 6 = Saturday.
    fn weekday(ts: Timestamp) -> u8 {
        let days = ts.unix_seconds().div_euclid(86_400);
        // 1970-01-01 was Thursday (4).
        (days + 4).rem_euclid(7) as u8
    }

    fn hms(ts: Timestamp) -> (u8, u8, u8) {
        let s = ts.unix_seconds().rem_euclid(86_400);
        ((s / 3600) as u8, ((s % 3600) / 60) as u8, (s % 60) as u8)
    }

    const SUN: u8 = 0;
    const MON: u8 = 1;
    const TUE: u8 = 2;
    const WED: u8 = 3;
    const THU: u8 = 4;
    const FRI: u8 = 5;
    const SAT: u8 = 6;

    fn fire_days(expr: &str) -> HashSet<u8> {
        let s = normalize_cron(expr).unwrap();
        s.upcoming().take(14).map(weekday).collect()
    }

    #[test]
    fn mixed_day_ranges_use_crontab_numbering() {
        let expected = fire_days("0 4 * * 1-5");
        assert_eq!(fire_days("0 4 * * MON-5"), expected);
        assert_eq!(fire_days("0 4 * * 1-FRI"), expected);
    }

    #[test]
    fn normalize_cron_five_field_prepends_seconds() {
        let s = normalize_cron("0 4 * * *").unwrap();
        for t in s.upcoming().take(3) {
            assert_eq!(hms(t), (4, 0, 0));
        }
    }

    #[test]
    fn normalize_cron_translates_numeric_dow() {
        assert_eq!(fire_days("0 4 * * 1"), HashSet::from([MON]));
        assert_eq!(fire_days("0 4 * * 0"), HashSet::from([SUN]));
        assert_eq!(fire_days("0 4 * * 7"), HashSet::from([SUN]));
        assert_eq!(
            fire_days("0 4 * * 1-5"),
            HashSet::from([MON, TUE, WED, THU, FRI])
        );
        assert_eq!(fire_days("0 4 * * 1,3"), HashSet::from([MON, WED]));
        // 5-7 wraps over Sunday (7 is Sunday).
        assert_eq!(fire_days("0 4 * * 5-7"), HashSet::from([FRI, SAT, SUN]));
        // Step over a numeric range.
        assert_eq!(fire_days("0 4 * * 1-5/2"), HashSet::from([MON, WED, FRI]));
        // Names and `*` pass through.
        assert_eq!(fire_days("0 4 * * MON"), HashSet::from([MON]));
        assert_eq!(fire_days("0 4 * * *").len(), 7);
        assert_eq!(fire_days("0 4 * * */2").len(), 4);
    }

    #[test]
    fn normalize_cron_rejects_garbage() {
        for bad in [
            "nonsense",
            "",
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
        ] {
            assert!(
                matches!(normalize_cron(bad), Err(Error::InvalidSpec(_))),
                "{bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn normalize_cron_passes_six_field_through() {
        // Six fields are seconds-first Quartz: Sunday is 1, so `1` is Sunday.
        let s = normalize_cron("*/10 * * * * *").unwrap();
        let t = s.upcoming().next().unwrap();
        assert_eq!(hms(t).2 % 10, 0);
        assert_eq!(
            s.upcoming().take(2).count(),
            2,
            "six fields parse as written"
        );
        assert_eq!(fire_days("0 0 4 * * 1"), HashSet::from([SUN]));
        assert!(normalize_cron("0 0 4 * * * 2099").is_ok(), "seven fields");
    }

    #[test]
    fn every_cron_example_in_the_docs_parses() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let re = regex::Regex::new(r#"restart_cron\s*=\s*"([^"]*)""#).unwrap();
        let mut files = vec![root.join("README.md")];
        for entry in std::fs::read_dir(root.join("examples")).unwrap() {
            files.push(entry.unwrap().path());
        }
        let mut found = 0;
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            for cap in re.captures_iter(&text) {
                found += 1;
                normalize_cron(&cap[1]).unwrap_or_else(|e| panic!("{}: {}", file.display(), e));
            }
        }
        assert!(
            found >= 4,
            "expected the README and example cron lines, found {found}"
        );
    }
}
