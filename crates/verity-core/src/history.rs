use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::{Error, Result};

const LATEST_HEADER: &str = "# Latest conversation";
const ENTRY_MARKER_PREFIX: &str = "<!-- verity-entry:";
const COMPACT_BYTES: usize = 6_000;
const COMPACT_LINES: usize = 120;
const SNIPPET_CHARS: usize = 160;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloverNeeded {
    pub compact_latest: bool,
    pub missing_weeks: Vec<(i32, u32)>,
    pub missing_months: Vec<(i32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub path: PathBuf,
    pub line: usize,
    pub snippet: String,
}

pub fn latest_path(root: &Path) -> PathBuf {
    root.join("latest.md")
}

pub fn daily_path(root: &Path, year: i32, month: u32, day: u32) -> PathBuf {
    root.join(format!("{year:04}"))
        .join(format!("{month:02}"))
        .join(format!("{year:04}-{month:02}-{day:02}.md"))
}

pub fn weekly_summary_path(root: &Path, iso_year: i32, iso_week: u32) -> PathBuf {
    root.join("summaries")
        .join(format!("{iso_year:04}-W{iso_week:02}.md"))
}

pub fn monthly_summary_path(root: &Path, month: u32) -> PathBuf {
    root.join("summaries").join(format!(
        "{}.md",
        month_name_lower(month).unwrap_or("unknown")
    ))
}

pub fn append_turn(
    root: &Path,
    now_secs: i64,
    user_label: &str,
    user_text: &str,
    bot_label: &str,
    bot_text: &str,
) -> Result<RolloverNeeded> {
    let now = DateTime::from_unix(now_secs);
    let today = now.date;
    let entry = format_entry(now, user_label, user_text, bot_label, bot_text);

    let daily = daily_path(root, today.0, today.1, today.2);
    append_markdown(
        &daily,
        &format!("# {:04}-{:02}-{:02}", today.0, today.1, today.2),
        &entry,
    )?;

    let latest = latest_path(root);
    append_markdown(&latest, LATEST_HEADER, &entry)?;

    let latest_content = fs::read_to_string(&latest)?;
    let compact_latest = latest_content.len() > COMPACT_BYTES
        || latest_content.lines().count() > COMPACT_LINES
        || contains_previous_day(&latest_content, today);

    let mut weeks = BTreeSet::new();
    let mut months = BTreeSet::new();
    let current_week = iso_week_date(today.0, today.1, today.2);
    let current_month = (today.0, today.1);

    for date in scan_daily_dates(root)? {
        let week = iso_week_date(date.0, date.1, date.2);
        if week < current_week && !weekly_summary_path(root, week.0, week.1).is_file() {
            weeks.insert(week);
        }

        let month = (date.0, date.1);
        if month < current_month && !month_year_summary_exists(root, date.0, date.1) {
            months.insert(month);
        }
    }

    Ok(RolloverNeeded {
        compact_latest,
        missing_weeks: weeks.into_iter().collect(),
        missing_months: months.into_iter().collect(),
    })
}

pub fn read_latest(root: &Path, max_chars: usize) -> String {
    let Ok(content) = fs::read_to_string(latest_path(root)) else {
        return String::new();
    };
    if max_chars == 0 {
        return String::new();
    }
    let total = content.chars().count();
    if total <= max_chars {
        return content;
    }
    content.chars().skip(total - max_chars).collect()
}

pub fn compact_latest_with_summary(
    root: &Path,
    summary: &str,
    keep_recent_entries: usize,
) -> Result<()> {
    let path = latest_path(root);
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err.into()),
    };
    let entries = parse_entries(&content);
    let keep = keep_recent_entries.min(entries.len());
    let recent = &entries[entries.len() - keep..];

    let mut out = String::new();
    out.push_str(LATEST_HEADER);
    out.push_str("\n\n");
    if !summary.trim().is_empty() {
        out.push_str("## Earlier conversation summary\n\n");
        out.push_str(summary.trim());
        out.push_str("\n\n");
    }
    for entry in recent {
        out.push_str(entry.text.trim_end());
        out.push_str("\n\n");
    }

    ensure_parent(&path)?;
    fs::write(&path, format!("{}\n", out.trim_end()))?;
    Ok(())
}

pub fn deterministic_compact_latest(root: &Path, keep_recent_entries: usize) -> Result<()> {
    let path = latest_path(root);
    if !path.is_file() {
        return Ok(());
    }
    let entries = parse_entries(&fs::read_to_string(&path)?);
    if entries.len() <= keep_recent_entries {
        return Ok(());
    }

    let drop_count = entries.len() - keep_recent_entries;
    let summary = deterministic_summary(&entries[..drop_count]);
    compact_latest_with_summary(root, &summary, keep_recent_entries)
}

pub fn write_weekly_summary(
    root: &Path,
    iso_year: i32,
    iso_week: u32,
    summary_md: &str,
) -> Result<PathBuf> {
    validate_iso_week(iso_year, iso_week)?;
    let path = weekly_summary_path(root, iso_year, iso_week);
    ensure_parent(&path)?;
    let content = format!(
        "# {:04}-W{:02}\n\n{}\n",
        iso_year,
        iso_week,
        summary_md.trim()
    );
    fs::write(&path, content)?;
    Ok(path)
}

pub fn write_monthly_summary(
    root: &Path,
    year: i32,
    month: u32,
    summary_md: &str,
) -> Result<PathBuf> {
    validate_month(month)?;
    let path = monthly_summary_path(root, month);
    let existing = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err.into()),
    };

    let mut sections = parse_year_sections(&existing);
    sections.insert(year, summary_md.trim().to_string());

    let mut out = format!("# {}\n\n", month_name_title(month));
    for (section_year, section) in sections {
        out.push_str(&format!("## {section_year:04}\n\n"));
        if !section.trim().is_empty() {
            out.push_str(section.trim());
            out.push('\n');
        }
        out.push('\n');
    }

    ensure_parent(&path)?;
    fs::write(&path, out)?;
    Ok(path)
}

pub fn collect_week_days(root: &Path, iso_year: i32, iso_week: u32) -> Result<String> {
    validate_iso_week(iso_year, iso_week)?;
    let monday = iso_week_start_day(iso_year, iso_week);
    let mut parts = Vec::new();
    for offset in 0..7 {
        let (year, month, day) = civil_from_days(monday + offset);
        let path = daily_path(root, year, month, day);
        if path.is_file() {
            let content = fs::read_to_string(path)?;
            if !content.trim().is_empty() {
                parts.push(content.trim_end().to_string());
            }
        }
    }
    Ok(parts.join("\n\n"))
}

pub fn collect_month_days(root: &Path, year: i32, month: u32) -> Result<String> {
    validate_month(month)?;
    let mut parts = Vec::new();
    for day in 1..=days_in_month(year, month) {
        let path = daily_path(root, year, month, day);
        if path.is_file() {
            let content = fs::read_to_string(path)?;
            if !content.trim().is_empty() {
                parts.push(content.trim_end().to_string());
            }
        }
    }
    Ok(parts.join("\n\n"))
}

pub fn search(root: &Path, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
    if query.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }

    let mut files = Vec::new();
    collect_markdown_files(root, &mut files)?;
    files.sort();

    let needle = query.to_lowercase();
    let mut hits = Vec::new();
    for path in files {
        let content = fs::read_to_string(&path)?;
        for (index, line) in content.lines().enumerate() {
            if line.to_lowercase().contains(&needle) {
                hits.push(SearchHit {
                    path: path.clone(),
                    line: index + 1,
                    snippet: make_snippet(line, query),
                });
                if hits.len() == limit {
                    return Ok(hits);
                }
            }
        }
    }
    Ok(hits)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Date(i32, u32, u32);

#[derive(Debug, Clone, Copy)]
struct DateTime {
    date: Date,
    hour: u32,
    minute: u32,
    second: u32,
}

impl DateTime {
    fn from_unix(secs: i64) -> Self {
        let days = secs.div_euclid(86_400);
        let day_secs = secs.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        Self {
            date: Date(year, month, day),
            hour: (day_secs / 3_600) as u32,
            minute: ((day_secs % 3_600) / 60) as u32,
            second: (day_secs % 60) as u32,
        }
    }
}

struct HistoryEntry {
    date: Date,
    text: String,
}

fn format_entry(
    now: DateTime,
    user_label: &str,
    user_text: &str,
    bot_label: &str,
    bot_text: &str,
) -> String {
    let date = now.date;
    let date_text = format!("{:04}-{:02}-{:02}", date.0, date.1, date.2);
    let time_text = format!("{:02}:{:02}:{:02}", now.hour, now.minute, now.second);
    format!(
        "{ENTRY_MARKER_PREFIX}{date_text}T{time_text}Z -->\n## {date_text} {time_text} UTC\n\n**{}**\n\n{}\n\n**{}**\n\n{}\n",
        clean_label(user_label),
        normalize_text(user_text),
        clean_label(bot_label),
        normalize_text(bot_text),
    )
}

fn clean_label(label: &str) -> String {
    label.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_end()
        .to_string()
}

fn append_markdown(path: &Path, header: &str, block: &str) -> Result<()> {
    ensure_parent(path)?;
    let len = match fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
        Err(err) => return Err(err.into()),
    };

    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    if len == 0 {
        writeln!(file, "{header}\n")?;
    } else {
        if !ends_with_newline(path)? {
            writeln!(file)?;
        }
        writeln!(file)?;
    }
    writeln!(file, "{}", block.trim_end())?;
    Ok(())
}

fn ends_with_newline(path: &Path) -> Result<bool> {
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::End(-1))?;
    let mut byte = [0_u8; 1];
    file.read_exact(&mut byte)?;
    Ok(byte[0] == b'\n')
}

fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn contains_previous_day(content: &str, today: Date) -> bool {
    parse_entries(content)
        .iter()
        .any(|entry| entry.date < today)
}

fn parse_entries(content: &str) -> Vec<HistoryEntry> {
    let mut marker_starts = Vec::new();
    let mut heading_starts = Vec::new();
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let bare = strip_line_ending(line);
        if let Some(date) = entry_marker_date(bare) {
            marker_starts.push((offset, date));
        }
        if let Some(date) = entry_heading_date(bare) {
            heading_starts.push((offset, date));
        }
        offset += line.len();
    }
    let starts = if marker_starts.is_empty() {
        heading_starts
    } else {
        marker_starts
    };

    let mut entries = Vec::new();
    for (index, (start, date)) in starts.iter().enumerate() {
        let end = starts
            .get(index + 1)
            .map(|(next, _)| *next)
            .unwrap_or(content.len());
        entries.push(HistoryEntry {
            date: *date,
            text: content[*start..end].trim().to_string(),
        });
    }
    entries
}

fn strip_line_ending(line: &str) -> &str {
    if let Some(stripped) = line.strip_suffix("\r\n") {
        stripped
    } else if let Some(stripped) = line.strip_suffix('\n') {
        stripped
    } else if let Some(stripped) = line.strip_suffix('\r') {
        stripped
    } else {
        line
    }
}

fn entry_heading_date(line: &str) -> Option<Date> {
    let rest = line.strip_prefix("## ")?;
    parse_ymd(rest.get(..10)?)
}

fn entry_marker_date(line: &str) -> Option<Date> {
    let rest = line.strip_prefix(ENTRY_MARKER_PREFIX)?;
    if rest.as_bytes().get(10) != Some(&b'T') {
        return None;
    }
    parse_ymd(rest.get(..10)?)
}

fn deterministic_summary(entries: &[HistoryEntry]) -> String {
    let count = entries.len();
    let noun = if count == 1 { "entry" } else { "entries" };
    let first = entries.first().map(|entry| entry.date);
    let last = entries.last().map(|entry| entry.date);
    match (first, last) {
        (Some(first), Some(last)) if first == last => format!(
            "{count} earlier conversation {noun} from {} {} compacted locally. Full details remain in the dated daily history files.",
            format_date(first),
            if count == 1 { "was" } else { "were" },
        ),
        (Some(first), Some(last)) => format!(
            "{count} earlier conversation {noun} from {} through {} were compacted locally. Full details remain in the dated daily history files.",
            format_date(first),
            format_date(last),
        ),
        _ => format!(
            "{count} earlier conversation {noun} were compacted locally. Full details remain in the dated daily history files."
        ),
    }
}

fn format_date(date: Date) -> String {
    format!("{:04}-{:02}-{:02}", date.0, date.1, date.2)
}

fn scan_daily_dates(root: &Path) -> Result<Vec<Date>> {
    let mut files = Vec::new();
    collect_markdown_files(root, &mut files)?;
    files.sort();
    Ok(files
        .iter()
        .filter_map(|path| daily_date_from_path(root, path))
        .collect())
}

fn daily_date_from_path(root: &Path, path: &Path) -> Option<Date> {
    let relative = path.strip_prefix(root).ok()?;
    let parts = relative.iter().collect::<Vec<_>>();
    if parts.len() != 3 {
        return None;
    }
    let year_text = parts[0].to_str()?;
    let month_text = parts[1].to_str()?;
    let file_text = parts[2].to_str()?;
    let year: i32 = year_text.parse().ok()?;
    let month: u32 = month_text.parse().ok()?;
    if year_text != format!("{year:04}") || month_text != format!("{month:02}") {
        return None;
    }
    let stem = file_text.strip_suffix(".md")?;
    let date = parse_ymd(stem)?;
    if date.0 != year || date.1 != month || !valid_date(date.0, date.1, date.2) {
        return None;
    }
    Some(date)
}

fn parse_ymd(text: &str) -> Option<Date> {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = text.get(..4)?.parse().ok()?;
    let month = text.get(5..7)?.parse().ok()?;
    let day = text.get(8..10)?.parse().ok()?;
    if !valid_date(year, month, day) {
        return None;
    }
    Some(Date(year, month, day))
}

fn month_year_summary_exists(root: &Path, year: i32, month: u32) -> bool {
    let Ok(content) = fs::read_to_string(monthly_summary_path(root, month)) else {
        return false;
    };
    let heading = format!("## {year:04}");
    content.lines().any(|line| line.trim_end() == heading)
}

fn parse_year_sections(content: &str) -> BTreeMap<i32, String> {
    let mut sections = BTreeMap::new();
    let mut current_year = None;
    let mut current = String::new();

    for line in content.lines() {
        if let Some(year) = parse_year_heading(line) {
            if let Some(previous) = current_year.replace(year) {
                sections.insert(previous, current.trim().to_string());
            }
            current.clear();
        } else if current_year.is_some() {
            current.push_str(line);
            current.push('\n');
        }
    }
    if let Some(year) = current_year {
        sections.insert(year, current.trim().to_string());
    }
    sections
}

fn parse_year_heading(line: &str) -> Option<i32> {
    let text = line.strip_prefix("## ")?.trim_end();
    if text.is_empty() || !text.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn collect_markdown_files(root: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    if !root.exists() {
        return Ok(());
    }
    collect_markdown_files_at(root, files)
}

fn collect_markdown_files_at(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_markdown_files_at(&path, files)?;
        } else if file_type.is_file() && path.extension().is_some_and(|ext| ext == "md") {
            files.push(path);
        }
    }
    Ok(())
}

fn make_snippet(line: &str, query: &str) -> String {
    let trimmed = line.trim();
    let total = trimmed.chars().count();
    if total <= SNIPPET_CHARS {
        return trimmed.to_string();
    }

    let lower = trimmed.to_lowercase();
    let byte_pos = lower.find(&query.to_lowercase()).unwrap_or(0);
    let match_pos = lower[..byte_pos].chars().count();
    let mut start = match_pos.saturating_sub(SNIPPET_CHARS / 3);
    let mut end = (start + SNIPPET_CHARS).min(total);
    start = end.saturating_sub(SNIPPET_CHARS);
    end = (start + SNIPPET_CHARS).min(total);

    let mut snippet = String::new();
    if start > 0 {
        snippet.push('…');
    }
    snippet.extend(trimmed.chars().skip(start).take(end - start));
    if end < total {
        snippet.push('…');
    }
    snippet
}

fn validate_month(month: u32) -> Result<()> {
    if (1..=12).contains(&month) {
        Ok(())
    } else {
        Err(Error::Other(format!("invalid month {month}")))
    }
}

fn validate_iso_week(iso_year: i32, iso_week: u32) -> Result<()> {
    let weeks = iso_weeks_in_year(iso_year);
    if (1..=weeks).contains(&iso_week) {
        Ok(())
    } else {
        Err(Error::Other(format!(
            "invalid ISO week {iso_year:04}-W{iso_week:02}"
        )))
    }
}

fn month_name_lower(month: u32) -> Option<&'static str> {
    match month {
        1 => Some("january"),
        2 => Some("february"),
        3 => Some("march"),
        4 => Some("april"),
        5 => Some("may"),
        6 => Some("june"),
        7 => Some("july"),
        8 => Some("august"),
        9 => Some("september"),
        10 => Some("october"),
        11 => Some("november"),
        12 => Some("december"),
        _ => None,
    }
}

fn month_name_title(month: u32) -> &'static str {
    match month {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => "Unknown",
    }
}

fn valid_date(year: i32, month: u32, day: u32) -> bool {
    (1..=12).contains(&month) && day >= 1 && day <= days_in_month(year, month)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let mut y = year as i64;
    if month <= 2 {
        y -= 1;
    }
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = (month as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (mp + if mp < 10 { 3 } else { -9 }) as u32;
    let year = if month <= 2 { y + 1 } else { y };
    (year as i32, month, day)
}

fn iso_weekday(days: i64) -> u32 {
    ((days + 3).rem_euclid(7) + 1) as u32
}

fn iso_week_date(year: i32, month: u32, day: u32) -> (i32, u32) {
    let days = days_from_civil(year, month, day);
    let weekday = iso_weekday(days) as i64;
    let day_of_year = days - days_from_civil(year, 1, 1) + 1;
    let week = (day_of_year - weekday + 10) / 7;
    if week < 1 {
        (year - 1, iso_weeks_in_year(year - 1))
    } else {
        let weeks = iso_weeks_in_year(year) as i64;
        if week > weeks {
            (year + 1, 1)
        } else {
            (year, week as u32)
        }
    }
}

fn iso_weeks_in_year(year: i32) -> u32 {
    let jan1 = days_from_civil(year, 1, 1);
    let weekday = iso_weekday(jan1);
    if weekday == 4 || (weekday == 3 && is_leap_year(year)) {
        53
    } else {
        52
    }
}

fn iso_week_start_day(iso_year: i32, iso_week: u32) -> i64 {
    let jan4 = days_from_civil(iso_year, 1, 4);
    let first_monday = jan4 - (iso_weekday(jan4) as i64 - 1);
    first_monday + (iso_week as i64 - 1) * 7
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timestamp(year: i32, month: u32, day: u32, hour: i64, minute: i64, second: i64) -> i64 {
        days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second
    }

    #[test]
    fn civil_dates_round_trip() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(
            days_from_civil(2024, 2, 29) - days_from_civil(2024, 2, 28),
            1
        );
        assert_eq!(civil_from_days(days_from_civil(2026, 12, 7)), (2026, 12, 7));

        let dt = DateTime::from_unix(1_704_067_200);
        assert_eq!(dt.date, Date(2024, 1, 1));
        assert_eq!((dt.hour, dt.minute, dt.second), (0, 0, 0));
    }

    #[test]
    fn iso_weeks_match_boundaries() {
        assert_eq!(iso_week_date(2015, 12, 31), (2015, 53));
        assert_eq!(iso_week_date(2016, 1, 1), (2015, 53));
        assert_eq!(iso_week_date(2016, 1, 4), (2016, 1));
        assert_eq!(iso_week_date(2020, 12, 31), (2020, 53));
        assert_eq!(iso_week_date(2021, 1, 3), (2020, 53));
        assert_eq!(iso_week_date(2021, 1, 4), (2021, 1));
        assert_eq!(iso_week_date(2026, 12, 7), (2026, 50));
    }

    #[test]
    fn paths_match_layout() {
        let root = Path::new("history");
        assert_eq!(latest_path(root), PathBuf::from("history/latest.md"));
        assert_eq!(
            daily_path(root, 2026, 12, 6),
            PathBuf::from("history/2026/12/2026-12-06.md")
        );
        assert_eq!(
            weekly_summary_path(root, 2026, 50),
            PathBuf::from("history/summaries/2026-W50.md")
        );
        assert_eq!(
            monthly_summary_path(root, 12),
            PathBuf::from("history/summaries/december.md")
        );
    }

    #[test]
    fn append_turn_writes_daily_and_latest() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let now = timestamp(2026, 12, 7, 12, 30, 45);

        let rollover =
            append_turn(root, now, "Alice", "hello bot", "Verity", "hello human").unwrap();

        assert!(!rollover.compact_latest);
        assert!(rollover.missing_weeks.is_empty());
        assert!(rollover.missing_months.is_empty());
        for path in [latest_path(root), daily_path(root, 2026, 12, 7)] {
            let content = fs::read_to_string(path).unwrap();
            assert!(content.contains("## 2026-12-07 12:30:45 UTC"));
            assert!(content.contains("**Alice**\n\nhello bot"));
            assert!(content.contains("**Verity**\n\nhello human"));
        }
    }

    #[test]
    fn rollover_detects_previous_day_in_latest() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        append_turn(
            root,
            timestamp(2026, 12, 6, 23, 59, 0),
            "Alice",
            "yesterday",
            "Verity",
            "reply",
        )
        .unwrap();

        let rollover = append_turn(
            root,
            timestamp(2026, 12, 7, 0, 1, 0),
            "Alice",
            "today",
            "Verity",
            "reply",
        )
        .unwrap();

        assert!(rollover.compact_latest);
    }

    #[test]
    fn rollover_reports_missing_completed_weeks_and_months() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let yesterday = daily_path(root, 2026, 12, 6);
        ensure_parent(&yesterday).unwrap();
        fs::write(&yesterday, "# 2026-12-06\n").unwrap();
        let october = daily_path(root, 2026, 10, 15);
        ensure_parent(&october).unwrap();
        fs::write(&october, "# 2026-10-15\n").unwrap();

        let rollover = append_turn(
            root,
            timestamp(2026, 12, 7, 12, 0, 0),
            "Alice",
            "today",
            "Verity",
            "reply",
        )
        .unwrap();

        assert_eq!(
            rollover.missing_weeks,
            vec![iso_week_date(2026, 10, 15), iso_week_date(2026, 12, 6)]
        );
        assert_eq!(rollover.missing_months, vec![(2026, 10)]);

        let week = iso_week_date(2026, 12, 6);
        write_weekly_summary(root, week.0, week.1, "week summary").unwrap();
        write_monthly_summary(root, 2026, 10, "october summary").unwrap();

        let rollover = append_turn(
            root,
            timestamp(2026, 12, 7, 12, 1, 0),
            "Alice",
            "again",
            "Verity",
            "reply",
        )
        .unwrap();
        assert_eq!(rollover.missing_weeks, vec![iso_week_date(2026, 10, 15)]);
        assert!(rollover.missing_months.is_empty());
    }

    #[test]
    fn monthly_summaries_keep_multiple_years() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();

        write_monthly_summary(root, 2025, 12, "old year").unwrap();
        write_monthly_summary(root, 2026, 12, "new year").unwrap();
        let content = fs::read_to_string(monthly_summary_path(root, 12)).unwrap();

        assert!(content.contains("# December"));
        assert!(content.contains("## 2025\n\nold year"));
        assert!(content.contains("## 2026\n\nnew year"));
        assert!(content.find("## 2025").unwrap() < content.find("## 2026").unwrap());

        write_monthly_summary(root, 2025, 12, "replacement").unwrap();
        let content = fs::read_to_string(monthly_summary_path(root, 12)).unwrap();
        assert!(content.contains("## 2025\n\nreplacement"));
        assert!(!content.contains("old year"));
        assert!(content.contains("## 2026\n\nnew year"));
    }

    #[test]
    fn compact_latest_with_summary_keeps_recent_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for index in 1..=4 {
            append_turn(
                root,
                timestamp(2026, 12, 7, 12, index, 0),
                "Alice",
                &format!("user {index}"),
                "Verity",
                &format!("bot {index}"),
            )
            .unwrap();
        }

        compact_latest_with_summary(root, "a concise summary", 2).unwrap();
        let latest = fs::read_to_string(latest_path(root)).unwrap();

        assert!(latest.contains("## Earlier conversation summary\n\na concise summary"));
        assert!(!latest.contains("user 1"));
        assert!(!latest.contains("user 2"));
        assert!(latest.contains("user 3"));
        assert!(latest.contains("user 4"));
        assert_eq!(latest.matches(ENTRY_MARKER_PREFIX).count(), 2);
    }

    #[test]
    fn deterministic_compaction_drops_only_older_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for index in 1..=3 {
            append_turn(
                root,
                timestamp(2026, 12, 7, 12, index, 0),
                "Alice",
                &format!("user {index}"),
                "Verity",
                &format!("bot {index}"),
            )
            .unwrap();
        }

        deterministic_compact_latest(root, 1).unwrap();
        let latest = fs::read_to_string(latest_path(root)).unwrap();

        assert!(latest.contains("2 earlier conversation entries"));
        assert!(latest.contains("compacted locally"));
        assert!(!latest.contains("user 1"));
        assert!(!latest.contains("user 2"));
        assert!(latest.contains("user 3"));
        assert_eq!(latest.matches(ENTRY_MARKER_PREFIX).count(), 1);
    }

    #[test]
    fn collect_week_and_month_concatenate_dated_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        append_turn(
            root,
            timestamp(2026, 12, 7, 10, 0, 0),
            "Alice",
            "monday",
            "Verity",
            "reply",
        )
        .unwrap();
        append_turn(
            root,
            timestamp(2026, 12, 13, 10, 0, 0),
            "Alice",
            "sunday",
            "Verity",
            "reply",
        )
        .unwrap();
        append_turn(
            root,
            timestamp(2026, 12, 14, 10, 0, 0),
            "Alice",
            "next week",
            "Verity",
            "reply",
        )
        .unwrap();

        let week = collect_week_days(root, 2026, 50).unwrap();
        assert!(week.contains("monday"));
        assert!(week.contains("sunday"));
        assert!(!week.contains("next week"));

        let month = collect_month_days(root, 2026, 12).unwrap();
        assert!(month.contains("monday"));
        assert!(month.contains("next week"));

        let november = collect_month_days(root, 2026, 11).unwrap();
        assert!(november.is_empty());
    }

    #[test]
    fn search_finds_case_insensitive_hits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        append_turn(
            root,
            timestamp(2026, 12, 7, 12, 0, 0),
            "Alice",
            "hello Rust history",
            "Verity",
            "nothing else",
        )
        .unwrap();

        let hits = search(root, "rust", 10).unwrap();
        assert!(hits.len() >= 2);
        assert!(hits.iter().any(|hit| hit.path == latest_path(root)));
        assert!(hits
            .iter()
            .any(|hit| hit.path == daily_path(root, 2026, 12, 7)));
        assert!(hits.iter().all(|hit| hit.line > 0));
        assert!(hits[0].snippet.to_lowercase().contains("rust"));

        let limited = search(root, "rust", 1).unwrap();
        assert_eq!(limited.len(), 1);
        assert!(search(root, "", 10).unwrap().is_empty());
    }

    #[test]
    fn read_latest_returns_utf8_safe_tail() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(latest_path(root), "abc-éxy").unwrap();

        assert_eq!(read_latest(root, 100), "abc-éxy");
        assert_eq!(read_latest(root, 3), "éxy");
        assert_eq!(read_latest(root, 0), "");
        assert_eq!(read_latest(&root.join("missing"), 10), "");
    }

    #[test]
    fn markdown_headings_inside_marked_entries_do_not_split() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();

        let rollover = append_turn(
            root,
            timestamp(2026, 12, 7, 12, 0, 0),
            "Alice",
            "question",
            "Verity",
            "## 2026-12-06 quoted notes\n\nanswer",
        )
        .unwrap();

        assert!(!rollover.compact_latest);
        let latest = fs::read_to_string(latest_path(root)).unwrap();
        assert_eq!(parse_entries(&latest).len(), 1);
    }

    #[test]
    fn deterministic_compaction_supports_heading_only_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(
            latest_path(root),
            "# Latest conversation\n\n## 2026-12-06 10:00:00 UTC\n\nold\n\n## 2026-12-07 10:00:00 UTC\n\nnew\n",
        )
        .unwrap();

        deterministic_compact_latest(root, 1).unwrap();
        let latest = fs::read_to_string(latest_path(root)).unwrap();
        assert!(!latest.contains("old"));
        assert!(latest.contains("new"));
    }

    #[test]
    fn compaction_byte_threshold_is_strictly_greater() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let now = timestamp(2026, 12, 7, 12, 0, 0);
        let entry = format_entry(DateTime::from_unix(now), "Alice", "a", "Verity", "b");
        let initial_len = COMPACT_BYTES - (entry.len() + 1);
        fs::write(
            latest_path(root),
            format!("{}\n", "x".repeat(initial_len - 1)),
        )
        .unwrap();

        let rollover = append_turn(root, now, "Alice", "a", "Verity", "b").unwrap();
        assert_eq!(
            fs::metadata(latest_path(root)).unwrap().len(),
            COMPACT_BYTES as u64
        );
        assert!(!rollover.compact_latest);

        let rollover = append_turn(root, now, "Alice", "a", "Verity", "b").unwrap();
        assert!(rollover.compact_latest);
    }

    #[test]
    fn compaction_line_threshold_is_strictly_greater() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let now = timestamp(2026, 12, 7, 12, 0, 0);
        let entry = format_entry(DateTime::from_unix(now), "Alice", "a", "Verity", "b");
        let initial_lines = COMPACT_LINES - (entry.lines().count() + 1);
        fs::write(latest_path(root), "\n".repeat(initial_lines)).unwrap();

        let rollover = append_turn(root, now, "Alice", "a", "Verity", "b").unwrap();
        assert_eq!(
            fs::read_to_string(latest_path(root))
                .unwrap()
                .lines()
                .count(),
            COMPACT_LINES
        );
        assert!(!rollover.compact_latest);

        let rollover = append_turn(root, now, "Alice", "a", "Verity", "b").unwrap();
        assert!(rollover.compact_latest);
    }
}
