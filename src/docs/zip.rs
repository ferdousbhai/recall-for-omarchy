//! Pure-Rust ZIP central-directory reader and streaming RFC 1951 DEFLATE decoder (Stored=0, Deflate=8).

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Take};
use std::path::Path;
use std::sync::LazyLock;

const EOCD_SIG: u32 = 0x0605_4b50;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4b50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const CD_SIG: u32 = 0x0201_4b50;
const LOCAL_SIG: u32 = 0x0403_4b50;
const MAX_CD_SIZE: u64 = 32 * 1024 * 1024;
const METHOD_STORED: u16 = 0;
const METHOD_DEFLATED: u16 = 8;

const WIN_SIZE: usize = 32_768;
const FAST_BITS: usize = 9;
const FAST_SIZE: usize = 1 << FAST_BITS;

const CODE_LEN_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
    8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13,
];

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

const CP437_HIGH: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å',
    'É', 'æ', 'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ',
    'á', 'í', 'ó', 'ú', 'ñ', 'Ñ', 'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»',
    '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐',
    '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧',
    '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐', '▀',
    'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩',
    '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{00A0}',
];

static FIXED_TABLES: LazyLock<(HuffTable, HuffTable)> = LazyLock::new(|| {
    let mut litlen = [0u8; 288];
    litlen[..144].fill(8);
    litlen[144..256].fill(9);
    litlen[256..280].fill(7);
    litlen[280..288].fill(8);
    let dist = [5u8; 32];
    (
        HuffTable::build(&litlen, false).expect("valid fixed litlen tree"),
        HuffTable::build(&dist, false).expect("valid fixed dist tree"),
    )
});

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, msg.into())
}

fn eof() -> io::Error {
    io::Error::new(ErrorKind::UnexpectedEof, "unexpected EOF in ZIP/DEFLATE stream")
}

fn u16_le(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

fn u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn u64_le(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc = CRC32_TABLE[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

fn crc32(bytes: &[u8]) -> u32 {
    !crc32_update(0xFFFF_FFFF, bytes)
}

fn decode_cp437(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| if b < 0x80 { b as char } else { CP437_HIGH[(b - 0x80) as usize] }).collect()
}

struct Entry {
    name: String,
    method: u16,
    flags: u16,
    crc32: u32,
    comp_size: u64,
    uncomp_size: u64,
    local_header_offset: u64,
}

/// Random-access ZIP reader backed by a seekable file; reads only the central directory on open.
pub(super) struct ZipArchive {
    file: File,
    file_len: u64,
    entries: Vec<Entry>,
    index: HashMap<String, usize>,
}

impl ZipArchive {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(invalid("Office archive is not a regular file"));
        }
        Self::new(file)
    }

    pub(super) fn new(mut file: File) -> io::Result<Self> {
        let file_len = file.seek(SeekFrom::End(0))?;
        if file_len < 22 {
            return Err(invalid("not a ZIP archive"));
        }
        let tail_len = file_len.min(65_535 + 22) as usize;
        let tail_start = file_len - tail_len as u64;
        file.seek(SeekFrom::Start(tail_start))?;
        let mut tail = vec![0u8; tail_len];
        file.read_exact(&mut tail)?;

        let eocd_pos = (0..=tail_len - 22)
            .rev()
            .find(|&p| u32_le(&tail[p..]) == EOCD_SIG && usize::from(u16_le(&tail[p + 20..])) == tail_len - (p + 22))
            .ok_or_else(|| invalid("missing ZIP end of central directory"))?;
        let eocd = &tail[eocd_pos..];
        let eocd_offset = tail_start + eocd_pos as u64;

        let disk_num = u16_le(&eocd[4..]);
        let cd_disk = u16_le(&eocd[6..]);
        let mut total_entries = u64::from(u16_le(&eocd[10..]));
        let mut cd_size = u64::from(u32_le(&eocd[12..]));
        let mut cd_offset = u64::from(u32_le(&eocd[16..]));

        let mut is_zip64 = false;
        if eocd_offset >= 20 {
            let mut loc = [0u8; 20];
            file.seek(SeekFrom::Start(eocd_offset - 20))?;
            file.read_exact(&mut loc)?;
            if u32_le(&loc[0..]) == ZIP64_LOCATOR_SIG {
                is_zip64 = true;
                let z64_offset = u64_le(&loc[8..]);
                if z64_offset.checked_add(56).is_none_or(|end| end > file_len) {
                    return Err(invalid("ZIP64 EOCD out of bounds"));
                }
                let mut z64 = [0u8; 56];
                file.seek(SeekFrom::Start(z64_offset))?;
                file.read_exact(&mut z64)?;
                if u32_le(&z64[0..]) != ZIP64_EOCD_SIG {
                    return Err(invalid("invalid ZIP64 EOCD signature"));
                }
                if u32_le(&z64[16..]) != 0 || u32_le(&z64[20..]) != 0 {
                    return Err(invalid("multi-disk ZIP archives are unsupported"));
                }
                if total_entries == 0xFFFF {
                    total_entries = u64_le(&z64[32..]);
                }
                if cd_size == 0xFFFF_FFFF {
                    cd_size = u64_le(&z64[40..]);
                }
                if cd_offset == 0xFFFF_FFFF {
                    cd_offset = u64_le(&z64[48..]);
                }
            }
        }
        if !is_zip64 && (disk_num != 0 || cd_disk != 0) {
            return Err(invalid("multi-disk ZIP archives are unsupported"));
        }
        if cd_size > MAX_CD_SIZE {
            return Err(invalid("ZIP central directory exceeds 32 MiB"));
        }
        if cd_offset.checked_add(cd_size).is_none_or(|end| end > file_len) {
            return Err(invalid("ZIP central directory extends past EOF"));
        }
        if total_entries > cd_size / 46 {
            return Err(invalid("ZIP entry count exceeds central directory size"));
        }

        let mut cd = vec![0u8; cd_size as usize];
        file.seek(SeekFrom::Start(cd_offset))?;
        file.read_exact(&mut cd)?;

        let mut entries = Vec::with_capacity(total_entries as usize);
        let mut index = HashMap::with_capacity(total_entries as usize);
        let mut cursor = 0usize;
        for _ in 0..total_entries {
            if cursor + 46 > cd.len() {
                return Err(invalid("truncated ZIP central directory"));
            }
            let h = &cd[cursor..cursor + 46];
            if u32_le(&h[0..]) != CD_SIG {
                return Err(invalid("invalid ZIP central directory entry signature"));
            }
            let flags = u16_le(&h[8..]);
            let method = u16_le(&h[10..]);
            let crc = u32_le(&h[16..]);
            let mut comp_size = u64::from(u32_le(&h[20..]));
            let mut uncomp_size = u64::from(u32_le(&h[24..]));
            let name_len = usize::from(u16_le(&h[28..]));
            let extra_len = usize::from(u16_le(&h[30..]));
            let comment_len = usize::from(u16_le(&h[32..]));
            let mut local_header_offset = u64::from(u32_le(&h[42..]));
            cursor += 46;

            let var_end = cursor + name_len + extra_len + comment_len;
            if var_end > cd.len() {
                return Err(invalid("truncated ZIP central directory record"));
            }
            let name_bytes = &cd[cursor..cursor + name_len];
            let extra = &cd[cursor + name_len..cursor + name_len + extra_len];
            cursor = var_end;

            let mut unicode_path = None;
            let mut ep = 0usize;
            while ep + 4 <= extra.len() {
                let id = u16_le(&extra[ep..]);
                let sz = usize::from(u16_le(&extra[ep + 2..]));
                ep += 4;
                if ep + sz > extra.len() {
                    break;
                }
                let data = &extra[ep..ep + sz];
                ep += sz;
                if id == 0x0001 {
                    let mut p = 0usize;
                    if uncomp_size == 0xFFFF_FFFF && p + 8 <= data.len() {
                        uncomp_size = u64_le(&data[p..]);
                        p += 8;
                    }
                    if comp_size == 0xFFFF_FFFF && p + 8 <= data.len() {
                        comp_size = u64_le(&data[p..]);
                        p += 8;
                    }
                    if local_header_offset == 0xFFFF_FFFF && p + 8 <= data.len() {
                        local_header_offset = u64_le(&data[p..]);
                    }
                } else if id == 0x7075 && data.len() >= 5 && data[0] == 1 && u32_le(&data[1..]) == crc32(name_bytes) {
                    if let Ok(s) = std::str::from_utf8(&data[5..]) {
                        unicode_path = Some(s.to_owned());
                    }
                }
            }

            let name = if let Some(s) = unicode_path {
                s
            } else if flags & 0x0800 != 0 {
                std::str::from_utf8(name_bytes).map_err(|_| invalid("invalid UTF-8 ZIP filename"))?.to_owned()
            } else if let Ok(s) = std::str::from_utf8(name_bytes) {
                s.to_owned()
            } else {
                decode_cp437(name_bytes)
            };

            let idx = entries.len();
            index.insert(name.clone(), idx);
            entries.push(Entry { name, method, flags, crc32: crc, comp_size, uncomp_size, local_header_offset });
        }

        Ok(Self { file, file_len, entries, index })
    }

    pub(super) fn members(&self) -> Vec<(String, u64)> {
        self.entries.iter().map(|e| (e.name.clone(), e.uncomp_size)).collect()
    }

    pub(super) fn by_name(&mut self, name: &str) -> io::Result<ZipMember<'_>> {
        let &idx = self.index.get(name).ok_or_else(|| io::Error::new(ErrorKind::NotFound, format!("missing ZIP member: {name}")))?;
        let entry = &self.entries[idx];
        if entry.flags & 0x0001 != 0 {
            return Err(invalid("encrypted ZIP members are unsupported"));
        }
        if entry.method != METHOD_STORED && entry.method != METHOD_DEFLATED {
            return Err(invalid(format!("unsupported ZIP compression method {}", entry.method)));
        }
        if entry.local_header_offset.checked_add(30).is_none_or(|end| end > self.file_len) {
            return Err(invalid("ZIP local header out of bounds"));
        }
        self.file.seek(SeekFrom::Start(entry.local_header_offset))?;
        let mut lh = [0u8; 30];
        self.file.read_exact(&mut lh)?;
        if u32_le(&lh[0..]) != LOCAL_SIG {
            return Err(invalid("invalid ZIP local file header signature"));
        }
        let local_name_len = u64::from(u16_le(&lh[26..]));
        let local_extra_len = u64::from(u16_le(&lh[28..]));
        let data_offset = entry
            .local_header_offset
            .checked_add(30)
            .and_then(|v| v.checked_add(local_name_len))
            .and_then(|v| v.checked_add(local_extra_len))
            .ok_or_else(|| invalid("ZIP data offset overflow"))?;
        if data_offset.checked_add(entry.comp_size).is_none_or(|end| end > self.file_len) {
            return Err(invalid("ZIP member data extends past EOF"));
        }
        self.file.seek(SeekFrom::Start(data_offset))?;

        let method = entry.method;
        let comp_size = entry.comp_size;
        let expected_size = entry.uncomp_size;
        let expected_crc = entry.crc32;
        let decoder = match method {
            METHOD_STORED => {
                if comp_size != expected_size {
                    return Err(invalid("stored ZIP member size mismatch"));
                }
                Decoder::Stored((&mut self.file).take(comp_size))
            }
            METHOD_DEFLATED => Decoder::Deflate(Box::new(Inflater::new((&mut self.file).take(comp_size)))),
            _ => unreachable!(),
        };
        Ok(ZipMember { decoder, crc: 0xFFFF_FFFF, written: 0, expected_crc, expected_size, verified: false })
    }
}

enum Decoder<'a> {
    Stored(Take<&'a mut File>),
    Deflate(Box<Inflater<Take<&'a mut File>>>),
}

/// Streaming reader over one ZIP member with CRC-32 and uncompressed-size verification on EOF.
pub(super) struct ZipMember<'a> {
    decoder: Decoder<'a>,
    crc: u32,
    written: u64,
    expected_crc: u32,
    expected_size: u64,
    verified: bool,
}

impl ZipMember<'_> {
    pub(super) fn size(&self) -> u64 {
        self.expected_size
    }
}

impl Read for ZipMember<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.verified {
            return Ok(0);
        }
        let n = match &mut self.decoder {
            Decoder::Stored(r) => r.read(buf)?,
            Decoder::Deflate(r) => r.read(buf)?,
        };
        if n > 0 {
            self.crc = crc32_update(self.crc, &buf[..n]);
            self.written += n as u64;
            return Ok(n);
        }
        self.verified = true;
        if self.written != self.expected_size {
            return Err(invalid("ZIP member uncompressed size mismatch"));
        }
        if !self.crc != self.expected_crc {
            return Err(invalid("ZIP member CRC-32 mismatch"));
        }
        Ok(0)
    }
}

// MARK: RFC 1951 DEFLATE Inflater

struct BitReader<R> {
    inner: R,
    buf: [u8; 8192],
    pos: usize,
    end: usize,
    bits: u64,
    nbits: u32,
}

impl<R: Read> BitReader<R> {
    fn new(inner: R) -> Self {
        Self { inner, buf: [0; 8192], pos: 0, end: 0, bits: 0, nbits: 0 }
    }

    fn refill_buf(&mut self) -> io::Result<bool> {
        if self.pos < self.end {
            return Ok(true);
        }
        loop {
            match self.inner.read(&mut self.buf) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    self.pos = 0;
                    self.end = n;
                    return Ok(true);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Fills up to 56 bits without failing at EOF so short Huffman codes at stream end succeed.
    fn fill_available(&mut self) -> io::Result<()> {
        while self.nbits <= 56 {
            if self.pos == self.end && !self.refill_buf()? {
                break;
            }
            while self.nbits <= 56 && self.pos < self.end {
                self.bits |= u64::from(self.buf[self.pos]) << self.nbits;
                self.nbits += 8;
                self.pos += 1;
            }
        }
        Ok(())
    }

    fn read_bits(&mut self, n: u32) -> io::Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        if self.nbits < n {
            self.fill_available()?;
            if self.nbits < n {
                return Err(eof());
            }
        }
        let val = (self.bits & ((1u64 << n) - 1)) as u32;
        self.bits >>= n;
        self.nbits -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop = self.nbits & 7;
        self.bits >>= drop;
        self.nbits -= drop;
    }

    fn read_aligned(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        let mut written = 0;
        while written < dst.len() && self.nbits >= 8 {
            dst[written] = (self.bits & 0xFF) as u8;
            self.bits >>= 8;
            self.nbits -= 8;
            written += 1;
        }
        if written < dst.len() && self.pos < self.end {
            let take = (self.end - self.pos).min(dst.len() - written);
            dst[written..written + take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            written += take;
        }
        if written > 0 {
            return Ok(written);
        }
        loop {
            match self.inner.read(dst) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }

    fn read_exact_aligned(&mut self, mut dst: &mut [u8]) -> io::Result<()> {
        while !dst.is_empty() {
            let n = self.read_aligned(dst)?;
            if n == 0 {
                return Err(eof());
            }
            dst = &mut dst[n..];
        }
        Ok(())
    }
}

struct HuffTable {
    fast: [u16; FAST_SIZE],
    counts: [u16; 16],
    first_code: [u32; 16],
    first_sym: [u16; 16],
    symbols: Vec<u16>,
    max_len: u8,
}

impl HuffTable {
    fn empty() -> Self {
        Self { fast: [0; FAST_SIZE], counts: [0; 16], first_code: [0; 16], first_sym: [0; 16], symbols: Vec::new(), max_len: 0 }
    }

    fn build(lengths: &[u8], allow_empty: bool) -> io::Result<Self> {
        let mut counts = [0u16; 16];
        let mut max_len = 0u8;
        let mut total = 0usize;
        for &len in lengths {
            if len > 15 {
                return Err(invalid("DEFLATE Huffman code length > 15"));
            }
            if len > 0 {
                counts[len as usize] += 1;
                max_len = max_len.max(len);
                total += 1;
            }
        }
        if total == 0 {
            return if allow_empty { Ok(Self::empty()) } else { Err(invalid("empty DEFLATE Huffman table")) };
        }
        let mut left = 1i32;
        for &c in &counts[1..=15] {
            left = (left << 1) - i32::from(c);
            if left < 0 {
                return Err(invalid("oversubscribed DEFLATE Huffman table"));
            }
        }
        // RFC 1951 / zlib permits an incomplete tree only for a single code of length 1.
        if left > 0 && !(total == 1 && counts[1] == 1) {
            return Err(invalid("incomplete DEFLATE Huffman table"));
        }

        let mut first_code = [0u32; 16];
        let mut first_sym = [0u16; 16];
        let mut code = 0u32;
        let mut offset = 0u16;
        for len in 1..=15 {
            code <<= 1;
            first_code[len] = code;
            first_sym[len] = offset;
            code += u32::from(counts[len]);
            offset += counts[len];
        }

        let mut symbols = vec![0u16; total];
        let mut fast = [0u16; FAST_SIZE];
        let mut sym_pos = first_sym;
        let mut next_code = first_code;
        for (sym, &len) in lengths.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let l = len as usize;
            symbols[sym_pos[l] as usize] = sym as u16;
            sym_pos[l] += 1;
            let c = next_code[l];
            next_code[l] += 1;
            if l <= FAST_BITS {
                let rev = ((c as u16).reverse_bits() >> (16 - l)) as usize;
                let entry = ((l as u16) << 10) | (sym as u16);
                let step = 1usize << l;
                let mut idx = rev;
                while idx < FAST_SIZE {
                    fast[idx] = entry;
                    idx += step;
                }
            }
        }
        Ok(Self { fast, counts, first_code, first_sym, symbols, max_len })
    }

    fn decode<R: Read>(&self, br: &mut BitReader<R>) -> io::Result<u16> {
        if self.max_len == 0 {
            return Err(invalid("DEFLATE symbol decoded from empty table"));
        }
        if br.nbits < FAST_BITS as u32 {
            br.fill_available()?;
        }
        let entry = self.fast[(br.bits as usize) & (FAST_SIZE - 1)];
        if entry != 0 {
            let len = u32::from(entry >> 10);
            if br.nbits < len {
                return Err(eof());
            }
            br.bits >>= len;
            br.nbits -= len;
            return Ok(entry & 0x03FF);
        }
        // Slow path for 10..=15-bit codes (or invalid bit in a 1-symbol tree).
        let mut code = 0u32;
        for len in 1..=(self.max_len as usize) {
            if br.nbits == 0 {
                br.fill_available()?;
                if br.nbits == 0 {
                    return Err(eof());
                }
            }
            code = (code << 1) | ((br.bits & 1) as u32);
            br.bits >>= 1;
            br.nbits -= 1;
            let count = u32::from(self.counts[len]);
            if code >= self.first_code[len] && code - self.first_code[len] < count {
                let idx = usize::from(self.first_sym[len]) + (code - self.first_code[len]) as usize;
                return Ok(self.symbols[idx]);
            }
        }
        Err(invalid("invalid DEFLATE Huffman code"))
    }
}

enum State {
    BlockHeader,
    Stored { rem: usize },
    Huffman,
    Copy { dist: usize, rem: usize },
    Done,
}

struct Inflater<R> {
    br: BitReader<R>,
    window: Box<[u8; WIN_SIZE]>,
    win_pos: usize,
    total_out: u64,
    bfinal: bool,
    use_fixed: bool,
    dyn_litlen: HuffTable,
    dyn_dist: HuffTable,
    state: State,
}

impl<R: Read> Inflater<R> {
    fn new(inner: R) -> Self {
        Self {
            br: BitReader::new(inner),
            window: Box::new([0u8; WIN_SIZE]),
            win_pos: 0,
            total_out: 0,
            bfinal: false,
            use_fixed: true,
            dyn_litlen: HuffTable::empty(),
            dyn_dist: HuffTable::empty(),
            state: State::BlockHeader,
        }
    }

    fn read_dynamic_tables(&mut self) -> io::Result<()> {
        let hlit = self.br.read_bits(5)? as usize + 257;
        let hdist = self.br.read_bits(5)? as usize + 1;
        let hclen = self.br.read_bits(4)? as usize + 4;
        if hlit > 286 || hdist > 30 {
            return Err(invalid("DEFLATE dynamic table counts out of range"));
        }
        let mut cl_lens = [0u8; 19];
        for &slot in &CODE_LEN_ORDER[..hclen] {
            cl_lens[slot] = self.br.read_bits(3)? as u8;
        }
        let cl_table = HuffTable::build(&cl_lens, false)?;

        let total = hlit + hdist;
        let mut lens = vec![0u8; total];
        let mut i = 0;
        while i < total {
            let sym = cl_table.decode(&mut self.br)?;
            match sym {
                0..=15 => {
                    lens[i] = sym as u8;
                    i += 1;
                }
                16 => {
                    if i == 0 {
                        return Err(invalid("DEFLATE code-length repeat at index 0"));
                    }
                    let rep = self.br.read_bits(2)? as usize + 3;
                    if i + rep > total {
                        return Err(invalid("DEFLATE code-length repeat overflow"));
                    }
                    let prev = lens[i - 1];
                    lens[i..i + rep].fill(prev);
                    i += rep;
                }
                17 | 18 => {
                    let rep = if sym == 17 { self.br.read_bits(3)? as usize + 3 } else { self.br.read_bits(7)? as usize + 11 };
                    if i + rep > total {
                        return Err(invalid("DEFLATE zero-run repeat overflow"));
                    }
                    i += rep;
                }
                _ => return Err(invalid("invalid DEFLATE code-length symbol")),
            }
        }
        if lens[256] == 0 {
            return Err(invalid("DEFLATE dynamic block missing end-of-block symbol"));
        }
        self.dyn_litlen = HuffTable::build(&lens[..hlit], false)?;
        self.dyn_dist = HuffTable::build(&lens[hlit..], true)?;
        Ok(())
    }

    fn push_window_slice(&mut self, bytes: &[u8]) {
        if bytes.len() >= WIN_SIZE {
            let tail = &bytes[bytes.len() - WIN_SIZE..];
            self.window.copy_from_slice(tail);
            self.win_pos = 0;
        } else {
            let first = (WIN_SIZE - self.win_pos).min(bytes.len());
            self.window[self.win_pos..self.win_pos + first].copy_from_slice(&bytes[..first]);
            let rest = bytes.len() - first;
            if rest > 0 {
                self.window[..rest].copy_from_slice(&bytes[first..]);
            }
            self.win_pos = (self.win_pos + bytes.len()) & (WIN_SIZE - 1);
        }
        self.total_out += bytes.len() as u64;
    }
}

impl<R: Read> Read for Inflater<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let mut written = 0;
        while written < out.len() {
            match self.state {
                State::Done => break,
                State::BlockHeader => {
                    self.bfinal = self.br.read_bits(1)? != 0;
                    match self.br.read_bits(2)? {
                        0 => {
                            self.br.align_byte();
                            let mut hdr = [0u8; 4];
                            self.br.read_exact_aligned(&mut hdr)?;
                            let len = u16::from_le_bytes([hdr[0], hdr[1]]);
                            let nlen = u16::from_le_bytes([hdr[2], hdr[3]]);
                            if len != !nlen {
                                return Err(invalid("corrupt DEFLATE stored block length"));
                            }
                            self.state = if len == 0 {
                                if self.bfinal { State::Done } else { State::BlockHeader }
                            } else {
                                State::Stored { rem: usize::from(len) }
                            };
                        }
                        1 => {
                            self.use_fixed = true;
                            self.state = State::Huffman;
                        }
                        2 => {
                            self.read_dynamic_tables()?;
                            self.use_fixed = false;
                            self.state = State::Huffman;
                        }
                        _ => return Err(invalid("invalid DEFLATE block type")),
                    }
                }
                State::Stored { mut rem } => {
                    let take = rem.min(out.len() - written);
                    let n = self.br.read_aligned(&mut out[written..written + take])?;
                    if n == 0 {
                        return Err(eof());
                    }
                    self.push_window_slice(&out[written..written + n]);
                    written += n;
                    rem -= n;
                    self.state = if rem == 0 {
                        if self.bfinal { State::Done } else { State::BlockHeader }
                    } else {
                        State::Stored { rem }
                    };
                }
                State::Copy { dist, mut rem } => {
                    while rem > 0 && written < out.len() {
                        let byte = self.window[self.win_pos.wrapping_sub(dist) & (WIN_SIZE - 1)];
                        self.window[self.win_pos] = byte;
                        self.win_pos = (self.win_pos + 1) & (WIN_SIZE - 1);
                        out[written] = byte;
                        written += 1;
                        self.total_out += 1;
                        rem -= 1;
                    }
                    self.state = if rem == 0 { State::Huffman } else { State::Copy { dist, rem } };
                }
                State::Huffman => {
                    let (litlen, dist_table) = if self.use_fixed {
                        (&FIXED_TABLES.0, &FIXED_TABLES.1)
                    } else {
                        (&self.dyn_litlen, &self.dyn_dist)
                    };
                    while written < out.len() {
                        let sym = litlen.decode(&mut self.br)?;
                        if sym < 256 {
                            let byte = sym as u8;
                            self.window[self.win_pos] = byte;
                            self.win_pos = (self.win_pos + 1) & (WIN_SIZE - 1);
                            out[written] = byte;
                            written += 1;
                            self.total_out += 1;
                        } else if sym == 256 {
                            self.state = if self.bfinal { State::Done } else { State::BlockHeader };
                            break;
                        } else if sym <= 285 {
                            let li = (sym - 257) as usize;
                            let len = usize::from(LEN_BASE[li]) + self.br.read_bits(u32::from(LEN_EXTRA[li]))? as usize;
                            let dsym = dist_table.decode(&mut self.br)?;
                            if dsym >= 30 {
                                return Err(invalid("invalid DEFLATE distance symbol"));
                            }
                            let di = usize::from(dsym);
                            let dist = usize::from(DIST_BASE[di]) + self.br.read_bits(u32::from(DIST_EXTRA[di]))? as usize;
                            if dist == 0 || (dist as u64) > self.total_out || dist > WIN_SIZE {
                                return Err(invalid("DEFLATE distance exceeds output history"));
                            }
                            self.state = State::Copy { dist, rem: len };
                            break;
                        } else {
                            return Err(invalid("invalid DEFLATE length symbol"));
                        }
                    }
                }
            }
        }
        Ok(written)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct RawEntry<'a> {
        name: &'a [u8],
        flags: u16,
        method: u16,
        crc: u32,
        payload: &'a [u8],
        uncomp_len: usize,
    }

    fn write_raw_zip(path: &Path, entries: &[RawEntry<'_>], comment: &[u8]) {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for e in entries {
            let RawEntry { name, flags, method, crc, payload, uncomp_len } = *e;
            let offset = out.len() as u32;
            let (local_crc, local_comp, local_uncomp) = if flags & 0x0008 != 0 {
                (0u32, 0u32, 0u32)
            } else {
                (crc, payload.len() as u32, uncomp_len as u32)
            };
            out.extend_from_slice(&LOCAL_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&flags.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0u8; 4]);
            out.extend_from_slice(&local_crc.to_le_bytes());
            out.extend_from_slice(&local_comp.to_le_bytes());
            out.extend_from_slice(&local_uncomp.to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name);
            out.extend_from_slice(payload);
            if flags & 0x0008 != 0 {
                out.extend_from_slice(&0x0807_4b50u32.to_le_bytes());
                out.extend_from_slice(&crc.to_le_bytes());
                out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
                out.extend_from_slice(&(uncomp_len as u32).to_le_bytes());
            }

            cd.extend_from_slice(&CD_SIG.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&flags.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&[0u8; 4]);
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(uncomp_len as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&[0u8; 12]);
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name);
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        out.extend_from_slice(comment);
        std::fs::File::create(path).unwrap().write_all(&out).unwrap();
    }

    /// Writes a multi-block RFC 1951 stored deflate stream (BTYPE=00).
    fn deflate_stored_blocks(data: &[u8], block_size: usize) -> Vec<u8> {
        let mut out = Vec::new();
        if data.is_empty() {
            out.extend_from_slice(&[0x01, 0x00, 0x00, 0xFF, 0xFF]);
            return out;
        }
        let chunks: Vec<&[u8]> = data.chunks(block_size).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let bfinal = u8::from(i + 1 == chunks.len());
            out.push(bfinal); // BTYPE = 00
            let len = chunk.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(chunk);
        }
        out
    }

    #[test]
    fn crc32_matches_ieee_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    const ODT_XML: &str = concat!(
        "<office:text><text:h>Lease Agreement</text:h>",
        "<text:p>Section 1: The tenant at 42 Maple Street may keep one cat &amp; two plants.</text:p>",
        "<text:p>Section 2: Monthly rent is 1500 EUR due on the first day of each month.</text:p>",
        "<text:p>Section 3: Utilities include water, heating, electricity, and fiber internet.</text:p>",
        "<text:p>Section 4: বাংলা ও العربية — multilingual search verification with café résumé.</text:p>",
        "</office:text>"
    );
    const ODT_DEFLATE: &[u8] = &[
        117, 145, 61, 78, 195, 64, 20, 132, 175, 50, 21, 85, 68, 126, 8, 141, 177, 44, 81, 208, 145, 134, 144, 3, 44,
        246, 115, 188, 98, 189, 182, 118, 159, 9, 233, 16, 162, 162, 133, 51, 24, 44, 209, 64, 71, 67, 147, 75, 56,
        157, 197, 73, 120, 129, 20, 145, 80, 154, 213, 254, 204, 124, 51, 218, 23, 22, 105, 170, 99, 10, 152, 110, 57,
        10, 55, 107, 144, 69, 231, 164, 60, 225, 116, 238, 136, 114, 178, 28, 246, 183, 247, 127, 239, 101, 52, 165,
        152, 117, 97, 49, 12, 112, 153, 17, 152, 172, 178, 12, 197, 24, 143, 48, 81, 165, 33, 76, 89, 188, 140, 92, 45,
        113, 77, 84, 162, 176, 132, 88, 4, 7, 42, 47, 79, 192, 139, 2, 165, 17, 143, 63, 220, 178, 203, 127, 236, 81,
        128, 73, 97, 57, 51, 75, 56, 233, 0, 237, 49, 60, 30, 12, 112, 54, 187, 64, 82, 145, 16, 193, 146, 157, 106,
        231, 25, 137, 228, 20, 41, 72, 197, 25, 242, 141, 107, 63, 247, 40, 192, 140, 181, 209, 172, 201, 67, 219, 216,
        84, 9, 97, 161, 152, 92, 15, 25, 41, 214, 118, 222, 3, 25, 81, 59, 29, 107, 94, 246, 160, 108, 34, 49, 87, 228,
        68, 46, 50, 75, 188, 159, 62, 14, 208, 213, 111, 93, 253, 213, 213, 247, 93, 253, 33, 27, 57, 63, 161, 125, 89,
        63, 180, 159, 237, 123, 251, 186, 126, 108, 27, 124, 223, 61, 35, 175, 204, 166, 134, 157, 87, 202, 192, 147,
        114, 82, 253, 134, 156, 150, 105, 168, 95, 212, 66, 115, 38, 127, 150, 174, 26, 184, 85, 227, 171, 124, 213,
        236, 228, 246, 119, 231, 246, 3,
    ];

    #[test]
    fn inflate_handles_stored_fixed_dynamic_and_long_huffman_codes() {
        // 1. Multi-block stored DEFLATE (BTYPE=00), read with tiny 7-byte buffer to test streaming resume.
        let text = b"The quick brown fox jumps over the lazy dog. 0123456789!";
        let stored_deflate = deflate_stored_blocks(text, 13);
        let mut inf = Inflater::new(stored_deflate.as_slice());
        let mut out = Vec::new();
        let mut tmp = [0u8; 7];
        loop {
            let n = inf.read(&mut tmp).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&tmp[..n]);
        }
        assert_eq!(out, text);

        // 2. Real zlib dynamic-Huffman (BTYPE=10) ODT XML with backreferences and UTF-8.
        let mut inflated = Vec::new();
        Inflater::new(ODT_DEFLATE).read_to_end(&mut inflated).unwrap();
        assert_eq!(std::str::from_utf8(&inflated).unwrap(), ODT_XML);

        // 3. Dynamic Huffman with 11-bit codes (> FAST_BITS=9 slow path) and empty distance table.
        let fib = [1usize, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144];
        let mut expected_fib = Vec::new();
        for (sym, &cnt) in fib.iter().enumerate() {
            expected_fib.resize(expected_fib.len() + cnt, b'a' + sym as u8);
        }
        const FIB_DEFLATE: &[u8] = &[
            5, 193, 65, 2, 195, 48, 12, 195, 176, 183, 174, 109, 98, 75, 228, 255, 207, 3, 126, 207, 251, 126, 223, 119,
            206, 57, 231, 222, 123, 239, 189, 119, 102, 102, 102, 102, 102, 102, 118, 119, 119, 119, 119, 119, 119, 119,
            119, 119, 55, 73, 146, 36, 73, 146, 36, 73, 146, 36, 73, 146, 36, 105, 219, 182, 109, 219, 182, 109, 219,
            182, 109, 219, 182, 109, 219, 182, 109, 219, 182, 109, 219, 182, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 168, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170,
            170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 254, 1,
        ];
        let mut fib_out = Vec::new();
        Inflater::new(FIB_DEFLATE).read_to_end(&mut fib_out).unwrap();
        assert_eq!(fib_out, expected_fib);

        // 4. Sliding-window wraparound (>32 KiB) across stored + fixed-Huffman blocks with max distance 32768.
        let mut stream = Vec::new();
        let seed = b"WINDOW-WRAP-MARKER-0123456789abc"; // 32 bytes
        let mut filler = vec![b'X'; 32_768 - seed.len()];
        let mut block1 = Vec::with_capacity(32_768);
        block1.extend_from_slice(seed);
        block1.append(&mut filler);
        // Non-final stored block (32768 bytes) fills the entire sliding window so win_pos wraps to 0.
        stream.push(0x00); // BFINAL=0, BTYPE=00
        stream.extend_from_slice(&(block1.len() as u16).to_le_bytes());
        stream.extend_from_slice(&(!(block1.len() as u16)).to_le_bytes());
        stream.extend_from_slice(&block1);
        // Final fixed-Huffman block copies 32 bytes from distance 32768 (symbol 272 = len 31..34, +1 extra bit = 32;
        // dist symbol 29 = base 24577 + 13 extra bits (8191) = 32768), then EOB.
        let mut bits = 0u64;
        let mut nbits = 0u32;
        let mut push = |val: u32, n: u32| {
            bits |= u64::from(val) << nbits;
            nbits += n;
            while nbits >= 8 {
                stream.push(bits as u8);
                bits >>= 8;
                nbits -= 8;
            }
        };
        push(1, 1); // BFINAL=1
        push(1, 2); // BTYPE=01 (fixed Huffman)
        // Litlen sym 272: 7-bit fixed code (272 - 256 = 16), reversed MSB-first
        push(((16u16).reverse_bits() >> 9) as u32, 7);
        push(1, 2); // base 31 + 1 = 32 (LEN_EXTRA[15] = 2)
        // Dist sym 29: 5-bit fixed code 29, reversed MSB-first
        push(((29u16).reverse_bits() >> 11) as u32, 5);
        push(8191, 13); // 24577 + 8191 = 32768
        push(0, 7); // EOB (sym 256 = 0b0000000)
        if nbits > 0 {
            stream.push(bits as u8);
        }
        let mut wrapped = Vec::new();
        Inflater::new(stream.as_slice()).read_to_end(&mut wrapped).unwrap();
        assert_eq!(wrapped.len(), 32_768 + seed.len());
        assert_eq!(&wrapped[32_768..], seed);
    }

    #[test]
    fn zip_reads_data_descriptors_comments_cp437_epub_and_odt_and_rejects_corrupt() {
        let dir = crate::paths::tempdir().unwrap();

        // EPUB-style mixed archive: Stored `mimetype` + Deflated XML with data descriptor bit 3 + fake EOCD in comment
        // + legacy CP437 member name (`caf\x82.txt` -> `café.txt`).
        let mimetype = b"application/epub+zip";
        let container = b"<container><rootfiles><rootfile full-path=\"OEBPS/content.opf\"/></rootfiles></container>";
        let container_deflate = deflate_stored_blocks(container, 32);
        let epub_path = dir.path().join("book.epub");
        let fake_comment = b"comment with PK\x05\x06 inside";
        write_raw_zip(
            &epub_path,
            &[
                RawEntry { name: b"mimetype", flags: 0, method: METHOD_STORED, crc: crc32(mimetype), payload: mimetype, uncomp_len: mimetype.len() },
                RawEntry {
                    name: b"META-INF/container.xml",
                    flags: 0x0808, // UTF-8 + data descriptor
                    method: METHOD_DEFLATED,
                    crc: crc32(container),
                    payload: &container_deflate,
                    uncomp_len: container.len(),
                },
                RawEntry { name: b"caf\x82.txt", flags: 0, method: METHOD_STORED, crc: crc32(b"hi"), payload: b"hi", uncomp_len: 2 },
            ],
            fake_comment,
        );
        let mut archive = ZipArchive::open(&epub_path).unwrap();
        let names: Vec<String> = archive.members().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["mimetype", "META-INF/container.xml", "café.txt"]);
        let mut body = String::new();
        archive.by_name("META-INF/container.xml").unwrap().read_to_string(&mut body).unwrap();
        assert_eq!(body, std::str::from_utf8(container).unwrap());

        // Real ODT extraction end-to-end from a dynamic-Huffman deflated ZIP.
        let odt_path = dir.path().join("lease.odt");
        write_raw_zip(
            &odt_path,
            &[RawEntry {
                name: b"content.xml",
                flags: 0x0800,
                method: METHOD_DEFLATED,
                crc: crc32(ODT_XML.as_bytes()),
                payload: ODT_DEFLATE,
                uncomp_len: ODT_XML.len(),
            }],
            b"",
        );
        let extracted = crate::docs::text_of(&odt_path).unwrap();
        assert!(extracted.contains("Lease Agreement\nSection 1: The tenant at 42 Maple Street may keep one cat & two plants."));
        assert!(extracted.contains("বাংলা ও العربية"));

        // ZIP64 EOCD + ZIP64 Locator + ZIP64 extra field (0x0001).
        let z64_path = dir.path().join("zip64.docx");
        let doc = b"<w:document><w:p>ZIP64 ok</w:p></w:document>";
        let name = b"word/document.xml";
        let crc = crc32(doc);
        let mut z64 = Vec::new();
        z64.extend_from_slice(&LOCAL_SIG.to_le_bytes());
        z64.extend_from_slice(&45u16.to_le_bytes());
        z64.extend_from_slice(&0x0800u16.to_le_bytes());
        z64.extend_from_slice(&METHOD_STORED.to_le_bytes());
        z64.extend_from_slice(&[0u8; 4]);
        z64.extend_from_slice(&crc.to_le_bytes());
        z64.extend_from_slice(&(doc.len() as u32).to_le_bytes());
        z64.extend_from_slice(&(doc.len() as u32).to_le_bytes());
        z64.extend_from_slice(&(name.len() as u16).to_le_bytes());
        z64.extend_from_slice(&0u16.to_le_bytes());
        z64.extend_from_slice(name);
        z64.extend_from_slice(doc);
        let cd_off = z64.len() as u64;
        let mut extra = Vec::new();
        extra.extend_from_slice(&0x0001u16.to_le_bytes());
        extra.extend_from_slice(&24u16.to_le_bytes());
        extra.extend_from_slice(&(doc.len() as u64).to_le_bytes());
        extra.extend_from_slice(&(doc.len() as u64).to_le_bytes());
        extra.extend_from_slice(&0u64.to_le_bytes());
        z64.extend_from_slice(&CD_SIG.to_le_bytes());
        z64.extend_from_slice(&45u16.to_le_bytes());
        z64.extend_from_slice(&45u16.to_le_bytes());
        z64.extend_from_slice(&0x0800u16.to_le_bytes());
        z64.extend_from_slice(&METHOD_STORED.to_le_bytes());
        z64.extend_from_slice(&[0u8; 4]);
        z64.extend_from_slice(&crc.to_le_bytes());
        z64.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        z64.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        z64.extend_from_slice(&(name.len() as u16).to_le_bytes());
        z64.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        z64.extend_from_slice(&[0u8; 10]);
        z64.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        z64.extend_from_slice(name);
        z64.extend_from_slice(&extra);
        let cd_sz = z64.len() as u64 - cd_off;
        let z64_eocd_off = z64.len() as u64;
        z64.extend_from_slice(&ZIP64_EOCD_SIG.to_le_bytes());
        z64.extend_from_slice(&44u64.to_le_bytes());
        z64.extend_from_slice(&45u16.to_le_bytes());
        z64.extend_from_slice(&45u16.to_le_bytes());
        z64.extend_from_slice(&0u32.to_le_bytes());
        z64.extend_from_slice(&0u32.to_le_bytes());
        z64.extend_from_slice(&1u64.to_le_bytes());
        z64.extend_from_slice(&1u64.to_le_bytes());
        z64.extend_from_slice(&cd_sz.to_le_bytes());
        z64.extend_from_slice(&cd_off.to_le_bytes());
        z64.extend_from_slice(&ZIP64_LOCATOR_SIG.to_le_bytes());
        z64.extend_from_slice(&0u32.to_le_bytes());
        z64.extend_from_slice(&z64_eocd_off.to_le_bytes());
        z64.extend_from_slice(&1u32.to_le_bytes());
        z64.extend_from_slice(&EOCD_SIG.to_le_bytes());
        z64.extend_from_slice(&0u16.to_le_bytes());
        z64.extend_from_slice(&0u16.to_le_bytes());
        z64.extend_from_slice(&0xFFFFu16.to_le_bytes());
        z64.extend_from_slice(&0xFFFFu16.to_le_bytes());
        z64.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        z64.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        z64.extend_from_slice(&0u16.to_le_bytes());
        std::fs::write(&z64_path, z64).unwrap();
        assert_eq!(crate::docs::text_of(&z64_path).unwrap(), "ZIP64 ok");

        // Reject encrypted members, unsupported methods, bad CRC, and truncated deflate streams.
        let bad = dir.path().join("bad.zip");
        write_raw_zip(
            &bad,
            &[
                RawEntry { name: b"enc", flags: 0x0001, method: METHOD_STORED, crc: crc32(b"x"), payload: b"x", uncomp_len: 1 },
                RawEntry { name: b"bzip", flags: 0, method: 12, crc: crc32(b"x"), payload: b"x", uncomp_len: 1 },
                RawEntry { name: b"badcrc", flags: 0, method: METHOD_STORED, crc: 0xDEAD_BEEF, payload: b"hello", uncomp_len: 5 },
                RawEntry { name: b"trunc", flags: 0, method: METHOD_DEFLATED, crc: crc32(b"hello"), payload: &[0x03], uncomp_len: 5 },
            ],
            b"",
        );
        let mut bad_arc = ZipArchive::open(&bad).unwrap();
        assert!(bad_arc.by_name("enc").is_err());
        assert!(bad_arc.by_name("bzip").is_err());
        let mut sink = Vec::new();
        assert!(bad_arc.by_name("badcrc").unwrap().read_to_end(&mut sink).is_err());
        sink.clear();
        assert!(bad_arc.by_name("trunc").unwrap().read_to_end(&mut sink).is_err());
    }
}
