//! Files a general task takes and gives (DAF Phase 15; 09 §5): what a file must be before the
//! Engine keeps it. Two checks, both always made: the bytes are of the kind the name says
//! (`fileContainer`), and the content is what the task promises (`fileContent`). A problem
//! names the rule, never what the file holds.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::manifest::Container;
use super::schema;

/// One file at most; the same limit as the database's.
pub const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;
/// A JSON file whose shape is checked: read as a whole, it takes up to a hundred times its size.
pub const MAX_CHECKED_JSON: usize = 1024 * 1024;
/// One such file is read at a time.
static CHECKING: std::sync::Mutex<()> = std::sync::Mutex::new(());
const MAX_COLUMNS: usize = 1000;
/// All files one run gives back.
pub const MAX_RUN_BYTES: i64 = 20 * 1024 * 1024;
pub const MAX_FILES: usize = 5;
pub const MAX_NAME: usize = 120;

/// What a task says of one file it gives (`files` in service.json).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileRules {
    pub title: String,
    /// The run is complete without it.
    #[serde(default)]
    pub optional: bool,
    /// csv: the columns of its first line, in order.
    #[serde(default)]
    pub columns: Vec<String>,
    /// csv: lines below the first at least.
    #[serde(default)]
    pub min_rows: usize,
    /// json: the schema of the content.
    #[serde(default)]
    pub schema: Option<Value>,
    /// csv, json, other: inputs whose value must stand in the file (is it the right one?).
    #[serde(default)]
    pub mentions: Vec<String>,
}

/// A file a request gives, as the Engine stores it with the task.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct GivenFile {
    pub container: Container,
    /// The task may make it itself when the site has none; it is labelled then.
    #[serde(default)]
    pub substitute: bool,
    #[serde(flatten)]
    pub rules: FileRules,
}

impl Container {
    pub fn name(self) -> &'static str {
        match self {
            Container::Pdf => "pdf",
            Container::Xls => "xls",
            Container::Xlsx => "xlsx",
            Container::Csv => "csv",
            Container::Png => "png",
            Container::Json => "json",
            Container::Other => "other",
        }
    }

    pub fn named(name: &str) -> Option<Container> {
        [
            Container::Pdf,
            Container::Xls,
            Container::Xlsx,
            Container::Csv,
            Container::Png,
            Container::Json,
            Container::Other,
        ]
        .into_iter()
        .find(|c| c.name() == name)
    }

    /// The kind a file's name says it is.
    pub fn of_name(name: &str) -> Container {
        name.rsplit_once('.')
            .and_then(|(_, ending)| Container::named(&ending.to_ascii_lowercase()))
            .unwrap_or(Container::Other)
    }
}

/// A name a file can have anywhere it goes (a folder, an e-mail, a download): letters, digits
/// and ` ._-()`, no path, no leading dot.
pub fn safe_name(given: &str) -> Result<String, &'static str> {
    let last = given.rsplit(['/', '\\']).next().unwrap_or_default();
    let name: String = last
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " ._-()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let name = name.trim().trim_matches('.').trim();
    if name.is_empty() {
        return Err("the file needs a name");
    }
    // 120 characters and 200 bytes: a folder takes names of 255 bytes at most.
    if name.chars().count() > MAX_NAME || name.len() > 200 {
        return Err("the file's name is too long (120 characters at most)");
    }
    Ok(name.to_string())
}

/// Whether the rules themselves make sense for the kind of file (checked when a task loads).
pub fn check_rules(container: Container, rules: &FileRules) -> Result<(), String> {
    if rules.title.trim().is_empty() {
        return Err("needs a title".into());
    }
    let text = matches!(
        container,
        Container::Csv | Container::Json | Container::Other
    );
    if container != Container::Csv && (!rules.columns.is_empty() || rules.min_rows > 0) {
        return Err("columns and minRows are for csv files".into());
    }
    if container == Container::Csv && rules.columns.is_empty() {
        return Err("a csv file names its columns".into());
    }
    match (&rules.schema, container) {
        (Some(wanted), Container::Json) => schema::check(wanted)?,
        (Some(_), _) => return Err("schema is for json files".into()),
        (None, Container::Json) => return Err("a json file gives the schema of its content".into()),
        _ => {}
    }
    if !text && !rules.mentions.is_empty() {
        return Err("mentions is for csv, json and other files".into());
    }
    Ok(())
}

/// The bytes are of the kind their name says: a login page saved as `statement.pdf` is not.
pub fn check_container(container: Container, data: &[u8]) -> Result<(), &'static str> {
    if data.is_empty() {
        return Err("the file is empty");
    }
    if data.len() > MAX_FILE_BYTES {
        return Err("the file is larger than 10 MB");
    }
    let tail = &data[data.len().saturating_sub(66_000)..];
    let has = |text: &[u8], part: &[u8]| text.windows(part.len()).any(|w| w == part);
    let ok = match container {
        Container::Pdf => {
            has(&data[..data.len().min(1024)], b"%PDF-")
                && has(&tail[tail.len().saturating_sub(2048)..], b"%%EOF")
        }
        Container::Png => {
            data.starts_with(b"\x89PNG\r\n\x1a\n")
                && data.get(12..16) == Some(b"IHDR")
                && has(&tail[tail.len().saturating_sub(64)..], b"IEND")
        }
        Container::Xlsx => {
            data.starts_with(b"PK\x03\x04")
                && has(data, b"[Content_Types].xml")
                && has(data, b"xl/")
                && has(tail, b"PK\x05\x06")
        }
        Container::Xls => data.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"),
        Container::Json => {
            return match serde_json::from_slice::<serde::de::IgnoredAny>(data) {
                Ok(_) => Ok(()),
                Err(_) => Err("the file is not JSON"),
            };
        }
        Container::Csv => return csv(data).map(|_| ()),
        Container::Other => true,
    };
    if ok {
        Ok(())
    } else {
        Err(match container {
            Container::Pdf => "the file is not a complete PDF",
            Container::Png => "the file is not a complete PNG picture",
            Container::Xlsx => "the file is not a complete XLSX workbook",
            _ => "the file is not an XLS workbook",
        })
    }
}

/// The content is what the task promises. `inputs`: what the run was given.
pub fn check_content(
    container: Container,
    rules: &FileRules,
    data: &[u8],
    inputs: &Value,
) -> Result<(), String> {
    if container == Container::Csv {
        let file = csv(data)?;
        let header: Vec<&str> = file.header.iter().map(|c| c.trim()).collect();
        if header != rules.columns {
            return Err(format!(
                "the first line must be the columns {}",
                rules.columns.join(", ")
            ));
        }
        if file.lines - 1 < rules.min_rows {
            return Err(format!(
                "the file must have at least {} line(s) below the first",
                rules.min_rows
            ));
        }
    }
    if let Some(wanted) = &rules.schema {
        if data.len() > MAX_CHECKED_JSON {
            return Err("a JSON file may have 1 MB at most".into());
        }
        let _one = CHECKING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let value: Value = serde_json::from_slice(data).map_err(|_| "the file is not JSON")?;
        let problems = schema::validate(wanted, &value);
        if !problems.is_empty() {
            return Err(format!(
                "the content does not have the shape the task promises: {}",
                schema::sentence(&problems)
            ));
        }
    }
    for name in &rules.mentions {
        let wanted = match inputs.get(name) {
            None | Some(Value::Null) => continue, // an optional input that was not given
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
        };
        if !String::from_utf8_lossy(data).contains(wanted.trim()) {
            return Err(format!(
                "the input {name} does not stand in the file: it may be the wrong one"
            ));
        }
    }
    Ok(())
}

/// What is known of a CSV file: the cells of its first line, and how many lines it has.
#[derive(Debug)]
struct Csv {
    header: Vec<String>,
    lines: usize,
}

/// Reads a CSV file (RFC 4180; commas, semicolons or tabs, whichever the first line uses): each
/// line has as many cells as the first. UTF-8, with or without a byte order mark. Nothing but
/// the first line is kept: ten million short lines take no more memory than one.
fn csv(data: &[u8]) -> Result<Csv, &'static str> {
    let text = std::str::from_utf8(data).map_err(|_| "the file is not CSV text in UTF-8")?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.trim_start().starts_with('<') {
        return Err("the file is a web page, not CSV");
    }
    if text.contains('\0') {
        return Err("the file is not CSV text in UTF-8");
    }
    let first = text.lines().next().unwrap_or_default();
    let separator = [',', ';', '\t']
        .into_iter()
        .max_by_key(|s| (first.matches(*s).count(), *s == ','))
        .unwrap_or(',');
    let mut found = Csv {
        header: Vec::new(),
        lines: 0,
    };
    // Lines seen, also the empty ones at the end, which are none.
    let mut seen = 0;
    let mut uneven = None;
    let (mut cells, mut blank) = (0, true);
    let mut cell = String::new(); // kept in the first line only
    let mut cell_empty = true;
    let mut quoted = false;
    let mut was_quoted = false;
    let mut chars = text.chars().peekable();
    loop {
        let c = chars.next();
        let Some(c) = c else {
            if quoted {
                return Err("the file ends inside a quoted CSV cell");
            }
            if cell_empty && cells == 0 && !was_quoted {
                break;
            }
            end_cell(&mut found, seen, &mut cell, &mut cells)?;
            end_line(&mut found, &mut seen, &mut uneven, cells, blank);
            break;
        };
        let mut add = None;
        if quoted {
            if c != '"' {
                add = Some(c);
            } else if chars.peek() == Some(&'"') {
                chars.next();
                add = Some('"');
            } else {
                quoted = false;
            }
        } else if c == '"' && cell_empty && !was_quoted {
            quoted = true;
            was_quoted = true;
        } else if c == separator {
            end_cell(&mut found, seen, &mut cell, &mut cells)?;
            (cell_empty, was_quoted) = (true, false);
        } else if c == '\n' || (c == '\r' && chars.peek() == Some(&'\n')) {
            if c == '\r' {
                chars.next();
            }
            end_cell(&mut found, seen, &mut cell, &mut cells)?;
            end_line(&mut found, &mut seen, &mut uneven, cells, blank);
            (cell_empty, was_quoted) = (true, false);
            (cells, blank) = (0, true);
        } else {
            add = Some(c);
        }
        if let Some(c) = add {
            cell_empty = false;
            blank &= c.is_whitespace();
            if seen == 0 {
                cell.push(c);
            }
        }
    }
    if found.lines == 0 {
        return Err("the file has no lines");
    }
    if uneven.is_some_and(|line| line < found.lines) {
        return Err("the lines of the CSV file do not all have as many cells as the first");
    }
    Ok(found)
}

fn end_cell(
    found: &mut Csv,
    line: usize,
    cell: &mut String,
    cells: &mut usize,
) -> Result<(), &'static str> {
    *cells += 1;
    if line == 0 {
        if *cells > MAX_COLUMNS {
            return Err("the CSV file has more than 1000 columns");
        }
        found.header.push(std::mem::take(cell));
    }
    Ok(())
}

fn end_line(
    found: &mut Csv,
    seen: &mut usize,
    uneven: &mut Option<usize>,
    cells: usize,
    blank: bool,
) {
    if cells != found.header.len() && uneven.is_none() {
        *uneven = Some(*seen);
    }
    *seen += 1;
    if cells > 1 || !blank {
        found.lines = *seen;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rules(value: Value) -> FileRules {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_name_is_safe_wherever_the_file_goes() {
        for (given, safe) in [
            ("report.csv", "report.csv"),
            ("../../etc/passwd", "passwd"),
            ("C:\\x\\Größe 1.pdf", "Größe 1.pdf"),
            (".hidden", "hidden"),
            ("a\r\nBcc: x@y.z.csv", "a__Bcc_ x_y.z.csv"),
            ("a\"b;c\u{202e}.csv", "a_b_c_.csv"),
        ] {
            assert_eq!(safe_name(given).unwrap(), safe);
        }
        for bad in ["", "..", "/", " . ", &"x".repeat(121), &"東".repeat(70)] {
            assert!(safe_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_file_is_what_its_name_says() {
        let pdf = b"%PDF-1.7\n1 0 obj\n%%EOF\n";
        assert!(check_container(Container::Pdf, pdf).is_ok());
        let page = b"<!doctype html><title>Sign in</title>";
        for kind in [
            Container::Pdf,
            Container::Csv,
            Container::Xlsx,
            Container::Xls,
            Container::Png,
            Container::Json,
        ] {
            assert!(check_container(kind, page).is_err(), "{kind:?}");
        }
        assert!(check_container(Container::Pdf, b"%PDF-1.7\ncut off").is_err());
        assert!(check_container(Container::Other, b"").is_err());
        assert!(check_container(Container::Other, &vec![b'x'; MAX_FILE_BYTES + 1]).is_err());
        assert!(check_container(Container::Png, b"\x89PNG").is_err());
        assert!(check_container(Container::Json, b"{\"a\": 1}").is_ok());
        assert!(check_container(Container::Json, b"{\"a\": 1").is_err());
        assert_eq!(Container::of_name("A.PDF"), Container::Pdf);
        assert_eq!(Container::of_name("notes.txt"), Container::Other);
        assert_eq!(Container::of_name("csv"), Container::Other);
    }

    #[test]
    fn csv_is_read_as_people_write_it() {
        for (text, rows) in [
            ("a,b\n1,2\n", 2),
            ("\u{feff}a;b\r\n\"x;\"\"y\"\"\";2", 2),
            ("a\tb\n\"two\nlines\"\t3\n\n", 2),
            ("a\n\"\"\n1", 3),
        ] {
            assert_eq!(csv(text.as_bytes()).unwrap().lines, rows, "{text}");
        }
        assert_eq!(csv(b"\"x,\"\"y\",2\n1,2").unwrap().header, ["x,\"y", "2"]);
        for bad in ["", "\n\n", "a,b\n1", "a,b\n\"1,2", "a\0"] {
            assert!(csv(bad.as_bytes()).is_err(), "{bad:?}");
        }
        assert!(csv(b"caf\xe9,b").is_err());
        // Empty lines between others are lines, at the end they are none.
        assert_eq!(csv(b"a\n\n\nb\n\n \n").unwrap().lines, 4);
        assert!(csv(b"a,b\n\n1,2").is_err());
        assert!(csv(",".repeat(1001).as_bytes()).is_err());
        let many = format!("a{}a", "\n".repeat(MAX_FILE_BYTES - 2));
        assert_eq!(csv(many.as_bytes()).unwrap().lines, MAX_FILE_BYTES - 1);
    }

    #[test]
    fn the_content_is_what_the_task_promises() {
        let wanted = rules(
            json!({"title": "Report", "columns": ["item", "sum"], "minRows": 1,
                                   "mentions": ["week", "none"]}),
        );
        check_rules(Container::Csv, &wanted).unwrap();
        let given = json!({"week": "2026-12-14"});
        let check = |text: &str| check_content(Container::Csv, &wanted, text.as_bytes(), &given);
        check("item,sum\n2026-12-14,1\n").unwrap();
        assert!(
            check("item,total\n2026-12-14,1\n")
                .unwrap_err()
                .contains("item, sum")
        );
        assert!(check("item,sum\n").unwrap_err().contains("at least 1"));
        let said = check("item,sum\n2026-12-07,1\n").unwrap_err();
        assert!(said.contains("week") && !said.contains("2026"), "{said}");

        let wanted = rules(
            json!({"title": "T", "schema": {"type": "object", "required": ["a"],
                                   "properties": {"a": {"type": "integer"}}}}),
        );
        check_rules(Container::Json, &wanted).unwrap();
        assert!(
            check_content(Container::Json, &wanted, b"{\"a\": \"SECRET\"}", &json!({})).is_err()
        );
        check_content(Container::Json, &wanted, b"{\"a\": 1}", &json!({})).unwrap();
    }

    #[test]
    fn rules_that_could_not_be_kept_are_refused() {
        for (kind, value) in [
            (Container::Csv, json!({"title": "T"})),
            (Container::Pdf, json!({"title": "T", "columns": ["a"]})),
            (Container::Pdf, json!({"title": "T", "mentions": ["a"]})),
            (Container::Json, json!({"title": "T"})),
            (Container::Pdf, json!({"title": " "})),
            (
                Container::Json,
                json!({"title": "T", "schema": {"pattern": "x"}}),
            ),
        ] {
            assert!(check_rules(kind, &rules(value.clone())).is_err(), "{value}");
        }
    }
}
