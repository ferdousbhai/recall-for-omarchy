//! Text from documents: txt and md as they are, HTML without its tags, docx and odt from their zipped XML, slide decks
//! (pptx) a slide at a time with their speaker notes, spreadsheets (xlsx) a row at a time under their column headers,
//! RTF read here, old Word files through catdoc or antiword; and the text cut into overlapping chunks for the model.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::LazyLock;

use unicode_segmentation::UnicodeSegmentation;

mod office;
mod xml;
mod zip;
use office::{Archive, CellType, Rows};
use xml::{Event, XmlReader};

use crate::model::IndexOptions;
use crate::rules;
use crate::tools::{self, ExtractError, Result};

/// Document chunk size and overlap (in grapheme clusters) used when indexing text documents.
pub const CHUNK_SIZE: usize = 1800;
pub const CHUNK_OVERLAP: usize = 200;

/// Extracted document text together with whether extraction stopped early at the chunk budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedText {
    pub text: String,
    pub truncated: bool,
}

/// Grapheme-cluster budget required to produce `max_chunks + 1` chunks from a spreadsheet so multi-byte
/// scripts reach the full `max_chunks` policy cap and any omitted rows/sheets remain observable.
pub fn sheet_grapheme_budget(max_chunks: usize) -> usize {
    max_chunks.saturating_add(1).saturating_mul(CHUNK_SIZE)
}

pub fn text_of(path: &Path) -> Result<String> {
    extract_text(path, IndexOptions::default().max_chunks).map(|extracted| extracted.text)
}

pub fn extract_text(path: &Path, max_chunks: usize) -> Result<ExtractedText> {
    match rules::extension(path).as_str() {
        "xlsx" => spreadsheet(path, sheet_grapheme_budget(max_chunks)),
        "docx" => Ok(ExtractedText {
            text: office::text(Archive::open(path)?.member("word/document.xml")?, "w:p", "w:tab", "w:br", None, false)?,
            truncated: false,
        }),
        "odt" => Ok(ExtractedText {
            text: office::text(
                Archive::open(path)?.member("content.xml")?,
                "text:p|text:h",
                "text:tab",
                "text:line-break",
                Some("text:s"),
                false,
            )?,
            truncated: false,
        }),
        "rtf" => {
            let (bytes, truncated) = read_bounded(path, office::MAX_TEXT)?;
            Ok(ExtractedText { text: rtf(&bytes), truncated })
        }
        "pptx" => Ok(ExtractedText { text: slides(path)?, truncated: false }),
        "doc" => Ok(ExtractedText { text: old_word(path)?, truncated: false }),
        "html" | "htm" => {
            let (text, truncated) = read_text_bounded(path, office::MAX_TEXT)?;
            Ok(ExtractedText { text: plain_text_from_html(&text), truncated })
        }
        _ => {
            let (text, truncated) = read_text_bounded(path, office::MAX_TEXT)?;
            Ok(ExtractedText { text, truncated })
        }
    }
}

/// Reads a regular file without following symlinks or blocking on FIFOs, bounded to `limit` bytes.
fn read_bounded(path: &Path, limit: usize) -> Result<(Vec<u8>, bool)> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| ExtractError::Unreadable(error.to_string()))?;
    if !file
        .metadata()
        .map_err(|error| ExtractError::Unreadable(error.to_string()))?
        .file_type()
        .is_file()
    {
        return Err(ExtractError::LeftOut("link or special file".into()));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| ExtractError::Unreadable(error.to_string()))?;
    let truncated = bytes.len() > limit;
    if truncated {
        bytes.truncate(limit);
    }
    Ok((bytes, truncated))
}

fn read_text_bounded(path: &Path, limit: usize) -> Result<(String, bool)> {
    let (mut bytes, truncated) = read_bounded(path, limit)?;
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return Ok((String::from_utf8_lossy(rest).into_owned(), truncated));
    }
    let utf16 = |rest: &[u8], little: bool| {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| if little { u16::from_le_bytes(*pair) } else { u16::from_be_bytes(*pair) })
            .collect();
        String::from_utf16_lossy(&units)
    };
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return Ok((utf16(rest, true), truncated));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return Ok((utf16(rest, false), truncated));
    }
    if truncated {
        // Trim any trailing incomplete UTF-8 sequence split at the byte cap.
        let mut end = bytes.len();
        while end > 0 && (bytes[end - 1] & 0xC0) == 0x80 {
            end -= 1;
        }
        if end > 0 && bytes[end - 1] >= 0xC0 && std::str::from_utf8(&bytes[end - 1..]).is_err() {
            bytes.truncate(end - 1);
        }
    }
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => error.into_bytes().iter().map(|byte| *byte as char).collect(),
    };
    Ok((text, truncated))
}

/// A text file in UTF-8 or UTF-16 (with its byte order mark), else Latin-1.
pub fn read_text(path: &Path) -> Result<String> {
    read_text_bounded(path, office::MAX_TEXT).map(|(text, _)| text)
}

fn old_word(path: &Path) -> Result<String> {
    let file = path.to_string_lossy().into_owned();
    for (tool, arguments) in [("catdoc", vec!["-d", "utf-8", "-w", file.as_str()]), ("antiword", vec!["-w", "0", file.as_str()])] {
        if tools::path(tool).is_some() {
            let read = tools::run(tool, &arguments)?;
            if !read.ok() {
                return Err(ExtractError::Unreadable(format!("{tool}: {}", read.complaint())));
            }
            return Ok(read.text());
        }
    }
    Err(ExtractError::Unreadable("old Word files need catdoc or antiword".into()))
}

/// A zipped document's members, read from its central directory without extracting them.
pub fn zip_members(path: &Path) -> Result<Vec<(String, u64)>> {
    Archive::open(path)?.members()
}

/// About how many characters of text a zipped document holds, from the size of the XML that has its words (the rest is
/// pictures and styles): for estimates, which can't go by the file's size.
pub fn zipped_text_size(path: &Path) -> Option<u64> {
    let text = |name: &str| match rules::extension(path).as_str() {
        "docx" => name == "word/document.xml",
        "odt" => name == "content.xml",
        "pptx" => name.starts_with("ppt/slides/slide") || name.starts_with("ppt/notesSlides/notesSlide"),
        "xlsx" => name == "xl/sharedStrings.xml" || name.starts_with("xl/worksheets/sheet"),
        _ => false,
    };
    let bytes: u64 = zip_members(path).ok()?.iter().filter(|(name, _)| text(name)).map(|(_, size)| size).sum();
    Some(bytes / 6) // the markup around each word is most of it
}

fn unescape(text: &str) -> String {
    decode_entities(text, false)
}

/// A part's relationships (`_rels/<part>.rels`): id → the member it points at.
fn relationships(archive: &mut Archive, part: &str) -> HashMap<String, (String, String)> {
    let (folder, name) = part.rsplit_once('/').unwrap_or(("", part));
    let rels = if folder.is_empty() { format!("_rels/{name}.rels") } else { format!("{folder}/_rels/{name}.rels") };
    let Ok(xml) = archive.xml(&rels) else { return Default::default() };
    let mut reader = XmlReader::from_str(&xml);
    let mut buf = Vec::new();
    let mut out = HashMap::new();
    while let Ok(event) = reader.next_event(&mut buf) {
        match event {
            Event::Start(tag) | Event::Empty(tag) if tag.name() == "Relationship" => {
                if let (Some(id), Some(target)) = (tag.attr("Id"), tag.attr("Target")) {
                    let kind = tag.attr("Type").unwrap_or_default();
                    out.insert(id, (resolve(folder, &target), kind));
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    out
}

/// `target` relative to the folder `base` (or from the root, with a leading slash), with `..` taken out.
fn resolve(base: &str, target: &str) -> String {
    let mut parts: Vec<&str> = if target.starts_with('/') { Vec::new() } else { base.split('/').filter(|p| !p.is_empty()).collect() };
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// The members named `prefix<n>.xml`, by n.
fn numbered(members: &[(String, u64)], prefix: &str) -> Vec<String> {
    let mut found: Vec<(u64, String)> = members
        .iter()
        .filter_map(|(name, _)| {
            let n = name.strip_prefix(prefix)?.strip_suffix(".xml")?.parse().ok()?;
            Some((n, name.clone()))
        })
        .collect();
    found.sort();
    found.into_iter().map(|(_, name)| name).collect()
}

// MARK: Slides

/// A deck's slides in the order they're shown, each with its speaker notes: "Slide 3", its text a paragraph a line,
/// then "Notes: …".
fn slides(path: &Path) -> Result<String> {
    let mut archive = Archive::open(path)?;
    let presentation = archive.xml("ppt/presentation.xml")?;
    let rels = relationships(&mut archive, "ppt/presentation.xml");
    let mut order = Vec::new();
    let mut reader = XmlReader::from_str(&presentation);
    let mut buf = Vec::new();
    while let Ok(event) = reader.next_event(&mut buf) {
        match event {
            Event::Start(tag) | Event::Empty(tag) if tag.name() == "p:sldId" => {
                if let Some(member) = tag.attr("r:id").and_then(|id| rels.get(&id).map(|(m, _)| m.clone())) {
                    order.push(member);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if order.is_empty() {
        order = numbered(&archive.members()?, "ppt/slides/slide");
    }
    let mut out = String::new();
    for (index, member) in order.iter().enumerate() {
        let Ok(input) = archive.member(member) else { continue };
        let text = office::text(input, "a:p", "a:tab", "a:br", None, false)?;
        // The notes, without the slide number field their page carries.
        let notes_member = relationships(&mut archive, member).into_values()
            .find(|(_, kind)| kind.ends_with("/notesSlide"));
        let notes = match notes_member.and_then(|(notes, _)| archive.member(&notes).ok()) {
            Some(input) => office::text(input, "a:p", "a:tab", "a:br", None, true)?,
            None => String::new(),
        };
        if text.is_empty() && notes.is_empty() {
            continue;
        }
        out += &format!("Slide {}\n", index + 1);
        if !text.is_empty() {
            out += &format!("{text}\n");
        }
        if !notes.is_empty() {
            out += &format!("Notes: {notes}\n");
        }
        out.push('\n');
        if out.len() > office::MAX_TEXT {
            return Err(ExtractError::Unreadable("Office slide text exceeds 64 MiB".into()));
        }
    }
    Ok(out.trim_end().to_string())
}

// MARK: Spreadsheets

/// Collapses runs of whitespace to single spaces and trims ends, returning `None` for empty/blank text,
/// reusing the owned `String` with zero allocations when it is already normalized.
fn clean_cell_value(value: String) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    if value.is_ascii() {
        let bytes = value.as_bytes();
        let clean = !bytes[0].is_ascii_whitespace()
            && !bytes[bytes.len() - 1].is_ascii_whitespace()
            && !bytes.iter().any(|&b| b.is_ascii_whitespace() && b != b' ')
            && !bytes.windows(2).any(|w| w[0] == b' ' && w[1] == b' ');
        if clean {
            return Some(value);
        }
    }
    let mut out = String::with_capacity(value.len());
    for word in value.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    (!out.is_empty()).then_some(out)
}

/// A workbook's visible sheets: "Sheet: Name", then each row as "Header: value · Header: value" under the first row's
/// column headers (when the first row looks like headers), so a row reads as a sentence about one thing. Dates are
/// written as dates. Stops pulling rows once extracted grapheme clusters exceed `grapheme_cap`.
fn spreadsheet(path: &Path, grapheme_cap: usize) -> Result<ExtractedText> {
    let mut archive = Archive::open(path)?;
    let workbook = archive.xml("xl/workbook.xml")?;
    let rels = relationships(&mut archive, "xl/workbook.xml");
    let shared: Vec<Option<String>> = match archive.member("xl/sharedStrings.xml") {
        Ok(input) => office::shared_strings(input)?.into_iter().map(clean_cell_value).collect(),
        Err(_) => Vec::new(),
    };
    let dates = date_styles(&mut archive);
    let mut sheets = Vec::new();
    let mut reader = XmlReader::from_str(&workbook);
    let mut buf = Vec::new();
    while let Ok(event) = reader.next_event(&mut buf) {
        match event {
            Event::Start(tag) | Event::Empty(tag) if tag.name() == "sheet" => {
                if tag.attr("state").is_some_and(|state| state != "visible") {
                    continue;
                }
                if let Some((member, _)) = tag.attr("r:id").and_then(|id| rels.get(&id).cloned()) {
                    sheets.push((tag.attr("name").unwrap_or_default(), member));
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let mut out = String::new();
    let mut graphemes = 0usize;
    for (name, member) in sheets {
        let Ok(input) = archive.member(&member) else { continue };
        let mut failure = None;
        let rows = Rows::new(input).map_while(|row| match row {
            Ok(row) => Some(row),
            Err(error) => { failure = Some(error); None }
        }).filter_map(|row| {
            let mut cells: Vec<(usize, Cow<'_, str>)> = Vec::with_capacity(row.len());
            for cell in row {
                let column = cell.column.unwrap_or(cell.position);
                let value: Option<Cow<'_, str>> = match cell.cell_type {
                    CellType::Shared => cell
                        .value
                        .and_then(|index| index.parse::<usize>().ok())
                        .and_then(|index| shared.get(index).and_then(|s| s.as_deref()))
                        .map(Cow::Borrowed),
                    CellType::InlineStr => clean_cell_value(cell.inline).map(Cow::Owned),
                    CellType::Bool => cell
                        .value
                        .map(|value| Cow::Borrowed(if value == "1" { "TRUE" } else { "FALSE" })),
                    CellType::Error => None,
                    CellType::Str => cell.value.and_then(clean_cell_value).map(Cow::Owned),
                    CellType::Other => cell
                        .value
                        .map(|value| match (cell.style.is_some_and(|style| dates.contains(&style)), value.parse::<f64>()) {
                            (true, Ok(serial)) => date(serial),
                            _ => value,
                        })
                        .and_then(clean_cell_value)
                        .map(Cow::Owned),
                };
                if let Some(value) = value {
                    cells.push((column, value));
                }
            }
            (!cells.is_empty()).then_some(cells)
        });
        let capped = render_sheet_rows(&mut out, &mut graphemes, &name, rows, grapheme_cap);
        if let Some(error) = failure { return Err(error); }
        if capped {
            return Ok(ExtractedText { text: out, truncated: true });
        }
    }
    Ok(ExtractedText { text: out.trim_end().to_string(), truncated: false })
}

/// Writes a sheet's rows (under its header row, when the first row is words and another follows); stops pulling rows
/// once extracted grapheme clusters pass `cap`, returning whether it did.
#[cfg(test)]
fn render_sheet(out: &mut String, name: &str, rows: impl Iterator<Item = Vec<(usize, String)>>, cap: usize) -> bool {
    let mut graphemes = crate::text::length_chars(out);
    render_sheet_rows(out, &mut graphemes, name, rows, cap)
}

fn render_sheet_rows<S: AsRef<str>>(
    out: &mut String,
    graphemes: &mut usize,
    name: &str,
    rows: impl Iterator<Item = Vec<(usize, S)>>,
    cap: usize,
) -> bool {
    let mut rows = rows.peekable();
    let Some(first) = rows.next() else { return false };
    let header_start = out.len();
    out.push_str("Sheet: ");
    out.push_str(name);
    out.push('\n');
    let wordy = first.iter().filter(|(_, value)| value.as_ref().parse::<f64>().is_err()).count();
    let has_headers = wordy * 2 > first.len() && rows.peek().is_some();
    let mut dense_headers: Vec<Option<String>> = Vec::new();
    let mut sparse_headers: HashMap<usize, String> = HashMap::new();
    if has_headers {
        let max_col = first.iter().map(|(c, _)| *c).max().unwrap_or(0);
        if max_col < 1024 {
            dense_headers.resize(max_col + 1, None);
            for (col, value) in &first {
                dense_headers[*col] = Some(value.as_ref().to_string());
            }
        } else {
            sparse_headers = first.iter().map(|(col, value)| (*col, value.as_ref().to_string())).collect();
        }
        out.push_str("Columns: ");
        for (idx, (_, value)) in first.iter().enumerate() {
            if idx > 0 {
                out.push_str(" · ");
            }
            out.push_str(value.as_ref());
        }
        out.push('\n');
    }
    *graphemes += crate::text::length_chars(&out[header_start..]);
    let first = (!has_headers).then_some(first);
    for row in first.into_iter().chain(rows) {
        let row_start = out.len();
        for (idx, (column, value)) in row.iter().enumerate() {
            if idx > 0 {
                out.push_str(" · ");
            }
            let header = if !dense_headers.is_empty() {
                dense_headers.get(*column).and_then(|h| h.as_deref())
            } else if !sparse_headers.is_empty() {
                sparse_headers.get(column).map(String::as_str)
            } else {
                None
            };
            if let Some(header) = header {
                out.push_str(header);
                out.push_str(": ");
            }
            out.push_str(value.as_ref());
        }
        out.push('\n');
        *graphemes += crate::text::length_chars(&out[row_start..]);
        if *graphemes > cap {
            return true;
        }
    }
    out.push('\n');
    *graphemes += 1;
    false
}

/// Whether a custom Excel number format code contains an unquoted/unescaped day or year token.
fn is_date_format(code: &str) -> bool {
    let bytes = code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                if let Some(end) = bytes[i + 1..].iter().position(|&b| b == b'"') {
                    i += end + 2;
                    continue;
                }
            }
            b'[' => {
                if let Some(end) = bytes[i + 1..].iter().position(|&b| b == b']') {
                    i += end + 2;
                    continue;
                }
            }
            b'\\' => {
                if i + 1 < bytes.len() {
                    i += 1;
                    i += code[i..].chars().next().map_or(1, char::len_utf8);
                    continue;
                }
            }
            b'd' | b'D' | b'y' | b'Y' => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// The cell styles (by index) that show a number as a date: Excel's own date formats (14–22, 45–47) and custom ones
/// with a day or a year in them.
fn date_styles(archive: &mut Archive) -> HashSet<usize> {
    let Ok(xml) = archive.xml("xl/styles.xml") else { return HashSet::new() };
    let mut formats: HashSet<u32> = (14..=22).chain(45..=47).collect();
    let mut cell_xfs = Vec::new();
    let mut in_cell_xfs = false;
    let mut reader = XmlReader::from_str(&xml);
    let mut buf = Vec::new();
    while let Ok(event) = reader.next_event(&mut buf) {
        match &event {
            Event::Start(tag) | Event::Empty(tag) => {
                let is_start = matches!(event, Event::Start(_));
                match tag.name() {
                    "numFmt" => {
                        if let (Some(id), Some(code)) = (tag.attr("numFmtId"), tag.attr("formatCode")) {
                            if is_date_format(&code) {
                                if let Ok(id) = id.parse() {
                                    formats.insert(id);
                                }
                            }
                        }
                    }
                    "cellXfs" if is_start => in_cell_xfs = true,
                    "xf" if in_cell_xfs => {
                        cell_xfs.push(tag.attr("numFmtId").and_then(|id| id.parse::<u32>().ok()));
                    }
                    _ => {}
                }
            }
            Event::End("cellXfs") => in_cell_xfs = false,
            Event::Eof => break,
            _ => {}
        }
    }
    cell_xfs
        .into_iter()
        .enumerate()
        .filter(|(_, id)| id.is_some_and(|id| formats.contains(&id)))
        .map(|(index, _)| index)
        .collect()
}

/// "B12" → 1 (columns from 0).
fn column_of(place: &str) -> Option<usize> {
    let mut column: usize = 0;
    let mut saw_letter = false;
    for byte in place.bytes().take_while(u8::is_ascii_alphabetic) {
        saw_letter = true;
        let digit = (byte.to_ascii_uppercase() - b'A' + 1) as usize;
        column = column.checked_mul(26)?.checked_add(digit)?;
    }
    saw_letter.then(|| column - 1)
}

/// A spreadsheet's date number (days since 30 December 1899) as "2026-03-14", with the time when it has one.
fn date(serial: f64) -> String {
    if !serial.is_finite() || !(-1e9..=1e9).contains(&serial) {
        return serial.to_string();
    }
    let mut whole = serial.floor();
    let mut seconds = ((serial - whole) * 86_400.0).round() as i64;
    if seconds >= 86_400 {
        whole += 1.0;
        seconds = 0;
    }
    let days = whole as i64 - 25569; // to days since 1970
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    if seconds == 0 {
        format!("{year:04}-{month:02}-{day:02}")
    } else {
        format!("{year:04}-{month:02}-{day:02} {:02}:{:02}", seconds / 3600, seconds / 60 % 60)
    }
}

fn decode_numeric_code(code: &str) -> Option<char> {
    let value = match code.strip_prefix(['x', 'X']) {
        Some(hex) if !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()) => {
            u32::from_str_radix(hex, 16).ok()
        }
        None if !code.is_empty() && code.bytes().all(|b| b.is_ascii_digit()) => code.parse().ok(),
        _ => return None,
    };
    Some(value.and_then(char::from_u32).unwrap_or(' '))
}

pub fn decode_numeric_entities(text: &str) -> String {
    if !text.contains("&#") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("&#") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 2..];
        let bytes = after.as_bytes();
        let mut end = 0;
        if bytes.first().is_some_and(|&b| b == b'x' || b == b'X') {
            end = 1;
            while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                end += 1;
            }
        } else {
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
        }
        if end > 0 && bytes.get(end) == Some(&b';') {
            if let Some(ch) = decode_numeric_code(&after[..end]) {
                out.push(ch);
                rest = &after[end + 1..];
                continue;
            }
        }
        out.push_str("&#");
        rest = after;
    }
    out.push_str(rest);
    out
}

fn decode_entities_cow(text: &str, html: bool) -> Cow<'_, str> {
    if !text.contains('&') {
        return Cow::Borrowed(text);
    }
    Cow::Owned(decode_entities(text, html))
}

fn decode_entities(text: &str, html: bool) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let max_len = after.len().min(16);
        if let Some(semi) = after[..max_len].find(';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "amp" => Some('&'),
                "nbsp" if html => Some(' '),
                "mdash" if html => Some('—'),
                "ndash" if html => Some('–'),
                "hellip" if html => Some('…'),
                other => other.strip_prefix('#').and_then(decode_numeric_code),
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn is_tag_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn starts_tag_ci(rest: &str, name: &str) -> bool {
    rest.len() >= name.len()
        && rest.is_char_boundary(name.len())
        && rest[..name.len()].eq_ignore_ascii_case(name)
        && rest.as_bytes().get(name.len()).is_none_or(|&b| !is_tag_word(b))
}

/// Finds `</name\s*>` (case-insensitive) in `haystack`, returning the byte offset immediately after `>`.
fn find_closing_tag(haystack: &str, name: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let mut i = 0;
    while let Some(rel) = haystack[i..].find("</") {
        let start = i + rel + 2;
        if start + name.len() < bytes.len()
            && haystack.is_char_boundary(start + name.len())
            && haystack[start..start + name.len()].eq_ignore_ascii_case(name)
        {
            let mut j = start + name.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'>') {
                return Some(j + 1);
            }
        }
        i = start;
    }
    None
}

fn is_html_block_break(tag_inner: &str) -> bool {
    const BREAKS: &[&str] = &[
        "br", "/p", "/div", "/li", "/h1", "/h2", "/h3", "/h4", "/h5", "/h6", "/tr", "/section", "/article",
    ];
    BREAKS.iter().any(|name| starts_tag_ci(tag_inner, name))
}

/// Good enough for search: drops scripts, styles and comments, turns block ends into line breaks, strips the remaining
/// tags, and decodes common entities.
pub fn plain_text_from_html(html: &str) -> String {
    let mut raw = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        raw.push_str(&rest[..lt]);
        let after = &rest[lt..];
        if let Some(comment) = after.strip_prefix("<!--") {
            if let Some(end) = comment.find("-->") {
                raw.push(' ');
                rest = &comment[end + 3..];
                continue;
            }
        }
        let body = &after[1..];
        let mut dropped = false;
        for name in ["script", "style", "head"] {
            if starts_tag_ci(body, name) {
                if let Some(end) = find_closing_tag(&body[name.len()..], name) {
                    raw.push(' ');
                    rest = &body[name.len() + end..];
                    dropped = true;
                }
                break;
            }
        }
        if dropped {
            continue;
        }
        if let Some(gt) = after.find('>') {
            if gt > 1 {
                let inner = &after[1..gt];
                raw.push(if is_html_block_break(inner) { '\n' } else { ' ' });
                rest = &after[gt + 1..];
                continue;
            }
        }
        raw.push('<');
        rest = &after[1..];
    }
    raw.push_str(rest);

    let decoded = decode_entities_cow(&raw, true);
    let mut out = String::with_capacity(decoded.len());
    for line in decoded.split('\n') {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        let mut space = false;
        for ch in line.chars() {
            if ch == ' ' || ch == '\t' {
                if !space {
                    out.push(' ');
                    space = true;
                }
            } else {
                out.push(ch);
                space = false;
            }
        }
    }
    out
}

fn push_collapsed_blanks(out: &mut String, slice: &str) {
    let mut in_blank = false;
    for ch in slice.chars() {
        if matches!(ch, ' ' | '\t' | '\u{00A0}') {
            if !in_blank {
                out.push(' ');
                in_blank = true;
            }
        } else {
            out.push(ch);
            in_blank = false;
        }
    }
}

fn normalize_chunk_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    if text.is_ascii() {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let start = i;
            while i < bytes.len() && !matches!(bytes[i], b'\n' | b' ' | b'\t') {
                i += 1;
            }
            if i > start {
                out.push_str(&text[start..i]);
                continue;
            }
            if bytes[i] == b'\n' {
                let mut nl_count = 0usize;
                let mut last_nl_end = i;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    if bytes[i] == b'\n' {
                        nl_count += 1;
                        last_nl_end = i + 1;
                    }
                    i += 1;
                }
                if nl_count >= 3 {
                    out.push_str("\n\n");
                    push_collapsed_blanks(&mut out, &text[last_nl_end..i]);
                } else {
                    push_collapsed_blanks(&mut out, &text[start..i]);
                }
            } else {
                out.push(' ');
                i += 1;
                while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                    i += 1;
                }
            }
        }
        return out;
    }
    let mut chars = text.char_indices().peekable();
    while let Some(&(start, ch)) = chars.peek() {
        if ch == '\n' {
            let mut nl_count = 0usize;
            let mut last_nl_end = start;
            let mut end = start;
            while let Some(&(idx, c)) = chars.peek() {
                if !c.is_whitespace() {
                    break;
                }
                end = idx + c.len_utf8();
                if c == '\n' {
                    nl_count += 1;
                    last_nl_end = end;
                }
                chars.next();
            }
            if nl_count >= 3 {
                out.push_str("\n\n");
                push_collapsed_blanks(&mut out, &text[last_nl_end..end]);
            } else {
                push_collapsed_blanks(&mut out, &text[start..end]);
            }
        } else if matches!(ch, ' ' | '\t' | '\u{00A0}') {
            out.push(' ');
            while chars.next_if(|&(_, c)| matches!(c, ' ' | '\t' | '\u{00A0}')).is_some() {}
        } else {
            out.push(ch);
            chars.next();
        }
    }
    out
}

/// Splits text into ~`size`-character pieces (~450 tokens) that overlap a little, breaking at whitespace. Characters
/// are counted as people see them (a Bengali letter with its vowel sign is one).
pub fn chunks(text: &str, size: usize, overlap: usize, limit: usize) -> Vec<String> {
    if size == 0 || limit == 0 {
        return Vec::new();
    }
    let clean = normalize_chunk_whitespace(text);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    // In ASCII without `\r`, every byte is one grapheme cluster, so we slice directly without the UAX #29 iterator.
    if trimmed.is_ascii() && !trimmed.as_bytes().contains(&b'\r') {
        return chunk_ascii(trimmed, size, overlap, limit);
    }
    chunk_graphemes(trimmed.graphemes(true), size, overlap, limit)
}

fn chunk_ascii(text: &str, size: usize, overlap: usize, limit: usize) -> Vec<String> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut start = 0;
    while out.len() < limit && start < len {
        let mut end = (start + size).min(len);
        if end < len {
            let min_space = start + size / 2;
            if let Some(rel) = bytes[start..end].iter().rposition(|b| b.is_ascii_whitespace()) {
                if start + rel > min_space {
                    end = start + rel;
                }
            }
        }
        let piece = text[start..end].trim();
        if !piece.is_empty() {
            out.push(piece.to_string());
        }
        if end >= len {
            break;
        }
        let step = end - start;
        let mut next = if step >= overlap { end - overlap } else { end };
        if next == start {
            next = end;
        }
        while next < end && !bytes[next].is_ascii_whitespace() {
            next += 1;
        }
        start = next;
    }
    out
}

/// Keep one chunk and a lookahead grapheme instead of an index of the whole document.
fn chunk_graphemes<'a>(mut graphemes: impl Iterator<Item = &'a str>, size: usize, overlap: usize, limit: usize) -> Vec<String> {
    let mut window: VecDeque<&'a str> = VecDeque::with_capacity(size.saturating_add(1));
    let mut out = Vec::new();
    while out.len() < limit {
        window.extend(graphemes.by_ref().take(size.saturating_add(1).saturating_sub(window.len())));
        if window.is_empty() {
            break;
        }
        let is_space = |index: usize| window[index].chars().all(char::is_whitespace);
        let mut end = size.min(window.len());
        if end < window.len() {
            if let Some(space) = (0..end).rev().find(|&index| is_space(index)) {
                if space > size / 2 {
                    end = space;
                }
            }
        }
        let mut lo = 0;
        while lo < end && is_space(lo) {
            lo += 1;
        }
        let mut hi = end;
        while hi > lo && is_space(hi - 1) {
            hi -= 1;
        }
        if lo < hi {
            let bytes: usize = window.range(lo..hi).map(|g| g.len()).sum();
            let mut chunk = String::with_capacity(bytes);
            for g in window.range(lo..hi) {
                chunk.push_str(g);
            }
            out.push(chunk);
        }
        if end >= window.len() {
            break;
        }
        let mut next = if end >= overlap { end - overlap } else { end };
        if next == 0 {
            next = end;
        }
        // Start the next chunk on a word boundary.
        while next < end && !is_space(next) {
            next += 1;
        }
        window.drain(..next);
    }
    out
}

/// Plain text from RTF: the body's text, without font tables, pictures, headers and other destinations.
pub fn rtf(bytes: &[u8]) -> String {
    static SKIPPED: LazyLock<HashSet<&str>> = LazyLock::new(|| {
        [
            "fonttbl", "colortbl", "stylesheet", "info", "pict", "header", "headerl", "headerr", "headerf", "footer",
            "footerl", "footerr", "footerf", "object", "themedata", "colorschememapping", "latentstyles", "datastore",
            "xmlnstbl", "listtable", "listoverridetable", "rsidtbl", "generator", "mmathPr", "fldinst", "filetbl",
            "revtbl", "pgdsctbl", "listtext", "pntext", "pntxta", "pntxtb", "bkmkstart", "bkmkend", "xe", "tc",
        ]
        .into_iter()
        .collect()
    });
    #[derive(Clone, Copy)]
    struct Group {
        skip: bool,
        unicode_skip: usize,
    }
    struct State {
        out: String,
        /// \'hh bytes, decoded together (a multi-byte code page character).
        pending: Vec<u8>,
        stack: Vec<Group>,
        /// Characters still to skip after a \u (its fallback).
        to_skip: usize,
    }
    impl State {
        fn skipping(&self) -> bool {
            self.stack.last().is_some_and(|group| group.skip)
        }
        fn flush(&mut self) {
            if self.pending.is_empty() {
                return;
            }
            // Windows-1252 for the bytes of the usual \ansicpg1252 (Latin-1 with its extra punctuation).
            if !self.skipping() {
                self.out.extend(self.pending.iter().map(|&byte| windows_1252(byte)));
            }
            self.pending.clear();
        }
        fn emit(&mut self, ch: char) {
            self.flush();
            if self.to_skip > 0 {
                self.to_skip -= 1;
                return;
            }
            if !self.skipping() {
                self.out.push(ch);
            }
        }
    }
    let mut state = State { out: String::new(), pending: Vec::new(), stack: vec![Group { skip: false, unicode_skip: 1 }], to_skip: 0 };
    let is_letter = |byte: u8| byte.is_ascii_alphabetic();
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        match byte {
            b'{' => {
                state.flush();
                let top = *state.stack.last().expect("a group");
                state.stack.push(top);
                // A destination nobody reads ("{\*\…}") or one of the known non-text ones.
                let mut j = i + 1;
                if j + 1 < bytes.len() && bytes[j] == b'\\' && bytes[j + 1] == b'*' {
                    state.stack.last_mut().expect("a group").skip = true;
                } else if j < bytes.len() && bytes[j] == b'\\' {
                    j += 1;
                    let start = j;
                    while j < bytes.len() && is_letter(bytes[j]) {
                        j += 1;
                    }
                    if std::str::from_utf8(&bytes[start..j]).is_ok_and(|word| SKIPPED.contains(word)) {
                        state.stack.last_mut().expect("a group").skip = true;
                    }
                }
                i += 1;
            }
            b'}' => {
                state.flush();
                if state.stack.len() > 1 {
                    state.stack.pop();
                }
                i += 1;
            }
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    break;
                }
                let next = bytes[i];
                if next == b'\'' && i + 2 < bytes.len() {
                    if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                        if let Ok(value) = u8::from_str_radix(hex, 16) {
                            if state.to_skip > 0 {
                                state.to_skip -= 1;
                            } else {
                                state.pending.push(value);
                            }
                            i += 3;
                            continue;
                        }
                    }
                }
                if is_letter(next) {
                    let start = i;
                    while i < bytes.len() && is_letter(bytes[i]) {
                        i += 1;
                    }
                    let word = std::str::from_utf8(&bytes[start..i]).unwrap_or("");
                    let digits_start = i;
                    if i < bytes.len() && bytes[i] == b'-' {
                        i += 1;
                    }
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    let parameter: Option<i64> = std::str::from_utf8(&bytes[digits_start..i]).ok().and_then(|s| s.parse().ok());
                    if i < bytes.len() && bytes[i] == b' ' {
                        i += 1; // the delimiter
                    }
                    match word {
                        "par" | "line" | "sect" | "page" | "row" => state.emit('\n'),
                        "tab" | "cell" => state.emit('\t'),
                        "emdash" => state.emit('\u{2014}'),
                        "endash" => state.emit('\u{2013}'),
                        "lquote" => state.emit('\u{2018}'),
                        "rquote" => state.emit('\u{2019}'),
                        "ldblquote" => state.emit('\u{201C}'),
                        "rdblquote" => state.emit('\u{201D}'),
                        "bullet" => state.emit('\u{2022}'),
                        "uc" => state.stack.last_mut().expect("a group").unicode_skip = parameter.unwrap_or(1).max(0) as usize,
                        "u" => {
                            if let Some(mut value) = parameter {
                                if value < 0 {
                                    value += 65536;
                                }
                                state.emit(char::from_u32(value as u32).unwrap_or('\u{FFFD}'));
                                state.to_skip = state.stack.last().expect("a group").unicode_skip;
                            }
                        }
                        other => {
                            if SKIPPED.contains(other) {
                                state.stack.last_mut().expect("a group").skip = true;
                            }
                        }
                    }
                } else {
                    // \\ \{ \} are the characters themselves; \~ is a no-break space, \- an optional hyphen.
                    match next {
                        b'~' => state.emit('\u{00A0}'),
                        b'-' | b'*' => {}
                        b'\n' | b'\r' => state.emit('\n'),
                        other => state.emit(other as char),
                    }
                    i += 1;
                }
            }
            b'\n' | b'\r' => i += 1, // line breaks in the source mean nothing
            _ => {
                if state.to_skip > 0 {
                    state.to_skip -= 1;
                } else if byte < 0x80 {
                    state.emit(byte as char);
                } else {
                    state.pending.push(byte);
                }
                i += 1;
            }
        }
    }
    state.flush();
    state.out.trim().to_string()
}

fn windows_1252(byte: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž', '\u{8F}', '\u{90}', '‘',
        '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9D}', 'ž', 'Ÿ',
    ];
    match byte {
        0x80..=0x9F => HIGH[(byte - 0x80) as usize],
        _ => byte as char,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_limit_bounds_grapheme_consumption() {
        let consumed = std::cell::Cell::new(0);
        let graphemes = std::iter::repeat_n("x", 1_000_000).inspect(|_| consumed.set(consumed.get() + 1));
        assert_eq!(chunk_graphemes(graphemes, 10, 2, 2), ["xxxxxxxxxx", "xxxxxxxxxx"]);
        assert_eq!(consumed.get(), 21);
        assert!(chunks("text", 0, 0, 10).is_empty());
        assert!(chunks("text", 10, 0, 0).is_empty());
    }

    #[test]
    fn utf16_decoding_keeps_byte_order_and_ignores_an_incomplete_unit() {
        let dir = crate::paths::tempdir().unwrap();
        let path = dir.path().join("utf16.txt");
        for little in [true, false] {
            let mut bytes = if little { vec![0xFF, 0xFE] } else { vec![0xFE, 0xFF] };
            for unit in "Hello বাংলা 😀".encode_utf16() {
                bytes.extend(if little { unit.to_le_bytes() } else { unit.to_be_bytes() });
            }
            bytes.push(0xAA);
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(read_text(&path).unwrap(), "Hello বাংলা 😀");
        }
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(read_text(&link).is_err());
        let plain = dir.path().join("cap.txt");
        std::fs::write(&plain, "abবাংলা").unwrap();
        let (cut, truncated) = read_text_bounded(&plain, 4).unwrap();
        assert!(truncated);
        assert_eq!(cut, "ab");
    }

    #[test]
    fn sheet_headers_require_a_second_nonempty_row() {
        let row = vec![(0, "Name".to_string()), (2, "Count".to_string())];
        let mut out = String::new();
        assert!(!render_sheet(&mut out, "One", std::iter::once(row.clone()), 1000));
        assert_eq!(out, "Sheet: One\nName · Count\n\n");
        out.clear();
        let data = vec![(0, "Apples".to_string()), (2, "3".to_string()), (3, "extra".to_string())];
        assert!(!render_sheet(&mut out, "Two", [row, data].into_iter(), 1000));
        assert_eq!(out, "Sheet: Two\nColumns: Name · Count\nName: Apples · Count: 3 · extra\n\n");
        out.clear();
        assert!(!render_sheet(&mut out, "Empty", std::iter::empty(), 1000));
        assert!(out.is_empty());
    }

    #[test]
    fn column_and_date_handle_edge_cases_without_panicking() {
        assert_eq!(column_of("A1"), Some(0));
        assert_eq!(column_of("B12"), Some(1));
        assert_eq!(column_of("AA1"), Some(26));
        assert_eq!(column_of("123"), None);
        assert_eq!(column_of("ZZZZZZZZZZZZZZZZZZZZ1"), None);
        assert_eq!(date(46095.0), "2026-03-14");
        assert_eq!(date(46095.5), "2026-03-14 12:00");
        assert_eq!(date(46095.999999), "2026-03-15");
        assert_eq!(date(f64::NAN), "NaN");
        assert_eq!(date(f64::INFINITY), "inf");
    }

    #[test]
    fn rtf_keeps_the_body_and_drops_tables() {
        let rtf_text = concat!(
            r"{\rtf1\ansi\ansicpg1252\deff0{\fonttbl{\f0\froman Times;}}{\colortbl;\red0\green0\blue0;}",
            "\n",
            r"{\*\generator Writer;}{\info{\title Lease}}",
            "\n",
            r"\pard\plain Section 7. Pets.\par",
            "\n",
            r"The tenant may keep one cat \endash  with consent.\tab Caf\'e9\par",
            "\n",
            r"{\*\bkmkstart pets}Unicode: \u1575?\u1604?\u1605? and \{braces\}.\par}",
        );
        assert_eq!(
            rtf(rtf_text.as_bytes()),
            "Section 7. Pets.\nThe tenant may keep one cat \u{2013} with consent.\tCafé\nUnicode: الم and {braces}."
        );
    }

    #[test]
    fn html_becomes_text() {
        let html = "<html><head><title>x</title></head><body><script>var a</script><h1>Trip &amp; plans</h1>\
                    <p>Fly to Tokyo on Friday.</p><p>Caf&#233; &mdash; ramen</p></body></html>";
        assert_eq!(plain_text_from_html(html), "Trip & plans\nFly to Tokyo on Friday.\nCafé — ramen");
    }

    #[test]
    fn chunks_overlap_and_break_at_spaces() {
        let text: String = (0..400).map(|i| format!("word{i} ")).collect();
        let pieces = chunks(&text, 500, 100, 100);
        assert!(pieces.len() > 4);
        assert!(pieces.iter().all(|piece| crate::text::length_chars(piece) <= 500));
        assert!(pieces.iter().all(|piece| piece.starts_with("word")));
        // Each next chunk starts within the end of the last one.
        let last_word = pieces[0].split_whitespace().last().unwrap();
        assert!(pieces[1].contains(last_word));
        // Graphemes (Bengali, ZWJ emoji) stay intact and blank gaps collapse.
        assert_eq!(chunks("  a   b\n\n\n c  ", 30, 0, 5), ["a b\n\n c"]);
        let multi = chunks("cafe\u{301} 😀 family 👨‍👩‍👧‍👦 hello", 12, 3, 10);
        assert!(multi.iter().all(|piece| crate::text::length_chars(piece) <= 12));
        assert!(multi.iter().any(|piece| piece.contains("👨‍👩‍👧‍👦")));
    }

    #[test]
    fn ascii_chunker_matches_grapheme_chunker_and_cell_cleaning_normalizes() {
        for sample in [
            "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi",
            "   one   two\t\tthree\n\n\n\nfour   five\n\nsix   ",
            "a".repeat(250).as_str(),
        ] {
            let clean = normalize_chunk_whitespace(sample);
            let trimmed = clean.trim();
            assert_eq!(chunk_ascii(trimmed, 24, 6, 20), chunk_graphemes(trimmed.graphemes(true), 24, 6, 20));
        }
        assert_eq!(clean_cell_value("already clean text".into()).as_deref(), Some("already clean text"));
        assert_eq!(clean_cell_value("  too   many\tspaces \n".into()).as_deref(), Some("too many spaces"));
        assert_eq!(clean_cell_value("   \t\n  ".into()), None);
    }

    #[test]
    fn render_sheet_budget_counts_graphemes_not_utf8_bytes() {
        // Each Bengali cluster "কা" is 6 UTF-8 bytes (2 scalar values) but 1 grapheme cluster.
        let word = "কা".repeat(5); // 5 graphemes, 30 UTF-8 bytes
        let rows = std::iter::once(vec![(0, "H".to_string())]).chain((0..5).map(|_| vec![(0, word.clone())]));
        let mut out = String::new();
        // "Sheet: BN\nColumns: H\n" (21 graphemes) + 5 * ("H: কাকাকাকাকা\n" = 9 graphemes) = 66 graphemes, ~186 UTF-8 bytes.
        assert!(!render_sheet(&mut out, "BN", rows, 80));
        assert!(out.len() > 160, "UTF-8 byte length exceeds cap while grapheme count fits");
        assert_eq!(crate::text::length_chars(&out), 67); // + trailing sheet separator newline

        // Adding enough rows to pass the grapheme cap stops pulling rows early.
        let many = std::iter::once(vec![(0, "H".to_string())]).chain((0..100).map(|_| vec![(0, word.clone())]));
        let mut capped_out = String::new();
        assert!(render_sheet(&mut capped_out, "BN", many, 80));
        assert!(crate::text::length_chars(&capped_out) > 80);
        assert!(crate::text::length_chars(&capped_out) < 95);
    }
}
