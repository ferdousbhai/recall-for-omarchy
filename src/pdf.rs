//! PDFs through poppler: text 50 pages at a time (one pdftotext run each), pictures of pages one at a time, and which
//! pages are read as text, rendered for the vision encoder, or read by OCR.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::ocr;
use crate::text::{self, PageTextProblem, ARABIC};
use crate::tools::{self, ExtractError, Result};

pub struct PdfFile {
    path: PathBuf,
    pub page_count: usize,
    pub title: Option<String>,
    texts: HashMap<usize, String>,
}

const TEXT_STEP: usize = 50;

fn fields(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.to_string(), value.trim().to_string()))
        .collect()
}

/// The page count alone (for estimates), or None when poppler can't open the file.
pub fn page_count(path: &Path) -> Option<usize> {
    let info = tools::run("pdfinfo", &[path.to_string_lossy().as_ref()]).ok()?;
    if !info.ok() {
        return None;
    }
    fields(&info.text()).get("Pages")?.parse().ok()
}

impl PdfFile {
    pub fn open(path: &Path) -> Result<Self> {
        let info = tools::run("pdfinfo", &["-enc", "UTF-8", &path.to_string_lossy()])?;
        if !info.ok() {
            if info.stderr.to_lowercase().contains("password") {
                return Err(ExtractError::Locked);
            }
            return Err(ExtractError::Unreadable(format!("can't open PDF: {}", info.complaint())));
        }
        let fields = fields(&info.text());
        Ok(Self {
            path: path.to_path_buf(),
            page_count: fields.get("Pages").and_then(|n| n.parse().ok()).unwrap_or(0),
            title: fields.get("Title").filter(|title| !title.is_empty()).cloned(),
            texts: HashMap::new(),
        })
    }

    /// Page `index`'s text (from 0).
    pub fn text(&mut self, index: usize) -> Result<String> {
        if let Some(text) = self.texts.get(&index) {
            return Ok(text.clone());
        }
        let (first, last) = (index, (index + TEXT_STEP).min(self.page_count).saturating_sub(1));
        self.texts.clear(); // only the stretch being read is kept
        let read = tools::run(
            "pdftotext",
            &["-enc", "UTF-8", "-f", &(first + 1).to_string(), "-l", &(last + 1).to_string(),
              &self.path.to_string_lossy(), "-"],
        )?;
        if !read.ok() {
            return Err(ExtractError::Unreadable(format!("can't read the PDF's text: {}", read.complaint())));
        }
        // A form feed ends each page.
        for (offset, page) in read.text().split('\u{0C}').enumerate() {
            if first + offset <= last {
                self.texts.insert(first + offset, page.to_string());
            }
        }
        Ok(self.texts.get(&index).cloned().unwrap_or_default())
    }

    /// Page `index` as a PNG in `folder`, fitted into a square of `pixels`.
    pub fn render(&self, index: usize, pixels: u32, folder: &Path) -> Result<PathBuf> {
        let base = folder.join(crate::paths::unique_name());
        let page = (index + 1).to_string();
        let made = tools::run(
            "pdftoppm",
            &["-f", &page, "-l", &page, "-png", "-scale-to", &pixels.to_string(), "-singlefile",
              &self.path.to_string_lossy(), &base.to_string_lossy()],
        )?;
        let out = base.with_extension("png");
        if !made.ok() || !out.exists() {
            return Err(ExtractError::Unreadable(format!("can't draw page {page}: {}", made.complaint())));
        }
        Ok(out)
    }
}

#[derive(Clone, Debug)]
pub struct Page {
    /// From 1.
    pub number: usize,
    /// May be empty for scans.
    pub text: String,
    /// Set when the page had too little text and was rendered for the vision encoder.
    pub image_path: Option<String>,
    /// The text came from OCR: a scan, or a text layer that was garbled (`LostLetters`).
    pub ocr: bool,
    /// Text read in glyph order (`GlyphOrder`): too garbled to show or match words against, but enough of its words
    /// survive for a meaning vector beside the page's picture.
    pub garbled: Option<String>,
}

pub struct Read {
    pub pages: Vec<Page>,
    pub total: usize,
    pub title: Option<String>,
    /// The first thing that went wrong with a page, when some of what's in the file couldn't be read.
    pub problem: Option<String>,
}

enum PageTask {
    Ready(Page),
    Render {
        index: usize,
        page_text: String,
        garbled: Option<String>,
        try_arabic_ocr: bool,
    },
}

/// The page as far as it could be read, and what went wrong if that isn't all of it.
fn render_page_task(document: &PdfFile, task: PageTask, min_text: usize, render_pixels: u32, folder: &Path)
    -> (Option<Page>, Option<String>) {
    let mut problem = None;
    let (index, mut page_text, garbled, try_arabic_ocr) = match task {
        PageTask::Ready(page) => return (Some(page), None),
        PageTask::Render { index, page_text, garbled, try_arabic_ocr } => (index, page_text, garbled, try_arabic_ocr),
    };
    if try_arabic_ocr {
        let read = document.render(index, 2000, folder).map_err(|error| error.to_string()).and_then(|image| {
            let read = ocr::text(&image);
            let _ = std::fs::remove_file(&image);
            read
        });
        match read {
            Ok(read) if text::length_chars(&read) >= min_text
                && PageTextProblem::check(&read).is_none()
                && read.chars().any(|ch| ARABIC.contains(&(ch as u32))) =>
            {
                return (Some(Page { number: index + 1, text: read, image_path: None, ocr: true, garbled: None }), None);
            }
            Ok(_) => {}
            Err(why) => problem = Some(why),
        }
        if text::length_chars(&page_text) >= min_text {
            return (Some(Page { number: index + 1, text: page_text, image_path: None, ocr: false, garbled: None }), problem);
        }
    }
    let image = match document.render(index, render_pixels, folder) {
        Ok(image) => image,
        Err(error) => return (None, Some(error.to_string())),
    };
    // A scan or a slide: its picture has the meaning, and what's written on it comes from OCR, for search by
    // words as in screenshots. Not for glyph-order pages: OCR can't read them.
    let mut read = false;
    if garbled.is_none() {
        match ocr::text(&image) {
            Ok(found) if text::length_chars(&found) > text::length_chars(&page_text) => {
                page_text = found;
                read = true;
            }
            Ok(_) => {}
            Err(why) => problem = Some(why),
        }
    }
    let page = Page {
        number: index + 1,
        text: page_text,
        image_path: Some(image.to_string_lossy().into_owned()),
        ocr: read,
        garbled,
    };
    (Some(page), problem)
}

/// Reads the pages in `range(page_count)` (from 0). Pages with real text become text; scans and slides are rendered,
/// and what's written on them comes from OCR, for search by words. Text layers read garbled are replaced: by OCR
/// where letters were lost (Arabic ligatures), by the rendered page where the words came out in glyph order (Bengali,
/// which the OCR can't read).
pub fn pages(path: &Path, range: impl FnOnce(usize) -> Range<usize>, min_text: usize, render_pixels: u32, folder: &Path)
    -> Result<Read> {
    let mut document = PdfFile::open(path)?;
    let total = document.page_count;
    let wanted = range(total);
    let wanted = wanted.start.min(total)..wanted.end.min(total);
    let mut tasks = Vec::with_capacity(wanted.len());
    let mut render_count = 0usize;
    let mut problem = None;
    let reads_arabic = ocr::reads_arabic();
    for index in wanted {
        let mut page_text = match document.text(index) {
            Ok(text) => text.trim().to_string(),
            Err(error) => {
                problem.get_or_insert(error.to_string());
                String::new() // read from its picture instead
            }
        };
        let garbling = PageTextProblem::check(&page_text);
        if let (Some(PageTextProblem::LostLetters), Err(why)) = (&garbling, &reads_arabic) {
            problem.get_or_insert(why.clone());
        }
        match garbling {
            Some(PageTextProblem::LostLetters) if matches!(reads_arabic, Ok(true)) => {
                render_count += 1;
                tasks.push(PageTask::Render { index, page_text, garbled: None, try_arabic_ocr: true });
            }
            Some(PageTextProblem::LostLetters) | None if text::length_chars(&page_text) >= min_text => {
                tasks.push(PageTask::Ready(Page { number: index + 1, text: page_text, image_path: None, ocr: false, garbled: None }));
            }
            Some(PageTextProblem::GlyphOrder) => {
                let garbled = Some(std::mem::take(&mut page_text));
                render_count += 1;
                tasks.push(PageTask::Render { index, page_text, garbled, try_arabic_ocr: false });
            }
            _ => {
                render_count += 1;
                tasks.push(PageTask::Render { index, page_text, garbled: None, try_arabic_ocr: false });
            }
        }
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(4)
        .min(render_count);
    let read: Vec<(Option<Page>, Option<String>)> = if workers <= 1 {
        tasks
            .into_iter()
            .map(|task| render_page_task(&document, task, min_text, render_pixels, folder))
            .collect()
    } else {
        let next = AtomicUsize::new(0);
        let tasks_ref: Vec<Mutex<Option<PageTask>>> = tasks.into_iter().map(|t| Mutex::new(Some(t))).collect();
        let results: Vec<Mutex<(Option<Page>, Option<String>)>> =
            (0..tasks_ref.len()).map(|_| Mutex::new((None, None))).collect();
        let document_ref = &document;
        std::thread::scope(|scope| {
            let run = || loop {
                let slot = next.fetch_add(1, Ordering::Relaxed);
                if slot >= tasks_ref.len() {
                    break;
                }
                let task = tasks_ref[slot].lock().unwrap().take().unwrap();
                let page = render_page_task(document_ref, task, min_text, render_pixels, folder);
                *results[slot].lock().unwrap() = page;
            };
            for _ in 1..workers {
                scope.spawn(run);
            }
            run();
        });
        results.into_iter().map(|slot| slot.into_inner().unwrap()).collect()
    };
    let mut pages = Vec::with_capacity(read.len());
    for (page, why) in read {
        pages.extend(page);
        problem = problem.or(why);
    }
    Ok(Read { pages, total, title: document.title, problem })
}
