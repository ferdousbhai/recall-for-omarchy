//! Hybrid search: meaning (EmbeddingGemma's vectors) + words (FTS5).
//!
//! Meaning is the model's cosine similarity, put on one scale per query (`meaning`): every vector is scored anyway, so
//! the distribution comes for free, and only segments that stand out (`z_gate`) count as meaning matches. That also
//! gives an honest "nothing found". Words rescue what a vector can't hold exactly: codes, IDs and names.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::LazyLock;

use anyhow::Result;
use rusqlite::{params, OptionalExtension};

use crate::code;
use crate::model::{FileKind, IndexOptions, Modality, SegmentKind};
use crate::store::{self, Info, Store};
use crate::text;
use crate::vectors::{self, VectorStorage, DIMENSION};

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

/// How much finding the query's words counts against meaning (`search`). Code's words count for less: they're
/// everywhere in code ("app", "running", "location"), and a stretch that shares a few of them beat the one that does
/// what the query says.
pub const WORD_WEIGHT: f64 = 2.0;
pub const CODE_WORD_WEIGHT: f64 = 1.0;

/// Packed per-row metadata bits: low 2 bits hold `Modality as u8` (0..=3), bit 2 marks whether the row sets the scale.
const MODALITY_MASK: u8 = 0x03;
const SETS_SCALE_BIT: u8 = 0x04;

pub struct Searcher {
    pub store: Store,
    matrix: Option<VectorStorage>,
    /// Dense file index per vector row (indexes `file_ids` and `file_kinds`).
    row_file_idx: Vec<u32>,
    row_segment: Vec<i64>,
    /// Packed `modality | (sets_scale << 2)` per vector row (`sets_scale` is false for later passes of long files).
    row_meta: Vec<u8>,
    file_ids: Vec<i64>,
    file_kinds: Vec<FileKind>,
    file_idx: HashMap<i64, u32>,
    big_pdfs: HashSet<i64>,
    /// Reusable scratch buffer for vector dot-product scores.
    scores_buf: Vec<f32>,
    /// SQLite `(PRAGMA data_version, total_changes)` when `file_*` and `matrix` were last loaded, so no-op
    /// `invalidate()` / `reload()` calls skip re-scanning unchanged databases.
    files_version: Option<(i64, u64)>,
    vectors_version: Option<(i64, u64)>,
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
            file_ids: Vec::new(),
            file_kinds: Vec::new(),
            file_idx: HashMap::new(),
            big_pdfs: HashSet::new(),
            scores_buf: Vec::new(),
            files_version: None,
            vectors_version: None,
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
        self.row_file_idx.len()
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

    /// Reads the files and all vectors again (after indexing added some).
    pub fn reload(&mut self) -> Result<()> {
        let version = self.db_version()?;
        if self.vectors_loaded && self.vectors_version == Some(version) {
            return Ok(());
        }
        self.release_vectors();
        if self.files_version != Some(version) {
            self.reload_files()?;
        }
        // `COUNT(*)` without a BLOB predicate uses the covering `segments_file` index instead of scanning every
        // 1.5 KB vector row twice; subtracting the one `name` segment per file gives a tight capacity estimate.
        let total_segments: i64 =
            self.store.db.prepare_cached("SELECT COUNT(*) FROM segments")?.query_row([], |row| row.get(0))?;
        if total_segments <= 0 {
            self.vectors_loaded = true;
            self.vectors_version = Some(self.db_version()?);
            return Ok(());
        }
        let est = (total_segments as usize).saturating_sub(self.file_ids.len());
        let mut matrix = VectorStorage::new(est);
        self.row_file_idx.reserve(est);
        self.row_segment.reserve(est);
        self.row_meta.reserve(est);
        let steps = IndexOptions::default();
        let pdf_step = steps.pdf_step as i64;
        let doc_step = steps.doc_step as i64;
        let chunk_str = SegmentKind::Chunk.as_str();
        // `reload_files` already read `files` (kind and big-PDF status), so this scans `segments` directly
        // without a per-segment B-tree lookup on `files` or `json_extract` per row.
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
            vectors::extend_halves_le(&mut matrix.halves, blob);
            self.row_segment.push(row.get(0)?);
            self.row_file_idx.push(file_idx);
            let modality = Modality::parse(row.get_ref(2)?.as_str_or_null()?.unwrap_or(""));
            // Past the first step of a long PDF (its pages) or document (its chunks).
            let kind = row.get_ref(4)?.as_str_or_null()?;
            let place = row.get::<_, Option<f64>>(5)?.map_or(0, |loc| loc as i64);
            let chunk = kind == Some(chunk_str);
            let later = if self.file_kinds[file_idx as usize] == FileKind::Pdf {
                !chunk && is_big_pdf && place > pdf_step
            } else {
                chunk && place > doc_step
            };
            self.row_meta.push((modality as u8) | if later { 0 } else { SETS_SCALE_BIT });
        }
        drop(cursor);
        drop(statement);
        matrix.rows = self.row_file_idx.len();
        if matrix.rows > 0 {
            self.matrix = Some(matrix);
        }
        self.vectors_loaded = true;
        self.vectors_version = Some(self.db_version()?);
        Ok(())
    }

    /// Refresh keyword metadata now; load updated vectors only when semantic search needs them.
    pub fn invalidate(&mut self) -> Result<()> {
        self.release_vectors();
        self.reload_files()
    }

    /// Like `invalidate`, but leaves loaded vectors in memory when the SQLite database has not changed since they were
    /// loaded. Returns `true` when metadata/vectors were actually invalidated.
    pub fn invalidate_if_changed(&mut self) -> Result<bool> {
        let version = self.db_version()?;
        if self.vectors_loaded && self.vectors_version == Some(version) {
            return Ok(false);
        }
        if !self.vectors_loaded && self.files_version == Some(version) {
            return Ok(false);
        }
        self.invalidate()?;
        Ok(true)
    }

    /// Frees the vectors' memory; keyword search keeps working.
    pub fn release_vectors(&mut self) {
        self.matrix = None;
        self.row_file_idx = Vec::new();
        self.row_segment = Vec::new();
        self.row_meta = Vec::new();
        self.scores_buf = Vec::new();
        self.vectors_loaded = false;
        self.vectors_version = None;
    }

    fn reload_files(&mut self) -> Result<()> {
        let version = self.db_version()?;
        self.file_ids.clear();
        self.file_kinds.clear();
        self.file_idx.clear();
        self.big_pdfs.clear();
        let big_pdf_pages = IndexOptions::default().big_pdf_pages as i64;
        let mut statement = self.store.db.prepare_cached(
            "SELECT id, kind, CASE WHEN kind = 'pdf' THEN CAST(json_extract(info, '$.pages') AS INTEGER) ELSE 0 END \
             FROM files",
        )?;
        let mut cursor = statement.query([])?;
        while let Some(row) = cursor.next()? {
            let id: i64 = row.get(0)?;
            if let Some(kind) = FileKind::parse(row.get_ref(1)?.as_str()?) {
                let idx = self.file_ids.len() as u32;
                self.file_ids.push(id);
                self.file_kinds.push(kind);
                self.file_idx.insert(id, idx);
                if kind == FileKind::Pdf && row.get::<_, Option<i64>>(2)?.unwrap_or(0) > big_pdf_pages {
                    self.big_pdfs.insert(id);
                }
            }
        }
        drop(cursor);
        drop(statement);
        self.vector_source = self.store.meta("vector_source")?;
        self.files_version = Some(version);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search(&mut self, text: &str, query_vector: Option<&[f32]>, kinds: Option<&HashSet<FileKind>>,
                  limit: usize, z_gate: f64, word_weight: Option<f64>, prefix_last: bool) -> Result<Vec<SearchHit>> {
        let is_code = self.is_code();
        let word_weight = word_weight.unwrap_or(if is_code { CODE_WORD_WEIGHT } else { WORD_WEIGHT });
        self.last_text_scale = None;
        if query_vector.is_some() && !self.vectors_loaded {
            self.reload()?;
        }
        let allowed_mask: u8 = match kinds {
            None => u8::MAX,
            Some(kinds) => kinds.iter().fold(0u8, |mask, &kind| mask | (1u8 << (kind as u8))),
        };
        let kind_allowed = |kind: FileKind| (allowed_mask & (1u8 << (kind as u8))) != 0;

        // Words first: FTS5 with Porter stemming over file names, folder names, OCR, page and document text. A name
        // from code ("quantize_row_q8_0_ref") is matched as one phrase, as it's written. Snippets are fetched later
        // only for the final hits that actually display them, avoiding snippet work across every FTS candidate row.
        let query_words = words_of(text);
        let terms = terms_from_words(&query_words);
        let identifier = if is_code { code::identifier(text) } else { None };
        let mut words: Vec<WordMatch> = Vec::new();
        let mut coverage: HashMap<i64, f64> = HashMap::new(); // share of the query's words found anywhere in the file
        let patterns = match &identifier {
            Some(identifier) => vec![code::phrase(identifier)],
            None => patterns(&terms, prefix_last),
        };
        let fts_expr = if patterns.is_empty() { String::new() } else { patterns.join(" OR ") };
        if !patterns.is_empty() {
            let mut seen = HashSet::with_capacity(128);
            // Rank the top 1000 FTS hits before probing `segments` (whose pages hold 1.5 KB vector blobs),
            // so rows past the top 1000 (and past our 100 unique files) never touch `segments`.
            let mut statement = self.store.db.prepare_cached(
                "SELECT s.file, top.id FROM \
                 (SELECT rowid AS id, bm25(fts, 3.0, 1.0) AS r FROM fts WHERE fts MATCH ? ORDER BY r LIMIT 1000) top \
                 JOIN segments s ON s.id = top.id ORDER BY top.r",
            )?;
            let mut cursor = statement.query([&fts_expr])?;
            while let Some(row) = cursor.next()? {
                let file: i64 = row.get(0)?;
                let allowed = allowed_mask == u8::MAX
                    || self.file_idx.get(&file).is_some_and(|&idx| kind_allowed(self.file_kinds[idx as usize]));
                if !allowed || !seen.insert(file) {
                    continue;
                }
                words.push(WordMatch { file, segment: row.get(1)? });
                if words.len() >= 100 {
                    break;
                }
            }
            drop(cursor);
            drop(statement);
            if !words.is_empty() {
                if patterns.len() == 1 {
                    coverage.reserve(words.len());
                    for word in &words {
                        coverage.insert(word.file, 1.0);
                    }
                } else {
                    // Resolve segment -> word index for the <= 100 matched files once via the covering `segments_file`
                    // index, then scan each pattern's FTS rowids without touching the vector-heavy `segments` table.
                    let mut file_to_slot: HashMap<i64, u16> = HashMap::with_capacity(words.len());
                    let mut seg_sql = String::with_capacity(48 + words.len() * 8);
                    seg_sql.push_str("SELECT id, file FROM segments WHERE file IN (");
                    for (i, word) in words.iter().enumerate() {
                        file_to_slot.insert(word.file, i as u16);
                        if i > 0 {
                            seg_sql.push(',');
                        }
                        let _ = write!(seg_sql, "{}", word.file);
                    }
                    seg_sql.push(')');
                    let mut seg_to_slot: HashMap<i64, u16> = HashMap::with_capacity(words.len() * 8);
                    let mut min_seg = i64::MAX;
                    let mut max_seg = i64::MIN;
                    {
                        let mut seg_stmt = self.store.db.prepare(&seg_sql)?;
                        let mut seg_rows = seg_stmt.query([])?;
                        while let Some(row) = seg_rows.next()? {
                            let seg_id: i64 = row.get(0)?;
                            let file_id: i64 = row.get(1)?;
                            if let Some(&slot) = file_to_slot.get(&file_id) {
                                seg_to_slot.insert(seg_id, slot);
                                min_seg = min_seg.min(seg_id);
                                max_seg = max_seg.max(seg_id);
                            }
                        }
                    }
                    let mut fts_stmt = self.store.db.prepare_cached("SELECT rowid FROM fts WHERE fts MATCH ?")?;
                    let mut hit_counts = vec![0u16; words.len()];
                    let mut seen_slot = vec![0u16; words.len()];
                    for (gen_idx, pattern) in patterns.iter().enumerate() {
                        let stamp = (gen_idx + 1) as u16;
                        let mut matched = 0usize;
                        let mut rows = fts_stmt.query([pattern])?;
                        while let Some(row) = rows.next()? {
                            let seg_id: i64 = row.get(0)?;
                            if seg_id < min_seg || seg_id > max_seg {
                                continue;
                            }
                            if let Some(&slot) = seg_to_slot.get(&seg_id) {
                                let s = slot as usize;
                                if seen_slot[s] != stamp {
                                    seen_slot[s] = stamp;
                                    hit_counts[s] += 1;
                                    matched += 1;
                                    if matched == words.len() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    let denom = patterns.len() as f64;
                    coverage.reserve(words.len());
                    for (word, &hits) in words.iter().zip(&hit_counts) {
                        if hits > 0 {
                            coverage.insert(word.file, f64::from(hits) / denom);
                        }
                    }
                }
            }
        }

        // Meaning: score every vector on this query's scale (`meaning`), keep each file's best segment.
        // Only files reaching `z_gate` or matched by keywords can enter `candidates`, so rows below a conservative
        // per-modality threshold for non-keyword files are skipped with one float compare and zero hashing.
        let mut best: HashMap<i64, Best> = HashMap::new();
        if let (Some(query), Some(matrix)) = (query_vector, &self.matrix) {
            if query.len() == DIMENSION && !self.row_file_idx.is_empty() {
                matrix.score_into(query, &mut self.scores_buf);
                let scores = &self.scores_buf;
                let (offsets, deviation) = meaning_scale_meta(scores, &self.row_meta);
                self.last_text_scale = Some((offsets[Modality::Text as usize], deviation));
                let inv_deviation = 1.0 / deviation;
                let gate_f32 = if z_gate.is_finite() {
                    [
                        (offsets[0] + z_gate * deviation - 1e-4) as f32,
                        (offsets[1] + z_gate * deviation - 1e-4) as f32,
                        (offsets[2] + z_gate * deviation - 1e-4) as f32,
                        (offsets[3] + z_gate * deviation - 1e-4) as f32,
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
                for (row, &score) in scores.iter().enumerate() {
                    let m = (self.row_meta[row] & MODALITY_MASK) as usize;
                    let fidx = self.row_file_idx[row] as usize;
                    if score < gate_f32[m] && (!has_words || (word_bits[fidx >> 6] & (1u64 << (fidx & 63))) == 0) {
                        continue;
                    }
                    if allowed_mask != u8::MAX && !kind_allowed(file_kinds[fidx]) {
                        continue;
                    }
                    let z = (f64::from(score) - offsets[m]) * inv_deviation;
                    let file = file_ids[fidx];
                    best.entry(file)
                        .and_modify(|entry| {
                            if z > entry.z {
                                *entry = Best { z, cosine: f64::from(score), row };
                            }
                        })
                        .or_insert(Best { z, cosine: f64::from(score), row });
                }
            }
        }

        // A file qualifies by standing out in meaning, or by containing at least half of the query's words.
        // Score: meaning z + a bonus that grows with word coverage, + 1 for the kind the query asks for.
        // One common word can't beat a strong meaning match; all the words of an exact lookup usually do.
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
        let mut scored: Vec<(i64, f64)> = candidates
            .into_iter()
            .map(|file| {
                let z = best.get(&file).map_or(0.0, |best| best.z).max(0.0);
                let mut score =
                    meaning_weight * z + words_weight * coverage.get(&file).copied().unwrap_or(0.0).powf(1.5);
                if !hinted.is_empty()
                    && self.file_idx.get(&file).is_some_and(|&idx| hinted.contains(&self.file_kinds[idx as usize]))
                {
                    score += 1.0;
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
            let semantic = best.get(&file).copied();
            let keyword = word_rank.get(&file);
            // Point at the best meaning segment if it stands out; else at the segment the words matched.
            let use_meaning = semantic.is_some_and(|semantic| semantic.z >= z_gate || keyword.is_none());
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
            let Some((path, kind, modified, size, info)) = self
                .store
                .db
                .prepare_cached("SELECT path, kind, mtime, size, info FROM files WHERE id = ?")?
                .query_row([file], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        FileKind::parse(row.get_ref(1)?.as_str()?).unwrap_or(FileKind::Doc),
                        row.get::<_, f64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get_ref(4)?.as_str_or_null()?.and_then(store::parse_info).unwrap_or_default(),
                    ))
                })
                .optional()?
            else {
                continue;
            };
            let Some((segment_kind, loc, loc_end, stored_excerpt)) = self
                .store
                .db
                .prepare_cached("SELECT kind, loc, loc_end, excerpt FROM segments WHERE id = ?")?
                .query_row([segment_id], |row| {
                    Ok((
                        SegmentKind::parse(row.get_ref(0)?.as_str()?).unwrap_or(SegmentKind::Name),
                        row.get::<_, Option<f64>>(1)?,
                        row.get::<_, Option<f64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .optional()?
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
                path,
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
                info,
                focus,
            });
        }
        Ok(hits)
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
                 WHERE fts MATCH ? AND s.file = ? ORDER BY s.loc LIMIT 300",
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

    /// Source path for checking a passage against the desktop's current folder selection.
    pub fn path_of_segment(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .store
            .db
            .prepare_cached("SELECT f.path FROM segments s JOIN files f ON f.id = s.file WHERE s.id = ?")?
            .query_row([id], |row| row.get(0))
            .optional()?)
    }

    /// The text of a page, a document's passage or a screenshot's OCR, as it's written: the preview shows the part of a
    /// document that matched.
    pub fn text_of_segment(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .store
            .db
            .prepare_cached("SELECT coalesce(original, body) FROM fts WHERE rowid = ?")?
            .query_row([id], |row| row.get(0))
            .optional()?
            .flatten())
    }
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
fn scale_from_moments(sum: [f64; 4], sum_sq: [f64; 4], count: [usize; 4]) -> ([f64; 4], [f64; 4], f64) {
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
    let squares: f64 = (0..4)
        .map(|idx| {
            let n = count[idx] as f64;
            let o = offsets[idx];
            sum_sq[idx] - 2.0 * o * sum[idx] + n * o * o
        })
        .sum();
    let deviation = (squares.max(0.0) / denom).sqrt().max(0.02);
    (means, offsets, deviation)
}

/// Computes per-modality offsets and shared standard deviation in a single pass over packed `row_meta`.
fn meaning_scale_meta(scores: &[f32], meta: &[u8]) -> ([f64; 4], f64) {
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
    let (_, offsets, deviation) = scale_from_moments(sum, sum_sq, count);
    (offsets, deviation)
}

/// Computes per-modality means, offsets (`means[m] + mean`) and shared standard deviation over `sets_scale` in one pass.
fn meaning_stats(scores: &[f32], modality: &[Modality], sets_scale: Option<&[bool]>) -> ([f64; 4], [f64; 4], f64) {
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
    let (_, offsets, deviation) = meaning_stats(scores, modality, sets_scale);
    let inv_deviation = 1.0 / deviation;
    scores
        .iter()
        .zip(modality)
        .map(|(&score, &m)| (f64::from(score) - offsets[m as usize]) * inv_deviation)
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
        let dir = tempfile::tempdir().unwrap();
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
        let dir = tempfile::tempdir().unwrap();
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
    fn invalidate_keeps_vectors_when_unchanged_and_drops_when_modified() {
        let dir = tempfile::tempdir().unwrap();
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

        // No database changes: invalidate_if_changed keeps loaded vectors hot in memory.
        assert!(!searcher.invalidate_if_changed().unwrap());
        assert!(searcher.vectors_loaded);
        assert_eq!(searcher.vector_count(), 1);

        // A write from another connection bumps PRAGMA data_version and invalidates loaded vectors.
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
        assert!(!searcher.vectors_loaded);
        searcher.reload().unwrap();
        assert_eq!(searcher.vector_count(), 2);

        // A write on the searcher's own connection bumps total_changes and also invalidates.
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
        assert!(!searcher.vectors_loaded);
        searcher.reload().unwrap();
        assert_eq!(searcher.vector_count(), 3);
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
        // Cross-check variance against explicit two-pass sum of squares.
        let mut sq = 0.0f64;
        let mut n = 0usize;
        for ((&s, &m), &in_scale) in scores.iter().zip(&modalities).zip(&sets) {
            if in_scale {
                let d = f64::from(s) - offsets[m as usize];
                sq += d * d;
                n += 1;
            }
        }
        let expected_dev = (sq / n as f64).sqrt().max(0.02);
        assert!((dev - expected_dev).abs() < 1e-12, "dev={dev} expected={expected_dev}");
    }
}
