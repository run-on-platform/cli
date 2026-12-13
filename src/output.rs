//! How an answer is shown: as the JSON it is, or laid out for a person.
//!
//! The API's answers are made for programs: names in camelCase, sizes in
//! bytes, times as long timestamps, and fields that are empty for every row.
//! Laid out for a person, a name is words, a value is in the unit a person
//! reads it in, and what says nothing is left out. Nothing is known here
//! about any one route: it goes by the shape of the answer and by what a
//! field's name says it holds (`sizeBytes`, `createdAt`, `uploadPercent`).
//! `--json` is always the answer exactly as the API gave it.

use std::io::Write;

use crate::json::Json;

/// The widest a cell is ever shown, and the narrowest it is squeezed to
/// before a table is allowed to run past the edge of the terminal.
const WIDEST_CELL: usize = 48;
const NARROWEST_CELL: usize = 12;
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";

pub struct Layout {
    /// Columns available; a table is squeezed to fit.
    pub width: usize,
    /// Whether to set headings in bold: only ever on a terminal.
    pub styled: bool,
}

/// What a field holds, told from its name and checked against its values.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Unit {
    Plain,
    Bytes,
    Megabytes,
    Gigabytes,
    /// A moment: a timestamp, or seconds since 1970.
    Time,
    Percent,
    Seconds,
    Millis,
    Minutes,
    Hours,
    Days,
}

/// Words that are written in capitals.
const INITIALS: &[&str] = &[
    "id", "url", "ip", "ssh", "dns", "php", "tls", "ssl", "cpu", "api", "http", "https", "ttl", "cdn", "sql", "dnssec",
    "uri", "mx", "ns", "txt", "cname", "caa", "srv", "ds", "os", "io", "utc", "waf", "html", "json", "ipv4", "ipv6",
    "asn", "ram", "tcp", "udp", "hsts", "csp", "cidr", "fqdn", "sha", "ua", "vpn", "ok",
];
/// Words with a spelling of their own.
const SPELLED: &[(&str, &str)] = &[
    ("vcpus", "vCPUs"),
    ("vcpu", "vCPU"),
    ("wordpress", "WordPress"),
    ("github", "GitHub"),
    ("mysql", "MySQL"),
    ("mariadb", "MariaDB"),
    ("postgresql", "PostgreSQL"),
    ("sqlite", "SQLite"),
    ("valkey", "Valkey"),
    ("nodejs", "Node.js"),
    ("emdash", "EmDash"),
    ("opcache", "OPcache"),
];
/// Two words that are one.
const JOINED: &[(&str, &str)] = &[("word", "press"), ("git", "hub"), ("em", "dash"), ("my", "sql")];
/// The fields that say which thing a row is: never left out of a table to make room.
const NAMING: &[&str] =
    &["name", "title", "slug", "domain", "hostname", "state", "status", "kind", "type", "key", "email"];
/// Names under which a bare number is a moment, in seconds since 1970.
const MOMENTS: &[&str] = &[
    "t",
    "at",
    "from",
    "to",
    "time",
    "timestamp",
    "modified",
    "created",
    "updated",
    "since",
    "until",
    "start",
    "end",
    "expires",
];

fn words(key: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut current = String::new();
    let characters: Vec<char> = key.chars().collect();
    for (index, &c) in characters.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !current.is_empty() {
                found.push(std::mem::take(&mut current));
            }
            continue;
        }
        // A capital begins a word, unless it carries on a run of capitals (`URL`).
        let begins = c.is_uppercase()
            && index > 0
            && (characters[index - 1].is_lowercase()
                || characters[index - 1].is_ascii_digit()
                || characters.get(index + 1).is_some_and(|next| next.is_lowercase()));
        if begins && !current.is_empty() {
            found.push(std::mem::take(&mut current));
        }
        current.extend(c.to_lowercase());
    }
    if !current.is_empty() {
        found.push(current);
    }
    let mut joined: Vec<String> = Vec::new();
    for word in found {
        match joined.last_mut() {
            Some(last) if JOINED.contains(&(last.as_str(), word.as_str())) => last.push_str(&word),
            _ => joined.push(word),
        }
    }
    joined
}

/// What a name's last word says the field holds.
fn unit_named(key: &str) -> Unit {
    match words(key).last().map(String::as_str) {
        Some("bytes") => Unit::Bytes,
        Some("mb") => Unit::Megabytes,
        Some("gb") => Unit::Gigabytes,
        Some("percent") => Unit::Percent,
        Some("seconds") => Unit::Seconds,
        Some("ms") => Unit::Millis,
        Some("minutes") => Unit::Minutes,
        Some("hours") => Unit::Hours,
        Some("days") => Unit::Days,
        Some(last) if MOMENTS.contains(&last) => Unit::Time,
        _ => Unit::Plain,
    }
}

fn is_timestamp(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 17
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && text.ends_with('Z')
        && bytes[..4].iter().all(u8::is_ascii_digit)
}

/// A number that can only sensibly be a moment counted from 1970: one between 2001 and 2100.
fn epoch(value: &Json) -> Option<i64> {
    match value {
        // In seconds, or in thousandths of one.
        Json::Number(number) => number
            .as_i64()
            .map(|count| if count >= 1_000_000_000_000 { count / 1000 } else { count })
            .filter(|seconds| (1_000_000_000..4_102_444_800).contains(seconds)),
        _ => None,
    }
}

fn fits(unit: Unit, value: &Json) -> bool {
    match (unit, value) {
        (_, Json::Null) => true,
        (Unit::Plain, _) => false,
        // Several of them, such as the lengths of time that may be chosen.
        (_, Json::Array(items)) => {
            !items.is_empty()
                && items.iter().all(|item| !matches!(item, Json::Array(_) | Json::Null) && fits(unit, item))
        }
        (Unit::Time, Json::String(text)) => is_timestamp(text),
        (Unit::Time, other) => epoch(other).is_some(),
        (_, Json::Number(_)) => true,
        _ => false,
    }
}

/// The unit a field is shown in: what its name says, if every value agrees.
fn unit_of<'a>(key: &str, mut values: impl Iterator<Item = &'a Json>) -> Unit {
    let named = unit_named(key);
    if named != Unit::Plain && values.all(|value| fits(named, value)) {
        named
    } else {
        Unit::Plain
    }
}

/// A field's name as a person would write it. The word that only named the
/// unit is dropped, since the value now says it.
fn label(key: &str, unit: Unit) -> String {
    let mut parts = words(key);
    let names_unit =
        !matches!(unit, Unit::Plain) && parts.last().is_some_and(|last| unit != Unit::Time || last == "at");
    if names_unit && parts.len() > 1 {
        parts.pop();
    }
    let spelled = |word: &String| -> Option<String> {
        if INITIALS.contains(&word.as_str()) {
            return Some(word.to_uppercase());
        }
        SPELLED.iter().find(|(plain, _)| plain == word).map(|(_, written)| (*written).to_owned())
    };
    let mut text = parts.iter().map(|word| spelled(word).unwrap_or_else(|| word.clone())).collect::<Vec<_>>().join(" ");
    // The first word begins with a capital, unless it has a spelling of its own.
    if parts.first().is_some_and(|first| spelled(first).is_none()) {
        if let Some(first) = text.get(..1).map(str::to_uppercase) {
            text.replace_range(..1, &first);
        }
    }
    if unit == Unit::Time {
        text.push_str(" (UTC)");
    }
    if text.is_empty() {
        key.to_owned()
    } else {
        text
    }
}

/// A table's heading: capitals, but for a word whose spelling is its own.
fn heading(key: &str, unit: Unit) -> String {
    label(key, unit)
        .split(' ')
        .map(
            |word| {
                if SPELLED.iter().any(|(_, written)| *written == word) {
                    word.to_owned()
                } else {
                    word.to_uppercase()
                }
            },
        )
        .collect::<Vec<_>>()
        .join(" ")
}

/// A number with no more figures after the point than say anything.
fn figure(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        return format!("{value:.0}");
    }
    let places = if value.abs() >= 100.0 {
        0
    } else if value.abs() >= 10.0 {
        1
    } else if value.abs() >= 1.0 {
        2
    } else {
        3
    };
    let text = format!("{value:.places$}");
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        text
    }
}

fn bytes(count: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = count;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 || size >= 100.0 || size.fract() == 0.0 {
        format!("{size:.0} {}", UNITS[unit])
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

/// A length of time in its two largest parts: "2 days 18 hours".
fn duration(seconds: f64) -> String {
    if !(60.0..1e12).contains(&seconds) || seconds.fract() != 0.0 {
        return format!("{}s", figure(seconds));
    }
    let mut left = seconds as u64;
    let mut parts: Vec<String> = Vec::new();
    for (size, one, many) in [(86_400, "day", "days"), (3_600, "hour", "hours"), (60, "minute", "minutes")] {
        let count = left / size;
        left %= size;
        if count > 0 {
            parts.push(format!("{count} {}", if count == 1 { one } else { many }));
        }
    }
    if left > 0 {
        parts.push(format!("{left}s"));
    }
    parts.truncate(2);
    parts.join(" ")
}

/// Seconds since 1970 as a date and a time of day, in UTC.
fn moment(seconds: i64) -> String {
    let (days, of_day) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // The civil date of a day counted from 1970, by the usual reckoning in
    // eras of four hundred years, each beginning on the first of March.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 { month_from_march + 3 } else { month_from_march - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}", of_day / 3_600, of_day % 3_600 / 60)
}

fn counted(number: f64, one: &str, many: &str) -> String {
    format!("{} {}", figure(number), if number == 1.0 { one } else { many })
}

fn measured(number: f64, unit: Unit) -> String {
    match unit {
        Unit::Bytes => bytes(number),
        Unit::Megabytes => bytes(number * 1024.0 * 1024.0),
        Unit::Gigabytes => bytes(number * 1024.0 * 1024.0 * 1024.0),
        Unit::Percent => format!("{}%", figure(number)),
        Unit::Seconds => duration(number),
        Unit::Millis if number >= 1000.0 => format!("{}s", figure(number / 1000.0)),
        Unit::Millis => format!("{} ms", figure(number)),
        Unit::Minutes => counted(number, "minute", "minutes"),
        Unit::Hours => counted(number, "hour", "hours"),
        Unit::Days => counted(number, "day", "days"),
        Unit::Time | Unit::Plain => figure(number),
    }
}

/// What stands for a list or an object where there is room for a word.
fn summary(value: &Json) -> String {
    match value {
        Json::Array(items) if items.iter().all(|item| item.scalar().is_some()) => {
            items.iter().filter_map(Json::scalar).collect::<Vec<_>>().join(", ")
        }
        Json::Array(items) => counted(items.len() as f64, "item", "items"),
        Json::Object(fields) if fields.is_empty() => String::new(),
        Json::Object(_) => ["name", "label", "title", "status", "state", "slug", "id"]
            .iter()
            .find_map(|key| value.get(key).and_then(Json::scalar).filter(|text| !text.is_empty()))
            .unwrap_or_else(|| value.compact()),
        other => other.scalar().unwrap_or_default(),
    }
}

/// A value as a person reads it. Empty for what is null or holds nothing.
fn show(value: &Json, unit: Unit) -> String {
    match (unit, value) {
        (_, Json::Null) => String::new(),
        (_, Json::Bool(yes)) => if *yes { "yes" } else { "no" }.to_owned(),
        (Unit::Time, Json::String(text)) if is_timestamp(text) => format!("{} {}", &text[..10], &text[11..16]),
        (Unit::Time, other) if epoch(other).is_some() => epoch(other).map(moment).unwrap_or_default(),
        (Unit::Plain, Json::Number(number)) if number.is_f64() => {
            number.as_f64().map_or_else(|| number.to_string(), figure)
        }
        (Unit::Plain | Unit::Time, other) => summary(other),
        (_, Json::Number(number)) => {
            number.as_f64().map_or_else(|| number.to_string(), |number| measured(number, unit))
        }
        (_, Json::Array(items)) => items.iter().map(|item| show(item, unit)).collect::<Vec<_>>().join(", "),
        (_, other) => summary(other),
    }
}

fn one_line(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn clip(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(width.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

fn bold(text: &str, layout: &Layout) -> String {
    if layout.styled {
        format!("{BOLD}{text}{RESET}")
    } else {
        text.to_owned()
    }
}

fn dim(text: &str, layout: &Layout) -> String {
    if layout.styled {
        format!("{DIM}{text}{RESET}")
    } else {
        text.to_owned()
    }
}

fn is_rows(value: &Json) -> bool {
    matches!(value, Json::Array(items) if !items.is_empty() && items.iter().all(|item| matches!(item, Json::Object(_))))
}

/// Whether there is nothing in a value to show, however it is wrapped.
fn is_empty(value: &Json) -> bool {
    match value {
        Json::Null => true,
        Json::String(text) => text.is_empty(),
        Json::Array(items) => items.is_empty(),
        Json::Object(fields) => fields.iter().all(|(_, inner)| is_empty(inner)),
        _ => false,
    }
}

/// Each line begun further in.
fn indented(text: &str, by: usize) -> String {
    let pad = " ".repeat(by);
    text.lines().map(|line| if line.is_empty() { "\n".to_owned() } else { format!("{pad}{line}\n") }).collect()
}

/// Long text broken at commas and spaces to the width there is, later lines
/// begun under the first.
fn wrapped(text: &str, first: usize, width: usize) -> String {
    let room = width.saturating_sub(first).max(30);
    if text.chars().count() <= room {
        return text.to_owned();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > room {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    lines.push(line);
    lines.join(&format!("\n{}", " ".repeat(first)))
}

const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
/// The most marks a measurement's shape is drawn with.
const SHAPE_WIDTH: usize = 40;

/// The field that says when each row was measured, if these rows are
/// measurements over time: a moment in every row, and nothing else but
/// numbers.
fn measured_over_time(rows: &[Json]) -> Option<&str> {
    if rows.len() < 8 {
        return None;
    }
    let Json::Object(first) = &rows[0] else { return None };
    let when = first.iter().map(|(key, _)| key.as_str()).find(|key| {
        unit_named(key) == Unit::Time
            && rows
                .iter()
                .all(|row| row.get(key).is_some_and(|value| !matches!(value, Json::Null) && fits(Unit::Time, value)))
    })?;
    let only_numbers = rows.iter().all(|row| matches!(row, Json::Object(fields) if fields.len() > 1 && fields.iter().all(|(key, value)| key == when || matches!(value, Json::Number(_) | Json::Null))));
    only_numbers.then_some(when)
}

/// Measurements over time, each as its shape and the figures that sum it up:
/// a person cannot read two hundred rows of numbers, and can read a line.
/// One line for each thing measured.
fn shape_lines(rows: &[Json], when: &str, title: Option<&str>) -> Vec<[String; 6]> {
    let Json::Object(first) = &rows[0] else { return Vec::new() };
    let keys: Vec<&str> = first.iter().map(|(key, _)| key.as_str()).filter(|key| *key != when).collect();
    let mut lines: Vec<[String; 6]> = Vec::new();
    for key in &keys {
        let values: Vec<f64> = rows
            .iter()
            .filter_map(|row| row.get(key))
            .filter_map(|value| if let Json::Number(number) = value { number.as_f64() } else { None })
            .collect();
        if values.is_empty() {
            continue;
        }
        // A list of one measurement under a name (`queries: [{t, v}]`) is that name's.
        let named_by_list = matches!(*key, "v" | "value") && title.is_some();
        let unit = if named_by_list {
            title.map_or(Unit::Plain, unit_named)
        } else {
            unit_of(key, rows.iter().filter_map(|row| row.get(key)))
        };
        let unit = if unit == Unit::Time { Unit::Plain } else { unit };
        let (low, high) =
            values.iter().fold((f64::MAX, f64::MIN), |(low, high), value| (low.min(*value), high.max(*value)));
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        let per_mark = values.len().div_ceil(SHAPE_WIDTH);
        let shape: String = values
            .chunks(per_mark)
            .map(|chunk| {
                let value = chunk.iter().sum::<f64>() / chunk.len() as f64;
                let step = if high > low { ((value - low) / (high - low) * 7.0).round() as usize } else { 0 };
                BARS[step.min(7)]
            })
            .collect();
        let name = match title {
            Some(title) if named_by_list => label(title, unit),
            _ => label(key, unit),
        };
        let say = |value: f64| measured(value, unit);
        lines.push([name, shape, say(*values.last().unwrap_or(&0.0)), say(low), say(mean), say(high)]);
    }
    lines
}

fn shapes(lines: &[[String; 6]], span: &str, layout: &Layout, out: &mut String) {
    if lines.is_empty() {
        return;
    }
    let headings = ["", "", "LATEST", "LOWEST", "AVERAGE", "HIGHEST"];
    let widths: Vec<usize> = headings
        .iter()
        .enumerate()
        .map(|(column, heading)| {
            lines.iter().map(|line| line[column].chars().count()).chain([heading.chars().count()]).max().unwrap_or(0)
        })
        .collect();
    let row = |cells: &[String]| {
        cells
            .iter()
            .enumerate()
            .map(|(column, cell)| format!("{cell:<width$}", width = widths[column]))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_owned()
    };
    // The headings sit over their figures: the space before them is kept.
    let over = headings
        .iter()
        .enumerate()
        .map(|(column, heading)| format!("{heading:<width$}", width = widths[column]))
        .collect::<Vec<_>>()
        .join("  ");
    out.push_str(&bold(over.trim_end(), layout));
    out.push('\n');
    for line in lines {
        out.push_str(&row(line));
        out.push('\n');
    }
    out.push_str(&dim(&format!("{span} --json has each one."), layout));
    out.push('\n');
}

/// How many measurements there are and the time they cover.
fn span(rows: &[Json], when: &str) -> String {
    let at = |row: &Json| row.get(when).map(|value| show(value, Unit::Time)).unwrap_or_default();
    format!("{} measurements, {} to {} (UTC).", rows.len(), at(&rows[0]), at(&rows[rows.len() - 1]))
}

struct Column {
    key: String,
    unit: Unit,
    heading: String,
    cells: Vec<String>,
    /// Says which thing the row is: the identifier, a name, a state.
    naming: bool,
    /// The same in every row of several, so it tells one row from another in nothing.
    constant: bool,
    /// Holds a list or an object, of which a cell shows only a word.
    nested: bool,
    filled: usize,
}

impl Column {
    fn natural(&self) -> usize {
        self.cells.iter().map(|cell| cell.chars().count()).chain([self.heading.chars().count()]).max().unwrap_or(0)
    }
}

/// Rows that each hold a list of their own (groups of rules, each with its
/// rules): shown one after another, each as its name, its own fields and
/// its list, since a list does not fit in a cell.
fn grouped(rows: &[Json], layout: &Layout, out: &mut String) -> bool {
    let holds_list = |row: &Json| matches!(row, Json::Object(fields) if fields.iter().any(|(_, value)| is_rows(value)));
    // Only where the list is what a row is for: a row with fields enough of
    // its own (a site, with its apps) is a row of a table like any other.
    let few_of_its_own = |row: &Json| matches!(row, Json::Object(fields) if fields.iter().filter(|(_, value)| !is_rows(value) && !is_empty(value)).count() <= 3);
    if rows.len() > 30
        || rows.iter().filter(|row| holds_list(row)).count() * 2 < rows.len()
        || !rows.iter().all(few_of_its_own)
    {
        return false;
    }
    for (index, row) in rows.iter().enumerate() {
        let Json::Object(object) = row else { continue };
        if index > 0 {
            out.push('\n');
        }
        let naming = object
            .iter()
            .find(|(key, value)| {
                (key == "id" || NAMING.contains(&words(key).last().map_or("", String::as_str)))
                    && value.scalar().is_some_and(|text| !text.is_empty())
            })
            .or_else(|| object.iter().find(|(_, value)| value.scalar().is_some()));
        let rest: Vec<(String, Json)> = object
            .iter()
            .filter(|(key, value)| !is_rows(value) && !is_empty(value) && naming.is_none_or(|(name, _)| name != key))
            .cloned()
            .collect();
        if let Some((_, name)) = naming {
            out.push_str(&format!("{}\n", bold(&one_line(&show(name, Unit::Plain)), layout)));
        }
        let inner = Layout { width: layout.width.saturating_sub(2).max(40), styled: layout.styled };
        let mut body = String::new();
        fields(&rest, 0, &inner, &mut body);
        for (key, value) in object.iter().filter(|(_, value)| is_rows(value)) {
            if let Json::Array(inner_rows) = value {
                if object.iter().filter(|(_, value)| is_rows(value)).count() > 1 {
                    body.push_str(&format!("{}\n", bold(&label(key, Unit::Plain), layout)));
                }
                table(inner_rows, Some(key), &inner, &mut body);
            }
        }
        out.push_str(&indented(&body, 2));
    }
    true
}

/// The rows of a list of objects, under the names of their fields.
///
/// A field that is empty in every row is left out. An identifier is always
/// shown whole, since it is what the next command is given. Where the table
/// is wider than the terminal, whole fields are left out rather than every
/// cell cut short: first those that are the same in every row, then those
/// that hold lists or objects, then those mostly empty, then from the right;
/// what was left out is named beneath.
fn table(rows: &[Json], title: Option<&str>, layout: &Layout, out: &mut String) {
    if let Some(when) = measured_over_time(rows) {
        return shapes(&shape_lines(rows, when, title), &span(rows, when), layout, out);
    }
    if grouped(rows, layout, out) {
        return;
    }
    let mut keys: Vec<&str> = Vec::new();
    for row in rows {
        if let Json::Object(fields) = row {
            for (name, _) in fields {
                if !keys.contains(&name.as_str()) {
                    keys.push(name);
                }
            }
        }
    }
    let mut columns: Vec<Column> = Vec::new();
    for (index, key) in keys.iter().enumerate() {
        let values: Vec<&Json> = rows.iter().filter_map(|row| row.get(key)).collect();
        let unit = unit_of(key, values.iter().copied());
        let cells: Vec<String> =
            rows.iter().map(|row| one_line(&row.get(key).map(|value| show(value, unit)).unwrap_or_default())).collect();
        let filled = cells.iter().filter(|cell| !cell.is_empty()).count();
        if filled == 0 {
            continue;
        }
        let last = words(key).last().cloned().unwrap_or_default();
        columns.push(Column {
            key: (*key).to_owned(),
            unit,
            heading: heading(key, unit),
            naming: index == 0 || *key == "id" || NAMING.contains(&last.as_str()),
            constant: rows.len() > 1 && cells.iter().all(|cell| cell == &cells[0]),
            nested: values.iter().any(|value| matches!(value, Json::Object(_)) || is_rows(value)),
            filled,
            cells,
        });
    }
    if columns.is_empty() {
        return;
    }
    let width_of =
        |column: &Column, cap: usize| if column.key == "id" { column.natural() } else { column.natural().min(cap) };
    let total = |columns: &[Column], cap: usize| {
        columns.iter().map(|column| width_of(column, cap)).sum::<usize>() + 2 * columns.len().saturating_sub(1)
    };
    let mut hidden: Vec<String> = Vec::new();
    while total(&columns, WIDEST_CELL) > layout.width {
        let candidates = || columns.iter().enumerate().filter(|(_, column)| !column.naming);
        let pick = candidates()
            .filter(|(_, column)| column.constant)
            .map(|(index, _)| index)
            .next_back()
            .or_else(|| candidates().filter(|(_, column)| column.nested).map(|(index, _)| index).next_back())
            .or_else(|| {
                candidates()
                    .filter(|(_, column)| column.filled * 2 < rows.len())
                    .min_by_key(|(index, column)| (column.filled, usize::MAX - index))
                    .map(|(index, _)| index)
            })
            .or_else(|| candidates().map(|(index, _)| index).next_back());
        let Some(index) = pick else { break };
        let gone = columns.remove(index);
        hidden.push(label(&gone.key, gone.unit).trim_end_matches(" (UTC)").to_owned());
    }
    // Only what names a row is left and it is still too wide: now cells give way.
    let mut cap = WIDEST_CELL;
    while total(&columns, cap) > layout.width && cap > NARROWEST_CELL {
        cap -= 1;
    }
    let widths: Vec<usize> = columns.iter().map(|column| width_of(column, cap)).collect();
    let line = |cells: Vec<String>| -> String {
        let padded: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(index, text)| format!("{:<width$}", clip(text, widths[index]), width = widths[index]))
            .collect();
        padded.join("  ").trim_end().to_owned()
    };
    out.push_str(&bold(&line(columns.iter().map(|column| column.heading.clone()).collect()), layout));
    out.push('\n');
    for index in 0..rows.len() {
        // A cell with nothing in it is marked, so the eye does not slip a column.
        let cells = columns
            .iter()
            .map(|column| if column.cells[index].is_empty() { "-".to_owned() } else { column.cells[index].clone() })
            .collect();
        out.push_str(&line(cells));
        out.push('\n');
    }
    if !hidden.is_empty() {
        hidden.reverse();
        out.push_str(&dim(&format!("Left out to fit: {}. --json has everything.", hidden.join(", ")), layout));
        out.push('\n');
    }
}

/// An object's own fields, one to a line: `Name  value`. A field with
/// nothing in it is left out. A field that is itself an object, or a list of
/// them, is set out beneath its name, one step in.
fn fields(object: &[(String, Json)], indent: usize, layout: &Layout, out: &mut String) {
    let shown: Vec<(&String, &Json, Unit)> = object
        .iter()
        .filter(|(_, value)| !is_empty(value))
        .map(|(key, value)| (key, value, unit_of(key, std::iter::once(value))))
        .collect();
    let set_out = |value: &Json| matches!(value, Json::Object(_)) || is_rows(value);
    let width = shown
        .iter()
        .filter(|(_, value, _)| !set_out(value))
        .map(|(key, _, unit)| label(key, *unit).chars().count())
        .max()
        .unwrap_or(0);
    let pad = " ".repeat(indent);
    let inner = Layout { width: layout.width.saturating_sub(indent + 2).max(40), styled: layout.styled };
    for (key, value, unit) in &shown {
        let name = label(key, *unit);
        match value {
            Json::Object(within) => {
                out.push_str(&format!("{pad}{}\n", bold(&name, layout)));
                fields(within, indent + 2, layout, out);
            }
            Json::Array(rows) if is_rows(value) => {
                out.push_str(&format!("{pad}{}\n", bold(&name, layout)));
                let mut body = String::new();
                table(rows, Some(key), &inner, &mut body);
                out.push_str(&indented(&body, indent + 2));
            }
            // What a sandbox printed is many lines and is shown as it is.
            Json::String(text) if text.trim_end().contains('\n') => {
                out.push_str(&format!("{pad}{}\n{}\n", bold(&name, layout), text.trim_end()))
            }
            other => {
                let text = wrapped(&one_line(&show(other, *unit)), indent + width + 2, layout.width);
                out.push_str(&format!(
                    "{pad}{}{}  {text}\n",
                    bold(&name, layout),
                    " ".repeat(width.saturating_sub(name.chars().count()))
                ));
            }
        }
    }
}

/// An answer laid out to be read.
pub fn readable(value: &Json, layout: &Layout) -> String {
    let mut out = String::new();
    match value {
        Json::Object(object) => {
            let lists: Vec<&(String, Json)> = object.iter().filter(|(_, value)| is_rows(value)).collect();
            let empty_lists: Vec<&String> = object
                .iter()
                .filter(|(_, value)| matches!(value, Json::Array(items) if items.is_empty()))
                .map(|(key, _)| key)
                .collect();
            let rest: Vec<(String, Json)> =
                object.iter().filter(|(_, value)| !is_rows(value) && !is_empty(value)).cloned().collect();
            // One thing, with lists of what belongs to it: itself first.
            // Otherwise it is a list with a few figures about it: the list
            // first, and the figures on a line beneath.
            let a_thing = object
                .iter()
                .any(|(key, value)| matches!(key.as_str(), "id" | "name" | "slug") && value.scalar().is_some());
            // What is merely "no" says nothing beside a list (`more: no`).
            let rest: Vec<(String, Json)> = if a_thing {
                rest
            } else {
                rest.into_iter().filter(|(_, value)| !matches!(value, Json::Bool(false))).collect()
            };
            let figures = !a_thing
                && (!lists.is_empty() || !empty_lists.is_empty())
                && rest.len() <= 5
                && rest.iter().all(|(_, value)| value.scalar().is_some());
            if !figures {
                fields(&rest, 0, layout, &mut out);
            }
            // Lists that are each one thing measured over time are drawn
            // together, a line apiece, and not one table after another.
            let measured_lists: Vec<(&String, &[Json], &str)> = lists
                .iter()
                .filter_map(|(key, value)| {
                    if let Json::Array(rows) = value {
                        measured_over_time(rows).map(|when| (key, rows.as_slice(), when))
                    } else {
                        None
                    }
                })
                .collect();
            let together = measured_lists.len() > 1;
            if together {
                let lines: Vec<[String; 6]> =
                    measured_lists.iter().flat_map(|(key, rows, when)| shape_lines(rows, when, Some(key))).collect();
                if !out.is_empty() {
                    out.push('\n');
                }
                let (_, rows, when) = measured_lists[0];
                shapes(&lines, &span(rows, when), layout, &mut out);
            }
            let lists: Vec<&(String, Json)> = lists
                .into_iter()
                .filter(|(key, _)| !together || !measured_lists.iter().any(|(measured, _, _)| *measured == key))
                .collect();
            let titled = lists.len() > 1 || together || (!figures && !rest.is_empty());
            for (key, rows) in &lists {
                if !out.is_empty() {
                    out.push('\n');
                }
                if titled {
                    out.push_str(&format!("{}\n", bold(&label(key, Unit::Plain), layout)));
                }
                if let Json::Array(rows) = rows {
                    table(rows, Some(key), layout, &mut out);
                }
            }
            // A list with nothing in it is said to be so, unless this is one
            // thing whose own fields are what was asked for.
            if !a_thing {
                for key in &empty_lists {
                    if !out.is_empty() && !out.ends_with(".\n") {
                        out.push('\n');
                    }
                    out.push_str(&format!("No {}.\n", label(key, Unit::Plain).to_lowercase()));
                }
            }
            if figures && !rest.is_empty() {
                let said: Vec<String> = rest
                    .iter()
                    .map(|(key, value)| {
                        let unit = unit_of(key, std::iter::once(value));
                        format!("{}: {}", label(key, unit), one_line(&show(value, unit)))
                    })
                    .collect();
                out.push_str(&format!("\n{}\n", dim(&said.join("   "), layout)));
            }
            if out.is_empty() {
                out.push_str("Nothing.\n");
            }
        }
        Json::Array(rows) if is_rows(value) => table(rows, None, layout, &mut out),
        Json::Array(items) if items.is_empty() => out.push_str("Nothing.\n"),
        Json::Array(items) => {
            for item in items {
                out.push_str(&one_line(&summary(item)));
                out.push('\n');
            }
        }
        Json::Null => out.push_str("Done.\n"),
        other => {
            out.push_str(&show(other, Unit::Plain));
            out.push('\n');
        }
    }
    if layout.styled {
        // The mark for "nothing here" is kept quiet beside what is there.
        out = out.replace("  -\n", &format!("  {DIM}-{RESET}\n")).replace("  -  ", &format!("  {DIM}-{RESET}  "));
    }
    out
}

fn terminal() -> Layout {
    let asked = std::env::var("COLUMNS").ok().and_then(|columns| columns.parse::<usize>().ok());
    let width = terminal_size::terminal_size()
        .map(|(terminal_size::Width(columns), _)| usize::from(columns))
        .or(asked)
        .unwrap_or(120);
    let styled = std::io::IsTerminal::is_terminal(&std::io::stdout())
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    Layout { width: width.max(40), styled }
}

pub fn print(value: &Json, as_json: bool) {
    let text = if as_json { format!("{}\n", value.pretty()) } else { readable(value, &terminal()) };
    // A closed pipe (`| head`) is the reader's choice and not a failure.
    let _ = std::io::stdout().lock().write_all(text.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Json {
        serde_json::from_str(text).unwrap()
    }

    fn at(text: &str, width: usize) -> String {
        readable(&read(text), &Layout { width, styled: false })
    }

    fn plain(text: &str) -> String {
        at(text, 200)
    }

    #[test]
    fn names_are_words_and_a_units_word_is_dropped_once_the_value_says_it() {
        assert_eq!(words("storedOffHost"), ["stored", "off", "host"]);
        assert_eq!(words("siteURLName"), ["site", "url", "name"]);
        assert_eq!(words("timeout_seconds"), ["timeout", "seconds"]);
        assert_eq!(words("runsWordPressTasks"), ["runs", "wordpress", "tasks"]);
        assert_eq!(label("storedOffHost", Unit::Plain), "Stored off host");
        assert_eq!(label("id", Unit::Plain), "ID");
        assert_eq!(label("sshUrl", Unit::Plain), "SSH URL");
        assert_eq!(label("vcpus", Unit::Plain), "vCPUs");
        assert_eq!(label("runsWordPressTasks", Unit::Plain), "Runs WordPress tasks");
        assert_eq!(label("sizeBytes", Unit::Bytes), "Size");
        assert_eq!(label("memoryMb", Unit::Megabytes), "Memory");
        assert_eq!(label("createdAt", Unit::Time), "Created (UTC)");
        assert_eq!(label("modified", Unit::Time), "Modified (UTC)", "a word that is more than the unit is kept");
        assert_eq!(label("bytes", Unit::Bytes), "Bytes", "a name that is only the unit keeps it");
        assert_eq!(heading("vcpus", Unit::Plain), "vCPUs");
        assert_eq!(heading("memoryMb", Unit::Megabytes), "MEMORY");
    }

    #[test]
    fn values_are_in_the_units_a_person_reads() {
        assert_eq!(duration(86_400.0), "1 day");
        assert_eq!(duration(600.0), "10 minutes");
        assert_eq!(duration(238_525.0), "2 days 18 hours");
        assert_eq!(duration(90.0), "1 minute 30s");
        assert_eq!(duration(10.0), "10s");
        assert_eq!(moment(0), "1970-01-01 00:00");
        assert_eq!(moment(1_797_120_766), "2026-12-13 00:12");
        assert_eq!(moment(951_782_400), "2000-02-29 00:00");
        assert_eq!(figure(0.367_647_058_823_529_44), "0.368");
        assert_eq!(figure(1.726_121), "1.73");
        assert_eq!(figure(177_106_395.4), "177106395");
        assert_eq!(figure(3.0), "3");
        assert_eq!(bytes(221_061_120.0), "211 MB");
        assert_eq!(bytes(536_870_912.0), "512 MB");
        assert_eq!(bytes(1536.0), "1.5 KB");
        assert_eq!(measured(512.0, Unit::Megabytes), "512 MB");
        assert_eq!(measured(1500.0, Unit::Millis), "1.5s");
    }

    #[test]
    fn a_list_reads_as_a_person_would_write_it() {
        let shown = plain(
            r#"{"backups":[
                {"id":"bak_1","kind":"automatic","deletable":false,"note":"Daily backup","status":"completed","uploadPercent":null,"sizeBytes":221061120,"createdAt":"2026-12-09T06:47:00.673Z","download":null},
                {"id":"bak_2","kind":"manual","deletable":true,"note":null,"status":"completed","uploadPercent":null,"sizeBytes":1536,"createdAt":"2026-12-08T06:46:04.664Z","download":null}
            ]}"#,
        );
        assert_eq!(
            shown,
            "ID     KIND       DELETABLE  NOTE          STATUS     SIZE    CREATED (UTC)\n\
             bak_1  automatic  no         Daily backup  completed  211 MB  2026-12-09 06:47\n\
             bak_2  manual     yes        -             completed  1.5 KB  2026-12-08 06:46\n"
        );
    }

    #[test]
    fn a_units_word_stays_where_the_values_are_not_that_unit() {
        let shown = plain(r#"[{"lookedAt":"yesterday","sizeBytes":"big","to":"somewhere","size":1151234567}]"#);
        assert_eq!(
            shown, "LOOKED AT  SIZE BYTES  TO         SIZE\nyesterday  big         somewhere  1151234567\n",
            "a large number is a moment only under a name that says so"
        );
    }

    #[test]
    fn a_bare_number_under_a_name_for_a_moment_is_a_date() {
        let shown = plain(r#"{"from":1797037948,"at":1797043768226,"entries":[{"name":"a","modified":1778185982}]}"#);
        assert_eq!(shown, "NAME  MODIFIED (UTC)\na     2026-05-07 20:33\n\nFrom (UTC): 2026-12-12 01:12   At (UTC): 2026-12-12 02:49\n");
    }

    #[test]
    fn one_thing_is_its_fields_then_the_lists_of_what_belongs_to_it() {
        let shown = plain(
            r#"{"name":"Shop","apps":[{"id":"a","sizeBytes":2048}],"region":{"id":"syd","spec":{"memoryMb":512,"tables":[{"name":"t","rows":3}]}},"primaryDomain":null,"tags":["a","b"],"sessionSeconds":86400}"#,
        );
        assert_eq!(
            shown,
            "Name     Shop\nRegion\n  ID  syd\n  Spec\n    Memory  512 MB\n    Tables\n      NAME  ROWS\n      t     3\nTags     a, b\nSession  1 day\n\nApps\nID  SIZE\na   2 KB\n",
            "what is empty is left out, and what is inside is set out beneath, however deep"
        );
    }

    #[test]
    fn a_list_with_figures_about_it_is_the_list_first() {
        let shown = plain(
            r#"{"sandboxes":[{"id":"sbx_1","state":"running"}],"running":1,"limit":100,"reachable":true,"internetBlockedForAll":false}"#,
        );
        assert_eq!(
            shown, "ID     STATE\nsbx_1  running\n\nRunning: 1   Limit: 100   Reachable: yes\n",
            "and what is merely no is not said"
        );
        assert_eq!(plain(r#"{"tickets":[],"more":false}"#), "No tickets.\n");
        assert_eq!(
            plain(r#"{"variables":[],"limit":100,"reminderDays":180}"#),
            "No variables.\n\nLimit: 100   Reminder: 180 days\n"
        );
        assert_eq!(plain(r#"{"keys":[],"allowedAddresses":[]}"#), "No keys.\nNo allowed addresses.\n");
    }

    #[test]
    fn an_identifier_is_never_cut_short_and_whole_fields_give_way_instead() {
        let rows = r#"{"sandboxes":[
            {"id":"sbx_pjhdan0x5691v20dwy606h6y","name":"new","template":"dev","size":"small","vcpus":1,"state":"running","endReason":null,"previewUrl":"http://{port}-pjhdan0x5691v20dwy606h6y.155-103-51-10.sslip.io:8700","ssh":{"host":"155.103.51.10"}},
            {"id":"sbx_m55242b8nfn9b78zwk3zpqtb","name":"mcp-check","template":"base","size":"small","vcpus":1,"state":"ended","endReason":"deleted","previewUrl":null,"ssh":null},
            {"id":"sbx_06882yk0b854j11j12w2m0by","name":"testing","template":"dev","size":"small","vcpus":1,"state":"ended","endReason":"deleted","previewUrl":null,"ssh":null}
        ]}"#;
        let shown = at(rows, 80);
        assert_eq!(
            shown,
            "ID                            NAME       TEMPLATE  STATE    END REASON\n\
             sbx_pjhdan0x5691v20dwy606h6y  new        dev       running  -\n\
             sbx_m55242b8nfn9b78zwk3zpqtb  mcp-check  base      ended    deleted\n\
             sbx_06882yk0b854j11j12w2m0by  testing    dev       ended    deleted\n\
             Left out to fit: Preview URL, SSH, Size, vCPUs. --json has everything.\n"
        );
        assert!(shown.lines().all(|line| line.chars().count() <= 80));
        // With room, nothing is left out.
        assert!(!at(rows, 300).contains("Left out"));
    }

    #[test]
    fn measurements_over_time_are_a_line_each_and_not_a_row_for_every_one() {
        let points: Vec<String> = (0..96)
            .map(|index| {
                format!(
                    r#"{{"t":{},"v":{}}}"#,
                    1_797_037_200 + index * 900,
                    if index == 95 { 4.0 } else { f64::from(index % 3) }
                )
            })
            .collect();
        let bytes: Vec<String> = (0..96)
            .map(|index| format!(r#"{{"t":{},"v":{}}}"#, 1_797_037_200 + index * 900, 1_048_576 * (index % 2 + 1)))
            .collect();
        let shown =
            plain(&format!(r#"{{"range":"24h","queries":[{}],"sizeBytes":[{}]}}"#, points.join(","), bytes.join(",")));
        let lines: Vec<&str> = shown.lines().collect();
        assert!(lines[0].ends_with("LATEST  LOWEST  AVERAGE  HIGHEST"), "{shown}");
        assert!(lines[1].starts_with("Queries  ") && lines[1].ends_with("4       0       1.02     4"), "{shown}");
        assert!(lines[2].starts_with("Size     ") && lines[2].ends_with("2 MB    1 MB    1.5 MB   2 MB"), "{shown}");
        assert_eq!(lines[3], "96 measurements, 2026-12-12 01:00 to 2026-12-13 00:45 (UTC). --json has each one.");
        assert_eq!(&lines[4..], ["", "Range: 24h"]);
        assert_eq!(lines[1].chars().filter(|c| BARS.contains(c)).count(), 32, "three measurements to a mark");
        // A few rows with a time in them are still a table.
        assert!(plain(r#"[{"t":1797037200,"v":1},{"t":1797038100,"v":2}]"#).starts_with("T (UTC)"));
    }

    #[test]
    fn rows_that_are_each_a_list_are_shown_one_after_another() {
        let shown = plain(
            r#"{"enabled":true,"groups":[{"name":"WordPress","rules":[{"id":"mr_a","usual":"block"}]},{"name":"Scanners","rules":[{"id":"mr_b","usual":"log"}]}]}"#,
        );
        assert_eq!(
            shown,
            "WordPress\n  ID    USUAL\n  mr_a  block\n\nScanners\n  ID    USUAL\n  mr_b  log\n\nEnabled: yes\n"
        );
        // A row with fields enough of its own stays a row.
        let sites = plain(r#"[{"slug":"a","name":"A","kind":"php","application":"PHP","apps":[{"id":"e1"}]}]"#);
        assert_eq!(sites, "SLUG  NAME  KIND  APPLICATION  APPS\na     A     php   PHP          1 item\n");
    }

    #[test]
    fn nothing_and_done_are_said() {
        assert_eq!(plain("[]"), "Nothing.\n");
        assert_eq!(plain("null"), "Done.\n");
        assert_eq!(plain("{}"), "Nothing.\n");
        assert_eq!(plain(r#"{"filters":{},"everyApp":{"keys":[]}}"#), "Nothing.\n", "however it is wrapped");
    }

    #[test]
    fn long_text_is_cut_in_a_table_and_wrapped_beside_a_name() {
        let rows = read(&format!(r#"[{{"id":"x","a":"{}","b":"line one\nline two"}}]"#, "z".repeat(80)));
        let wide = readable(&rows, &Layout { width: 200, styled: false });
        assert_eq!(wide.lines().count(), 2);
        assert!(
            wide.lines().nth(1).unwrap().contains(&format!("{}…", "z".repeat(47)))
                && wide.contains("line one line two")
        );
        let list: Vec<String> = (0..40).map(|index| format!("\"word{index}\"")).collect();
        let shown = at(&format!(r#"{{"name":"n","extensions":[{}]}}"#, list.join(",")), 60);
        assert!(shown.lines().count() > 3 && shown.lines().all(|line| line.chars().count() <= 60), "{shown}");
        assert!(shown.lines().nth(2).unwrap().starts_with("            word"), "later lines begin under the first");
    }

    #[test]
    fn headings_are_bold_only_where_asked() {
        let styled =
            readable(&read(r#"[{"id":"a","note":null}, {"id":"b","note":"n"}]"#), &Layout { width: 80, styled: true });
        assert!(styled.starts_with("\x1b[1mID  NOTE\x1b[0m\n"));
        assert!(styled.contains("a   \x1b[2m-\x1b[0m\n"));
        assert!(!plain(r#"[{"id":"a"}]"#).contains('\x1b'));
    }

    #[test]
    fn what_a_command_printed_is_shown_as_it_is() {
        let shown = plain(r#"{"exitCode":0,"stdout":"one\ntwo\n","stderr":"","durationMs":12}"#);
        assert_eq!(shown, "Exit code  0\nStdout\none\ntwo\nDuration   12 ms\n");
    }
}
