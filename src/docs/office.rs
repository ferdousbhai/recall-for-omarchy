//! In-process Office archives, bounded metadata, and incremental XML text/rows.
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use quick_xml::{Reader, events::{BytesStart, Event}};
use zip::{ZipArchive, read::ZipFile};

use crate::tools::{ExtractError, Result};

pub(super) const MAX_TEXT: usize = 64 * 1024 * 1024;
const MAX_METADATA: u64 = 8 * 1024 * 1024;
const MAX_XML: u64 = 64 * 1024 * 1024;
const MAX_ELEMENT: usize = 1024 * 1024;
const MAX_SHARED_BYTES: usize = 16 * 1024 * 1024;
const MAX_SHARED_COUNT: usize = 250_000;

fn unreadable(error: impl std::fmt::Display) -> ExtractError {
    ExtractError::Unreadable(format!("Office document: {error}"))
}

pub(super) fn attr(tag: &BytesStart<'_>, name: &str) -> Option<String> {
    tag.try_get_attribute(name).ok().flatten().map(|a| super::unescape(&a.value))
}

pub(super) fn push_entity(out: &mut String, reference: &str) {
    match reference {
        "lt" => out.push('<'),
        "gt" => out.push('>'),
        "quot" => out.push('"'),
        "apos" => out.push('\''),
        "amp" => out.push('&'),
        other => {
            if let Some(code) = other.strip_prefix('#') {
                if let Some(ch) = super::decode_numeric_code(code) {
                    out.push(ch);
                    return;
                }
            }
            out.push('&');
            out.push_str(other);
            out.push(';');
        }
    }
}

pub(super) struct Archive(ZipArchive<File>);

impl Archive {
    pub(super) fn open(path: &Path) -> Result<Self> {
        Ok(Self(ZipArchive::new(File::open(path).map_err(unreadable)?).map_err(unreadable)?))
    }

    pub(super) fn members(&self) -> Result<Vec<(String, u64)>> {
        (0..self.0.len()).map(|index| {
            let file = self.0.by_index_data(index).map_err(unreadable)?;
            Ok((file.name().map_err(unreadable)?.into_owned(), file.size()))
        }).collect()
    }

    pub(super) fn member(&mut self, name: &str) -> Result<ZipFile<'_, File>> {
        self.0.by_name(name).map_err(unreadable)
    }

    pub(super) fn xml(&mut self, name: &str) -> Result<String> {
        let member = self.member(name)?;
        if member.size() > MAX_METADATA {
            return Err(unreadable("XML metadata exceeds 8 MiB"));
        }
        let mut bytes = Vec::new();
        member.take(MAX_METADATA + 1).read_to_end(&mut bytes).map_err(unreadable)?;
        if bytes.is_empty() || bytes.len() as u64 > MAX_METADATA {
            return Err(unreadable("empty or oversized XML metadata"));
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CellType {
    Shared,
    InlineStr,
    Bool,
    Error,
    Str,
    Other,
}

#[derive(Debug)]
pub(super) struct Cell {
    pub(super) position: usize,
    pub(super) column: Option<usize>,
    pub(super) cell_type: CellType,
    pub(super) style: Option<usize>,
    pub(super) value: Option<String>,
    pub(super) inline: String,
}

fn parse_cell_attrs(tag: &BytesStart<'_>) -> (Option<usize>, CellType, Option<usize>) {
    let (mut column, mut cell_type, mut style) = (None, CellType::Other, None);
    for attr in tag.attributes().flatten() {
        let key = attr.key.as_ref();
        if !matches!(key, "r" | "t" | "s") {
            continue;
        }
        let raw = &*attr.value;
        let decoded = if raw.contains('&') {
            std::borrow::Cow::Owned(super::unescape(raw))
        } else {
            std::borrow::Cow::Borrowed(raw)
        };
        match key {
            "r" => column = super::column_of(&decoded),
            "t" => {
                cell_type = match decoded.as_ref() {
                    "s" => CellType::Shared,
                    "inlineStr" => CellType::InlineStr,
                    "b" => CellType::Bool,
                    "e" => CellType::Error,
                    "str" => CellType::Str,
                    _ => CellType::Other,
                };
            }
            "s" => style = decoded.parse().ok(),
            _ => {}
        }
    }
    (column, cell_type, style)
}

fn cell_target(cell: &mut Cell, in_v: bool, in_t: bool) -> Option<&mut String> {
    if in_v {
        cell.value.as_mut()
    } else if in_t {
        Some(&mut cell.inline)
    } else {
        None
    }
}

/// Worksheet `<row>` elements parsed directly from XML, one row at a time.
pub(super) struct Rows<R: Read> {
    reader: Reader<BufReader<std::io::Take<R>>>,
    buffer: Vec<u8>,
    done: bool,
}

impl<R: Read> Rows<R> {
    pub(super) fn new(reader: R) -> Self {
        Self { reader: Reader::from_reader(BufReader::new(reader.take(MAX_XML + 1))), buffer: Vec::new(), done: false }
    }

    fn next_row(&mut self) -> Result<Option<Vec<Cell>>> {
        let mut row_depth = 0usize;
        let mut row_start = 0u64;
        let mut cells = Vec::new();
        let mut cell_pos = 0usize;
        let mut current: Option<Cell> = None;
        let mut in_v = false;
        let mut in_t = false;
        let mut phonetic = 0usize;

        loop {
            self.buffer.clear();
            let event_start = self.reader.buffer_position();
            let event = self.reader.read_event_into(&mut self.buffer).map_err(unreadable)?;
            let pos = self.reader.buffer_position();
            if pos > MAX_XML {
                return Err(unreadable("XML scan exceeds 64 MiB"));
            }
            if row_depth > 0 && pos.saturating_sub(row_start) > MAX_ELEMENT as u64 {
                return Err(unreadable("XML row or shared string exceeds 1 MiB"));
            }
            match event {
                Event::Start(tag) => {
                    let name = tag.name();
                    if row_depth == 0 {
                        if name.as_ref() == "row" {
                            row_depth = 1;
                            row_start = event_start;
                        }
                    } else {
                        row_depth += 1;
                        if row_depth == 2 && name.as_ref() == "c" {
                            let (column, cell_type, style) = parse_cell_attrs(&tag);
                            current = Some(Cell {
                                position: cell_pos,
                                column,
                                cell_type,
                                style,
                                value: None,
                                inline: String::new(),
                            });
                            cell_pos += 1;
                        } else if let Some(cell) = current.as_mut() {
                            if phonetic > 0 || name.as_ref() == "rPh" {
                                phonetic += 1;
                            } else if name.as_ref() == "v" {
                                in_v = true;
                                cell.value.get_or_insert_with(String::new);
                            } else if name.as_ref() == "t" {
                                in_t = true;
                            }
                        }
                    }
                }
                Event::Empty(tag) => {
                    let name = tag.name();
                    if row_depth == 0 && name.as_ref() == "row" {
                        return Ok(Some(Vec::new()));
                    } else if row_depth == 1 && name.as_ref() == "c" {
                        cell_pos += 1;
                    }
                }
                Event::End(tag) if row_depth > 0 => {
                    let name = tag.name();
                    if current.is_some() {
                        if phonetic > 0 {
                            phonetic -= 1;
                        } else if name.as_ref() == "v" {
                            in_v = false;
                        } else if name.as_ref() == "t" {
                            in_t = false;
                        } else if row_depth == 2 && name.as_ref() == "c" {
                            if let Some(cell) = current.take() {
                                if cell.value.is_some() || !cell.inline.is_empty() {
                                    cells.push(cell);
                                }
                            }
                        }
                    }
                    row_depth -= 1;
                    if row_depth == 0 {
                        return Ok(Some(cells));
                    }
                }
                Event::Text(text) if phonetic == 0 => {
                    if let Some(dest) = current.as_mut().and_then(|c| cell_target(c, in_v, in_t)) {
                        dest.push_str(&text);
                    }
                }
                Event::CData(text) if phonetic == 0 => {
                    if let Some(dest) = current.as_mut().and_then(|c| cell_target(c, in_v, in_t)) {
                        dest.push_str(&text);
                    }
                }
                Event::GeneralRef(reference) if phonetic == 0 => {
                    if let Some(dest) = current.as_mut().and_then(|c| cell_target(c, in_v, in_t)) {
                        push_entity(dest, &reference);
                    }
                }
                Event::Eof if row_depth > 0 => return Err(unreadable("unfinished XML element")),
                Event::Eof => return Ok(None),
                _ => {}
            }
        }
    }
}

impl<R: Read> Iterator for Rows<R> {
    type Item = Result<Vec<Cell>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.next_row() {
            Ok(Some(row)) => Some(Ok(row)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}

/// Shared string table (`xl/sharedStrings.xml`) parsed directly in one pass, keeping empty `<si/>` entries and
/// skipping phonetic `<rPh>` runs.
pub(super) fn shared_strings(input: impl Read) -> Result<Vec<String>> {
    let mut reader = Reader::from_reader(BufReader::new(input.take(MAX_XML + 1)));
    let mut buffer = Vec::new();
    let mut strings = Vec::new();
    let mut bytes = 0usize;
    let mut si_depth = 0usize;
    let mut si_start = 0u64;
    let mut current = String::new();
    let mut in_t = false;
    let mut phonetic = 0usize;

    let push_entry = |strings: &mut Vec<String>, bytes: &mut usize, text: String| -> Result<()> {
        *bytes += text.len();
        if *bytes > MAX_SHARED_BYTES || strings.len() >= MAX_SHARED_COUNT {
            return Err(ExtractError::Unreadable(
                format!("Office shared strings exceed 16 MiB or {MAX_SHARED_COUNT} entries"),
            ));
        }
        strings.push(text);
        Ok(())
    };

    loop {
        buffer.clear();
        let event_start = reader.buffer_position();
        let event = reader.read_event_into(&mut buffer).map_err(unreadable)?;
        let pos = reader.buffer_position();
        if pos > MAX_XML {
            return Err(unreadable("XML scan exceeds 64 MiB"));
        }
        if si_depth > 0 && pos.saturating_sub(si_start) > MAX_ELEMENT as u64 {
            return Err(unreadable("XML row or shared string exceeds 1 MiB"));
        }
        match event {
            Event::Start(tag) => {
                let name = tag.name();
                if si_depth == 0 {
                    if name.as_ref() == "si" {
                        si_depth = 1;
                        si_start = event_start;
                        current.clear();
                        in_t = false;
                        phonetic = 0;
                    }
                } else {
                    si_depth += 1;
                    if phonetic > 0 || name.as_ref() == "rPh" {
                        phonetic += 1;
                    } else if name.as_ref() == "t" {
                        in_t = true;
                    }
                }
            }
            Event::Empty(tag) if si_depth == 0 && tag.name().as_ref() == "si" => {
                push_entry(&mut strings, &mut bytes, String::new())?;
            }
            Event::End(tag) if si_depth > 0 => {
                if phonetic > 0 {
                    phonetic -= 1;
                } else if tag.name().as_ref() == "t" {
                    in_t = false;
                }
                si_depth -= 1;
                if si_depth == 0 {
                    push_entry(&mut strings, &mut bytes, std::mem::take(&mut current))?;
                }
            }
            Event::Text(text) if si_depth > 0 && phonetic == 0 && in_t => current.push_str(&text),
            Event::CData(text) if si_depth > 0 && phonetic == 0 && in_t => current.push_str(&text),
            Event::GeneralRef(reference) if si_depth > 0 && phonetic == 0 && in_t => {
                push_entity(&mut current, &reference);
            }
            Event::Eof if si_depth > 0 => return Err(unreadable("unfinished XML element")),
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(strings)
}

/// Word-processing paragraphs and slide text, with one XML token in memory.
pub(super) fn text(input: impl Read, paragraph: &str, tab: &str, br: &str, space: Option<&str>, notes: bool) -> Result<String> {
    let mut reader = Reader::from_reader(BufReader::new(input.take(MAX_XML + 1)));
    let mut buffer = Vec::new();
    let mut out = String::new();
    let mut skipped = 0;
    let (p1, p2) = match paragraph.split_once('|') {
        Some((a, b)) => (a, Some(b)),
        None => (paragraph, None),
    };
    let is_para = |name: &str| name == p1 || p2 == Some(name);
    loop {
        buffer.clear();
        let event = reader.read_event_into(&mut buffer).map_err(unreadable)?;
        if reader.buffer_position() > MAX_XML {
            return Err(unreadable("XML scan exceeds 64 MiB"));
        }
        match event {
            Event::Start(tag) => {
                if skipped > 0 || (notes && tag.name().as_ref() == "a:fld") {
                    skipped += 1;
                }
            }
            Event::End(_) if skipped > 0 => skipped -= 1,
            Event::End(tag) if is_para(tag.name().as_ref()) => out.push('\n'),
            Event::Empty(tag) if skipped == 0 => {
                let name = tag.name();
                if is_para(name.as_ref()) || br == name.as_ref() {
                    out.push('\n');
                } else if tab == name.as_ref() {
                    out.push('\t');
                } else if space == Some(name.as_ref()) {
                    out.push(' ');
                }
            }
            Event::Text(text) if skipped == 0 => out.push_str(&text),
            Event::CData(text) if skipped == 0 => out.push_str(&text),
            Event::GeneralRef(reference) if skipped == 0 => push_entity(&mut out, &reference),
            Event::Eof => break,
            _ => {}
        }
        if out.len() >= MAX_TEXT {
            truncate(&mut out, MAX_TEXT);
            break;
        }
    }
    Ok(out.trim().to_string())
}

pub(super) fn truncate(text: &mut String, mut limit: usize) {
    if text.len() > limit {
        while !text.is_char_boundary(limit) { limit -= 1; }
        text.truncate(limit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Counted<'a> {
        input: &'a [u8],
        bytes: &'a Cell<usize>,
    }

    impl Read for Counted<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let count = self.input.read(buffer)?;
            self.bytes.set(self.bytes.get() + count);
            Ok(count)
        }
    }

    #[test]
    fn streaming_rows_stop_reading_when_the_output_is_full() {
        let xml = format!("<worksheet><sheetData>{}</sheetData></worksheet>", "<row><c><v>1234567890</v></c></row>".repeat(100_000));
        let bytes = Cell::new(0);
        let input = Counted { input: xml.as_bytes(), bytes: &bytes };
        let rows = Rows::new(input).map(|row| {
            let cells = row.unwrap();
            vec![(0, cells[0].value.clone().unwrap())]
        });
        let mut out = String::new();
        assert!(super::super::render_sheet(&mut out, "Numbers", rows, 40));
        assert_eq!(out, "Sheet: Numbers\n1234567890\n1234567890\n1234567890\n");
        assert!(bytes.get() <= 8192, "read {} of {} bytes", bytes.get(), xml.len());
    }

    #[test]
    fn an_oversized_or_unfinished_row_fails_once() {
        let xml = format!("<row><c><v>{}</v></c></row>", "x".repeat(MAX_ELEMENT));
        let mut rows = Rows::new(xml.as_bytes());
        assert!(rows.next().unwrap().unwrap_err().to_string().contains("1 MiB"));
        assert!(rows.next().is_none());
        let mut rows = Rows::new("<row><c>unfinished".as_bytes());
        assert!(rows.next().unwrap().is_err());
        assert!(rows.next().is_none());
    }

    #[test]
    fn streaming_text_matches_paragraphs_entities_tabs_and_notes() {
        let xml = concat!(
            "<w:document><w:p><w:t>Pets &amp; rent &#233; &#xE9; &amp;lt;</w:t></w:p>",
            "<w:p>One<w:tab/>cat<w:br/>today</w:p><w:p/></w:document>"
        );
        assert_eq!(
            text(xml.as_bytes(), "w:p", "w:tab", "w:br", None, false).unwrap(),
            "Pets & rent é é &lt;\nOne\tcat\ntoday"
        );
        let notes = "<p:notes><a:p>Keep <a:fld><a:r><a:t>27</a:t></a:r></a:fld>notes</a:p></p:notes>";
        assert_eq!(text(notes.as_bytes(), "a:p", "a:tab", "a:br", None, true).unwrap(), "Keep notes");
        let odt = "<office:text><text:h>Lease</text:h><text:p>A<text:s/>b<text:line-break/>c</text:p></office:text>";
        assert_eq!(
            text(odt.as_bytes(), "text:p|text:h", "text:tab", "text:line-break", Some("text:s"), false).unwrap(),
            "Lease\nA b\nc"
        );
        let shared = shared_strings("<sst><si/><si><t>next</t></si></sst>".as_bytes()).unwrap();
        assert_eq!(shared, vec!["", "next"]);
    }
}
