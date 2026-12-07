//! Unified one-shot and recurring reminders.
//!
//! Times are stored as unix epoch seconds. Human clock/calendar times are
//! interpreted in the machine's local timezone, using the fixed offset
//! reported by `date +%z` and proleptic Gregorian civil-date math.

use serde::{Deserialize, Serialize};
use sqlite::{Connection, State};
use std::path::Path;
use std::sync::OnceLock;

use crate::{Error, Result};

const REMINDER_COLUMNS: &str = "id, bot, chat_id, text, fire_at, recur, created_at, active";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Reminder {
    pub id: i64,
    pub bot: String,
    pub chat_id: i64,
    pub text: String,
    pub fire_at: i64,
    pub recur: Option<String>,
    pub created_at: i64,
    pub active: bool,
}

/// Create the reminders table and its due-time index if needed.
pub fn init(db: &Path) -> Result<()> {
    open(db).map(|_| ())
}

/// Parse `when_spec` and store a new active reminder.
pub fn add(
    db: &Path,
    bot: &str,
    chat_id: i64,
    when_spec: &str,
    text: &str,
    now_secs: i64,
) -> Result<Reminder> {
    let (fire_at, recur) = parse_when(when_spec, now_secs)?;
    let conn = open(db)?;
    {
        let mut stmt = conn.prepare(
            "INSERT INTO reminders (bot, chat_id, text, fire_at, recur, created_at, active)
             VALUES (?, ?, ?, ?, ?, ?, 1)",
        )?;
        stmt.bind((1, bot))?;
        stmt.bind((2, chat_id))?;
        stmt.bind((3, text))?;
        stmt.bind((4, fire_at))?;
        stmt.bind((5, recur.as_deref()))?;
        stmt.bind((6, now_secs))?;
        stmt.next()?;
    }
    let mut id_stmt = conn.prepare("SELECT last_insert_rowid()")?;
    let id = match id_stmt.next()? {
        State::Row => id_stmt.read(0)?,
        State::Done => {
            return Err(Error::Other(
                "reminders: insert did not return a rowid".into(),
            ));
        }
    };
    Ok(Reminder {
        id,
        bot: bot.into(),
        chat_id,
        text: text.into(),
        fire_at,
        recur,
        created_at: now_secs,
        active: true,
    })
}

/// Active reminders for one bot, soonest first.
pub fn list(db: &Path, bot: &str) -> Result<Vec<Reminder>> {
    let conn = open(db)?;
    let mut stmt = conn.prepare(format!(
        "SELECT {REMINDER_COLUMNS} FROM reminders
         WHERE bot = ? AND active = 1 ORDER BY fire_at ASC, id ASC"
    ))?;
    stmt.bind((1, bot))?;
    let mut out = Vec::new();
    while let State::Row = stmt.next()? {
        out.push(read_reminder(&stmt)?);
    }
    Ok(out)
}

/// Mark one active reminder inactive. Returns false when no matching
/// active reminder existed (including reminders owned by another bot).
pub fn cancel(db: &Path, bot: &str, id: i64) -> Result<bool> {
    let conn = open(db)?;
    let mut stmt = conn.prepare(
        "UPDATE reminders SET active = 0
         WHERE id = ? AND bot = ? AND active = 1",
    )?;
    stmt.bind((1, id))?;
    stmt.bind((2, bot))?;
    stmt.next()?;
    Ok(conn.change_count() > 0)
}

/// Atomically collect all reminders due at `now_secs` and retire or
/// reschedule them. Returned rows describe the reminders as they fired;
/// recurring rows in the database already point at their next occurrence.
pub fn take_due(db: &Path, now_secs: i64) -> Result<Vec<Reminder>> {
    let conn = open(db)?;
    conn.execute("BEGIN IMMEDIATE")?;
    let result = (|| {
        let due = {
            let mut stmt = conn.prepare(format!(
                "SELECT {REMINDER_COLUMNS} FROM reminders
                 WHERE active = 1 AND fire_at <= ? ORDER BY fire_at ASC, id ASC"
            ))?;
            stmt.bind((1, now_secs))?;
            let mut out = Vec::new();
            while let State::Row = stmt.next()? {
                out.push(read_reminder(&stmt)?);
            }
            out
        };

        for reminder in &due {
            if let Some(recur) = reminder.recur.as_deref() {
                let next = advance_recurrence(recur, reminder.fire_at, now_secs)?;
                let mut stmt = conn.prepare("UPDATE reminders SET fire_at = ? WHERE id = ?")?;
                stmt.bind((1, next))?;
                stmt.bind((2, reminder.id))?;
                stmt.next()?;
            } else {
                let mut stmt = conn.prepare("UPDATE reminders SET active = 0 WHERE id = ?")?;
                stmt.bind((1, reminder.id))?;
                stmt.next()?;
            }
        }
        conn.execute("COMMIT")?;
        Ok(due)
    })();
    if result.is_err() {
        let _ = conn.execute("ROLLBACK");
    }
    result
}

/// Parse a natural-language reminder time. The returned recurrence string,
/// when present, is canonicalized so `take_due` can interpret it later.
pub fn parse_when(spec: &str, now_secs: i64) -> Result<(i64, Option<String>)> {
    let normalized = normalize_spec(spec);
    if normalized.is_empty() {
        return Err(invalid_spec(spec));
    }

    if let Some(recurrence) = parse_recurrence(&normalized) {
        let recurrence = recurrence?;
        return Ok((
            recurrence.initial_fire(now_secs)?,
            Some(recurrence.canonical()),
        ));
    }

    if let Some(rest) = strip_prefix_word(&normalized, "in") {
        let seconds = parse_duration(rest)
            .filter(|seconds| *seconds > 0)
            .ok_or_else(|| invalid_spec(spec))?;
        return Ok((checked_add(now_secs, seconds)?, None));
    }

    let body = strip_leading_time_preposition(&normalized);
    if let Some(rest) = strip_prefix_word(body, "today") {
        let clock = parse_clock_phrase(rest).ok_or_else(|| invalid_spec(spec))?;
        let now = local_civil(now_secs);
        return Ok((
            local_datetime_to_epoch(
                now.year,
                now.month,
                now.day,
                clock.hour,
                clock.minute,
                clock.second,
            ),
            None,
        ));
    }
    if let Some(rest) = strip_prefix_word(body, "tomorrow") {
        let clock = parse_clock_phrase(rest).ok_or_else(|| invalid_spec(spec))?;
        let now = local_civil(now_secs);
        let (year, month, day) = civil_from_days(days_from_civil(now.year, now.month, now.day) + 1);
        return Ok((
            local_datetime_to_epoch(year, month, day, clock.hour, clock.minute, clock.second),
            None,
        ));
    }
    if let Some(timestamp) = parse_utc_datetime(body) {
        return Ok((timestamp, None));
    }
    if let Some(timestamp) = parse_unix_timestamp(body) {
        return Ok((timestamp, None));
    }
    if let Some(timestamp) = parse_local_datetime(body) {
        return Ok((timestamp, None));
    }
    if let Some(clock) = parse_clock_phrase(body) {
        return Ok((next_daily_at(clock, now_secs), None));
    }

    Err(invalid_spec(spec))
}

/// Human-readable one-line display for menus and chat replies.
pub fn format_reminder(r: &Reminder) -> String {
    let when = format_epoch_local(r.fire_at);
    match r.recur.as_deref() {
        Some(recur) => format!("#{} · {} · repeats {} · {}", r.id, when, recur, r.text),
        None => format!("#{} · {} · {}", r.id, when, r.text),
    }
}

fn open(db: &Path) -> Result<Connection> {
    if let Some(dir) = db.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let conn = Connection::open(db)?;
    conn.execute(
        "PRAGMA busy_timeout = 5000;
         PRAGMA journal_mode = WAL;
         CREATE TABLE IF NOT EXISTS reminders (
             id         INTEGER PRIMARY KEY AUTOINCREMENT,
             bot        TEXT NOT NULL,
             chat_id    INTEGER NOT NULL,
             text       TEXT NOT NULL,
             fire_at    INTEGER NOT NULL,
             recur      TEXT,
             created_at INTEGER NOT NULL,
             active     INTEGER NOT NULL DEFAULT 1
         );
         CREATE INDEX IF NOT EXISTS reminders_due_idx
             ON reminders (active, fire_at);",
    )?;
    Ok(conn)
}

fn read_reminder(stmt: &sqlite::Statement) -> Result<Reminder> {
    Ok(Reminder {
        id: stmt.read(0)?,
        bot: stmt.read(1)?,
        chat_id: stmt.read(2)?,
        text: stmt.read(3)?,
        fire_at: stmt.read(4)?,
        recur: stmt.read::<Option<String>, _>(5)?,
        created_at: stmt.read(6)?,
        active: stmt.read::<i64, _>(7)? != 0,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Clock {
    hour: u32,
    minute: u32,
    second: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recurrence {
    Interval(i64),
    Hourly,
    Daily(Option<Clock>),
    Weekdays(Clock),
    Weekday(i64, Option<Clock>),
    Weekly,
}

impl Recurrence {
    fn canonical(self) -> String {
        match self {
            Self::Interval(seconds) => format!("every {}", compact_duration(seconds)),
            Self::Hourly => "hourly".into(),
            Self::Daily(None) => "daily".into(),
            Self::Daily(Some(clock)) => format!("daily at {}", format_clock(clock)),
            Self::Weekdays(clock) => format!("weekdays at {}", format_clock(clock)),
            Self::Weekday(weekday, None) => format!("every {}", weekday_name(weekday)),
            Self::Weekday(weekday, Some(clock)) => {
                format!("every {} at {}", weekday_name(weekday), format_clock(clock))
            }
            Self::Weekly => "weekly".into(),
        }
    }

    fn initial_fire(self, now_secs: i64) -> Result<i64> {
        match self {
            Self::Interval(seconds) => checked_add(now_secs, seconds),
            Self::Hourly => checked_add(now_secs, 3_600),
            Self::Daily(None) => checked_add(now_secs, 86_400),
            Self::Daily(Some(clock)) => Ok(next_daily_at(clock, now_secs)),
            Self::Weekdays(clock) => Ok(next_weekdays_at(clock, now_secs)),
            Self::Weekday(weekday, clock) => {
                let clock = clock.unwrap_or_else(|| clock_at_epoch(now_secs));
                Ok(next_weekday_at(weekday, clock, now_secs))
            }
            Self::Weekly => checked_add(now_secs, 604_800),
        }
    }

    fn advance(self, last_fire_at: i64, now_secs: i64) -> Result<i64> {
        match self {
            Self::Interval(seconds) => advance_interval(last_fire_at, seconds, now_secs),
            Self::Hourly => advance_interval(last_fire_at, 3_600, now_secs),
            Self::Daily(None) => advance_interval(last_fire_at, 86_400, now_secs),
            Self::Daily(Some(clock)) => Ok(next_daily_at(clock, now_secs)),
            Self::Weekdays(clock) => Ok(next_weekdays_at(clock, now_secs)),
            Self::Weekday(weekday, clock) => {
                let clock = clock.unwrap_or_else(|| clock_at_epoch(last_fire_at));
                Ok(next_weekday_at(weekday, clock, now_secs))
            }
            Self::Weekly => advance_interval(last_fire_at, 604_800, now_secs),
        }
    }
}

fn advance_recurrence(spec: &str, last_fire_at: i64, now_secs: i64) -> Result<i64> {
    let normalized = normalize_spec(spec);
    match parse_recurrence(&normalized) {
        Some(Ok(recurrence)) => recurrence.advance(last_fire_at, now_secs),
        Some(Err(error)) => Err(error),
        None => Err(Error::Other(format!(
            "reminders: unknown recurrence {spec:?}"
        ))),
    }
}

fn parse_recurrence(spec: &str) -> Option<Result<Recurrence>> {
    if spec == "hourly" {
        return Some(Ok(Recurrence::Hourly));
    }
    if spec == "weekly" || spec == "every week" {
        return Some(Ok(Recurrence::Weekly));
    }
    if let Some(rest) = strip_prefix_word(spec, "daily") {
        return Some(parse_daily_recurrence(spec, rest));
    }
    if let Some(rest) = strip_prefix_word(spec, "every day") {
        return Some(parse_daily_recurrence(spec, rest));
    }
    if let Some(rest) = strip_prefix_word(spec, "every weekday") {
        return Some(parse_weekdays_recurrence(spec, rest));
    }
    if let Some(rest) = strip_prefix_word(spec, "weekdays") {
        return Some(parse_weekdays_recurrence(spec, rest));
    }
    if let Some(rest) = strip_prefix_word(spec, "every") {
        if let Some(seconds) = parse_duration(rest).filter(|seconds| *seconds > 0) {
            return Some(Ok(Recurrence::Interval(seconds)));
        }
        for (name, weekday) in WEEKDAY_NAMES {
            if let Some(tail) = strip_prefix_word(rest, name) {
                if tail.is_empty() {
                    return Some(Ok(Recurrence::Weekday(weekday, None)));
                }
                return Some(
                    parse_clock_phrase(tail)
                        .map(|clock| Recurrence::Weekday(weekday, Some(clock)))
                        .ok_or_else(|| invalid_spec(spec)),
                );
            }
        }
        return Some(Err(invalid_spec(spec)));
    }
    None
}

fn parse_daily_recurrence(original: &str, rest: &str) -> Result<Recurrence> {
    if rest.is_empty() {
        return Ok(Recurrence::Daily(None));
    }
    parse_clock_phrase(rest)
        .map(|clock| Recurrence::Daily(Some(clock)))
        .ok_or_else(|| invalid_spec(original))
}

fn parse_weekdays_recurrence(original: &str, rest: &str) -> Result<Recurrence> {
    parse_clock_phrase(rest)
        .map(Recurrence::Weekdays)
        .ok_or_else(|| invalid_spec(original))
}

fn parse_duration(text: &str) -> Option<i64> {
    let text = text.trim();
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut total: i64 = 0;
    let mut parts = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i == bytes.len() {
            break;
        }
        if !bytes[i].is_ascii_digit() {
            return None;
        }
        let number_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let amount: i64 = text[number_start..i].parse().ok()?;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        if unit_start == i {
            return None;
        }
        let multiplier = match &text[unit_start..i] {
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
            "d" | "day" | "days" => 86_400,
            "w" | "week" | "weeks" => 604_800,
            _ => return None,
        };
        total = total.checked_add(amount.checked_mul(multiplier)?)?;
        parts += 1;
    }
    (parts > 0).then_some(total)
}

fn parse_clock_phrase(text: &str) -> Option<Clock> {
    let mut phrase = text.trim();
    if let Some(rest) = strip_prefix_word(phrase, "at") {
        phrase = rest;
    }
    if let Some(clock) = parse_clock(phrase) {
        return Some(clock);
    }
    let compact: String = phrase.chars().filter(|ch| !ch.is_whitespace()).collect();
    if compact != phrase {
        return parse_clock(&compact);
    }
    None
}

fn parse_clock(text: &str) -> Option<Clock> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let (time, meridiem) = if let Some(time) = text.strip_suffix("am") {
        (time, Some(false))
    } else if let Some(time) = text.strip_suffix("pm") {
        (time, Some(true))
    } else {
        (text, None)
    };
    let parts: Vec<&str> = time.split(':').collect();
    if parts.len() > 3 || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    if parts.len() == 1 && meridiem.is_none() {
        return None;
    }
    let hour = parse_number(parts[0])?;
    let minute = if parts.len() >= 2 {
        parse_number(parts[1])?
    } else {
        0
    };
    let second = if parts.len() == 3 {
        parse_number(parts[2])?
    } else {
        0
    };
    if minute > 59 || second > 59 {
        return None;
    }
    let hour = match meridiem {
        Some(pm) => {
            if !(1..=12).contains(&hour) {
                return None;
            }
            match (hour, pm) {
                (12, false) => 0,
                (12, true) => 12,
                (hour, false) => hour,
                (hour, true) => hour + 12,
            }
        }
        None => {
            if hour > 23 {
                return None;
            }
            hour
        }
    };
    Some(Clock {
        hour: hour as u32,
        minute: minute as u32,
        second: second as u32,
    })
}

fn parse_number(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn parse_unix_timestamp(text: &str) -> Option<i64> {
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        text.parse().ok()
    } else {
        None
    }
}

fn parse_utc_datetime(text: &str) -> Option<i64> {
    let body = text.strip_suffix('z')?;
    let (date, time) = body.split_once('t').or_else(|| body.split_once(' '))?;
    let (year, month, day) = parse_date(date)?;
    let clock = parse_clock(time)?;
    Some(utc_datetime_to_epoch(
        year,
        month,
        day,
        clock.hour,
        clock.minute,
        clock.second,
    ))
}

fn parse_local_datetime(text: &str) -> Option<i64> {
    let (date, time) = text.split_once(' ')?;
    let (year, month, day) = parse_date(date)?;
    let clock = parse_clock_phrase(time)?;
    Some(local_datetime_to_epoch(
        year,
        month,
        day,
        clock.hour,
        clock.minute,
        clock.second,
    ))
}

fn parse_date(text: &str) -> Option<(i64, u32, u32)> {
    let mut parts = text.split('-');
    let year = parts.next()?;
    let month = parts.next()?;
    let day = parts.next()?;
    if parts.next().is_some() || year.len() != 4 || month.len() > 2 || day.len() > 2 {
        return None;
    }
    let year = parse_number(year)?;
    let month = parse_number(month)?;
    let day = parse_number(day)?;
    if !(1..=12).contains(&month) {
        return None;
    }
    let month = month as u32;
    let day = day as u32;
    if day == 0 || day > days_in_month(year, month) {
        return None;
    }
    Some((year, month, day))
}

fn normalize_spec(spec: &str) -> String {
    spec.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn strip_leading_time_preposition(text: &str) -> &str {
    for word in ["at", "on"] {
        if let Some(rest) = strip_prefix_word(text, word) {
            return rest;
        }
    }
    text
}

fn strip_prefix_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    if text == word {
        return Some("");
    }
    text.strip_prefix(word)?
        .strip_prefix(' ')
        .map(str::trim_start)
}

fn invalid_spec(spec: &str) -> Error {
    Error::Other(format!("reminders: invalid time spec {spec:?}"))
}

fn checked_add(base: i64, seconds: i64) -> Result<i64> {
    base.checked_add(seconds)
        .ok_or_else(|| Error::Other("reminders: timestamp overflow while scheduling".into()))
}

fn advance_interval(last_fire_at: i64, interval: i64, now_secs: i64) -> Result<i64> {
    if interval <= 0 {
        return Err(Error::Other(
            "reminders: recurrence interval must be positive".into(),
        ));
    }
    if last_fire_at > now_secs {
        return Ok(last_fire_at);
    }
    let steps = (now_secs - last_fire_at) / interval + 1;
    let advance = steps
        .checked_mul(interval)
        .ok_or_else(|| Error::Other("reminders: timestamp overflow while advancing".into()))?;
    checked_add(last_fire_at, advance)
}

fn next_daily_at(clock: Clock, now_secs: i64) -> i64 {
    let now = local_civil(now_secs);
    let mut days = days_from_civil(now.year, now.month, now.day);
    let mut fire_at = local_datetime_to_epoch(
        now.year,
        now.month,
        now.day,
        clock.hour,
        clock.minute,
        clock.second,
    );
    if fire_at <= now_secs {
        days += 1;
        let (year, month, day) = civil_from_days(days);
        fire_at = local_datetime_to_epoch(year, month, day, clock.hour, clock.minute, clock.second);
    }
    fire_at
}

fn next_weekdays_at(clock: Clock, now_secs: i64) -> i64 {
    let now = local_civil(now_secs);
    let today = days_from_civil(now.year, now.month, now.day);
    for offset in 0..=7 {
        let days = today + offset;
        let weekday = weekday_from_days(days);
        if !(1..=5).contains(&weekday) {
            continue;
        }
        let (year, month, day) = civil_from_days(days);
        let fire_at =
            local_datetime_to_epoch(year, month, day, clock.hour, clock.minute, clock.second);
        if fire_at > now_secs {
            return fire_at;
        }
    }
    unreachable!("a weekday always occurs within seven days")
}

fn next_weekday_at(target_weekday: i64, clock: Clock, now_secs: i64) -> i64 {
    let now = local_civil(now_secs);
    let today = days_from_civil(now.year, now.month, now.day);
    let current_weekday = weekday_from_days(today);
    let mut days = today + (target_weekday - current_weekday).rem_euclid(7);
    let (mut year, mut month, mut day) = civil_from_days(days);
    let mut fire_at =
        local_datetime_to_epoch(year, month, day, clock.hour, clock.minute, clock.second);
    if fire_at <= now_secs {
        days += 7;
        (year, month, day) = civil_from_days(days);
        fire_at = local_datetime_to_epoch(year, month, day, clock.hour, clock.minute, clock.second);
    }
    fire_at
}

fn clock_at_epoch(epoch: i64) -> Clock {
    let civil = local_civil(epoch);
    Clock {
        hour: civil.hour,
        minute: civil.minute,
        second: civil.second,
    }
}

#[derive(Debug, Clone, Copy)]
struct Civil {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
}

fn local_civil(epoch: i64) -> Civil {
    let local = epoch + local_offset_seconds();
    let days = local.div_euclid(86_400);
    let second_of_day = local.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    Civil {
        year,
        month,
        day,
        hour: (second_of_day / 3_600) as u32,
        minute: ((second_of_day % 3_600) / 60) as u32,
        second: (second_of_day % 60) as u32,
    }
}

fn local_datetime_to_epoch(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> i64 {
    utc_datetime_to_epoch(year, month, day, hour, minute, second) - local_offset_seconds()
}

fn utc_datetime_to_epoch(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> i64 {
    days_from_civil(year, month, day) * 86_400
        + hour as i64 * 3_600
        + minute as i64 * 60
        + second as i64
}

fn local_offset_seconds() -> i64 {
    static OFFSET: OnceLock<i64> = OnceLock::new();
    *OFFSET.get_or_init(|| {
        std::process::Command::new("date")
            .arg("+%z")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| parse_tz_offset(&String::from_utf8_lossy(&output.stdout)))
            .unwrap_or(0)
    })
}

fn parse_tz_offset(text: &str) -> Option<i64> {
    let text = text.trim();
    let bytes = text.as_bytes();
    if bytes.len() != 5 {
        return None;
    }
    let sign = match bytes[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    if !bytes[1..].iter().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let hours: i64 = text[1..3].parse().ok()?;
    let minutes: i64 = text[3..5].parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3_600 + minutes * 60))
}

// Howard Hinnant's civil-date algorithms, public-domain reference math:
// https://howardhinnant.github.io/date_algorithms.html
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (month as i64 + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year, month as u32, day as u32)
}

fn weekday_from_days(days: i64) -> i64 {
    // 1970-01-01 was a Thursday. Return 0=Sunday through 6=Saturday.
    (days + 4).rem_euclid(7)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn format_clock(clock: Clock) -> String {
    if clock.second == 0 {
        format!("{:02}:{:02}", clock.hour, clock.minute)
    } else {
        format!("{:02}:{:02}:{:02}", clock.hour, clock.minute, clock.second)
    }
}

fn format_epoch_local(epoch: i64) -> String {
    let civil = local_civil(epoch);
    let clock = Clock {
        hour: civil.hour,
        minute: civil.minute,
        second: civil.second,
    };
    format!(
        "{:04}-{:02}-{:02} {}",
        civil.year,
        civil.month,
        civil.day,
        format_clock(clock)
    )
}

fn compact_duration(seconds: i64) -> String {
    for (unit_seconds, suffix) in [(604_800, "w"), (86_400, "d"), (3_600, "h"), (60, "m")] {
        if seconds % unit_seconds == 0 {
            return format!("{}{}", seconds / unit_seconds, suffix);
        }
    }
    format!("{seconds}s")
}

fn weekday_name(weekday: i64) -> &'static str {
    WEEKDAY_NAMES
        .iter()
        .find_map(|(name, index)| (*index == weekday).then_some(*name))
        .unwrap_or("sunday")
}

const WEEKDAY_NAMES: [(&str, i64); 7] = [
    ("sunday", 0),
    ("monday", 1),
    ("tuesday", 2),
    ("wednesday", 3),
    ("thursday", 4),
    ("friday", 5),
    ("saturday", 6),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestDb(PathBuf);

    impl TestDb {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "verity-reminders-{name}-{}-{nanos}.sqlite",
                std::process::id()
            ));
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
            let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
        }
    }

    fn clock(hour: u32, minute: u32) -> Clock {
        Clock {
            hour,
            minute,
            second: 0,
        }
    }

    fn local_date_time(year: i64, month: u32, day: u32, hour: u32, minute: u32) -> i64 {
        local_datetime_to_epoch(year, month, day, hour, minute, 0)
    }

    #[test]
    fn parses_relative_delays() {
        let now = 1_700_000_000;
        for (spec, seconds) in [
            ("in 30s", 30),
            ("in 15m", 15 * 60),
            ("in 2h", 2 * 3_600),
            ("in 3d", 3 * 86_400),
            ("in 1w", 604_800),
            ("in 1h30m", 5_400),
            ("in 2 hours", 7_200),
            ("in 10 minutes", 600),
            ("in 5 mins", 300),
            ("in 1 day", 86_400),
        ] {
            assert_eq!(
                parse_when(spec, now).unwrap(),
                (now + seconds, None),
                "{spec}"
            );
        }
    }

    #[test]
    fn parses_clock_times_and_rolls_passed_times_to_tomorrow() {
        let seed = 1_700_000_000;
        let local = local_civil(seed);
        let now = local_date_time(local.year, local.month, local.day, 8, 0);
        let today_days = days_from_civil(local.year, local.month, local.day);
        let (tomorrow_year, tomorrow_month, tomorrow_day) = civil_from_days(today_days + 1);

        for spec in ["at 15:00", "15:00", "3pm"] {
            assert_eq!(
                parse_when(spec, now).unwrap(),
                (
                    local_date_time(local.year, local.month, local.day, 15, 0),
                    None
                ),
                "{spec}"
            );
        }
        assert_eq!(
            parse_when("3:30pm", now).unwrap(),
            (
                local_date_time(local.year, local.month, local.day, 15, 30),
                None
            )
        );
        assert_eq!(
            parse_when("at 07:00", now).unwrap(),
            (
                local_date_time(tomorrow_year, tomorrow_month, tomorrow_day, 7, 0),
                None
            )
        );
    }

    #[test]
    fn parses_today_tomorrow_and_explicit_calendar_times() {
        let seed = 1_700_000_000;
        let local = local_civil(seed);
        let now = local_date_time(local.year, local.month, local.day, 8, 0);
        let today_days = days_from_civil(local.year, local.month, local.day);
        let (tomorrow_year, tomorrow_month, tomorrow_day) = civil_from_days(today_days + 1);

        assert_eq!(
            parse_when("today 18:30", now).unwrap(),
            (
                local_date_time(local.year, local.month, local.day, 18, 30),
                None
            )
        );
        assert_eq!(
            parse_when("tomorrow 09:00", now).unwrap().0,
            local_date_time(tomorrow_year, tomorrow_month, tomorrow_day, 9, 0)
        );
        assert_eq!(
            parse_when("tomorrow at 9am", now).unwrap().0,
            local_date_time(tomorrow_year, tomorrow_month, tomorrow_day, 9, 0)
        );
        assert_eq!(
            parse_when("2025-01-02 15:30", 0).unwrap().0,
            local_datetime_to_epoch(2025, 1, 2, 15, 30, 0)
        );
        assert_eq!(
            parse_when("2025-01-02T15:30:45Z", 0).unwrap().0,
            utc_datetime_to_epoch(2025, 1, 2, 15, 30, 45)
        );
        assert_eq!(parse_when("1735689600", 0).unwrap(), (1_735_689_600, None));
        assert_eq!(parse_when("1060", 1_000).unwrap(), (1_060, None));
    }

    #[test]
    fn parses_interval_recurrences() {
        let now = 1_700_000_000;
        for (spec, seconds, canonical) in [
            ("every 30m", 1_800, "every 30m"),
            ("every 2h", 7_200, "every 2h"),
            ("every 10s", 10, "every 10s"),
            ("hourly", 3_600, "hourly"),
            ("weekly", 604_800, "weekly"),
            ("every week", 604_800, "weekly"),
        ] {
            assert_eq!(
                parse_when(spec, now).unwrap(),
                (now + seconds, Some(canonical.into())),
                "{spec}"
            );
        }
        assert_eq!(
            parse_when("every day", now).unwrap(),
            (now + 86_400, Some("daily".into()))
        );
        assert_eq!(
            parse_when("daily", now).unwrap(),
            (now + 86_400, Some("daily".into()))
        );
    }

    #[test]
    fn parses_calendar_recurrences() {
        let now = 1_700_000_000;
        for spec in ["every day at 09:00", "daily 09:00", "daily at 9am"] {
            let (fire_at, recur) = parse_when(spec, now).unwrap();
            assert_eq!(fire_at, next_daily_at(clock(9, 0), now), "{spec}");
            assert_eq!(recur.as_deref(), Some("daily at 09:00"), "{spec}");
        }

        let (fire_at, recur) = parse_when("every weekday at 08:30", now).unwrap();
        assert_eq!(fire_at, next_weekdays_at(clock(8, 30), now));
        assert_eq!(recur.as_deref(), Some("weekdays at 08:30"));

        let (fire_at, recur) = parse_when("weekdays 09:00", now).unwrap();
        assert_eq!(fire_at, next_weekdays_at(clock(9, 0), now));
        assert_eq!(recur.as_deref(), Some("weekdays at 09:00"));

        for (name, weekday) in WEEKDAY_NAMES {
            let spec = format!("every {name} at 10:00");
            let (fire_at, recur) = parse_when(&spec, now).unwrap();
            assert_eq!(
                fire_at,
                next_weekday_at(weekday, clock(10, 0), now),
                "{spec}"
            );
            assert_eq!(
                recur.as_deref(),
                Some(format!("every {name} at 10:00").as_str()),
                "{spec}"
            );
        }
    }

    #[test]
    fn civil_math_matches_known_epoch() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(weekday_from_days(0), 4);
        assert_eq!(
            utc_datetime_to_epoch(2023, 11, 14, 22, 13, 20),
            1_700_000_000
        );
    }

    #[test]
    fn calendar_recurrences_use_real_weekdays() {
        // 2025-01-03 was a Friday.
        let friday_morning = local_date_time(2025, 1, 3, 8, 0);
        assert_eq!(
            parse_when("daily 09:00", friday_morning).unwrap().0,
            local_date_time(2025, 1, 3, 9, 0)
        );
        assert_eq!(
            parse_when("daily 07:00", friday_morning).unwrap().0,
            local_date_time(2025, 1, 4, 7, 0)
        );
        assert_eq!(
            parse_when("every weekday at 09:00", friday_morning)
                .unwrap()
                .0,
            local_date_time(2025, 1, 3, 9, 0)
        );
        assert_eq!(
            parse_when("weekdays 07:00", friday_morning).unwrap().0,
            local_date_time(2025, 1, 6, 7, 0)
        );
        assert_eq!(
            parse_when("every monday at 10:00", friday_morning)
                .unwrap()
                .0,
            local_date_time(2025, 1, 6, 10, 0)
        );
        assert_eq!(
            parse_when("every friday at 07:00", friday_morning)
                .unwrap()
                .0,
            local_date_time(2025, 1, 10, 7, 0)
        );
        assert_eq!(
            parse_when("every saturday at 07:00", friday_morning)
                .unwrap()
                .0,
            local_date_time(2025, 1, 4, 7, 0)
        );
    }

    #[test]
    fn rejects_invalid_time_specs() {
        for spec in [
            "",
            "in bananas",
            "in 0s",
            "every whenever",
            "32:00",
            "2025-02-30 10:00",
            "daily at bananas",
        ] {
            assert!(parse_when(spec, 1_700_000_000).is_err(), "{spec}");
        }
    }

    #[test]
    fn advances_recurrences_strictly_past_now() {
        assert_eq!(
            advance_recurrence("every 10s", 1_000, 1_095).unwrap(),
            1_100
        );
        assert_eq!(
            advance_recurrence("hourly", 1_000, 10_000).unwrap(),
            10_000 + 3_600 - (10_000 - 1_000) % 3_600
        );
        let now = 1_700_000_000;
        assert_eq!(
            advance_recurrence("daily at 09:00", now - 400_000, now).unwrap(),
            next_daily_at(clock(9, 0), now)
        );
    }

    #[test]
    fn sqlite_crud_lists_and_cancels_active_reminders() {
        let db = TestDb::new("crud");
        init(db.path()).unwrap();
        let now = 1_800_000_000;
        let later = add(db.path(), "scout", 42, "in 2h", "later", now).unwrap();
        let sooner = add(db.path(), "scout", 42, "in 30m", "sooner", now).unwrap();
        add(db.path(), "other", 42, "in 10m", "other bot", now).unwrap();

        assert!(sooner.id > 0);
        assert_eq!(sooner.bot, "scout");
        assert_eq!(sooner.chat_id, 42);
        assert_eq!(sooner.text, "sooner");
        assert_eq!(sooner.fire_at, now + 1_800);
        assert_eq!(sooner.created_at, now);
        assert!(sooner.active);

        let reminders = list(db.path(), "scout").unwrap();
        assert_eq!(
            reminders
                .iter()
                .map(|reminder| reminder.id)
                .collect::<Vec<_>>(),
            vec![sooner.id, later.id]
        );

        assert!(!cancel(db.path(), "other", sooner.id).unwrap());
        assert!(cancel(db.path(), "scout", sooner.id).unwrap());
        assert!(!cancel(db.path(), "scout", sooner.id).unwrap());
        assert_eq!(
            list(db.path(), "scout")
                .unwrap()
                .iter()
                .map(|reminder| reminder.id)
                .collect::<Vec<_>>(),
            vec![later.id]
        );
    }

    #[test]
    fn take_due_retires_one_shots_and_advances_recurrences_atomically() {
        let db = TestDb::new("due");
        init(db.path()).unwrap();
        let now = 1_800_000_000;
        let recurring = add(db.path(), "scout", 42, "every 10s", "again", now).unwrap();
        let one_shot = add(db.path(), "scout", 42, "in 30s", "once", now).unwrap();
        let future = add(db.path(), "scout", 42, "in 2h", "future", now).unwrap();

        assert!(take_due(db.path(), now + 9).unwrap().is_empty());
        let due = take_due(db.path(), now + 95).unwrap();
        assert_eq!(
            due.iter().map(|reminder| reminder.id).collect::<Vec<_>>(),
            vec![recurring.id, one_shot.id]
        );
        assert_eq!(due[0].fire_at, now + 10);
        assert_eq!(due[1].fire_at, now + 30);
        assert!(due.iter().all(|reminder| reminder.active));

        let remaining = list(db.path(), "scout").unwrap();
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].id, recurring.id);
        assert_eq!(remaining[0].fire_at, now + 100);
        assert_eq!(remaining[1].id, future.id);
        assert!(take_due(db.path(), now + 95).unwrap().is_empty());

        let conn = open(db.path()).unwrap();
        let mut stmt = conn
            .prepare("SELECT active FROM reminders WHERE id = ?")
            .unwrap();
        stmt.bind((1, one_shot.id)).unwrap();
        assert_eq!(stmt.next().unwrap(), State::Row);
        assert_eq!(stmt.read::<i64, _>(0).unwrap(), 0);
    }

    #[test]
    fn take_due_rolls_back_all_updates_when_one_recurrence_is_invalid() {
        let db = TestDb::new("rollback");
        init(db.path()).unwrap();
        let now = 1_800_000_000;
        let one_shot = add(db.path(), "scout", 42, "in 10s", "once", now).unwrap();
        let invalid_id = {
            let conn = open(db.path()).unwrap();
            let mut stmt = conn
                .prepare(
                    "INSERT INTO reminders (bot, chat_id, text, fire_at, recur, created_at, active)
                     VALUES ('scout', 42, 'broken', ?, 'every whenever', ?, 1)",
                )
                .unwrap();
            stmt.bind((1, now + 20)).unwrap();
            stmt.bind((2, now)).unwrap();
            stmt.next().unwrap();
            drop(stmt);
            let mut id_stmt = conn.prepare("SELECT last_insert_rowid()").unwrap();
            assert_eq!(id_stmt.next().unwrap(), State::Row);
            id_stmt.read::<i64, _>(0).unwrap()
        };

        assert!(take_due(db.path(), now + 30).is_err());
        let conn = open(db.path()).unwrap();
        let mut stmt = conn
            .prepare("SELECT active, fire_at FROM reminders WHERE id = ?")
            .unwrap();
        stmt.bind((1, one_shot.id)).unwrap();
        assert_eq!(stmt.next().unwrap(), State::Row);
        assert_eq!(stmt.read::<i64, _>(0).unwrap(), 1);
        assert_eq!(stmt.read::<i64, _>(1).unwrap(), now + 10);
        drop(stmt);

        let mut stmt = conn
            .prepare("SELECT active, fire_at FROM reminders WHERE id = ?")
            .unwrap();
        stmt.bind((1, invalid_id)).unwrap();
        assert_eq!(stmt.next().unwrap(), State::Row);
        assert_eq!(stmt.read::<i64, _>(0).unwrap(), 1);
        assert_eq!(stmt.read::<i64, _>(1).unwrap(), now + 20);
    }

    #[test]
    fn formats_reminders_for_display() {
        let reminder = Reminder {
            id: 7,
            bot: "scout".into(),
            chat_id: 42,
            text: "stretch".into(),
            fire_at: 1_735_689_600,
            recur: Some("daily at 09:00".into()),
            created_at: 1_735_689_000,
            active: true,
        };
        let display = format_reminder(&reminder);
        assert!(display.starts_with("#7 · "));
        assert!(display.contains("repeats daily at 09:00"));
        assert!(display.ends_with("stretch"));
    }
}
