//! Hybrid search: meaning (EmbeddingGemma's vectors) + words (FTS5).
//!
//! Meaning is the model's cosine similarity, put on one scale per query (`meaning`): every vector is scored anyway, so
//! the distribution comes for free, and only segments that stand out (`z_gate`) count as meaning matches. That also
//! gives an honest "nothing found". Words rescue what a vector can't hold exactly: codes, IDs and names.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::LazyLock;

use crate::{bail, format_err};
use crate::error::Result;
use rusqlite::{params, OptionalExtension};

use crate::code;
use crate::folders;
use crate::model::{FileKind, IndexOptions, Modality, SegmentKind};
use crate::store::{self, Info, Store};
use crate::text;
use crate::vectors::{self, VectorStorage, DIMENSION};

/// Optional closed-loop query filters applied before candidate capping and ranking.
#[derive(Clone, Debug, Default)]
pub struct SearchFilter<'a> {
    pub kinds: Option<&'a HashSet<FileKind>>,
    /// Only files inside this directory (or equal to it).
    pub folder: Option<&'a str>,
    /// Inclusive lower bound on effective file timestamp (EXIF `taken` when present, else `mtime`), in Unix seconds.
    pub after: Option<f64>,
    /// Inclusive upper bound on effective file timestamp, in Unix seconds.
    pub before: Option<f64>,
    /// When true, pass the query directly to SQLite FTS5 (`fts MATCH ?`) instead of natural-language tokenization.
    pub fts: bool,
    /// Maximum hits returned per file (`<= 1` keeps the classic 1-hit-per-file behavior).
    pub per_file: usize,
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if is_leap_year(year) { 29 } else { 28 },
        _ => 0,
    }
}

/// Days since Unix epoch (1970-01-01) using Howard Hinnant's civil-to-days formula.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn parse_digits(raw: &str) -> Option<i64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

/// Parses `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM:SS[Z|±HH:MM]`, `YYYY-MM-DD HH:MM:SS`, or EXIF `YYYY:MM:DD HH:MM:SS`
/// into Unix epoch seconds. When `end_of_day` is true and no time component is given, returns the end of that day.
pub fn parse_timestamp(raw: &str, end_of_day: bool) -> Result<f64> {
    let text = raw.trim();
    let bytes = text.as_bytes();
    if bytes.len() < 10 {
        bail!("Date must be YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS[Z|±HH:MM]");
    }
    let sep = bytes[4];
    if (sep != b'-' && sep != b':') || bytes[7] != sep {
        bail!("Date must be YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS[Z|±HH:MM]");
    }
    let year = parse_digits(&text[0..4]).ok_or_else(|| format_err!("Invalid year in date"))?;
    let month = parse_digits(&text[5..7]).ok_or_else(|| format_err!("Invalid month in date"))? as u32;
    let day = parse_digits(&text[8..10]).ok_or_else(|| format_err!("Invalid day in date"))? as u32;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        bail!("Calendar date out of range: {text}");
    }
    let base_days = days_from_civil(year, month, day);
    if text.len() == 10 {
        let secs = base_days * 86_400;
        return Ok(if end_of_day { secs as f64 + 86_399.999_999 } else { secs as f64 });
    }
    if bytes.len() < 19 || !matches!(bytes[10], b'T' | b't' | b' ') || bytes[13] != b':' || bytes[16] != b':' {
        bail!("Date must be YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS[Z|±HH:MM]");
    }
    let hour = parse_digits(&text[11..13]).ok_or_else(|| format_err!("Invalid hour in date"))?;
    let minute = parse_digits(&text[14..16]).ok_or_else(|| format_err!("Invalid minute in date"))?;
    let second = parse_digits(&text[17..19]).ok_or_else(|| format_err!("Invalid second in date"))?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=59).contains(&second) {
        bail!("Clock time out of range: {text}");
    }
    let mut rest = &text[19..];
    let mut frac = 0.0f64;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            bail!("Invalid fractional seconds in date: {text}");
        }
        let frac_str = &after_dot[..digits.min(9)];
        let val: f64 = frac_str.parse().unwrap_or(0.0);
        frac = val / 10f64.powi(frac_str.len() as i32);
        rest = &after_dot[digits..];
    }
    let tz_offset: i64 = match rest {
        "" | "Z" | "z" => 0,
        other if (other.starts_with('+') || other.starts_with('-')) && (other.len() == 6 || other.len() == 5) => {
            let sign = if other.starts_with('+') { 1 } else { -1 };
            let (hh, mm) = if other.len() == 6 && other.as_bytes()[3] == b':' {
                (&other[1..3], &other[4..6])
            } else if other.len() == 5 {
                (&other[1..3], &other[3..5])
            } else {
                bail!("Invalid timezone offset in date: {text}");
            };
            let tzh = parse_digits(hh).ok_or_else(|| format_err!("Invalid timezone hour"))?;
            let tzm = parse_digits(mm).ok_or_else(|| format_err!("Invalid timezone minute"))?;
            if !(0..=23).contains(&tzh) || !(0..=59).contains(&tzm) {
                bail!("Timezone offset out of range: {text}");
            }
            sign * (tzh * 3600 + tzm * 60)
        }
        _ => bail!("Invalid timezone suffix in date: {text}"),
    };
    let secs = base_days * 86_400 + hour * 3600 + minute * 60 + second - tz_offset;
    Ok(secs as f64 + frac)
}

fn effective_timestamp(mtime: f64, taken: Option<&str>) -> f64 {
    taken.and_then(|raw| parse_timestamp(raw, false).ok()).unwrap_or(mtime)
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub path: String,
    pub kind: FileKind,
    /// Fused rank score, for ordering only.
    pub score: f64,
    /// How far the best segment stands out for this query (`meaning`).
    pub z: Option<f64>,
    pub cosine: Option<f64>,
    /// 1-based rank among keyword matches.
    pub keyword_rank: Option<usize>,
    pub segment: SegmentKind,
    /// The segment the hit points at (its text is `Searcher::text_of_segment`).
    pub segment_id: i64,
    /// PDF page, or seconds into audio/video.
    pub loc: Option<f64>,
    pub loc_end: Option<f64>,
    pub excerpt: Option<String>,
    /// The file's modification date (seconds since 1970), and what indexing learned about it: "width", "height",
    /// "taken", "pages", "duration"… (see `indexer`).
    pub modified: f64,
    pub size: i64,
    pub info: Info,
    /// Code: the line to open at, in the stretch (`loc`…`loc_end`): where the name looked up is defined, or the first
    /// line with the query's words. None: the stretch's first line.
    pub focus: Option<f64>,
}


pub const WORD_WEIGHT: f64 = 2.0;
pub const CODE_WORD_WEIGHT: f64 = 1.0;

/// Bitset over all query patterns without a 64-term ceiling.
/// Keeps <= 64 patterns inline with zero heap allocation and spills to `Vec<u64>` for longer queries.
#[derive(Clone, Debug)]
enum PatternBits {
    Small(u64),
    Large(Vec<u64>),
}

impl PatternBits {
    fn new(pattern_count: usize) -> Self {
        if pattern_count <= 64 {
            Self::Small(0)
        } else {
            Self::Large(vec![0; pattern_count.div_ceil(64)])
        }
    }

    fn set(&mut self, bit: usize) {
        match self {
            Self::Small(mask) => *mask |= 1u64 << bit,
            Self::Large(words) => words[bit >> 6] |= 1u64 << (bit & 63),
        }
    }

    fn count_ones(&self) -> u32 {
        match self {
            Self::Small(mask) => mask.count_ones(),
            Self::Large(words) => words.iter().map(|w| w.count_ones()).sum(),
        }
    }

    fn union_count(&self, other: &Self) -> u32 {
        match (self, other) {
            (Self::Small(a), Self::Small(b)) => (a | b).count_ones(),
            (Self::Large(a), Self::Large(b)) => a.iter().zip(b).map(|(x, y)| (x | y).count_ones()).sum(),
            _ => unreachable!("PatternBits variants always match within one search"),
        }
    }
}

/// Packed per-row metadata bits:
/// - bits 0..1: `Modality as u8` (0..=3)
/// - bit 2: whether the row sets the modality z-scale (cleared on later passes of long files and tombstones)
/// - bit 3: tombstone flag (dead row excluded from scoring and scale until compacted)
const MODALITY_MASK: u8 = 0x03;
const SETS_SCALE_BIT: u8 = 0x04;
const TOMBSTONE_BIT: u8 = 0x08;
/// Compact the in-memory matrix in place once tombstoned rows exceed 20% of allocated rows.
const COMPACT_TOMBSTONE_NUM: usize = 1;
const COMPACT_TOMBSTONE_DEN: usize = 5;

fn row_meta_byte(
    file_kind: FileKind,
    is_big_pdf: bool,
    modality: Modality,
    kind: Option<&str>,
    place: i64,
    pdf_step: i64,
    doc_step: i64,
) -> u8 {
    let chunk = kind == Some(SegmentKind::Chunk.as_str());
    let later = if file_kind == FileKind::Pdf {
        !chunk && is_big_pdf && place > pdf_step
    } else {
        chunk && place > doc_step
    };
    (modality as u8) | if later { 0 } else { SETS_SCALE_BIT }
}

pub struct Searcher {
    pub store: Store,
    matrix: Option<VectorStorage>,
    /// Dense file index per vector row (indexes `file_ids` and `file_kinds`).
    row_file_idx: Vec<u32>,
    row_segment: Vec<i64>,
    /// Packed `modality | (sets_scale << 2) | (tombstone << 3)` per vector row.
    row_meta: Vec<u8>,
    /// Live `segment_id -> row` index for O(1) incremental tombstoning on edit/delete.
    row_by_segment: HashMap<i64, u32>,
    tombstones: usize,
    file_ids: Vec<i64>,
    file_kinds: Vec<FileKind>,
    file_paths: Vec<String>,
    file_timestamps: Vec<f64>,
    file_idx: HashMap<i64, u32>,
    big_pdfs: HashSet<i64>,
    /// Reusable scratch buffer for vector dot-product scores.
    scores_buf: Vec<f32>,
    /// SQLite `(PRAGMA data_version, total_changes)` when `file_*` and `matrix` were last loaded, so no-op
    /// `invalidate_if_changed()` / `reload()` calls skip re-scanning unchanged databases.
    files_version: Option<(i64, u64)>,
    vectors_version: Option<(i64, u64)>,
    /// Highest `vector_changes.seq` and `vector_reset_epoch` applied to the in-memory vector matrix.
    vectors_seq: i64,
    vectors_epoch: i64,
    full_reloads: usize,
    incremental_updates: usize,
    compactions: usize,
    pub vector_source: Option<String>,
    /// False after `release_vectors()` (or `load_vectors: false`): keyword search still works, and the next search with
    /// a query vector loads them again.
    pub vectors_loaded: bool,
    /// `(offset, deviation)` of the text modality from the last semantic search, for scoring federated text hits on
    /// this index's exact z-scale.
    pub last_text_scale: Option<(f64, f64)>,
}

#[derive(Clone, Copy)]
struct Best {
    z: f64,
    cosine: f64,
    row: usize,
}

#[derive(Clone, Copy)]
struct WordMatch {
    file: i64,
    segment: i64,
}

struct FileMeta {
    path: String,
    kind: FileKind,
    modified: f64,
    size: i64,
    info: Info,
}

struct SegmentMeta {
    kind: SegmentKind,
    loc: Option<f64>,
    loc_end: Option<f64>,
    excerpt: Option<String>,
}

struct SegmentMetaMap {
    /// `segment_id -> (file_id, is_name)` loaded from the covering `segments_meta` index.
    by_seg: HashMap<i64, (i64, bool)>,
    min_seg: i64,
    max_seg: i64,
}

struct SegmentFileMap {
    /// `segment_id -> file_id` loaded from the covering `segments_file` index.
    by_seg: HashMap<i64, i64>,
    min_seg: i64,
    max_seg: i64,
}

impl Searcher {
    /// With `load_vectors: false` only keyword search is ready; vectors load on the first meaning search. The app uses
    /// that to stay small while idle: 20k vectors are ~30 MB.
    pub fn new(store: Store, load_vectors: bool) -> Result<Self> {
        let mut searcher = Self {
            store,
            matrix: None,
            row_file_idx: Vec::new(),
            row_segment: Vec::new(),
            row_meta: Vec::new(),
            row_by_segment: HashMap::new(),
            tombstones: 0,
            file_ids: Vec::new(),
            file_kinds: Vec::new(),
            file_paths: Vec::new(),
            file_timestamps: Vec::new(),
            file_idx: HashMap::new(),
            big_pdfs: HashSet::new(),
            scores_buf: Vec::new(),
            files_version: None,
            vectors_version: None,
            vectors_seq: 0,
            vectors_epoch: 0,
            full_reloads: 0,
            incremental_updates: 0,
            compactions: 0,
            vector_source: None,
            vectors_loaded: false,
            last_text_scale: None,
        };
        if load_vectors {
            searcher.reload()?;
        } else {
            searcher.reload_files()?;
        }
        Ok(searcher)
    }

    pub fn vector_count(&self) -> usize {
        self.row_file_idx.len().saturating_sub(self.tombstones)
    }

    pub fn tombstone_count(&self) -> usize {
        self.tombstones
    }

    pub fn full_reload_count(&self) -> usize {
        self.full_reloads
    }

    pub fn incremental_update_count(&self) -> usize {
        self.incremental_updates
    }

    pub fn compaction_count(&self) -> usize {
        self.compactions
    }

    /// This is the code index's searcher: names are looked up as names.
    pub fn is_code(&self) -> bool {
        self.store.is_code()
    }

    fn db_version(&self) -> Result<(i64, u64)> {
        let data_version: i64 =
            self.store.db.prepare_cached("PRAGMA data_version")?.query_row([], |row| row.get(0))?;
        Ok((data_version, self.store.db.total_changes()))
    }

    fn with_read_snapshot<T>(&mut self, body: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let started = self.store.db.is_autocommit();
        if started {
            self.store.db.execute_batch("BEGIN DEFERRED")?;
        }
        let outcome = body(self);
        if started {
            let _ = self.store.db.execute_batch(if outcome.is_ok() { "COMMIT" } else { "ROLLBACK" });
        }
        outcome
    }

    fn vector_log_state(&self) -> Result<(i64, i64, i64)> {
        let floor: i64 = self
            .store
            .meta("vector_log_floor")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let epoch: i64 = self
            .store
            .meta("vector_reset_epoch")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let max_seq: i64 = self
            .store
            .db
            .prepare_cached("SELECT COALESCE(MAX(seq), 0) FROM vector_changes")?
            .query_row([], |row| row.get(0))?;
        Ok((floor, epoch, max_seq))
    }

    /// Refreshes files and vectors: applies incremental inserts/tombstones when vectors are already loaded, or does a
    /// full load from scratch when unloaded or after a full reset/log truncation.
    pub fn reload(&mut self) -> Result<()> {
        let version = self.db_version()?;
        if self.vectors_loaded {
            if self.vectors_version == Some(version) {
                return Ok(());
            }
            return self.sync_vectors();
        }
        self.full_reload()
    }

    fn full_reload(&mut self) -> Result<()> {
        self.with_read_snapshot(|s| s.full_reload_in_snapshot())
    }

    fn full_reload_in_snapshot(&mut self) -> Result<()> {
        self.release_vectors();
        self.reload_files_in_snapshot()?;
        let (floor, epoch, max_seq) = self.vector_log_state()?;
        // `COUNT(*)` without a BLOB predicate uses the covering `segments_file` index instead of scanning every
        // 1.5 KB vector row twice; subtracting the one `name` segment per file gives a tight capacity estimate.
        let total_segments: i64 =
            self.store.db.prepare_cached("SELECT COUNT(*) FROM segments")?.query_row([], |row| row.get(0))?;
        if total_segments > 0 {
            let est = (total_segments as usize).saturating_sub(self.file_ids.len());
            let mut matrix = VectorStorage::new(est);
            self.row_file_idx.reserve(est);
            self.row_segment.reserve(est);
            self.row_meta.reserve(est);
            self.row_by_segment.reserve(est);
            let steps = IndexOptions::default();
            let pdf_step = steps.pdf_step as i64;
            let doc_step = steps.doc_step as i64;
            // `reload_files_in_snapshot` already read `files` (kind and big-PDF status), so this scans `segments`
            // directly without a per-segment B-tree lookup on `files` or `json_extract` per row.
            let mut statement = self.store.db.prepare_cached(
                "SELECT id, file, modality, vec, kind, loc FROM segments WHERE vec IS NOT NULL ORDER BY id",
            )?;
            let mut cursor = statement.query([])?;
            let mut last_file_id: i64 = -1;
            let mut last_file_idx: u32 = 0;
            let mut last_big_pdf = false;
            while let Some(row) = cursor.next()? {
                let file_id: i64 = row.get(1)?;
                let (file_idx, is_big_pdf) = if file_id == last_file_id {
                    (last_file_idx, last_big_pdf)
                } else {
                    let Some(&idx) = self.file_idx.get(&file_id) else {
                        continue;
                    };
                    let big = self.file_kinds[idx as usize] == FileKind::Pdf && self.big_pdfs.contains(&file_id);
                    last_file_id = file_id;
                    last_file_idx = idx;
                    last_big_pdf = big;
                    (idx, big)
                };
                let blob = row.get_ref(3)?.as_blob()?;
                if blob.len() != DIMENSION * 2 {
                    continue;
                }
                let seg_id: i64 = row.get(0)?;
                let row_idx = self.row_file_idx.len() as u32;
                vectors::extend_halves_le(&mut matrix.halves, blob);
                self.row_segment.push(seg_id);
                self.row_file_idx.push(file_idx);
                self.row_by_segment.insert(seg_id, row_idx);
                let modality = Modality::parse(row.get_ref(2)?.as_str_or_null()?.unwrap_or(""));
                let kind = row.get_ref(4)?.as_str_or_null()?;
                let place = row.get::<_, Option<f64>>(5)?.map_or(0, |loc| loc as i64);
                self.row_meta.push(row_meta_byte(
                    self.file_kinds[file_idx as usize],
                    is_big_pdf,
                    modality,
                    kind,
                    place,
                    pdf_step,
                    doc_step,
                ));
            }
            drop(cursor);
            drop(statement);
            matrix.rows = self.row_file_idx.len();
            if matrix.rows > 0 {
                self.matrix = Some(matrix);
            }
        }
        let version = self.db_version()?;
        self.tombstones = 0;
        self.vectors_seq = max_seq.max(floor);
        self.vectors_epoch = epoch;
        self.vectors_loaded = true;
        self.vectors_version = Some(version);
        self.files_version = Some(version);
        self.full_reloads += 1;
        Ok(())
    }

    fn sync_vectors(&mut self) -> Result<()> {
        self.with_read_snapshot(|s| s.sync_vectors_in_snapshot())
    }

    fn sync_vectors_in_snapshot(&mut self) -> Result<()> {
        let (floor, epoch, max_seq_hint) = self.vector_log_state()?;
        let new_vector_source = self.store.meta("vector_source")?;
        if epoch != self.vectors_epoch
            || floor > self.vectors_seq
            || new_vector_source != self.vector_source
        {
            return self.full_reload_in_snapshot();
        }
        let mut max_seq = self.vectors_seq;
        let mut tombstone_candidates: HashSet<i64> = HashSet::new();
        let mut to_fetch: HashSet<i64> = HashSet::new();
        if max_seq_hint > self.vectors_seq {
            let mut stmt = self
                .store
                .db
                .prepare_cached("SELECT seq, segment_id, op FROM vector_changes WHERE seq > ? ORDER BY seq")?;
            let mut cursor = stmt.query([self.vectors_seq])?;
            while let Some(row) = cursor.next()? {
                let seq: i64 = row.get(0)?;
                let seg_id: i64 = row.get(1)?;
                let op: i64 = row.get(2)?;
                if seq > max_seq {
                    max_seq = seq;
                }
                tombstone_candidates.insert(seg_id);
                if op != 0 {
                    to_fetch.insert(seg_id);
                } else {
                    to_fetch.remove(&seg_id);
                }
            }
        }
        if tombstone_candidates.len() > self.row_file_idx.len().max(64) {
            return self.full_reload_in_snapshot();
        }

        let old_file_ids = std::mem::take(&mut self.file_ids);
        let old_file_kinds = std::mem::take(&mut self.file_kinds);
        let old_big_pdfs = std::mem::take(&mut self.big_pdfs);
        self.reload_files_in_snapshot()?;

        let mut remap: Vec<Option<u32>> = Vec::with_capacity(old_file_ids.len());
        let mut is_identity = true;
        let mut changed_file_meta: HashSet<u32> = HashSet::new();
        for (old_idx, &file_id) in old_file_ids.iter().enumerate() {
            match self.file_idx.get(&file_id).copied() {
                Some(new_idx) => {
                    if new_idx as usize != old_idx {
                        is_identity = false;
                    }
                    if self.file_kinds[new_idx as usize] != old_file_kinds[old_idx]
                        || self.big_pdfs.contains(&file_id) != old_big_pdfs.contains(&file_id)
                    {
                        changed_file_meta.insert(old_idx as u32);
                    }
                    remap.push(Some(new_idx));
                }
                None => {
                    is_identity = false;
                    remap.push(None);
                }
            }
        }

        // If any file whose kind or big-PDF status changed still owns a live vector row that isn't being replaced,
        // fall back to a full reload so `SETS_SCALE_BIT` remains exact.
        if !changed_file_meta.is_empty() {
            let needs_full = (0..self.row_file_idx.len()).any(|r| {
                (self.row_meta[r] & TOMBSTONE_BIT) == 0
                    && changed_file_meta.contains(&self.row_file_idx[r])
                    && !tombstone_candidates.contains(&self.row_segment[r])
            });
            if needs_full {
                return self.full_reload_in_snapshot();
            }
        }

        if !is_identity {
            for r in 0..self.row_file_idx.len() {
                if (self.row_meta[r] & TOMBSTONE_BIT) != 0 {
                    continue;
                }
                let old_fidx = self.row_file_idx[r] as usize;
                match remap.get(old_fidx).copied().flatten() {
                    Some(new_fidx) => self.row_file_idx[r] = new_fidx,
                    None => {
                        self.row_by_segment.remove(&self.row_segment[r]);
                        self.row_meta[r] = (self.row_meta[r] & !SETS_SCALE_BIT) | TOMBSTONE_BIT;
                        self.tombstones += 1;
                    }
                }
            }
        }

        for seg_id in &tombstone_candidates {
            if let Some(row) = self.row_by_segment.remove(seg_id) {
                let r = row as usize;
                if (self.row_meta[r] & TOMBSTONE_BIT) == 0 {
                    self.row_meta[r] = (self.row_meta[r] & !SETS_SCALE_BIT) | TOMBSTONE_BIT;
                    self.tombstones += 1;
                }
            }
        }

        if !to_fetch.is_empty() {
            const SQL_IN_CHUNK: usize = 500;
            let mut ids: Vec<i64> = to_fetch.into_iter().collect();
            ids.sort_unstable();
            let steps = IndexOptions::default();
            let pdf_step = steps.pdf_step as i64;
            let doc_step = steps.doc_step as i64;
            let mut matrix = self.matrix.take().unwrap_or_else(|| VectorStorage::new(ids.len()));
            self.row_file_idx.reserve(ids.len());
            self.row_segment.reserve(ids.len());
            self.row_meta.reserve(ids.len());
            self.row_by_segment.reserve(ids.len());
            for chunk in ids.chunks(SQL_IN_CHUNK) {
                let sql = format!(
                    "{} AND vec IS NOT NULL ORDER BY id",
                    sql_in_list("SELECT id, file, modality, vec, kind, loc FROM segments WHERE id IN (", chunk)
                );
                let mut stmt = self.store.db.prepare(&sql)?;
                let mut cursor = stmt.query([])?;
                while let Some(row) = cursor.next()? {
                    let file_id: i64 = row.get(1)?;
                    let Some(&file_idx) = self.file_idx.get(&file_id) else {
                        continue;
                    };
                    let blob = row.get_ref(3)?.as_blob()?;
                    if blob.len() != DIMENSION * 2 {
                        continue;
                    }
                    let seg_id: i64 = row.get(0)?;
                    let row_idx = self.row_file_idx.len() as u32;
                    vectors::extend_halves_le(&mut matrix.halves, blob);
                    self.row_segment.push(seg_id);
                    self.row_file_idx.push(file_idx);
                    self.row_by_segment.insert(seg_id, row_idx);
                    let file_kind = self.file_kinds[file_idx as usize];
                    let is_big_pdf = file_kind == FileKind::Pdf && self.big_pdfs.contains(&file_id);
                    let modality = Modality::parse(row.get_ref(2)?.as_str_or_null()?.unwrap_or(""));
                    let kind = row.get_ref(4)?.as_str_or_null()?;
                    let place = row.get::<_, Option<f64>>(5)?.map_or(0, |loc| loc as i64);
                    self.row_meta.push(row_meta_byte(
                        file_kind, is_big_pdf, modality, kind, place, pdf_step, doc_step,
                    ));
                }
            }
            matrix.rows = self.row_file_idx.len();
            if matrix.rows > 0 {
                self.matrix = Some(matrix);
            }
        }

        let total_rows = self.row_file_idx.len();
        if self.tombstones > 0
            && (self.tombstones == total_rows
                || self.tombstones * COMPACT_TOMBSTONE_DEN > total_rows * COMPACT_TOMBSTONE_NUM)
        {
            self.compact_vectors();
        }

        let version = self.db_version()?;
        self.vectors_seq = max_seq.max(floor);
        self.vectors_version = Some(version);
        self.files_version = Some(version);
        self.incremental_updates += 1;
        Ok(())
    }

    fn compact_vectors(&mut self) {
        let Some(mut matrix) = self.matrix.take() else {
            self.tombstones = 0;
            return;
        };
        let total = self.row_file_idx.len();
        let mut dst = 0usize;
        self.row_by_segment.clear();
        for src in 0..total {
            if (self.row_meta[src] & TOMBSTONE_BIT) != 0 {
                continue;
            }
            if dst != src {
                let s_off = src * DIMENSION;
                let d_off = dst * DIMENSION;
                matrix.halves.copy_within(s_off..s_off + DIMENSION, d_off);
                self.row_file_idx[dst] = self.row_file_idx[src];
                self.row_segment[dst] = self.row_segment[src];
                self.row_meta[dst] = self.row_meta[src];
            }
            self.row_by_segment.insert(self.row_segment[dst], dst as u32);
            dst += 1;
        }
        matrix.halves.truncate(dst * DIMENSION);
        self.row_file_idx.truncate(dst);
        self.row_segment.truncate(dst);
        self.row_meta.truncate(dst);
        matrix.rows = dst;
        self.tombstones = 0;
        if dst > 0 {
            if matrix.halves.capacity() > dst * DIMENSION * 2 {
                matrix.halves.shrink_to_fit();
            }
            self.matrix = Some(matrix);
        }
        self.compactions += 1;
    }

    /// Drops loaded vectors and refreshes file metadata; updated vectors load lazily on the next semantic search.
    pub fn invalidate(&mut self) -> Result<()> {
        self.release_vectors();
        self.reload_files()
    }

    /// Checks whether the SQLite database changed since the last refresh. When vectors are loaded, applies incremental
    /// inserts and tombstones in place instead of discarding and re-reading every embedding BLOB; when unloaded,
    /// refreshes only file metadata. Returns `true` when updates were applied.
    pub fn invalidate_if_changed(&mut self) -> Result<bool> {
        let version = self.db_version()?;
        if self.vectors_loaded {
            if self.vectors_version == Some(version) {
                return Ok(false);
            }
            self.sync_vectors()?;
            return Ok(true);
        }
        if self.files_version == Some(version) {
            return Ok(false);
        }
        self.reload_files()?;
        Ok(true)
    }

    /// Frees the vectors' memory; keyword search keeps working.
    pub fn release_vectors(&mut self) {
        self.matrix = None;
        self.row_file_idx = Vec::new();
        self.row_segment = Vec::new();
        self.row_meta = Vec::new();
        self.row_by_segment = HashMap::new();
        self.tombstones = 0;
        self.scores_buf = Vec::new();
        self.vectors_loaded = false;
        self.vectors_version = None;
        self.vectors_seq = 0;
        self.vectors_epoch = 0;
    }

    fn reload_files(&mut self) -> Result<()> {
        self.with_read_snapshot(|s| {
            s.reload_files_in_snapshot()?;
            s.files_version = Some(s.db_version()?);
            Ok(())
        })
    }

    fn reload_files_in_snapshot(&mut self) -> Result<()> {
        self.file_ids.clear();
        self.file_kinds.clear();
        self.file_paths.clear();
        self.file_timestamps.clear();
        self.file_idx.clear();
        self.big_pdfs.clear();
        let big_pdf_pages = IndexOptions::default().big_pdf_pages as i64;
        let mut statement = self.store.db.prepare_cached(
            "SELECT id, path, kind, mtime, \
             CASE WHEN kind = 'pdf' THEN CAST(json_extract(info, '$.pages') AS INTEGER) ELSE 0 END, \
             json_extract(info, '$.taken') \
             FROM files",
        )?;
        let mut cursor = statement.query([])?;
        while let Some(row) = cursor.next()? {
            let id: i64 = row.get(0)?;
            if let Some(kind) = FileKind::parse(row.get_ref(2)?.as_str()?) {
                let idx = self.file_ids.len() as u32;
                let path: String = row.get(1)?;
                let mtime: f64 = row.get(3)?;
                let taken = row.get_ref(5)?.as_str_or_null()?;
                self.file_ids.push(id);
                self.file_kinds.push(kind);
                self.file_paths.push(path);
                self.file_timestamps.push(effective_timestamp(mtime, taken));
                self.file_idx.insert(id, idx);
                if kind == FileKind::Pdf && row.get::<_, Option<i64>>(4)?.unwrap_or(0) > big_pdf_pages {
                    self.big_pdfs.insert(id);
                }
            }
        }
        drop(cursor);
        drop(statement);
        self.vector_source = self.store.meta("vector_source")?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search(&mut self, text: &str, query_vector: Option<&[f32]>, kinds: Option<&HashSet<FileKind>>,
                  limit: usize, z_gate: f64, word_weight: Option<f64>, prefix_last: bool) -> Result<Vec<SearchHit>> {
        let filter = SearchFilter { kinds, ..SearchFilter::default() };
        self.search_filtered(text, query_vector, &filter, limit, z_gate, word_weight, prefix_last)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered(&mut self, text: &str, query_vector: Option<&[f32]>, filter: &SearchFilter<'_>,
                           limit: usize, z_gate: f64, word_weight: Option<f64>, prefix_last: bool)
        -> Result<Vec<SearchHit>> {
        let is_code = self.is_code();
        let word_weight = word_weight.unwrap_or(if is_code { CODE_WORD_WEIGHT } else { WORD_WEIGHT });
        self.last_text_scale = None;
        if query_vector.is_some() && !filter.fts {
            if !self.vectors_loaded || self.vectors_version != Some(self.db_version()?) {
                self.reload()?;
            }
        } else if self.files_version != Some(self.db_version()?) {
            if self.vectors_loaded {
                self.sync_vectors()?;
            } else {
                self.reload_files()?;
            }
        }
        let allowed_mask: u8 = match filter.kinds {
            None => u8::MAX,
            Some(kinds) => kinds.iter().fold(0u8, |mask, &kind| mask | (1u8 << (kind as u8))),
        };
        let folder = filter.folder.map(|f| f.trim_end_matches('/')).filter(|f| !f.is_empty());
        let after = filter.after;
        let before = filter.before;
        let has_file_filter = allowed_mask != u8::MAX || folder.is_some() || after.is_some() || before.is_some();
        let per_file = filter.per_file.max(1);

        // Exact SQLite FTS5 mode (`--fts`): run the caller's FTS5 expression verbatim (phrases, AND/OR/NOT/NEAR)
        // over extracted document, PDF, code, and OCR text, honoring folder/kind/date filters and `per_file`.
        if filter.fts {
            return self.search_fts_raw(text, limit, per_file, allowed_mask, folder, after, before);
        }

        // Words first: FTS5 with Porter stemming over file names, folder names, OCR, page and document text. A name
        // from code ("quantize_row_q8_0_ref") is matched as one phrase, as it's written. Snippets are fetched later
        // only for the final hits that actually display them, avoiding snippet work across every FTS candidate row.
        let query_words = words_of(text);
        let terms = terms_from_words(&query_words);
        let identifier = if is_code { code::identifier(text) } else { None };
        let mut words: Vec<WordMatch> = Vec::new();
        let mut extra_word_segs: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut coverage: HashMap<i64, f64> = HashMap::new(); // best single-segment (+ filename) share of query words
        let mut file_to_word_slot: HashMap<i64, usize> = HashMap::new();
        let mut name_mask: Vec<PatternBits> = Vec::new();
        let mut seg_mask: HashMap<i64, (u32, PatternBits)> = HashMap::new();
        let patterns = match &identifier {
            Some(identifier) => vec![code::phrase(identifier)],
            None => patterns(&terms, prefix_last),
        };
        let multi_pattern = patterns.len() >= 2;
        let pattern_count = patterns.len();
        let pattern_denom = pattern_count as f64;
        let fts_expr = if patterns.is_empty() { String::new() } else { patterns.join(" OR ") };
        if !patterns.is_empty() {
            let allowed_files = if has_file_filter {
                Some(self.allowed_file_ids(allowed_mask, folder, after, before))
            } else {
                None
            };
            if allowed_files.as_ref().is_none_or(|ids| !ids.is_empty()) {
                let mut seen = HashSet::with_capacity(128);
                let mut record_match = |file: i64, seg_id: i64| {
                    if seen.insert(file) {
                        words.push(WordMatch { file, segment: seg_id });
                    } else if per_file > 1 {
                        let extras = extra_word_segs.entry(file).or_default();
                        if extras.len() < per_file && !extras.contains(&seg_id) {
                            extras.push(seg_id);
                        }
                    }
                };
                // Resolve segment -> file via the covering `segments_meta` index whenever filtering to a subset or
                // handling many FTS rows, avoiding per-row probes into `segments` (which hold 1.5 KB vector blobs)
                // without imposing any pre-filter or pre-coverage row cap.
                let mut loaded_meta: Option<HashMap<i64, (i64, bool)>> = None;
                let selective_filter = allowed_files
                    .as_ref()
                    .is_some_and(|ids| ids.len().saturating_mul(2) <= self.file_ids.len());
                if selective_filter {
                    let meta = self.load_segment_meta_map(allowed_files.as_deref())?;
                    if !meta.by_seg.is_empty() {
                        let mut statement = self.store.db.prepare_cached(
                            "SELECT rowid FROM fts WHERE fts MATCH ? ORDER BY bm25(fts, 3.0, 1.0)",
                        )?;
                        let mut cursor = statement.query([&fts_expr])?;
                        while let Some(row) = cursor.next()? {
                            let seg_id: i64 = row.get(0)?;
                            if seg_id < meta.min_seg || seg_id > meta.max_seg {
                                continue;
                            }
                            if let Some(&(file, _)) = meta.by_seg.get(&seg_id) {
                                record_match(file, seg_id);
                            }
                        }
                    }
                    loaded_meta = Some(meta.by_seg);
                } else {
                    let mut fts_seg_ids: Vec<i64> = Vec::new();
                    {
                        let mut statement = self.store.db.prepare_cached(
                            "SELECT rowid FROM fts WHERE fts MATCH ? ORDER BY bm25(fts, 3.0, 1.0)",
                        )?;
                        let mut cursor = statement.query([&fts_expr])?;
                        while let Some(row) = cursor.next()? {
                            fts_seg_ids.push(row.get(0)?);
                        }
                    }
                    // For a small FTS result set, point lookups on `segments(id)` avoid scanning the whole index;
                    // above 256 rows, one covering-index scan of `segments_meta` avoids touching vector pages.
                    if fts_seg_ids.len() <= 256 {
                        let mut file_stmt = self.store.db.prepare_cached("SELECT file FROM segments WHERE id = ?")?;
                        for seg_id in fts_seg_ids {
                            let Some(file): Option<i64> = file_stmt.query_row([seg_id], |r| r.get(0)).optional()?
                            else {
                                continue;
                            };
                            if self.file_id_allowed(file, has_file_filter, allowed_mask, folder, after, before) {
                                record_match(file, seg_id);
                            }
                        }
                    } else {
                        let meta = self.load_segment_meta_map(None)?;
                        for seg_id in fts_seg_ids {
                            let Some(&(file, _)) = meta.by_seg.get(&seg_id) else {
                                continue;
                            };
                            if self.file_id_allowed(file, has_file_filter, allowed_mask, folder, after, before) {
                                record_match(file, seg_id);
                            }
                        }
                        loaded_meta = Some(meta.by_seg);
                    }
                }
                if !words.is_empty() {
                    if !multi_pattern {
                        coverage.reserve(words.len());
                        for word in &words {
                            coverage.insert(word.file, 1.0);
                        }
                    } else {
                        // Measure word coverage per segment (plus the file's own filename/folder `name` segment) via
                        // the covering `segments_meta` index so a 250-page book with one query word on page 3 and
                        // another on page 211 does not claim full coverage.
                        file_to_word_slot.reserve(words.len());
                        let mut word_file_ids = Vec::with_capacity(words.len());
                        for (i, word) in words.iter().enumerate() {
                            file_to_word_slot.insert(word.file, i);
                            word_file_ids.push(word.file);
                        }
                        let mut seg_to_slot: HashMap<i64, (u32, bool)> = HashMap::with_capacity(words.len() * 8);
                        let mut min_seg = i64::MAX;
                        let mut max_seg = i64::MIN;
                        let seg_meta = match loaded_meta {
                            Some(map) => map,
                            None => self.load_segment_meta_map(Some(&word_file_ids))?.by_seg,
                        };
                        for (seg_id, (file_id, is_name)) in seg_meta {
                            if let Some(&slot) = file_to_word_slot.get(&file_id) {
                                seg_to_slot.insert(seg_id, (slot as u32, is_name));
                                min_seg = min_seg.min(seg_id);
                                max_seg = max_seg.max(seg_id);
                            }
                        }
                        name_mask.resize(words.len(), PatternBits::new(pattern_count));
                        if !seg_to_slot.is_empty() {
                            let mut fts_stmt = self.store.db.prepare_cached("SELECT rowid FROM fts WHERE fts MATCH ?")?;
                            for (pat_idx, pattern) in patterns.iter().enumerate() {
                                let mut rows = fts_stmt.query([pattern])?;
                                while let Some(row) = rows.next()? {
                                    let seg_id: i64 = row.get(0)?;
                                    if seg_id < min_seg || seg_id > max_seg {
                                        continue;
                                    }
                                    if let Some(&(slot, is_name)) = seg_to_slot.get(&seg_id) {
                                        if is_name {
                                            name_mask[slot as usize].set(pat_idx);
                                        } else {
                                            seg_mask
                                                .entry(seg_id)
                                                .or_insert_with(|| (slot, PatternBits::new(pattern_count)))
                                                .1
                                                .set(pat_idx);
                                        }
                                    }
                                }
                            }
                        }
                        let mut best_key: Vec<(u32, bool, std::cmp::Reverse<i64>)> = words
                            .iter()
                            .enumerate()
                            .map(|(s, w)| (name_mask[s].count_ones(), true, std::cmp::Reverse(w.segment)))
                            .collect();
                        let mut best_seg: Vec<i64> = words.iter().map(|w| w.segment).collect();
                        for (&seg_id, (slot, mask)) in &seg_mask {
                            let s = *slot as usize;
                            let hits = mask.union_count(&name_mask[s]);
                            let key = (hits, seg_id == words[s].segment, std::cmp::Reverse(seg_id));
                            if key > best_key[s] {
                                best_key[s] = key;
                                best_seg[s] = seg_id;
                            }
                        }
                        coverage.reserve(words.len());
                        for (slot, word) in words.iter_mut().enumerate() {
                            word.segment = best_seg[slot];
                            if best_key[slot].0 > 0 {
                                coverage.insert(word.file, f64::from(best_key[slot].0) / pattern_denom);
                            }
                        }
                    }
                }
            }
        }

        // Meaning: score every vector on this query's scale (`meaning`), keep each file's best segment.
        // Only files reaching `z_gate` or matched by keywords can enter `candidates`, so rows below a conservative
        // per-modality threshold for non-keyword files are skipped with one float compare and zero hashing.
        let mut best: HashMap<i64, Best> = HashMap::new();
        let mut extra_best: HashMap<i64, Vec<Best>> = HashMap::new();
        let mut best_kw_meaning: HashMap<i64, Best> = HashMap::new();
        if let (Some(query), Some(matrix)) = (query_vector, &self.matrix) {
            if query.len() == DIMENSION && self.vector_count() > 0 {
                matrix.score_into(query, &mut self.scores_buf);
                let scores = &self.scores_buf;
                let (offsets, deviations) = meaning_scale_meta(scores, &self.row_meta);
                self.last_text_scale = Some((offsets[Modality::Text as usize], deviations[Modality::Text as usize]));
                let inv_deviations = [
                    1.0 / deviations[0],
                    1.0 / deviations[1],
                    1.0 / deviations[2],
                    1.0 / deviations[3],
                ];
                let gate_f32 = if z_gate.is_finite() {
                    [
                        (offsets[0] + z_gate * deviations[0] - 1e-4) as f32,
                        (offsets[1] + z_gate * deviations[1] - 1e-4) as f32,
                        (offsets[2] + z_gate * deviations[2] - 1e-4) as f32,
                        (offsets[3] + z_gate * deviations[3] - 1e-4) as f32,
                    ]
                } else {
                    [f32::NEG_INFINITY; 4]
                };
                let mut word_bits: Vec<u64> = Vec::new();
                if !words.is_empty() {
                    word_bits.resize(self.file_ids.len().div_ceil(64), 0);
                    for word in &words {
                        if let Some(&idx) = self.file_idx.get(&word.file) {
                            word_bits[(idx as usize) >> 6] |= 1u64 << (idx & 63);
                        }
                    }
                }
                let has_words = !word_bits.is_empty();
                let file_ids = &self.file_ids;
                let file_kinds = &self.file_kinds;
                let file_paths = &self.file_paths;
                let file_timestamps = &self.file_timestamps;
                for (row, &score) in scores.iter().enumerate() {
                    let meta = self.row_meta[row];
                    if (meta & TOMBSTONE_BIT) != 0 {
                        continue;
                    }
                    let m = (meta & MODALITY_MASK) as usize;
                    let fidx = self.row_file_idx[row] as usize;
                    let is_word_file = has_words && (word_bits[fidx >> 6] & (1u64 << (fidx & 63))) != 0;
                    if score < gate_f32[m] && !is_word_file {
                        continue;
                    }
                    if has_file_filter
                        && !file_matches(
                            fidx,
                            allowed_mask,
                            folder,
                            after,
                            before,
                            file_kinds,
                            file_paths,
                            file_timestamps,
                        )
                    {
                        continue;
                    }
                    let z = (f64::from(score) - offsets[m]) * inv_deviations[m];
                    let file = file_ids[fidx];
                    let candidate = Best { z, cosine: f64::from(score), row };
                    best.entry(file)
                        .and_modify(|entry| {
                            if z > entry.z {
                                *entry = candidate;
                            }
                        })
                        .or_insert(candidate);
                    if per_file > 1 && z >= z_gate {
                        let list = extra_best.entry(file).or_default();
                        list.push(candidate);
                    }
                    if multi_pattern && is_word_file {
                        if let Some(&slot) = file_to_word_slot.get(&file) {
                            if self.row_segment[row] == words[slot].segment {
                                best_kw_meaning.insert(file, candidate);
                            }
                        }
                    }
                }
            }
        }

        // A file qualifies by standing out in meaning, or by containing at least half of the query's words.
        // Score: meaning z + a bonus that grows with segment-local word coverage (+ filename), + 2 for the kind the
        // query asks for. One common word can't beat a strong meaning match; all the words of an exact lookup do.
        let lookup = is_lookup(&terms) || identifier.is_some();
        let (meaning_weight, words_weight) = if lookup { (0.5, word_weight * 2.0) } else { (1.0, word_weight) };
        let hinted = kind_hints_from_words(&query_words);
        let mut candidates: HashSet<i64> =
            best.iter().filter(|(_, best)| best.z >= z_gate).map(|(file, _)| *file).collect();
        for (file, share) in &coverage {
            if *share >= 0.5 {
                candidates.insert(*file);
            }
        }
        let mut prefer_word_seg: HashSet<i64> = HashSet::new();
        let mut scored: Vec<(i64, f64)> = candidates
            .into_iter()
            .map(|file| {
                let kind = self.file_idx.get(&file).map(|&idx| self.file_kinds[idx as usize]);
                let single_picture = matches!(kind, Some(FileKind::Image | FileKind::Screenshot));
                let file_cov = coverage.get(&file).copied().unwrap_or(0.0);
                let sem = best.get(&file).copied();
                let mut score = if multi_pattern && !single_picture {
                    let local_cov = sem
                        .and_then(|s| {
                            let slot = *file_to_word_slot.get(&file)?;
                            let seg_id = self.row_segment[s.row];
                            let hits = match seg_mask.get(&seg_id) {
                                Some((_, smask)) => smask.union_count(&name_mask[slot]),
                                None => name_mask[slot].count_ones(),
                            };
                            Some(f64::from(hits) / pattern_denom)
                        })
                        .unwrap_or(0.0);
                    let meaning_score = sem.map_or(0.0, |s| meaning_weight * s.z.max(0.0))
                        + words_weight * local_cov.powf(1.5);
                    if file_cov >= 0.5 {
                        let kw_z = best_kw_meaning.get(&file).map_or(0.0, |s| s.z).max(0.0);
                        let kw_score = meaning_weight * kw_z + words_weight * file_cov.powf(1.5);
                        if kw_score > meaning_score {
                            prefer_word_seg.insert(file);
                            kw_score
                        } else {
                            meaning_score
                        }
                    } else {
                        meaning_score
                    }
                } else {
                    let z = sem.map_or(0.0, |s| s.z).max(0.0);
                    meaning_weight * z + words_weight * file_cov.powf(1.5)
                };
                if !hinted.is_empty() && kind.is_some_and(|k| hinted.contains(&k)) {
                    score += 2.0;
                }
                (file, score)
            })
            .collect();
        let compare = |a: &(i64, f64), b: &(i64, f64)| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0));
        if limit < scored.len() {
            scored.select_nth_unstable_by(limit, compare);
            scored.truncate(limit);
        }
        scored.sort_unstable_by(compare);

        let mut word_rank: HashMap<i64, (usize, WordMatch)> = HashMap::with_capacity(words.len());
        for (offset, word) in words.iter().enumerate() {
            word_rank.entry(word.file).or_insert((offset + 1, *word));
        }
        let mut hits = Vec::with_capacity(scored.len().min(limit));
        for (file, score) in scored.into_iter().take(limit) {
            let rank = hits.len();
            let semantic = if prefer_word_seg.contains(&file) {
                best_kw_meaning.get(&file).copied().or_else(|| best.get(&file).copied())
            } else {
                best.get(&file).copied()
            };
            let keyword = word_rank.get(&file);
            // Point at the best meaning segment if it stands out (unless the keyword segment outscored it); else
            // at the segment the words matched.
            let use_meaning = !prefer_word_seg.contains(&file)
                && semantic.is_some_and(|semantic| semantic.z >= z_gate || keyword.is_none());
            let segment = if use_meaning {
                semantic.map(|semantic| self.row_segment[semantic.row])
            } else {
                keyword.map(|(_, word)| word.segment)
            };
            let Some(mut segment_id) = segment else { continue };
            let mut focus = None;
            if is_code {
                // Where a name is defined is looked for in the first 10 results only: a name used all over a big repo
                // (ggml_tensor) is in hundreds of stretches of every file that has it.
                let words_here = keyword.is_some_and(|(_, word)| word.segment == segment_id) || identifier.is_some();
                (segment_id, focus) = self.code_place(file, segment_id,
                    if rank < 10 { identifier.as_deref() } else { None }, text, &terms, words_here)?;
            }
            let Some(FileMeta { path, kind, modified, size, info }) = self.fetch_file_meta(file)? else {
                continue;
            };
            let Some(SegmentMeta { kind: segment_kind, loc, loc_end, excerpt: stored_excerpt }) =
                self.fetch_segment_meta(segment_id)?
            else {
                continue;
            };
            // Quote the matched words only when they come from the segment we point at, so a PDF hit on page 5 never
            // shows page 2's words. A segment with no place and no text of its own (a screenshot's image vector) can
            // borrow them from its file's OCR text, which describes the same picture.
            let mut snippet = if let Some((_, matched)) = keyword.filter(|(_, word)| word.segment == segment_id) {
                self.keyword_snippet(&fts_expr, matched.segment, &terms)?
            } else {
                None
            };
            if snippet.is_none() && stored_excerpt.is_none() && loc.is_none() {
                if let Some((_, matched)) = keyword.filter(|(_, word)| word.segment != segment_id) {
                    let matched_kind: Option<String> = self
                        .store
                        .db
                        .prepare_cached("SELECT kind FROM segments WHERE id = ?")?
                        .query_row([matched.segment], |row| row.get(0))
                        .optional()?;
                    if matched_kind.as_deref() != Some(SegmentKind::Name.as_str()) {
                        snippet = self.keyword_snippet(&fts_expr, matched.segment, &terms)?;
                    }
                }
            }
            hits.push(SearchHit {
                path: path.clone(),
                kind,
                score,
                z: semantic.map(|semantic| semantic.z),
                cosine: semantic.map(|semantic| semantic.cosine),
                keyword_rank: keyword.map(|(rank, _)| *rank),
                segment: segment_kind,
                segment_id,
                loc,
                loc_end,
                excerpt: snippet.or(stored_excerpt),
                modified,
                size,
                info: info.clone(),
                focus,
            });
            if per_file > 1 && hits.len() < limit {
                let mut used_segs = HashSet::from([segment_id]);
                let mut candidates_extra: Vec<(i64, Option<Best>, bool)> = Vec::new();
                if let Some(mut sem_list) = extra_best.remove(&file) {
                    sem_list.sort_by(|a, b| b.z.total_cmp(&a.z));
                    for item in sem_list {
                        let sid = self.row_segment[item.row];
                        if used_segs.insert(sid) {
                            candidates_extra.push((sid, Some(item), false));
                        }
                    }
                }
                if let Some(word_segs) = extra_word_segs.remove(&file) {
                    for sid in word_segs {
                        if used_segs.insert(sid) {
                            candidates_extra.push((sid, None, true));
                        }
                    }
                }
                for (extra_sid, extra_sem, from_kw) in candidates_extra.into_iter().take(per_file - 1) {
                    if hits.len() >= limit {
                        break;
                    }
                    let Some(SegmentMeta { kind: extra_kind, loc: extra_loc, loc_end: extra_end, excerpt: extra_stored }) =
                        self.fetch_segment_meta(extra_sid)?
                    else {
                        continue;
                    };
                    if extra_kind == SegmentKind::Name {
                        continue;
                    }
                    let extra_snippet = if from_kw || !fts_expr.is_empty() {
                        self.keyword_snippet(&fts_expr, extra_sid, &terms)?
                    } else {
                        None
                    };
                    let extra_score = extra_sem.map_or(score * 0.9, |s| meaning_weight * s.z.max(0.0));
                    hits.push(SearchHit {
                        path: path.clone(),
                        kind,
                        score: extra_score,
                        z: extra_sem.map(|s| s.z),
                        cosine: extra_sem.map(|s| s.cosine),
                        keyword_rank: from_kw.then(|| keyword.map(|(r, _)| *r)).flatten(),
                        segment: extra_kind,
                        segment_id: extra_sid,
                        loc: extra_loc,
                        loc_end: extra_end,
                        excerpt: extra_snippet.or(extra_stored),
                        modified,
                        size,
                        info: info.clone(),
                        focus: None,
                    });
                }
            }
            if hits.len() >= limit {
                break;
            }
        }
        Ok(hits)
    }

    #[allow(clippy::too_many_arguments)]
    fn file_id_allowed(
        &self,
        file: i64,
        has_file_filter: bool,
        allowed_mask: u8,
        folder: Option<&str>,
        after: Option<f64>,
        before: Option<f64>,
    ) -> bool {
        !has_file_filter
            || self.file_idx.get(&file).is_some_and(|&idx| {
                file_matches(
                    idx as usize,
                    allowed_mask,
                    folder,
                    after,
                    before,
                    &self.file_kinds,
                    &self.file_paths,
                    &self.file_timestamps,
                )
            })
    }

    fn allowed_file_ids(
        &self,
        allowed_mask: u8,
        folder: Option<&str>,
        after: Option<f64>,
        before: Option<f64>,
    ) -> Vec<i64> {
        (0..self.file_ids.len())
            .filter(|&idx| {
                file_matches(
                    idx,
                    allowed_mask,
                    folder,
                    after,
                    before,
                    &self.file_kinds,
                    &self.file_paths,
                    &self.file_timestamps,
                )
            })
            .map(|idx| self.file_ids[idx])
            .collect()
    }

    /// Loads `seg_id -> (file_id, is_name)` using the covering `segments_meta` index (no vector BLOB reads).
    fn load_segment_meta_map(&self, files: Option<&[i64]>) -> Result<SegmentMetaMap> {
        // Chunk `IN (...)` clauses to stay well below SQLite's SQL length limit while returning all matching rows.
        const SQL_IN_CHUNK: usize = 500;
        let mut by_seg: HashMap<i64, (i64, bool)> = HashMap::new();
        let mut min_seg = i64::MAX;
        let mut max_seg = i64::MIN;
        match files {
            Some(file_ids) => {
                for chunk in file_ids.chunks(SQL_IN_CHUNK) {
                    let sql = sql_in_list("SELECT id, file, kind FROM segments WHERE file IN (", chunk);
                    let mut stmt = self.store.db.prepare(&sql)?;
                    let mut rows = stmt.query([])?;
                    while let Some(row) = rows.next()? {
                        let seg_id: i64 = row.get(0)?;
                        let file_id: i64 = row.get(1)?;
                        let is_name = row.get_ref(2)?.as_str_or_null()? == Some("name");
                        by_seg.insert(seg_id, (file_id, is_name));
                        min_seg = min_seg.min(seg_id);
                        max_seg = max_seg.max(seg_id);
                    }
                }
            }
            None => {
                let mut stmt = self.store.db.prepare_cached("SELECT id, file, kind FROM segments")?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    let seg_id: i64 = row.get(0)?;
                    let file_id: i64 = row.get(1)?;
                    let is_name = row.get_ref(2)?.as_str_or_null()? == Some("name");
                    by_seg.insert(seg_id, (file_id, is_name));
                    min_seg = min_seg.min(seg_id);
                    max_seg = max_seg.max(seg_id);
                }
            }
        }
        Ok(SegmentMetaMap { by_seg, min_seg, max_seg })
    }

    /// Loads `seg_id -> file_id` for `file_ids` using the covering `segments_file` index (no vector BLOB reads).
    fn load_segment_file_map(&self, file_ids: &[i64]) -> Result<SegmentFileMap> {
        const SQL_IN_CHUNK: usize = 500;
        let mut by_seg: HashMap<i64, i64> = HashMap::new();
        let mut min_seg = i64::MAX;
        let mut max_seg = i64::MIN;
        for chunk in file_ids.chunks(SQL_IN_CHUNK) {
            let sql = sql_in_list("SELECT id, file FROM segments WHERE file IN (", chunk);
            let mut stmt = self.store.db.prepare(&sql)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let seg_id: i64 = row.get(0)?;
                let file_id: i64 = row.get(1)?;
                by_seg.insert(seg_id, file_id);
                min_seg = min_seg.min(seg_id);
                max_seg = max_seg.max(seg_id);
            }
        }
        Ok(SegmentFileMap { by_seg, min_seg, max_seg })
    }

    /// Raw SQLite FTS5 query mode (`--fts`): runs `fts MATCH ?` directly without natural-language rewriting,
    /// supporting exact phrases, `AND`/`OR`/`NOT`, `NEAR(...)`, and column prefixes over extracted text/OCR.
    #[allow(clippy::too_many_arguments)]
    fn search_fts_raw(
        &self,
        fts_query_text: &str,
        limit: usize,
        per_file: usize,
        allowed_mask: u8,
        folder: Option<&str>,
        after: Option<f64>,
        before: Option<f64>,
    ) -> Result<Vec<SearchHit>> {
        let query = fts_query_text.trim();
        if query.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let has_file_filter = allowed_mask != u8::MAX || folder.is_some() || after.is_some() || before.is_some();
        let allowed_files = if has_file_filter {
            Some(self.allowed_file_ids(allowed_mask, folder, after, before))
        } else {
            None
        };
        if allowed_files.as_ref().is_some_and(Vec::is_empty) {
            // Still parse the FTS5 expression so invalid syntax fails consistently even when no files match filters.
            let mut check = self.store.db.prepare_cached("SELECT rowid FROM fts WHERE fts MATCH ? LIMIT 1")?;
            let mut rows = check
                .query([query])
                .map_err(|err| format_err!("Invalid FTS5 query: {err}"))?;
            let _ = rows
                .next()
                .map_err(|err| format_err!("Invalid FTS5 query: {err}"))?;
            return Ok(Vec::new());
        }
        let selective_filter = allowed_files
            .as_ref()
            .is_some_and(|ids| ids.len().saturating_mul(2) <= self.file_ids.len());
        let preloaded = if selective_filter {
            Some(self.load_segment_file_map(allowed_files.as_deref().unwrap())?)
        } else {
            None
        };
        // Stream FTS5 matches in BM25 order with no pre-filter LIMIT so filtered and deduplicated queries never
        // drop matching files behind high-volume matches outside the filter or inside one large document.
        let mut statement = self.store.db.prepare_cached(
            "SELECT rowid, bm25(fts, 3.0, 1.0) AS r FROM fts WHERE fts MATCH ? ORDER BY r",
        )?;
        let mut file_stmt = self.store.db.prepare_cached("SELECT file FROM segments WHERE id = ?")?;
        let mut rows = statement
            .query([query])
            .map_err(|err| format_err!("Invalid FTS5 query: {err}"))?;
        let mut selected: Vec<(i64, i64, f64)> = Vec::new();
        let mut seen_per_file: HashMap<i64, usize> = HashMap::new();
        while let Some(row) = rows
            .next()
            .map_err(|err| format_err!("Invalid FTS5 query: {err}"))?
        {
            let segment_id: i64 = row.get(0)?;
            let bm25_rank: f64 = row.get(1)?;
            let file = if let Some(pre) = &preloaded {
                if segment_id < pre.min_seg || segment_id > pre.max_seg {
                    continue;
                }
                let Some(&file) = pre.by_seg.get(&segment_id) else {
                    continue;
                };
                file
            } else {
                let Some(file): Option<i64> = file_stmt.query_row([segment_id], |r| r.get(0)).optional()? else {
                    continue;
                };
                if !self.file_id_allowed(file, has_file_filter, allowed_mask, folder, after, before) {
                    continue;
                }
                file
            };
            let count = seen_per_file.entry(file).or_insert(0);
            if *count >= per_file {
                continue;
            }
            *count += 1;
            selected.push((file, segment_id, (-bm25_rank).max(0.001)));
            if selected.len() >= limit {
                break;
            }
        }
        drop(rows);
        drop(statement);
        drop(file_stmt);

        let is_code = self.is_code();
        let terms = terms(query);
        let mut hits = Vec::with_capacity(selected.len());
        for (rank, (file, segment_id, score)) in selected.into_iter().enumerate() {
            let Some(FileMeta { path, kind, modified, size, info }) = self.fetch_file_meta(file)? else {
                continue;
            };
            let Some(SegmentMeta { kind: segment_kind, loc, loc_end, excerpt: stored_excerpt }) =
                self.fetch_segment_meta(segment_id)?
            else {
                continue;
            };
            let snippet = self.fts_snippet(query, segment_id)?;
            let focus = if is_code {
                self.text_of_segment(segment_id)?
                    .and_then(|body| code::first_line(&terms, &body, loc.unwrap_or(1.0) as usize))
                    .map(|line| line as f64)
            } else {
                None
            };
            hits.push(SearchHit {
                path,
                kind,
                score,
                z: None,
                cosine: None,
                keyword_rank: Some(rank + 1),
                segment: segment_kind,
                segment_id,
                loc,
                loc_end,
                excerpt: snippet.or(stored_excerpt),
                modified,
                size,
                info,
                focus,
            });
        }
        Ok(hits)
    }

    fn fetch_file_meta(&self, file_id: i64) -> Result<Option<FileMeta>> {
        Ok(self
            .store
            .db
            .prepare_cached("SELECT path, kind, mtime, size, info FROM files WHERE id = ?")?
            .query_row([file_id], |row| {
                Ok(FileMeta {
                    path: row.get(0)?,
                    kind: FileKind::parse(row.get_ref(1)?.as_str()?).unwrap_or(FileKind::Doc),
                    modified: row.get(2)?,
                    size: row.get(3)?,
                    info: row.get_ref(4)?.as_str_or_null()?.and_then(store::parse_info).unwrap_or_default(),
                })
            })
            .optional()?)
    }

    fn fetch_segment_meta(&self, segment_id: i64) -> Result<Option<SegmentMeta>> {
        Ok(self
            .store
            .db
            .prepare_cached("SELECT kind, loc, loc_end, excerpt FROM segments WHERE id = ?")?
            .query_row([segment_id], |row| {
                Ok(SegmentMeta {
                    kind: SegmentKind::parse(row.get_ref(0)?.as_str()?).unwrap_or(SegmentKind::Name),
                    loc: row.get(1)?,
                    loc_end: row.get(2)?,
                    excerpt: row.get(3)?,
                })
            })
            .optional()?)
    }

    /// Snippet for raw FTS5 queries: prefers body column highlights, then filename column highlights.
    fn fts_snippet(&self, fts_expr: &str, segment_id: i64) -> Result<Option<String>> {
        let row: Option<(Option<String>, Option<String>)> = self
            .store
            .db
            .prepare_cached(
                "SELECT snippet(fts, 1, '«', '»', '…', 16), snippet(fts, 0, '«', '»', '…', 16) \
                 FROM fts WHERE fts MATCH ? AND fts.rowid = ?",
            )?
            .query_row(params![fts_expr, segment_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((body_snip, name_snip)) = row else {
            return Ok(None);
        };
        let picked = body_snip
            .filter(|s| s.contains('«'))
            .or_else(|| name_snip.filter(|s| s.contains('«')));
        Ok(picked.map(|s| text::excerpt(&s, 400)))
    }

    /// Snippet for one matched segment, using the text as written when normalization changed it.
    fn keyword_snippet(&self, fts_expr: &str, segment_id: i64, terms: &[String]) -> Result<Option<String>> {
        if fts_expr.is_empty() {
            return Ok(None);
        }
        let row: Option<(Option<String>, Option<String>)> = self
            .store
            .db
            .prepare_cached(
                "SELECT snippet(fts, 1, '«', '»', '…', 12), fts.original FROM fts WHERE fts MATCH ? AND fts.rowid = ?",
            )?
            .query_row(params![fts_expr, segment_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((sql_snippet, original)) = row else {
            return Ok(None);
        };
        let snippet = original
            .and_then(|original| text::snippet(&original, terms, 12))
            .or(sql_snippet);
        Ok(snippet.filter(|s| s.contains('«')).map(|s| text::excerpt(&s, 400)))
    }

    /// Code: the stretch to point at, and the line in it to open at. A name looked up points at the stretch that
    /// defines it, when one does (not the ones that call it). Otherwise the line is the first with the query's words,
    /// when they matched in this stretch; a match by meaning alone opens at the stretch's first line.
    fn code_place(&self, file: i64, segment: i64, identifier: Option<&[String]>, query: &str, terms: &[String],
                  words_here: bool) -> Result<(i64, Option<f64>)> {
        let name = query.trim().replace("()", "");
        if let Some(identifier) = identifier {
            let mut best: Option<(i64, usize, u8)> = None;
            let mut statement = self.store.db.prepare_cached(
                "SELECT s.id, s.loc, coalesce(fts.original, fts.body) FROM fts JOIN segments s ON s.id = fts.rowid \
                 WHERE fts MATCH ? AND s.file = ? ORDER BY s.loc",
            )?;
            let mut cursor = statement.query(params![code::phrase(identifier), file])?;
            while let Some(row) = cursor.next()? {
                if best.map_or(0, |best| best.2) >= 2 {
                    break;
                }
                let Some(text) = row.get::<_, Option<String>>(2)? else { continue };
                let first = row.get::<_, Option<f64>>(1)?.unwrap_or(0.0) as usize;
                if let Some((line, strength)) = code::definition(&name, &text, first) {
                    if strength > best.map_or(0, |best| best.2) {
                        best = Some((row.get(0)?, line, strength));
                    }
                }
            }
            if let Some((segment, line, _)) = best {
                return Ok((segment, Some(line as f64)));
            }
        }
        if !(words_here || identifier.is_some()) {
            return Ok((segment, None));
        }
        let Some(text) = self.text_of_segment(segment)? else { return Ok((segment, None)) };
        let first: Option<f64> = self
            .store
            .db
            .prepare_cached("SELECT loc FROM segments WHERE id = ?")?
            .query_row([segment], |row| row.get(0))
            .optional()?
            .flatten();
        let words = if identifier.is_none() { terms.to_vec() } else { vec![name.to_lowercase()] };
        Ok((segment, code::first_line(&words, &text, first.unwrap_or(1.0) as usize).map(|line| line as f64)))
    }

    /// The text of a page, a document's passage or a screenshot's OCR, as it's written: the preview shows the part of a
    /// document that matched.
    pub fn text_of_segment(&self, id: i64) -> Result<Option<String>> {
        Ok(self.store.db
            .prepare_cached("SELECT coalesce(original, body) FROM fts WHERE rowid = ?")?
            .query_row([id], |row| row.get(0))
            .optional()?
            .flatten())
    }
}

fn sql_in_list(prefix: &str, ids: &[i64]) -> String {
    let mut sql = String::with_capacity(prefix.len() + ids.len() * 8 + 1);
    sql.push_str(prefix);
    for (i, &id) in ids.iter().enumerate() {
        if i > 0 {
            sql.push(',');
        }
        let _ = write!(sql, "{id}");
    }
    sql.push(')');
    sql
}

#[allow(clippy::too_many_arguments)]
fn file_matches(
    fidx: usize,
    allowed_mask: u8,
    folder: Option<&str>,
    after: Option<f64>,
    before: Option<f64>,
    file_kinds: &[FileKind],
    file_paths: &[String],
    file_timestamps: &[f64],
) -> bool {
    if allowed_mask != u8::MAX && (allowed_mask & (1u8 << (file_kinds[fidx] as u8))) == 0 {
        return false;
    }
    if let Some(dir) = folder {
        let path = &file_paths[fidx];
        if path != dir && !folders::is_inside(path, dir) {
            return false;
        }
    }
    if let Some(min_ts) = after {
        if file_timestamps[fidx] < min_ts {
            return false;
        }
    }
    if let Some(max_ts) = before {
        if file_timestamps[fidx] > max_ts {
            return false;
        }
    }
    true
}

/// Codes and IDs ("K7Q2LM", "TRX50") and long numbers ("4815162342": an order, a phone number) mean nothing to an
/// embedding but everything to keyword search: a query made of them weighs words double and meaning half.
pub fn is_lookup(terms: &[String]) -> bool {
    !terms.is_empty()
        && terms.iter().all(|term| {
            term.chars().any(char::is_numeric)
                && (term.chars().any(char::is_alphabetic) || text::length_chars(term) >= 4)
        })
}

/// How many of `hits` (best first) are strong: scoring at least `ratio` × the top hit. The rest pass the gates but
/// trail far behind, and the app folds them under "weaker matches".
pub fn strong_count(hits: &[SearchHit], ratio: f64) -> usize {
    match hits.first() {
        Some(top) if top.score > 0.0 => hits.iter().take_while(|hit| hit.score >= top.score * ratio).count(),
        _ => hits.len(),
    }
}

/// This query's meaning scores: each vector's cosine similarity minus the average of its modality (text, image and
/// audio vectors can sit at slightly different levels for the same query), in standard deviations of all of them
/// together. Within a modality that's the model's own order.
///
/// The scale (the averages and the deviation) comes from the vectors in `sets_scale` (all by default): `search` leaves
/// out the later pages of long files, which are scored on it but don't move it.
/// Per-modality `(means, offsets, deviations)` from first and second moments. Modalities with >= 20 vectors use
/// their own standard deviation (clamped at 0.02 so bunched-up modalities never inflate, while tighter cross-modal
/// distributions like images/audio are not compressed by text's wider spread); smaller groups share the pooled spread.
fn scale_from_moments(sum: [f64; 4], sum_sq: [f64; 4], count: [usize; 4]) -> ([f64; 4], [f64; 4], [f64; 4]) {
    let total: usize = count.iter().sum();
    let denom = total.max(1) as f64;
    let all = sum.iter().sum::<f64>() / denom;
    let mut means = [all; 4];
    for idx in 0..4 {
        if count[idx] >= 20 {
            means[idx] = sum[idx] / count[idx] as f64;
        }
    }
    let centered_sum: f64 = (0..4).map(|idx| sum[idx] - count[idx] as f64 * means[idx]).sum();
    let mean = centered_sum / denom;
    let offsets = [means[0] + mean, means[1] + mean, means[2] + mean, means[3] + mean];
    let pooled_squares: f64 = (0..4)
        .map(|idx| {
            let n = count[idx] as f64;
            let o = offsets[idx];
            sum_sq[idx] - 2.0 * o * sum[idx] + n * o * o
        })
        .sum();
    let pooled_dev = (pooled_squares.max(0.0) / denom).sqrt().max(0.02);
    let mut deviations = [pooled_dev; 4];
    for idx in 0..4 {
        if count[idx] >= 20 {
            let n = count[idx] as f64;
            let o = offsets[idx];
            let sq = sum_sq[idx] - 2.0 * o * sum[idx] + n * o * o;
            deviations[idx] = (sq.max(0.0) / n).sqrt().max(0.02);
        }
    }
    (means, offsets, deviations)
}

/// Computes per-modality offsets and deviations in a single pass over packed `row_meta`.
fn meaning_scale_meta(scores: &[f32], meta: &[u8]) -> ([f64; 4], [f64; 4]) {
    let mut sum = [0.0f64; 4];
    let mut sum_sq = [0.0f64; 4];
    let mut count = [0usize; 4];
    for (&score, &m) in scores.iter().zip(meta) {
        if (m & SETS_SCALE_BIT) != 0 {
            let idx = (m & MODALITY_MASK) as usize;
            let s = f64::from(score);
            sum[idx] += s;
            sum_sq[idx] += s * s;
            count[idx] += 1;
        }
    }
    let (_, offsets, deviations) = scale_from_moments(sum, sum_sq, count);
    (offsets, deviations)
}

/// Computes per-modality means, offsets (`means[m] + mean`) and deviations over `sets_scale` in one pass.
fn meaning_stats(scores: &[f32], modality: &[Modality], sets_scale: Option<&[bool]>) -> ([f64; 4], [f64; 4], [f64; 4]) {
    let mut sum = [0.0f64; 4];
    let mut sum_sq = [0.0f64; 4];
    let mut count = [0usize; 4];
    if let Some(sets) = sets_scale {
        for ((&score, &m), &in_scale) in scores.iter().zip(modality).zip(sets) {
            if in_scale {
                let idx = m as usize;
                let s = f64::from(score);
                sum[idx] += s;
                sum_sq[idx] += s * s;
                count[idx] += 1;
            }
        }
    } else {
        for (&score, &m) in scores.iter().zip(modality) {
            let idx = m as usize;
            let s = f64::from(score);
            sum[idx] += s;
            sum_sq[idx] += s * s;
            count[idx] += 1;
        }
    }
    scale_from_moments(sum, sum_sq, count)
}

pub fn meaning(scores: &[f32], modality: &[Modality], sets_scale: Option<&[bool]>) -> Vec<f64> {
    let (_, offsets, deviations) = meaning_stats(scores, modality, sets_scale);
    let inv_deviations = [
        1.0 / deviations[0],
        1.0 / deviations[1],
        1.0 / deviations[2],
        1.0 / deviations[3],
    ];
    scores
        .iter()
        .zip(modality)
        .map(|(&score, &m)| {
            let idx = m as usize;
            (f64::from(score) - offsets[idx]) * inv_deviations[idx]
        })
        .collect()
}

/// The average score of each modality for this query. Small groups (< 20 vectors) take the average of all.
pub fn modality_means(scores: &[f32], modality: &[Modality], sets_scale: Option<&[bool]>) -> HashMap<Modality, f64> {
    let (means, _, _) = meaning_stats(scores, modality, sets_scale);
    Modality::ALL.into_iter().map(|modality| (modality, means[modality as usize])).collect()
}

static STOPWORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "a", "an", "the", "of", "in", "on", "at", "to", "for", "with", "and", "or", "my", "me", "that", "this",
        "these", "those", "from", "about", "where", "what", "which", "who", "when", "is", "was", "are", "were", "be",
        "it", "its", "some", "any", "find", "show", "file", "files", "photo", "photos", "picture", "image", "images",
        "screenshot", "screenshots", "video", "videos", "pdf", "document", "documents", "recording",
        // Bengali and Arabic (normalized, as `terms` sees them)
        "এবং", "ও", "এই", "সেই", "একটি", "আমার", "থেকে", "জন্য", "সাথে", "মধ্যে", "কোথায়", "কোন", "কী", "কি", "যে",
        "ছবি", "স্ক্রিনশট", "ভিডিও", "ফাইল", "পিডিএফ",
        "في", "من", "على", "الى", "عن", "مع", "هذا", "هذه", "ذلك", "التي", "الذي", "اين", "ما",
        "صورة", "صور", "لقطة", "شاشة", "فيديو", "ملف", "مستند",
    ]
    .into_iter()
    .collect()
});

fn words_of(text: &str) -> Vec<String> {
    text::normalized(text)
        .to_lowercase()
        .split(|ch: char| !text::is_word_char(ch))
        .map(String::from)
        .collect()
}

fn terms_from_words(words: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    words
        .iter()
        .filter(|word| word.chars().count() >= 2 && !STOPWORDS.contains(word.as_str()) && seen.insert(word.as_str()))
        .cloned()
        .collect()
}

/// The content words of a query, normalized as keyword search keeps its text. Kind words ("screenshot", "video") and
/// stopwords are dropped: they describe what to look for, not what's in it. Words of two letters or more count; a
/// Bengali letter with its vowel sign ("মা") is two.
pub fn terms(text: &str) -> Vec<String> {
    terms_from_words(&words_of(text))
}

/// FTS5 patterns for the query's words: quoted, and as prefixes for the last word while it's being typed and for words
/// of languages that attach endings (`text::inflects`).
pub fn patterns(terms: &[String], prefix_last: bool) -> Vec<String> {
    terms
        .iter()
        .enumerate()
        .map(|(index, term)| {
            let prefix = (prefix_last && index == terms.len() - 1) || text::inflects(term);
            format!("\"{term}\"{}", if prefix { "*" } else { "" })
        })
        .collect()
}

/// The query's words as an FTS5 OR-query.
pub fn fts_query(text: &str, prefix_last: bool) -> Option<String> {
    let words = terms(text);
    (!words.is_empty()).then(|| patterns(&words, prefix_last).join(" OR "))
}

static KIND_WORDS: LazyLock<Vec<(&'static str, FileKind)>> = LazyLock::new(|| {
    use FileKind::*;
    vec![
        ("screenshot", Screenshot), ("screenshots", Screenshot), ("photo", Image), ("photos", Image),
        ("picture", Image), ("pictures", Image), ("image", Image), ("images", Image), ("pdf", Pdf), ("pdfs", Pdf),
        ("paper", Pdf), ("papers", Pdf), ("document", Doc), ("documents", Doc), ("note", Doc), ("notes", Doc),
        ("video", Video), ("videos", Video), ("clip", Video), ("movie", Video), ("audio", Audio), ("song", Audio),
        ("podcast", Audio), ("voice", Audio), ("sound", Audio),
        ("স্ক্রিনশট", Screenshot), ("ছবি", Image), ("পিডিএফ", Pdf), ("নোট", Doc), ("ভিডিও", Video), ("অডিও", Audio),
        ("গান", Audio), ("রেকর্ডিং", Audio),
        ("لقطة", Screenshot), ("صورة", Image), ("صور", Image), ("مستند", Doc), ("ملاحظات", Doc), ("فيديو", Video),
        ("مقطع", Video), ("صوت", Audio), ("تسجيل", Audio), ("اغنية", Audio),
    ]
});

static KIND_EXACT: LazyLock<HashMap<&'static str, FileKind>> = LazyLock::new(|| {
    KIND_WORDS.iter().copied().collect()
});

static KIND_PREFIXES: LazyLock<Vec<(&'static str, FileKind)>> = LazyLock::new(|| {
    KIND_WORDS.iter().copied().filter(|(key, _)| text::inflects(key) && key.chars().count() >= 3).collect()
});

fn kind_hints_from_words(words: &[String]) -> HashSet<FileKind> {
    words
        .iter()
        .filter_map(|word| {
            KIND_EXACT.get(word.as_str()).copied().or_else(|| {
                text::inflects(word)
                    .then(|| KIND_PREFIXES.iter().find(|(key, _)| word.starts_with(key)).map(|(_, kind)| *kind))
                    .flatten()
            })
        })
        .collect()
}

/// Kinds the query asks for ("…in a video", "screenshot of…", "ভিডিওতে"): a soft boost, not a filter. Bengali
/// attaches case endings, so a Bengali kind word also counts at the start of a longer word.
pub fn kind_hints(text: &str) -> HashSet<FileKind> {
    kind_hints_from_words(&words_of(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_hints_find_the_kind_asked_for() {
        assert_eq!(kind_hints("budget talk in a video"), HashSet::from([FileKind::Video]));
        assert!(kind_hints("budget").is_empty());
    }

    #[test]
    fn fts_query_drops_stopwords_and_kind_words() {
        assert_eq!(terms("invoice INV-2024-0042"), ["invoice", "inv", "2024", "0042"]);
        assert_eq!(fts_query("the screenshot of my payment error", false).as_deref(), Some("\"payment\" OR \"error\""));
        assert_eq!(fts_query("quarterly rev", true).as_deref(), Some("\"quarterly\" OR \"rev\"*"));
        assert_eq!(fts_query("zebr", true).as_deref(), Some("\"zebr\"*"));
        assert_eq!(fts_query("a screenshot", false), None);
    }

    #[test]
    fn query_words_of_languages_with_endings_are_prefixes() {
        assert_eq!(fts_query("কুমির", false).as_deref(), Some("\"কুমির\"*"));
        assert_eq!(fts_query("مدرسة الأطفال", false).as_deref(), Some("\"مدرسة\"* OR \"الاطفال\"*"));
        assert_eq!(fts_query("মা", false).as_deref(), Some("\"মা\"*")); // a letter and its vowel sign: two, so it counts
        assert_eq!(fts_query("payment error", false).as_deref(), Some("\"payment\" OR \"error\""));
        assert_eq!(kind_hints("জেব্রার ভিডিওতে"), HashSet::from([FileKind::Video]));
        assert_eq!(kind_hints("صورة حمار وحشي"), HashSet::from([FileKind::Image]));
    }

    #[test]
    fn codes_and_long_numbers_are_lookups() {
        let lookup = |list: &[&str]| is_lookup(&list.iter().map(|term| term.to_string()).collect::<Vec<_>>());
        assert!(lookup(&["k7q2lm"]));
        assert!(lookup(&["trx50"]));
        assert!(lookup(&["4815162342"]));
        assert!(lookup(&["2041"]));
        assert!(!lookup(&["417"])); // too short to be an ID
        assert!(!lookup(&["inv", "2041"])); // a word in it
        assert!(!lookup(&[]));
    }

    #[test]
    fn weaker_matches_fold_below_half_the_top_score() {
        let hit = |score: f64| SearchHit {
            path: format!("/{score}"),
            kind: FileKind::Image,
            score,
            z: None,
            cosine: None,
            keyword_rank: None,
            segment: SegmentKind::Image,
            segment_id: 1,
            loc: None,
            loc_end: None,
            excerpt: None,
            modified: 0.0,
            size: 0,
            info: Info::new(),
            focus: None,
        };
        assert_eq!(strong_count(&[hit(6.0), hit(4.1), hit(3.0), hit(2.9), hit(0.7)], 0.5), 3);
        assert_eq!(strong_count(&[hit(0.71)], 0.5), 1);
        assert_eq!(strong_count(&[], 0.5), 0);
    }

    #[test]
    fn meaning_takes_out_each_modalitys_level_on_one_scale() {
        // Text scores sit higher than image scores here: that level comes out. The spread is shared, so a modality
        // whose scores are bunched up doesn't get its best ones inflated: 0.01 above average beats 0.002 above, 5:1.
        let text: Vec<f32> = (0..30).map(|i| 0.70 + (i % 3) as f32 * 0.01).collect();
        let image: Vec<f32> = (0..30).map(|i| 0.55 + (i % 3) as f32 * 0.002).collect();
        let scores = [text, image].concat();
        let modality = [vec![Modality::Text; 30], vec![Modality::Image; 30]].concat();
        let z = meaning(&scores, &modality, None);
        assert!(z[1].abs() < 1e-4 && z[31].abs() < 1e-4); // 0.71 and 0.552: each at its modality's average
        assert!((z[2] / z[32] - 5.0).abs() < 0.01);
        let means = modality_means(&scores, &modality, None);
        assert!((means[&Modality::Text] - 0.71).abs() < 0.001 && (means[&Modality::Image] - 0.552).abs() < 0.001);
        assert!((means[&Modality::Audio] - 0.631).abs() < 0.001); // no audio vectors: the average of all
    }

    #[test]
    fn later_pages_are_scored_without_moving_the_scale() {
        // A long book's later pages, far from the query, would pull the text average down and lift all text.
        let scores: Vec<f32> = (0..30)
            .map(|i| 0.70 + (i % 3) as f32 * 0.01)
            .chain((0..30).map(|i| 0.55 + (i % 3) as f32 * 0.002))
            .collect();
        let modality = [vec![Modality::Text; 30], vec![Modality::Image; 30]].concat();
        let mut book: Vec<f32> = (0..400).map(|i| 0.60 + (i % 5) as f32 * 0.004).collect();
        book.push(0.80); // one page that matches
        let z = meaning(&scores, &modality, None);
        let sets_scale = [vec![true; 60], vec![false; 401]].concat();
        let with_book = meaning(
            &[scores, book.clone()].concat(),
            &[modality, vec![Modality::Text; book.len()]].concat(),
            Some(&sets_scale),
        );
        for row in 0..60 {
            assert!((z[row] - with_book[row]).abs() < 1e-9);
        }
        // The matching page stands out on the same scale.
        assert!(*with_book.last().unwrap() > z.iter().copied().fold(f64::NEG_INFINITY, f64::max));
    }

    #[test]
    fn search_skips_files_deleted_concurrently() {
        let dir = crate::paths::tempdir().unwrap();
        let store = Store::open(dir.path(), store::MAIN_FILE).unwrap();
        let mut target = vec![0f32; DIMENSION];
        target[0] = 1.0;
        let mut background = vec![0f32; DIMENSION];
        background[1] = 1.0;
        for i in 0..25 {
            let id = store
                .insert(&crate::crawler::Candidate {
                    path: format!("/d/f{i}.txt"),
                    kind: FileKind::Doc,
                    size: 10,
                    mtime: 1.0,
                    inode: i + 1,
                    device: 1,
                })
                .unwrap();
            let vec = if i == 0 { &target } else { &background };
            store.add_segment(id, SegmentKind::Chunk, Modality::Text, Some(1.0), None, None, Some("alpha"), Some(vec)).unwrap();
        }
        let mut searcher = Searcher::new(store, true).unwrap();
        // Simulate another process deleting the top hit after vectors were loaded in memory.
        let writer = Store::open(dir.path(), store::MAIN_FILE).unwrap();
        let doomed = writer.files_under(&["/d".into()]).unwrap().into_iter().find(|f| f.path == "/d/f0.txt").unwrap();
        writer.delete(doomed.id).unwrap();
        let hits = searcher.search("", Some(&target), None, 5, 2.0, None, false).unwrap();
        assert!(hits.iter().all(|h| h.path != "/d/f0.txt"));
    }

    #[test]
    fn deferred_snippets_and_multiword_coverage_preserve_original_and_ocr_fallback() {
        let dir = crate::paths::tempdir().unwrap();
        let store = Store::open(dir.path(), store::MAIN_FILE).unwrap();
        let mut target = vec![0f32; DIMENSION];
        target[0] = 1.0;
        let mut bg = vec![0f32; DIMENSION];
        bg[1] = 1.0;
        // 1. Arabic doc where normalized != original (must quote diacritics via text::snippet).
        let ar = store
            .insert(&crate::crawler::Candidate {
                path: "/d/arabic.txt".into(),
                kind: FileKind::Doc,
                size: 50,
                mtime: 1.0,
                inode: 1,
                device: 1,
            })
            .unwrap();
        store
            .add_segment(
                ar,
                SegmentKind::Chunk,
                Modality::Text,
                Some(1.0),
                None,
                None,
                Some("إِنَّ الْمَكْتَبَةَ الْعَامَّةَ تُغْلَقُ مَسَاءً"),
                Some(&bg),
            )
            .unwrap();
        // 2. Screenshot whose image vector wins meaning while OCR segment supplies snippet fallback.
        let shot = store
            .insert(&crate::crawler::Candidate {
                path: "/d/shot.png".into(),
                kind: FileKind::Screenshot,
                size: 50,
                mtime: 2.0,
                inode: 2,
                device: 1,
            })
            .unwrap();
        store.add_segment(shot, SegmentKind::Image, Modality::Image, None, None, None, None, Some(&target)).unwrap();
        store
            .add_segment(
                shot,
                SegmentKind::Ocr,
                Modality::Text,
                None,
                None,
                None,
                Some("Payment gateway error code TRX50"),
                None,
            )
            .unwrap();
        // 3. Background files so z-score scale is well-formed.
        for i in 0..25i64 {
            let id = store
                .insert(&crate::crawler::Candidate {
                    path: format!("/d/bg_{i}.txt"),
                    kind: FileKind::Doc,
                    size: 10,
                    mtime: 1.0,
                    inode: (i + 10) as u64,
                    device: 1,
                })
                .unwrap();
            store
                .add_segment(
                    id,
                    SegmentKind::Chunk,
                    Modality::Text,
                    Some(1.0),
                    None,
                    None,
                    Some("routine background note payment"),
                    Some(&bg),
                )
                .unwrap();
        }
        let mut searcher = Searcher::new(store, true).unwrap();
        let ar_hits = searcher.search("المكتبة", None, None, 5, 2.0, None, false).unwrap();
        assert_eq!(ar_hits.len(), 1);
        assert!(ar_hits[0].excerpt.as_deref().unwrap_or("").contains("«الْمَكْتَبَةَ»"));

        let shot_hits = searcher.search("payment error", Some(&target), None, 5, 2.0, None, false).unwrap();
        let shot_hit = shot_hits.iter().find(|h| h.path == "/d/shot.png").unwrap();
        assert_eq!(shot_hit.segment, SegmentKind::Image);
        assert!(shot_hit.excerpt.as_deref().unwrap_or("").contains("«error»"));
    }

    #[test]
    fn invalidate_keeps_vectors_when_unchanged_and_updates_incrementally_when_modified() {
        let dir = crate::paths::tempdir().unwrap();
        let store = Store::open(dir.path(), store::MAIN_FILE).unwrap();
        let mut vec = vec![0f32; DIMENSION];
        vec[0] = 1.0;
        let id = store
            .insert(&crate::crawler::Candidate {
                path: "/d/a.txt".into(),
                kind: FileKind::Doc,
                size: 10,
                mtime: 1.0,
                inode: 1,
                device: 1,
            })
            .unwrap();
        store.add_segment(id, SegmentKind::Chunk, Modality::Text, Some(1.0), None, None, Some("alpha"), Some(&vec)).unwrap();
        let mut searcher = Searcher::new(store, true).unwrap();
        assert!(searcher.vectors_loaded);
        assert_eq!(searcher.vector_count(), 1);
        assert_eq!(searcher.full_reload_count(), 1);
        assert_eq!(searcher.incremental_update_count(), 0);

        // No database changes: invalidate_if_changed is a no-op and keeps loaded vectors hot in memory.
        assert!(!searcher.invalidate_if_changed().unwrap());
        assert!(searcher.vectors_loaded);
        assert_eq!(searcher.vector_count(), 1);
        assert_eq!(searcher.full_reload_count(), 1);

        // A write from another connection bumps PRAGMA data_version and updates the matrix incrementally.
        let writer = Store::open(dir.path(), store::MAIN_FILE).unwrap();
        let id2 = writer
            .insert(&crate::crawler::Candidate {
                path: "/d/b.txt".into(),
                kind: FileKind::Doc,
                size: 10,
                mtime: 2.0,
                inode: 2,
                device: 1,
            })
            .unwrap();
        writer.add_segment(id2, SegmentKind::Chunk, Modality::Text, Some(1.0), None, None, Some("beta"), Some(&vec)).unwrap();
        assert!(searcher.invalidate_if_changed().unwrap());
        assert!(searcher.vectors_loaded);
        assert_eq!(searcher.vector_count(), 2);
        assert_eq!(searcher.full_reload_count(), 1);
        assert_eq!(searcher.incremental_update_count(), 1);

        // A write on the searcher's own connection bumps total_changes and also updates incrementally.
        let id3 = searcher
            .store
            .insert(&crate::crawler::Candidate {
                path: "/d/c.txt".into(),
                kind: FileKind::Doc,
                size: 10,
                mtime: 3.0,
                inode: 3,
                device: 1,
            })
            .unwrap();
        searcher
            .store
            .add_segment(id3, SegmentKind::Chunk, Modality::Text, Some(1.0), None, None, Some("gamma"), Some(&vec))
            .unwrap();
        assert!(searcher.invalidate_if_changed().unwrap());
        assert!(searcher.vectors_loaded);
        assert_eq!(searcher.vector_count(), 3);
        assert_eq!(searcher.full_reload_count(), 1);
        assert_eq!(searcher.incremental_update_count(), 2);

        // Explicit invalidate() still releases vectors to free RAM.
        searcher.invalidate().unwrap();
        assert!(!searcher.vectors_loaded);
        assert_eq!(searcher.vector_count(), 0);
    }

    #[test]
    fn incremental_inserts_edits_deletes_tombstones_and_compaction_match_full_reload() {
        let dir = crate::paths::tempdir().unwrap();
        let writer = Store::open(dir.path(), store::MAIN_FILE).unwrap();
        let unit = |seed: usize| -> Vec<f32> {
            let mut v = vec![0f32; DIMENSION];
            let a = (seed * 7) % DIMENSION;
            let b = (seed * 13 + 3) % DIMENSION;
            v[a] = 0.8;
            v[b] += 0.6;
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            v.iter_mut().for_each(|x| *x /= norm);
            v
        };
        let make_cand = |i: usize, mtime: f64| crate::crawler::Candidate {
            path: format!("/d/file_{i:02}.txt"),
            kind: FileKind::Doc,
            size: 100 + i as i64,
            mtime,
            inode: (i + 1) as u64,
            device: 1,
        };

        // Seed 30 files with 1 vector segment each.
        let mut fids = Vec::new();
        for i in 0..30usize {
            let fid = writer.insert(&make_cand(i, 10.0 + i as f64)).unwrap();
            let v = unit(i + 1);
            writer
                .add_segment(fid, SegmentKind::Chunk, Modality::Text, Some(1.0), None, None, Some(&format!("topic {i}")), Some(&v))
                .unwrap();
            writer.finish(fid, "done", None, &store::Info::new()).unwrap();
            fids.push(fid);
        }

        let reader_store = Store::open(dir.path(), store::MAIN_FILE).unwrap();
        let mut inc = Searcher::new(reader_store, true).unwrap();
        assert_eq!(inc.vector_count(), 30);
        assert_eq!(inc.full_reload_count(), 1);
        assert_eq!(inc.tombstone_count(), 0);

        let assert_parity = |inc: &mut Searcher, query_vec: &[f32], query_text: &str| {
            let fresh_store = Store::open(dir.path(), store::MAIN_FILE).unwrap();
            let mut fresh = Searcher::new(fresh_store, true).unwrap();
            let a = inc.search(query_text, Some(query_vec), None, 10, 0.5, None, false).unwrap();
            let b = fresh.search(query_text, Some(query_vec), None, 10, 0.5, None, false).unwrap();
            assert_eq!(inc.vector_count(), fresh.vector_count());
            assert_eq!(a.len(), b.len(), "hit count mismatch for {query_text}");
            for (ha, hb) in a.iter().zip(&b) {
                assert_eq!(ha.path, hb.path);
                assert_eq!(ha.segment_id, hb.segment_id);
                assert!((ha.score - hb.score).abs() < 1e-5, "score {} vs {}", ha.score, hb.score);
                assert!((ha.z.unwrap_or(0.0) - hb.z.unwrap_or(0.0)).abs() < 1e-5);
                assert!((ha.cosine.unwrap_or(0.0) - hb.cosine.unwrap_or(0.0)).abs() < 1e-5);
            }
            if let (Some((oa, da)), Some((ob, db))) = (inc.last_text_scale, fresh.last_text_scale) {
                assert!((oa - ob).abs() < 1e-6 && (da - db).abs() < 1e-6);
            }
        };

        // 1. Edit the newest file (fids[29]) — its segment was max rowid, so SQLite reuses the exact same segment id!
        let edited_vec = unit(99);
        writer.requeue_as(fids[29], &make_cand(29, 200.0)).unwrap();
        writer
            .add_segment(fids[29], SegmentKind::Chunk, Modality::Text, Some(1.0), None, None, Some("rewritten newest"), Some(&edited_vec))
            .unwrap();
        writer.finish(fids[29], "done", None, &store::Info::new()).unwrap();

        assert!(inc.invalidate_if_changed().unwrap());
        assert_eq!(inc.full_reload_count(), 1, "single-file edit must not trigger full reload");
        assert_eq!(inc.incremental_update_count(), 1);
        assert_eq!(inc.tombstone_count(), 1);
        assert_eq!(inc.compaction_count(), 0);
        assert_eq!(inc.vector_count(), 30);
        assert_parity(&mut inc, &edited_vec, "rewritten");
        assert_parity(&mut inc, &unit(30), "topic");

        // 2. Delete a middle file (fids[5]) via Store::delete (triggers files_vec_bd + remaps row_file_idx)
        //    and another via raw SQL DELETE FROM files (testing ON DELETE CASCADE trigger directly).
        writer.delete(fids[5]).unwrap();
        writer.db.execute("DELETE FROM files WHERE id = ?", [fids[10]]).unwrap();
        // Also insert 2 brand-new files.
        for i in 30..32usize {
            let fid = writer.insert(&make_cand(i, 300.0 + i as f64)).unwrap();
            let v = unit(i + 1);
            writer
                .add_segment(fid, SegmentKind::Chunk, Modality::Text, Some(1.0), None, None, Some(&format!("added {i}")), Some(&v))
                .unwrap();
            writer.finish(fid, "done", None, &store::Info::new()).unwrap();
            fids.push(fid);
        }
        assert!(inc.invalidate_if_changed().unwrap());
        assert_eq!(inc.full_reload_count(), 1);
        assert_eq!(inc.tombstone_count(), 3); // 3 / 33 = 9.1% <= 20%
        assert_eq!(inc.compaction_count(), 0);
        assert_eq!(inc.vector_count(), 30);
        assert_parity(&mut inc, &unit(6), "topic");
        assert_parity(&mut inc, &unit(31), "added");

        // 3. Delete 5 more files -> 8 / 33 = 24.2% > 20% -> triggers in-place compaction with ZERO full reload!
        for &fid in &fids[0..5] {
            writer.delete(fid).unwrap();
        }
        assert!(inc.invalidate_if_changed().unwrap());
        assert_eq!(inc.full_reload_count(), 1, "compaction must run in place without full SQLite BLOB reload");
        assert_eq!(inc.compaction_count(), 1);
        assert_eq!(inc.tombstone_count(), 0);
        assert_eq!(inc.vector_count(), 25);
        assert_parity(&mut inc, &edited_vec, "rewritten");
        assert_parity(&mut inc, &unit(15), "topic");

        // 4. Full reset_all() bumps vector_reset_epoch -> Searcher cleanly falls back to full reload.
        writer.reset_all().unwrap();
        assert!(inc.invalidate_if_changed().unwrap());
        assert_eq!(inc.full_reload_count(), 2);
        assert_eq!(inc.vector_count(), 0);
        assert_eq!(inc.tombstone_count(), 0);

        // 5. After reset_all(), subsequent inserts still apply incrementally without colliding with floor!
        let post_vec = unit(77);
        writer
            .add_segment(fids[15], SegmentKind::Chunk, Modality::Text, Some(1.0), None, None, Some("after reset"), Some(&post_vec))
            .unwrap();
        assert!(inc.invalidate_if_changed().unwrap());
        assert_eq!(inc.full_reload_count(), 2);
        assert_eq!(inc.vector_count(), 1);
        assert_parity(&mut inc, &post_vec, "after reset");
    }

    #[test]
    fn single_pass_meaning_scale_handles_constant_and_mixed_scores() {
        let constant = vec![0.55f32; 40];
        let mods = vec![Modality::Text; 40];
        let z = meaning(&constant, &mods, None);
        assert!(z.iter().all(|v| v.abs() < 1e-12));

        let scores: Vec<f32> = (0..120).map(|i| 0.45 + ((i * 37) % 100) as f32 * 0.004).collect();
        let modalities: Vec<Modality> = (0..120)
            .map(|i| match i % 3 {
                0 => Modality::Text,
                1 => Modality::Image,
                _ => Modality::Audio,
            })
            .collect();
        let sets: Vec<bool> = (0..120).map(|i| i % 5 != 0).collect();
        let (_, offsets, dev) = meaning_stats(&scores, &modalities, Some(&sets));
        let packed: Vec<u8> = modalities
            .iter()
            .zip(&sets)
            .map(|(&m, &s)| (m as u8) | if s { SETS_SCALE_BIT } else { 0 })
            .collect();
        let (offsets_meta, dev_meta) = meaning_scale_meta(&scores, &packed);
        assert_eq!(offsets, offsets_meta);
        assert_eq!(dev, dev_meta);
        // Cross-check per-modality variance against explicit two-pass sum of squares.
        let mut sq = [0.0f64; 4];
        let mut n = [0usize; 4];
        for ((&s, &m), &in_scale) in scores.iter().zip(&modalities).zip(&sets) {
            if in_scale {
                let idx = m as usize;
                let d = f64::from(s) - offsets[idx];
                sq[idx] += d * d;
                n[idx] += 1;
            }
        }
        for idx in [Modality::Text as usize, Modality::Image as usize, Modality::Audio as usize] {
            let expected_dev = (sq[idx] / n[idx] as f64).sqrt().max(0.02);
            assert!((dev[idx] - expected_dev).abs() < 1e-12, "idx={idx} dev={} expected={expected_dev}", dev[idx]);
        }
    }

    #[test]
    fn cross_modal_spread_and_segment_local_coverage_let_photos_rank_fairly() {
        let dir = crate::paths::tempdir().unwrap();
        let store = Store::open(dir.path(), store::MAIN_FILE).unwrap();
        let mut query = vec![0f32; DIMENSION];
        query[0] = 1.0;

        // Build 30 background text segments (wider spread ~0.04) and 30 background image segments (tighter spread ~0.025).
        let unit = |c: f32| {
            let mut v = vec![0f32; DIMENSION];
            v[0] = c;
            v[1] = (1.0 - c * c).max(0.0).sqrt();
            v
        };
        for i in 0..30i64 {
            let tid = store
                .insert(&crate::crawler::Candidate {
                    path: format!("/d/bg_text_{i}.txt"),
                    kind: FileKind::Doc,
                    size: 10,
                    mtime: 1.0,
                    inode: (i + 1) as u64,
                    device: 1,
                })
                .unwrap();
            let tc = 0.55 + ((i % 3) as f32 - 1.0) * 0.05; // std ~ 0.041
            store
                .add_segment(tid, SegmentKind::Chunk, Modality::Text, Some(1.0), None, None, Some("routine background"), Some(&unit(tc)))
                .unwrap();

            let iid = store
                .insert(&crate::crawler::Candidate {
                    path: format!("/d/bg_img_{i}.jpg"),
                    kind: FileKind::Image,
                    size: 10,
                    mtime: 1.0,
                    inode: (i + 100) as u64,
                    device: 1,
                })
                .unwrap();
            let ic = 0.58 + ((i % 3) as f32 - 1.0) * 0.03; // std ~ 0.0245
            store
                .add_segment(iid, SegmentKind::Image, Modality::Image, None, None, None, None, Some(&unit(ic)))
                .unwrap();
        }

        // A long book with "two" on page 1, "kids" on page 2, and a modest semantic match on page 3 (neither word).
        let book = store
            .insert(&crate::crawler::Candidate {
                path: "/d/long_book.pdf".into(),
                kind: FileKind::Pdf,
                size: 1000,
                mtime: 2.0,
                inode: 500,
                device: 1,
            })
            .unwrap();
        store.add_segment(book, SegmentKind::Page, Modality::Text, Some(1.0), None, None, Some("chapter two overview"), Some(&unit(0.55))).unwrap();
        store.add_segment(book, SegmentKind::Page, Modality::Text, Some(2.0), None, None, Some("some kids played"), Some(&unit(0.55))).unwrap();
        store.add_segment(book, SegmentKind::Page, Modality::Text, Some(3.0), None, None, Some("family stepchildren story"), Some(&unit(0.68))).unwrap();

        // A strong photo of the user's two kids (no words in filename).
        let photo = store
            .insert(&crate::crawler::Candidate {
                path: "/d/IMG_0001.jpg".into(),
                kind: FileKind::Image,
                size: 500,
                mtime: 3.0,
                inode: 501,
                device: 1,
            })
            .unwrap();
        store.add_segment(photo, SegmentKind::Image, Modality::Image, None, None, None, None, Some(&unit(0.70))).unwrap();

        let mut searcher = Searcher::new(store, true).unwrap();
        // The photo (~4.6 std above image background) beats the book whose words are split across unrelated pages.
        let hits = searcher.search("my two kids", Some(&query), None, 5, 2.0, None, false).unwrap();
        assert_eq!(hits[0].path, "/d/IMG_0001.jpg", "hits={hits:?}");

        // Asking explicitly for "photos of my two kids" boosts the photo even further.
        let photo_hits = searcher.search("photos of my two kids", Some(&query), None, 5, 2.0, None, false).unwrap();
        assert_eq!(photo_hits[0].path, "/d/IMG_0001.jpg", "photo_hits={photo_hits:?}");
        assert!(photo_hits[0].score >= hits[0].score + 1.9);
    }

    #[test]
    fn timestamp_parser_handles_iso_exif_bounds_and_rejects_invalid_dates() {
        let start = parse_timestamp("2026-03-01", false).unwrap();
        let end = parse_timestamp("2026-03-01", true).unwrap();
        let midday = parse_timestamp("2026-03-01T12:00:00Z", false).unwrap();
        let next_day = parse_timestamp("2026-03-02", false).unwrap();
        let exif = parse_timestamp("2026:03:01 12:00:00", false).unwrap();
        let offset = parse_timestamp("2026-03-01T20:00:00+08:00", false).unwrap();
        assert_eq!(start, 1_772_323_200.0);
        assert!(start < midday && midday < end && end < next_day);
        assert_eq!(midday, exif);
        assert_eq!(midday, offset);
        assert!(parse_timestamp("2024-02-29", false).is_ok()); // leap year
        assert!(parse_timestamp("2025-02-29", false).is_err());
        assert!(parse_timestamp("2026-13-01", false).is_err());
        assert!(parse_timestamp("not-a-date", false).is_err());
    }

    #[test]
    fn filters_and_fts_work_without_loading_vectors() {
        let dir = crate::paths::tempdir().unwrap();
        let store = Store::open(dir.path(), store::MAIN_FILE).unwrap();
        let mar = parse_timestamp("2026-03-20T10:00:00Z", false).unwrap();

        // Multi-page PDF in /d/tax (March).
        let pdf_id = store
            .insert(&crate::crawler::Candidate {
                path: "/d/tax/contract.pdf".into(),
                kind: FileKind::Pdf,
                size: 4000,
                mtime: mar,
                inode: 1,
                device: 1,
            })
            .unwrap();
        store
            .add_segment(pdf_id, SegmentKind::Page, Modality::Text, Some(1.0), None, Some("cover"), Some("early termination overview and preamble"), None)
            .unwrap();
        store
            .add_segment(pdf_id, SegmentKind::Page, Modality::Text, Some(2.0), None, Some("indemnity"), Some("early termination requires indemnity notice in writing"), None)
            .unwrap();
        store
            .add_segment(pdf_id, SegmentKind::Page, Modality::Text, Some(3.0), None, Some("schedule"), Some("payment schedule and early termination fee"), None)
            .unwrap();
        store.finish(pdf_id, "done", None, &Info::from([("pages".into(), "3".into())])).unwrap();

        // Sibling folder /d/tax2 must NOT match --folder /d/tax.
        let sibling_id = store
            .insert(&crate::crawler::Candidate {
                path: "/d/tax2/other.pdf".into(),
                kind: FileKind::Pdf,
                size: 2000,
                mtime: mar,
                inode: 2,
                device: 1,
            })
            .unwrap();
        store
            .add_segment(sibling_id, SegmentKind::Page, Modality::Text, Some(1.0), None, None, Some("early termination indemnity in sibling folder"), None)
            .unwrap();
        store.finish(sibling_id, "done", None, &Info::new()).unwrap();

        // Photo with recent mtime (March) but EXIF taken in January: date filters must honor `taken`.
        let img_id = store
            .insert(&crate::crawler::Candidate {
                path: "/d/tax/receipt.jpg".into(),
                kind: FileKind::Image,
                size: 1500,
                mtime: mar,
                inode: 3,
                device: 1,
            })
            .unwrap();
        store
            .add_segment(img_id, SegmentKind::Ocr, Modality::Text, None, None, None, Some("early termination receipt"), None)
            .unwrap();
        store
            .finish(img_id, "done", None, &Info::from([("taken".into(), "2026:01:15 10:00:00".into())]))
            .unwrap();

        let mut searcher = Searcher::new(store, false).unwrap();

        // Folder + after filter excludes /d/tax2 and the Jan-taken receipt even though its mtime is March.
        let filter = SearchFilter {
            folder: Some("/d/tax"),
            after: Some(parse_timestamp("2026-03-01", false).unwrap()),
            before: Some(parse_timestamp("2026-03-31", true).unwrap()),
            ..SearchFilter::default()
        };
        let hits = searcher.search_filtered("early termination", None, &filter, 10, 2.0, None, false).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "/d/tax/contract.pdf");

        // Raw FTS5 exact phrase + boolean NOT + multi-hit per file.
        let fts_filter = SearchFilter {
            folder: Some("/d/tax"),
            fts: true,
            per_file: 3,
            ..SearchFilter::default()
        };
        let fts_hits = searcher
            .search_filtered("\"early termination\" NOT indemnity", None, &fts_filter, 10, 2.0, None, false)
            .unwrap();
        let locs: Vec<Option<f64>> = fts_hits.iter().filter(|h| h.path == "/d/tax/contract.pdf").map(|h| h.loc).collect();
        assert_eq!(locs.len(), 2, "expected pages 1 and 3, got {fts_hits:?}");
        assert!(locs.contains(&Some(1.0)) && locs.contains(&Some(3.0)));
        // Invalid FTS5 syntax fails cleanly instead of panicking.
        assert!(searcher.search_filtered("\"unterminated", None, &fts_filter, 10, 2.0, None, false).is_err());
        assert!(!searcher.vectors_loaded);
    }

    #[test]
    fn fts_raw_and_keyword_filters_do_not_drop_hits_behind_large_noise_docs() {
        let dir = crate::paths::tempdir().unwrap();
        let store = Store::open(dir.path(), store::MAIN_FILE).unwrap();

        // One large noise file outside `/d/target` with 5,500 short segments matching "indemnity"
        // (surpassing the old 5,000-row FTS5 cap).
        let noise_id = store
            .insert(&crate::crawler::Candidate {
                path: "/d/noise/big.txt".into(),
                kind: FileKind::Doc,
                size: 100_000,
                mtime: 10.0,
                inode: 1,
                device: 1,
            })
            .unwrap();
        store
            .transaction(|| {
                for page in 1..=5_500 {
                    store.add_segment(
                        noise_id,
                        SegmentKind::Chunk,
                        Modality::Text,
                        Some(page as f64),
                        None,
                        None,
                        Some("indemnity"),
                        None,
                    )?;
                }
                Ok(())
            })
            .unwrap();

        // Target file inside `/d/target` with longer text so its BM25 score sits behind all 5,500 short segments.
        let target_id = store
            .insert(&crate::crawler::Candidate {
                path: "/d/target/agreement.txt".into(),
                kind: FileKind::Doc,
                size: 500,
                mtime: 20.0,
                inode: 2,
                device: 1,
            })
            .unwrap();
        store
            .add_segment(
                target_id,
                SegmentKind::Chunk,
                Modality::Text,
                Some(1.0),
                None,
                None,
                Some("long preamble section clause details schedule appendix notes indemnity"),
                None,
            )
            .unwrap();

        let mut searcher = Searcher::new(store, false).unwrap();

        // Raw `--fts` with `--folder` finds the target even behind 5,500 higher-BM25 out-of-folder segments.
        let raw_filtered = SearchFilter { folder: Some("/d/target"), fts: true, per_file: 1, ..SearchFilter::default() };
        let hits = searcher.search_filtered("indemnity", None, &raw_filtered, 10, 2.0, None, false).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "/d/target/agreement.txt");

        // Unfiltered raw `--fts` with `per_file: 1` also reaches the second file past 5,500 segments of `big.txt`.
        let raw_unfiltered = SearchFilter { fts: true, per_file: 1, ..SearchFilter::default() };
        let all_hits = searcher.search_filtered("indemnity", None, &raw_unfiltered, 5, 2.0, None, false).unwrap();
        assert_eq!(all_hits.len(), 2);
        assert!(all_hits.iter().any(|h| h.path == "/d/target/agreement.txt"));

        // Non-raw keyword search with `--folder` also finds `/d/target/agreement.txt` without truncation.
        let kw_filtered = SearchFilter { folder: Some("/d/target"), ..SearchFilter::default() };
        let kw_hits = searcher.search_filtered("indemnity", None, &kw_filtered, 10, 2.0, None, false).unwrap();
        assert_eq!(kw_hits.len(), 1);
        assert_eq!(kw_hits[0].path, "/d/target/agreement.txt");
    }

    #[test]
    fn multiword_keyword_coverage_does_not_stop_at_100_files_or_64_terms() {
        let dir = crate::paths::tempdir().unwrap();
        let store = Store::open(dir.path(), store::MAIN_FILE).unwrap();

        // 1. 120 short single-word docs rank ahead by BM25 on `"alpha" OR "beta"`, while 1 longer doc has BOTH words.
        store
            .transaction(|| {
                for i in 0..120i64 {
                    let id = store.insert(&crate::crawler::Candidate {
                        path: format!("/d/single_{i:03}.txt"),
                        kind: FileKind::Doc,
                        size: 10,
                        mtime: 1.0,
                        inode: (i + 1) as u64,
                        device: 1,
                    })?;
                    store.add_segment(id, SegmentKind::Chunk, Modality::Text, Some(1.0), None, None, Some("alpha"), None)?;
                }
                let both = store.insert(&crate::crawler::Candidate {
                    path: "/d/both_words.txt".into(),
                    kind: FileKind::Doc,
                    size: 400,
                    mtime: 2.0,
                    inode: 999,
                    device: 1,
                })?;
                store.add_segment(
                    both,
                    SegmentKind::Chunk,
                    Modality::Text,
                    Some(1.0),
                    None,
                    None,
                    Some("filler filler filler filler filler filler filler filler filler filler alpha beta"),
                    None,
                )?;
                Ok(())
            })
            .unwrap();

        let mut searcher = Searcher::new(store, false).unwrap();
        let hits = searcher.search("alpha beta", None, None, 5, 2.0, None, false).unwrap();
        assert_eq!(hits[0].path, "/d/both_words.txt", "both-words doc must not be dropped past file 100");

        // 2. Queries with > 64 distinct terms must count terms past index 63 in coverage.
        let dir2 = crate::paths::tempdir().unwrap();
        let store2 = Store::open(dir2.path(), store::MAIN_FILE).unwrap();
        let query_terms: Vec<String> = (0..70).map(|i| format!("qterm{i:02}")).collect();
        let query = query_terms.join(" ");
        // 31 terms from indices 0..31 plus 6 terms from indices 64..70 = 37/70 (>= 0.5 only when terms 64+ count).
        let doc_body = query_terms[0..31]
            .iter()
            .chain(query_terms[64..70].iter())
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        let id = store2
            .insert(&crate::crawler::Candidate {
                path: "/d/long_query_match.txt".into(),
                kind: FileKind::Doc,
                size: 500,
                mtime: 1.0,
                inode: 1,
                device: 1,
            })
            .unwrap();
        store2
            .add_segment(id, SegmentKind::Chunk, Modality::Text, Some(1.0), None, None, Some(&doc_body), None)
            .unwrap();

        let mut searcher2 = Searcher::new(store2, false).unwrap();
        let hits2 = searcher2.search(&query, None, None, 5, 2.0, None, false).unwrap();
        assert_eq!(hits2.len(), 1, "terms past index 63 must count toward >= 0.5 coverage");
        assert_eq!(hits2[0].path, "/d/long_query_match.txt");
    }

    #[test]
    fn code_place_finds_definitions_past_300_stretches() {
        let dir = crate::paths::tempdir().unwrap();
        let store = Store::open(dir.path(), store::CODE_FILE).unwrap();
        let file_id = store
            .insert(&crate::crawler::Candidate {
                path: "/repo/big.rs".into(),
                kind: FileKind::Code,
                size: 200_000,
                mtime: 1.0,
                inode: 1,
                device: 1,
            })
            .unwrap();
        store
            .transaction(|| {
                for stretch in 0..340usize {
                    let first = (stretch * 10 + 1) as f64;
                    let last = (stretch * 10 + 5) as f64;
                    store.add_segment(
                        file_id,
                        SegmentKind::Lines,
                        Modality::Text,
                        Some(first),
                        Some(last),
                        None,
                        Some("    let out = target_helper_fn(x);"),
                        None,
                    )?;
                }
                store.add_segment(
                    file_id,
                    SegmentKind::Lines,
                    Modality::Text,
                    Some(3501.0),
                    Some(3510.0),
                    None,
                    Some("pub fn target_helper_fn(x: usize) -> usize {\n    x + 1\n}"),
                    None,
                )?;
                Ok(())
            })
            .unwrap();

        let mut searcher = Searcher::new(store, false).unwrap();
        let hits = searcher.search("target_helper_fn", None, None, 5, 2.0, None, false).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].loc, Some(3501.0));
        assert_eq!(hits[0].focus, Some(3501.0));
    }
}
