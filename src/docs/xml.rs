//! Minimal streaming XML tokenizer for Office Open XML and OpenDocument archives.

use std::io::{self, BufRead, ErrorKind};

const TEXT_CHUNK_SOFT_LIMIT: usize = 32 * 1024;
const MAX_MARKUP: usize = 2 * 1024 * 1024;

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, msg)
}

pub(super) enum Event<'a> {
    Start(Tag<'a>),
    Empty(Tag<'a>),
    End(&'a str),
    Text(&'a str),
    CData(&'a str),
    Eof,
}

pub(super) struct Tag<'a> {
    raw: &'a str,
}

impl<'a> Tag<'a> {
    pub(super) fn name(&self) -> &'a str {
        match self.raw.find(|c: char| c.is_ascii_whitespace()) {
            Some(i) => &self.raw[..i],
            None => self.raw,
        }
    }

    pub(super) fn attributes(&self) -> Attributes<'a> {
        let rest = &self.raw[self.name().len()..];
        Attributes { rest }
    }

    pub(super) fn attr(&self, target: &str) -> Option<String> {
        self.attributes()
            .find(|&(k, _)| k == target)
            .map(|(_, v)| super::unescape(v))
    }
}

pub(super) struct Attributes<'a> {
    rest: &'a str,
}

impl<'a> Iterator for Attributes<'a> {
    type Item = (&'a str, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        let s = self.rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        if s.is_empty() {
            self.rest = "";
            return None;
        }
        let eq = s.find('=')?;
        let key = s[..eq].trim_end_matches(|c: char| c.is_ascii_whitespace());
        let after_eq = s[eq + 1..].trim_start_matches(|c: char| c.is_ascii_whitespace());
        let quote = match after_eq.as_bytes().first().copied() {
            Some(q @ (b'"' | b'\'')) => q as char,
            _ => {
                self.rest = "";
                return None;
            }
        };
        let body = &after_eq[1..];
        let end = body.find(quote)?;
        let value = &body[..end];
        self.rest = &body[end + 1..];
        Some((key, value))
    }
}

/// Appends XML text to `out`, decoding standard and numeric XML character references in one pass.
pub(super) fn push_unescaped(out: &mut String, text: &str) {
    if !text.contains('&') {
        out.push_str(text);
        return;
    }
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let limit = after.len().min(16);
        if let Some(semi) = after[..limit].find(';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "amp" => Some('&'),
                other => other.strip_prefix('#').and_then(super::decode_numeric_code),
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
}

/// Incremental XML reader over any `BufRead` (including `&[u8]` for in-memory strings).
pub(super) struct XmlReader<R> {
    reader: R,
    pos: u64,
    started: bool,
}

impl<'a> XmlReader<&'a [u8]> {
    pub(super) fn from_str(xml: &'a str) -> Self {
        Self::new(xml.as_bytes())
    }
}

impl<R: BufRead> XmlReader<R> {
    pub(super) fn new(reader: R) -> Self {
        Self { reader, pos: 0, started: false }
    }

    pub(super) fn position(&self) -> u64 {
        self.pos
    }

    fn fill(&mut self) -> io::Result<&[u8]> {
        loop {
            match self.reader.fill_buf() {
                Ok([]) => return Ok(&[]),
                Ok(_) => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        self.reader.fill_buf()
    }

    fn consume(&mut self, n: usize) {
        self.reader.consume(n);
        self.pos += n as u64;
    }

    fn read_byte(&mut self) -> io::Result<Option<u8>> {
        let avail = self.fill()?;
        let Some(&b) = avail.first() else { return Ok(None) };
        self.consume(1);
        Ok(Some(b))
    }

    fn peek_byte(&mut self) -> io::Result<Option<u8>> {
        Ok(self.fill()?.first().copied())
    }

    fn strip_bom(&mut self) -> io::Result<()> {
        if self.fill()?.starts_with(&[0xEF, 0xBB, 0xBF]) {
            self.consume(3);
        }
        Ok(())
    }

    pub(super) fn next_event<'b>(&mut self, buf: &'b mut Vec<u8>) -> io::Result<Event<'b>> {
        if !self.started {
            self.started = true;
            self.strip_bom()?;
        }
        loop {
            buf.clear();
            let Some(first) = self.peek_byte()? else {
                return Ok(Event::Eof);
            };
            if first != b'<' {
                let text = self.read_text(buf)?;
                return Ok(Event::Text(text));
            }
            self.consume(1); // '<'
            let Some(next) = self.read_byte()? else {
                return Err(invalid("unclosed XML tag"));
            };
            match next {
                b'/' => {
                    let name = self.read_end_tag(buf)?;
                    return Ok(Event::End(name));
                }
                b'?' => self.skip_pi()?,
                b'!' => {
                    if self.read_bang(buf)? {
                        let s = std::str::from_utf8(buf).map_err(|_| invalid("invalid UTF-8 in XML CDATA"))?;
                        return Ok(Event::CData(s));
                    }
                }
                first_name_byte => {
                    buf.push(first_name_byte);
                    return self.read_start_or_empty(buf);
                }
            }
        }
    }

    fn read_text<'b>(&mut self, buf: &'b mut Vec<u8>) -> io::Result<&'b str> {
        loop {
            let avail = self.fill()?;
            if avail.is_empty() {
                break;
            }
            let stop = avail.iter().position(|&b| b == b'<');
            let take = match stop {
                Some(i) => i,
                None => avail.len().min(TEXT_CHUNK_SOFT_LIMIT.saturating_sub(buf.len()).max(1)),
            };
            buf.extend_from_slice(&avail[..take]);
            self.consume(take);
            if stop.is_some() {
                break;
            }
            if buf.len() >= TEXT_CHUNK_SOFT_LIMIT {
                // Complete any trailing multi-byte UTF-8 char before yielding the chunk.
                for _ in 0..3 {
                    match std::str::from_utf8(buf) {
                        Ok(_) => break,
                        Err(e) if e.error_len().is_none() => {
                            let Some(b) = self.peek_byte()? else { break };
                            if b == b'<' {
                                break;
                            }
                            self.consume(1);
                            buf.push(b);
                        }
                        Err(_) => return Err(invalid("invalid UTF-8 in XML text")),
                    }
                }
                // Complete any trailing ASCII `&entity;` so entity decoding never splits across chunks.
                let tail_start = buf.len().saturating_sub(16);
                let tail = &buf[tail_start..];
                if let Some(amp) = tail.iter().rposition(|&b| b == b'&') {
                    if !tail[amp + 1..].iter().any(|&b| b == b';' || !b.is_ascii() || b.is_ascii_whitespace()) {
                        for _ in 0..16 {
                            let Some(b) = self.peek_byte()? else { break };
                            if b == b'<' || !b.is_ascii() || b.is_ascii_whitespace() {
                                break;
                            }
                            self.consume(1);
                            buf.push(b);
                            if b == b';' {
                                break;
                            }
                        }
                    }
                }
                break;
            }
        }
        std::str::from_utf8(buf).map_err(|_| invalid("invalid UTF-8 in XML text"))
    }

    fn read_end_tag<'b>(&mut self, buf: &'b mut Vec<u8>) -> io::Result<&'b str> {
        loop {
            let avail = self.fill()?;
            if avail.is_empty() {
                return Err(invalid("unclosed XML end tag"));
            }
            if let Some(gt) = avail.iter().position(|&b| b == b'>') {
                if buf.len() + gt > MAX_MARKUP {
                    return Err(invalid("XML end tag exceeds limit"));
                }
                buf.extend_from_slice(&avail[..gt]);
                self.consume(gt + 1);
                break;
            }
            if buf.len() + avail.len() > MAX_MARKUP {
                return Err(invalid("XML end tag exceeds limit"));
            }
            buf.extend_from_slice(avail);
            let n = avail.len();
            self.consume(n);
        }
        if buf.contains(&b'<') {
            return Err(invalid("unexpected '<' in XML end tag"));
        }
        let s = std::str::from_utf8(buf).map_err(|_| invalid("invalid UTF-8 in XML end tag"))?;
        let trimmed = s.trim_matches(|c: char| c.is_ascii_whitespace());
        if trimmed.is_empty() {
            return Err(invalid("empty XML end tag"));
        }
        Ok(trimmed)
    }

    fn read_start_or_empty<'b>(&mut self, buf: &'b mut Vec<u8>) -> io::Result<Event<'b>> {
        let mut quote: Option<u8> = None;
        loop {
            let Some(b) = self.read_byte()? else {
                return Err(invalid("unclosed XML start tag"));
            };
            match quote {
                Some(q) => {
                    if b == q {
                        quote = None;
                    }
                    buf.push(b);
                }
                None => match b {
                    b'>' => break,
                    b'"' | b'\'' => {
                        quote = Some(b);
                        buf.push(b);
                    }
                    b'<' => return Err(invalid("unexpected '<' in XML start tag")),
                    _ => buf.push(b),
                },
            }
            if buf.len() > MAX_MARKUP {
                return Err(invalid("XML start tag exceeds limit"));
            }
        }
        let s = std::str::from_utf8(buf).map_err(|_| invalid("invalid UTF-8 in XML start tag"))?;
        let trimmed = s.trim_end_matches(|c: char| c.is_ascii_whitespace());
        if let Some(raw) = trimmed.strip_suffix('/') {
            let raw = raw.trim_end_matches(|c: char| c.is_ascii_whitespace());
            if raw.is_empty() {
                return Err(invalid("empty XML tag"));
            }
            Ok(Event::Empty(Tag { raw }))
        } else {
            if trimmed.is_empty() {
                return Err(invalid("empty XML tag"));
            }
            Ok(Event::Start(Tag { raw: trimmed }))
        }
    }

    fn skip_pi(&mut self) -> io::Result<()> {
        let mut prev = 0u8;
        let mut seen = 0usize;
        loop {
            let Some(b) = self.read_byte()? else {
                return Err(invalid("unclosed XML processing instruction"));
            };
            if prev == b'?' && b == b'>' {
                return Ok(());
            }
            prev = b;
            seen += 1;
            if seen > MAX_MARKUP {
                return Err(invalid("XML processing instruction exceeds limit"));
            }
        }
    }

    /// Handles `<!-- ... -->`, `<![CDATA[ ... ]]>`, and `<!DOCTYPE ...>` / declarations.
    /// Returns `Ok(true)` when CDATA bytes were written into `buf`.
    fn read_bang(&mut self, buf: &mut Vec<u8>) -> io::Result<bool> {
        let Some(b1) = self.read_byte()? else {
            return Err(invalid("unclosed XML declaration"));
        };
        if b1 == b'-' {
            let Some(b2) = self.read_byte()? else {
                return Err(invalid("unclosed XML comment"));
            };
            if b2 == b'-' {
                let mut prev2 = 0u8;
                let mut prev1 = 0u8;
                let mut seen = 0usize;
                loop {
                    let Some(b) = self.read_byte()? else {
                        return Err(invalid("unclosed XML comment"));
                    };
                    if seen >= 2 && prev2 == b'-' && prev1 == b'-' && b == b'>' {
                        return Ok(false);
                    }
                    prev2 = prev1;
                    prev1 = b;
                    seen += 1;
                    if seen > MAX_MARKUP {
                        return Err(invalid("XML comment exceeds limit"));
                    }
                }
            }
            self.skip_decl(b2 == b'>', 0)?;
            return Ok(false);
        }
        if b1 == b'[' {
            let mut brackets = 1usize;
            for &expected in b"CDATA[" {
                let Some(b) = self.read_byte()? else {
                    return Err(invalid("unclosed XML CDATA section"));
                };
                if b != expected {
                    if b == b'[' {
                        brackets += 1;
                    } else if b == b']' {
                        brackets = brackets.saturating_sub(1);
                    }
                    self.skip_decl(b == b'>' && brackets == 0, brackets)?;
                    return Ok(false);
                }
            }
            loop {
                let Some(b) = self.read_byte()? else {
                    return Err(invalid("unclosed XML CDATA section"));
                };
                buf.push(b);
                if buf.len() >= 3 && &buf[buf.len() - 3..] == b"]]>" {
                    buf.truncate(buf.len() - 3);
                    return Ok(true);
                }
                if buf.len() > MAX_MARKUP {
                    return Err(invalid("XML CDATA exceeds limit"));
                }
            }
        }
        self.skip_decl(b1 == b'>', 0)?;
        Ok(false)
    }

    fn skip_decl(&mut self, already_closed: bool, mut brackets: usize) -> io::Result<()> {
        if already_closed {
            return Ok(());
        }
        let mut quote: Option<u8> = None;
        let mut seen = 0usize;
        loop {
            let Some(b) = self.read_byte()? else {
                return Err(invalid("unclosed XML declaration"));
            };
            match quote {
                Some(q) if b == q => quote = None,
                Some(_) => {}
                None => match b {
                    b'"' | b'\'' => quote = Some(b),
                    b'[' => brackets += 1,
                    b']' => brackets = brackets.saturating_sub(1),
                    b'>' if brackets == 0 => return Ok(()),
                    _ => {}
                },
            }
            seen += 1;
            if seen > MAX_MARKUP {
                return Err(invalid("XML declaration exceeds limit"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bom_pi_comments_doctype_cdata_quoted_gt_and_entities() {
        let xml = concat!(
            "\u{FEFF}<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
            "<!DOCTYPE doc [<!ENTITY x \"ignored >\">]>",
            "<!-- comment with <tags> & -- inside -->",
            "<root a=\"1 &gt; 0\" b='it&apos;s'>",
            "Hello &amp; &#233; &#xE9; &amp;lt; &unknown;",
            "<![CDATA[raw <tag> &amp; text]]>",
            "<empty x=\"y\" />",
            "</root >"
        );
        let mut reader = XmlReader::from_str(xml);
        let mut buf = Vec::new();
        let mut out = String::new();
        let mut root_attrs = Vec::new();
        let mut saw_empty = false;
        let mut saw_end = false;

        loop {
            match reader.next_event(&mut buf).unwrap() {
                Event::Start(tag) => {
                    assert_eq!(tag.name(), "root");
                    root_attrs.push(tag.attr("a").unwrap());
                    root_attrs.push(tag.attr("b").unwrap());
                }
                Event::Empty(tag) => {
                    assert_eq!(tag.name(), "empty");
                    assert_eq!(tag.attr("x").as_deref(), Some("y"));
                    saw_empty = true;
                }
                Event::End(name) => {
                    assert_eq!(name, "root");
                    saw_end = true;
                }
                Event::Text(t) => push_unescaped(&mut out, t),
                Event::CData(c) => out.push_str(c),
                Event::Eof => break,
            }
        }
        assert_eq!(root_attrs, ["1 > 0", "it's"]);
        assert_eq!(out, "Hello & é é &lt; &unknown;raw <tag> &amp; text");
        assert!(saw_empty && saw_end);
    }

    #[test]
    fn chunked_large_text_preserves_multibyte_utf8_and_entities() {
        // Place multi-byte UTF-8 and an entity right across the 32 KiB chunk boundary.
        let prefix = "a".repeat(TEXT_CHUNK_SOFT_LIMIT - 2);
        let xml = format!("<t>{prefix}বাংলা&amp;end</t>");
        let mut reader = XmlReader::from_str(&xml);
        let mut buf = Vec::new();
        let mut text = String::new();
        loop {
            match reader.next_event(&mut buf).unwrap() {
                Event::Text(t) => push_unescaped(&mut text, t),
                Event::Eof => break,
                _ => {}
            }
        }
        assert_eq!(text, format!("{prefix}বাংলা&end"));
    }

    #[test]
    fn rejects_unclosed_markup() {
        for bad in ["<unclosed", "<!-- unclosed", "<![CDATA[unclosed", "<?pi", "</end"] {
            let mut reader = XmlReader::from_str(bad);
            let mut buf = Vec::new();
            assert!(reader.next_event(&mut buf).is_err(), "expected error for {bad:?}");
        }
    }
}
