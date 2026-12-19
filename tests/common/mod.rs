//! What a test does when something it needs isn't on this machine, plus pure-Rust ZIP fixture builder.
#![allow(dead_code)]
use std::io::Write;
use std::path::Path;

/// True on GitHub Actions (and most other CI), which sets `CI`. CI installs the tools the tests need, so a tool
/// missing there is a broken workflow, and a test that quietly skipped would leave the run green having proved nothing.
pub fn in_ci() -> bool {
    std::env::var_os("CI").is_some_and(|value| !value.is_empty() && value != "false")
}

/// Call when `needed` is missing, then return from the test. With `required` the test fails instead of skipping.
/// The skip is written straight to the terminal, not through `eprintln!`: libtest hides what a passing test prints,
/// and a skip nobody sees reads as a pass.
pub fn skip(test: &str, needed: &str, required: bool) {
    if required {
        panic!("{test} needs {needed}, which is missing here");
    }
    let _ = writeln!(std::io::stderr(), "\nSKIPPED {test}: {needed} is missing; the test did not run.");
}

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

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc = CRC32_TABLE[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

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

struct BitWriter {
    buf: Vec<u8>,
    bits: u64,
    nbits: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self { buf: Vec::new(), bits: 0, nbits: 0 }
    }

    fn write_bits(&mut self, val: u32, n: u32) {
        self.bits |= u64::from(val) << self.nbits;
        self.nbits += n;
        while self.nbits >= 8 {
            self.buf.push(self.bits as u8);
            self.bits >>= 8;
            self.nbits -= 8;
        }
    }

    fn write_huff(&mut self, code: u16, len: u32) {
        let rev = (code.reverse_bits() >> (16 - len)) as u32;
        self.write_bits(rev, len);
    }

    fn write_litlen(&mut self, sym: u16) {
        match sym {
            0..=143 => self.write_huff(0x30 + sym, 8),
            144..=255 => self.write_huff(0x190 + (sym - 144), 9),
            256..=279 => self.write_huff(sym - 256, 7),
            280..=287 => self.write_huff(0xC0 + (sym - 280), 8),
            _ => unreachable!(),
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.nbits > 0 {
            self.buf.push(self.bits as u8);
        }
        self.buf
    }
}

/// Minimal RFC 1951 fixed-Huffman + LZ77 DEFLATE encoder for test fixtures.
fn deflate_fixed(data: &[u8]) -> Vec<u8> {
    let mut bw = BitWriter::new();
    bw.write_bits(1, 1); // BFINAL = 1
    bw.write_bits(1, 2); // BTYPE = 01 (fixed Huffman)

    let mut head = vec![u32::MAX; 4096];
    let mut i = 0usize;
    while i < data.len() {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        if i > 0 && data[i] == data[i - 1] {
            let max = (data.len() - i).min(258);
            let mut l = 1;
            while l < max && data[i + l] == data[i - 1] {
                l += 1;
            }
            if l >= 3 {
                best_len = l;
                best_dist = 1;
            }
        }
        if best_len < 258 && i + 3 <= data.len() {
            let h = (((usize::from(data[i]) << 8) ^ (usize::from(data[i + 1]) << 4) ^ usize::from(data[i + 2])) * 2654435761usize) >> (usize::BITS - 12);
            let prev = head[h];
            head[h] = i as u32;
            if prev != u32::MAX {
                let p = prev as usize;
                let dist = i - p;
                if dist > 0 && dist <= 32_768 {
                    let max = (data.len() - i).min(258);
                    let mut l = 0;
                    while l < max && data[p + l] == data[i + l] {
                        l += 1;
                    }
                    if l >= 3 && l > best_len {
                        best_len = l;
                        best_dist = dist;
                    }
                }
            }
        }
        if best_len >= 3 {
            let li = LEN_BASE.partition_point(|&b| usize::from(b) <= best_len) - 1;
            bw.write_litlen(257 + li as u16);
            if LEN_EXTRA[li] > 0 {
                bw.write_bits((best_len - usize::from(LEN_BASE[li])) as u32, u32::from(LEN_EXTRA[li]));
            }
            let di = DIST_BASE.partition_point(|&b| usize::from(b) <= best_dist) - 1;
            bw.write_huff(di as u16, 5);
            if DIST_EXTRA[di] > 0 {
                bw.write_bits((best_dist - usize::from(DIST_BASE[di])) as u32, u32::from(DIST_EXTRA[di]));
            }
            i += best_len;
        } else {
            bw.write_litlen(u16::from(data[i]));
            i += 1;
        }
    }
    bw.write_litlen(256); // EOB
    bw.finish()
}

/// Writes a valid ZIP archive with Stored (method 0) or Deflated (method 8) members.
pub fn write_zip(path: &Path, deflated: bool, members: &[(&str, &str)]) {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    let method: u16 = if deflated { 8 } else { 0 };
    let flags: u16 = 0x0800; // UTF-8 names
    for &(name, text) in members {
        let raw = text.as_bytes();
        let crc = crc32(raw);
        let payload = if deflated { deflate_fixed(raw) } else { raw.to_vec() };
        let offset = out.len() as u32;
        let name_bytes = name.as_bytes();

        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&payload);

        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&flags.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&[0u8; 4]);
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cd.extend_from_slice(&[0u8; 12]);
        cd.extend_from_slice(&offset.to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(members.len() as u16).to_le_bytes());
    out.extend_from_slice(&(members.len() as u16).to_le_bytes());
    out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    std::fs::File::create(path).unwrap().write_all(&out).unwrap();
}
