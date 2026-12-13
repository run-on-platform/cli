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
    Time,
    Percent,
    Seconds,
    Millis,
}

/// Words that are written in capitals.
const INITIALS: &[&str] = &[
    "id", "url", "ip", "ssh", "dns", "php", "tls", "ssl", "cpu", "api", "http", "https", "ttl", "cdn", "sql", "dnssec",
    "uri",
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
    found
}

/// What a name's last word says the field holds.
fn unit_named(key: &str) -> Unit {
    match words(key).last().map(String::as_str) {
        Some("bytes") => Unit::Bytes,
        Some("at") => Unit::Time,
        Some("percent") => Unit::Percent,
        Some("seconds") => Unit::Seconds,
        Some("ms") => Unit::Millis,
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

fn fits(unit: Unit, value: &Json) -> bool {
    match (unit, value) {
        (_, Json::Null) => true,
        (Unit::Time, Json::String(text)) => is_timestamp(text),
        (Unit::Bytes | Unit::Percent | Unit::Seconds | Unit::Millis, Json::Number(_)) => true,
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
    if unit != Unit::Plain && parts.len() > 1 {
        parts.pop();
    }
    let mut text = parts
        .iter()
        .map(|word| if INITIALS.contains(&word.as_str()) { word.to_uppercase() } else { word.clone() })
        .collect::<Vec<_>>()
        .join(" ");
    if let Some(first) = text.get(..1).map(str::to_uppercase) {
        text.replace_range(..1, &first);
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

fn bytes(count: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = count;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 || size >= 100.0 {
        format!("{size:.0} {}", UNITS[unit])
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

/// What stands for a list or an object where there is room for a word.
fn summary(value: &Json) -> String {
    match value {
        Json::Array(items) if items.is_empty() => String::new(),
        Json::Array(items) if items.iter().all(|item| item.scalar().is_some()) => {
            items.iter().filter_map(Json::scalar).collect::<Vec<_>>().join(", ")
        }
        Json::Array(items) => format!("{} items", items.len()),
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
        (Unit::Bytes, Json::Number(number)) => number.as_f64().map_or_else(|| number.to_string(), bytes),
        (Unit::Percent, Json::Number(number)) => format!("{number}%"),
        (Unit::Seconds, Json::Number(number)) => format!("{number}s"),
        (Unit::Millis, Json::Number(number)) => format!("{number} ms"),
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

fn is_rows(value: &Json) -> bool {
    matches!(value, Json::Array(items) if !items.is_empty() && items.iter().all(|item| matches!(item, Json::Object(_))))
}

/// The rows of a list of objects, under the names of their fields. A field
/// that is empty in every row is left out, and cells are narrowed, widest
/// first, until the table fits the terminal.
fn table(rows: &[Json], layout: &Layout, out: &mut String) {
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
    let mut columns: Vec<(String, Vec<String>)> = Vec::new();
    for key in keys {
        let unit = unit_of(key, rows.iter().filter_map(|row| row.get(key)));
        let cells: Vec<String> =
            rows.iter().map(|row| one_line(&row.get(key).map(|value| show(value, unit)).unwrap_or_default())).collect();
        if cells.iter().any(|cell| !cell.is_empty()) {
            columns.push((label(key, unit).to_uppercase(), cells));
        }
    }
    if columns.is_empty() {
        return;
    }
    let natural: Vec<usize> = columns
        .iter()
        .map(|(heading, cells)| {
            cells.iter().map(|cell| cell.chars().count()).chain([heading.chars().count()]).max().unwrap_or(0)
        })
        .collect();
    let mut cap = WIDEST_CELL;
    let widths = loop {
        let widths: Vec<usize> = natural.iter().map(|&width| width.min(cap)).collect();
        let total = widths.iter().sum::<usize>() + 2 * (widths.len() - 1);
        if total <= layout.width || cap <= NARROWEST_CELL {
            break widths;
        }
        cap -= 1;
    };
    let line = |cells: Vec<String>| -> String {
        let padded: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(index, text)| format!("{:<width$}", clip(text, widths[index]), width = widths[index]))
            .collect();
        padded.join("  ").trim_end().to_owned()
    };
    out.push_str(&bold(&line(columns.iter().map(|(heading, _)| heading.clone()).collect()), layout));
    out.push('\n');
    for index in 0..rows.len() {
        // A cell with nothing in it is marked, so the eye does not slip a column.
        let cells = columns
            .iter()
            .map(|(_, cells)| if cells[index].is_empty() { "-".to_owned() } else { cells[index].clone() })
            .collect();
        out.push_str(&line(cells));
        out.push('\n');
    }
}

/// An object's own fields, one to a line: `Name  value`. A field that is
/// itself an object is set out beneath its name, one step in.
fn fields(object: &[(String, Json)], indent: usize, layout: &Layout, out: &mut String) {
    let plain: Vec<(String, &Json, Unit)> = object
        .iter()
        .filter(|(_, value)| !is_rows(value))
        .map(|(key, value)| {
            let unit = unit_of(key, std::iter::once(value));
            (label(key, unit), value, unit)
        })
        .collect();
    let width = plain
        .iter()
        .filter(|(_, value, _)| !matches!(value, Json::Object(inner) if !inner.is_empty() && indent == 0))
        .map(|(name, _, _)| name.chars().count())
        .max()
        .unwrap_or(0);
    let pad = " ".repeat(indent);
    for (name, value, unit) in &plain {
        match value {
            Json::Object(inner) if !inner.is_empty() && indent == 0 => {
                out.push_str(&format!("{pad}{}\n", bold(name, layout)));
                fields(inner, indent + 2, layout, out);
            }
            // What a sandbox printed is many lines and is shown as it is.
            Json::String(text) if text.trim_end().contains('\n') => {
                out.push_str(&format!("{pad}{}\n{}\n", bold(name, layout), text.trim_end()))
            }
            other => {
                let shown = one_line(&show(other, *unit));
                let shown = if shown.is_empty() { "-".to_owned() } else { shown };
                out.push_str(&format!(
                    "{pad}{}{}  {shown}\n",
                    bold(name, layout),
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
            let alone =
                lists.len() == 1 && object.iter().all(|(_, value)| is_rows(value) || matches!(value, Json::Null));
            fields(object, 0, layout, &mut out);
            if alone {
                // An answer that is one list under a name is just the list.
                out.clear();
            }
            for (key, rows) in lists {
                if !out.is_empty() {
                    out.push('\n');
                }
                if !alone {
                    out.push_str(&format!("{}\n", bold(&label(key, Unit::Plain), layout)));
                }
                if let Json::Array(rows) = rows {
                    table(rows, layout, &mut out);
                }
            }
            // An answer that is one empty list under a name: "No backups."
            if let [(key, Json::Array(items))] = object.as_slice() {
                if items.is_empty() {
                    out = format!("No {}.\n", label(key, Unit::Plain).to_lowercase());
                }
            }
            if out.is_empty() {
                out.push_str("Nothing.\n");
            }
        }
        Json::Array(rows) if is_rows(value) => table(rows, layout, &mut out),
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
    let width = terminal_size::terminal_size().map_or(120, |(terminal_size::Width(columns), _)| usize::from(columns));
    Layout { width: width.max(40), styled: std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()) }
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

    fn plain(text: &str) -> String {
        readable(&read(text), &Layout { width: 200, styled: false })
    }

    #[test]
    fn names_are_words_and_a_units_word_is_dropped_once_the_value_says_it() {
        assert_eq!(words("storedOffHost"), ["stored", "off", "host"]);
        assert_eq!(words("phpSeries"), ["php", "series"]);
        assert_eq!(words("siteURLName"), ["site", "url", "name"]);
        assert_eq!(words("timeout_seconds"), ["timeout", "seconds"]);
        assert_eq!(label("storedOffHost", Unit::Plain), "Stored off host");
        assert_eq!(label("id", Unit::Plain), "ID");
        assert_eq!(label("sshUrl", Unit::Plain), "SSH URL");
        assert_eq!(label("sizeBytes", Unit::Bytes), "Size");
        assert_eq!(label("createdAt", Unit::Time), "Created (UTC)");
        assert_eq!(label("bytes", Unit::Bytes), "Bytes", "a name that is only the unit keeps it");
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
        let shown = plain(r#"[{"lookedAt":"yesterday","sizeBytes":"big"}]"#);
        assert_eq!(shown, "LOOKED AT  SIZE BYTES\nyesterday  big\n");
    }

    #[test]
    fn an_object_is_its_fields_then_its_lists_each_under_its_name() {
        let shown = plain(
            r#"{"name":"Shop","apps":[{"id":"a","sizeBytes":2048}],"region":{"id":"syd","name":"Sydney"},"primaryDomain":null,"createdAt":"2026-12-01T10:00:00.000Z","tags":["a","b"]}"#,
        );
        assert_eq!(shown, "Name            Shop\nRegion\n  ID    syd\n  Name  Sydney\nPrimary domain  -\nCreated (UTC)   2026-12-01 10:00\nTags            a, b\n\nApps\nID  SIZE\na   2.0 KB\n");
    }

    #[test]
    fn an_object_in_a_cell_is_the_word_that_names_it() {
        let shown = plain(
            r#"[{"id":"b1","download":{"status":"ready","parts":[{"n":1},{"n":2}]},"parts":[{"n":1},{"n":2}],"odd":{"x":1}}]"#,
        );
        assert_eq!(shown, "ID  DOWNLOAD  PARTS    ODD\nb1  ready     2 items  {\"x\":1}\n");
    }

    #[test]
    fn nothing_and_done_are_said() {
        assert_eq!(plain("[]"), "Nothing.\n");
        assert_eq!(plain("null"), "Done.\n");
        assert_eq!(plain(r#"{"backups":[]}"#), "No backups.\n");
        assert_eq!(plain(r#"{"cronJobs":[]}"#), "No cron jobs.\n");
        assert_eq!(plain("{}"), "Nothing.\n");
    }

    #[test]
    fn a_table_is_narrowed_to_the_terminal_and_never_broken_by_a_cell() {
        let rows = read(&format!(r#"[{{"id":"x","a":"{}","b":"line one\nline two"}}]"#, "z".repeat(80)));
        let wide = readable(&rows, &Layout { width: 200, styled: false });
        assert_eq!(wide.lines().count(), 2);
        assert!(
            wide.lines().nth(1).unwrap().contains(&format!("{}…", "z".repeat(47)))
                && wide.contains("line one line two")
        );
        let narrow = readable(&rows, &Layout { width: 50, styled: false });
        assert!(narrow.lines().all(|line| line.chars().count() <= 50), "{narrow}");
        assert!(narrow.contains("x  "), "a short cell is not what gives way");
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
        let shown = plain(r#"{"exitCode":0,"stdout":"one\ntwo\n","durationMs":12}"#);
        assert_eq!(shown, "Exit code  0\nStdout\none\ntwo\nDuration   12 ms\n");
    }
}
