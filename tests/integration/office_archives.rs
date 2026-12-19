//! Office archive extraction uses no helper processes and bounds decompressed XML work.
use std::fs;
use std::path::{Path, PathBuf};

use crate::common;
use recall::paths::tempdir;

fn archive(base: &Path, name: &str, deflated: bool, members: &[(&str, &str)]) -> PathBuf {
    let path = base.join(name);
    common::write_zip(&path, deflated, members);
    path
}

#[test]
fn stored_and_deflated_word_documents_read_without_external_tools() {
    let dir = tempdir().unwrap();
    for (name, deflated) in [("stored.docx", false), ("compressed.docx", true)] {
        let path = archive(dir.path(), name, deflated, &[
            ("word/document.xml", "<w:document><w:p>Hello &amp; 世界</w:p><w:p>next<w:tab/>line</w:p></w:document>"),
            ("a member with spaces ", "ignored"),
        ]);
        assert_eq!(recall::docs::text_of(&path).unwrap(), "Hello & 世界\nnext\tline");
        assert!(recall::docs::zip_members(&path).unwrap().iter().any(|(name, _)| name == "a member with spaces "));
        assert!(recall::docs::zipped_text_size(&path).unwrap() > 0);
    }
}

#[test]
fn missing_corrupt_and_oversized_xml_parts_are_reported() {
    let dir = tempdir().unwrap();
    let broken = dir.path().join("broken.docx");
    fs::write(&broken, b"not a zip").unwrap();
    assert!(recall::docs::text_of(&broken).is_err());
    let missing = archive(dir.path(), "missing.docx", false, &[("other.xml", "<x/>")]);
    assert!(recall::docs::text_of(&missing).is_err());
    let corrupt = archive(dir.path(), "corrupt.docx", false,
                          &[("word/document.xml", "<w:document><w:p>Hello</w:p></w:document>")]);
    let mut bytes = fs::read(&corrupt).unwrap();
    let at = bytes.windows(5).position(|w| w == b"Hello").unwrap();
    bytes[at] = b'J';
    fs::write(&corrupt, bytes).unwrap();
    assert!(recall::docs::text_of(&corrupt).is_err(), "a bad ZIP checksum must not be accepted");
    let huge = " ".repeat(8 * 1024 * 1024 + 1);
    let oversized = archive(dir.path(), "oversized.xlsx", true, &[("xl/workbook.xml", &huge)]);
    assert!(recall::docs::text_of(&oversized).unwrap_err().to_string().contains("8 MiB"));
}

#[test]
fn shared_string_indices_keep_empty_entries_and_rich_text() {
    let dir = tempdir().unwrap();
    let path = archive(dir.path(), "book.xlsx", true, &[
        ("xl/workbook.xml", "<workbook><sheets><sheet name=\"Data\" r:id=\"one\"/></sheets></workbook>"),
        ("xl/_rels/workbook.xml.rels", "<Relationships><Relationship Id=\"one\" Target=\"worksheets/sheet1.xml\"/></Relationships>"),
        ("xl/sharedStrings.xml", "<sst><si/><si><r><t>First</t></r><r><t> &amp; second</t></r><rPh><t>omit</t></rPh></si></sst>"),
        ("xl/worksheets/sheet1.xml", "<worksheet><row><c t=\"s\"><v>0</v></c><c t=\"s\"><v>1</v></c></row></worksheet>"),
    ]);
    assert_eq!(recall::docs::text_of(&path).unwrap(), "Sheet: Data\nFirst & second");
}
