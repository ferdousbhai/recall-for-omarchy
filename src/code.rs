//! Code for the code index: a source file, a repo's doc or a notebook, cut into stretches of whole lines (a notebook's
//! into whole cells) that the model reads one at a time, each knowing where it is, so that a result opens there.
//! And names in code: a query that's a name finds it exactly, and the place that defines it rather than every place
//! that uses it.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use crate::folders;
use crate::model::IndexOptions;
use crate::paths;
use crate::rules;
use crate::tools::{ExtractError, Result};

/// A stretch of a file: its text, and its first and last lines (or cells), from 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Piece {
    pub text: String,
    pub first: usize,
    pub last: usize,
}

pub struct File {
    pub pieces: Vec<Piece>,
    /// For the model, the file's title: its path in its repo ("payments/retry.py" in the "billing" repo reads
    /// "billing/payments/retry.py"), which says more about code than its name alone.
    pub title: String,
    /// The repo (or code project) it's in, if any.
    pub repo: Option<String>,
    pub lines: usize,
    /// A notebook's cells (code and notes; outputs are never read). None for anything else.
    pub cells: Option<usize>,
}

/// Splits a single line longer than `size` characters into pieces of at most `size` characters,
/// breaking at whitespace in the second half when possible so words stay intact for FTS5 and
/// semantic search without truncating any text.
fn split_long_line(line: &str, size: usize) -> Vec<String> {
    let limit = size.max(1);
    let mut out = Vec::new();
    let mut rest = line;
    while !rest.is_empty() {
        let mut split_at = rest.len();
        let mut last_ws: Option<(usize, usize)> = None;
        for (char_idx, (byte_idx, ch)) in rest.char_indices().enumerate() {
            if char_idx == limit {
                split_at = byte_idx;
                break;
            }
            if ch.is_whitespace() {
                last_ws = Some((byte_idx, char_idx));
            }
        }
        if split_at < rest.len() {
            if let Some((ws_byte, ws_chars)) = last_ws {
                if ws_chars > limit / 2 {
                    split_at = ws_byte;
                }
            }
        }
        let piece = rest[..split_at].trim_end();
        if !piece.is_empty() {
            out.push(piece.to_string());
        }
        rest = rest[split_at..].trim_start();
    }
    out
}

pub fn read(path: &Path, options: &IndexOptions) -> Result<File> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let ext = rules::extension(path);
    let byte_limit = if ext == "ipynb" {
        options.max_notebook_bytes.max(0) as u64
    } else {
        options.max_code_bytes.max(0) as u64
    };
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
    let mut data = Vec::new();
    file.take(byte_limit.saturating_add(1))
        .read_to_end(&mut data)
        .map_err(|error| ExtractError::Unreadable(error.to_string()))?;
    if data.len() as u64 > byte_limit {
        return Err(ExtractError::LeftOut("too big to be written by hand".into()));
    }
    let (repo, title) = place(&path.to_string_lossy());
    if ext == "ipynb" {
        let cells = notebook_cells(&data)?;
        let text = cells.join("\n");
        // As for any code: more than this was written by a program (data pasted into a cell).
        if text.len() as i64 > options.max_code_bytes {
            return Err(ExtractError::LeftOut(format!("cells over {} MB", options.max_code_bytes >> 20)));
        }
        check(&text, true)?;
        return Ok(File {
            pieces: cells_to_pieces(&cells, options.code_stretch),
            title,
            repo,
            lines: line_count(&text),
            cells: Some(cells.len()),
        });
    }
    if data.iter().take(8000).any(|byte| *byte == 0) {
        return Err(ExtractError::LeftOut("not text".into()));
    }
    let text = match String::from_utf8(data) {
        Ok(text) => text,
        Err(error) => error.into_bytes().iter().map(|byte| *byte as char).collect(),
    };
    check(&text, rules::is_source_extension(&ext))?;
    Ok(File { pieces: lines(&text, options.code_stretch), title, repo, lines: line_count(&text), cells: None })
}

/// Code that's no use to read: it holds a private key, or (`source`: code, not a repo's notes) a program wrote it (its
/// generator says so at the top) or it's minified.
pub fn check(text: &str, source: bool) -> Result<()> {
    if text.contains("PRIVATE KEY-----") {
        return Err(ExtractError::LeftOut("holds a private key".into()));
    }
    if !source {
        return Ok(());
    }
    let top = match text.char_indices().nth(1000) {
        Some((at, _)) => &text[..at],
        None => text,
    };
    for mark in ["DO NOT EDIT", "@generated", "Code generated by", "Autogenerated by", "Generated by the protocol"] {
        if top.contains(mark) {
            return Err(ExtractError::LeftOut(format!("made by a program (“{mark}”)")));
        }
    }
    // Minified: few lines, and long ones (a bundle can be one line of 100,000 characters).
    let lines = line_count(text).max(1);
    let characters = if text.is_ascii() { text.len() } else { text.chars().count() };
    if characters / lines > 300
        && text.split('\n').any(|line| if line.is_ascii() { line.len() } else { line.chars().count() } > 3000)
    {
        return Err(ExtractError::LeftOut(format!("minified ({} characters a line)", characters / lines)));
    }
    Ok(())
}

pub fn line_count(text: &str) -> usize {
    let count = text.bytes().filter(|byte| *byte == b'\n').count();
    if text.ends_with('\n') || text.is_empty() {
        count
    } else {
        count + 1
    }
}

/// A text's lines, "\r\n" or "\n" ending each.
fn split_lines(text: &str) -> Vec<&str> {
    text.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).collect()
}

/// Lines that close a block (shell, Ruby, Lua, Objective-C, the C preprocessor).
const CLOSERS: [&str; 8] = ["end", "fi", "done", "esac", "@end", "#endif", "end;", "end)"];

/// Stretches of whole lines, each at most `size` characters (a longer line is split into multiple pieces
/// pointing at that line so no text is lost from FTS5 or embeddings). A stretch ends,
/// when it can, where the code does: before a line that starts a new block at the left margin, or after a blank line,
/// in its last 60%. One that had to stop in the middle of a block hands its last two lines on to the next, so whatever
/// spans the cut is read whole once.
pub fn lines(text: &str, size: usize) -> Vec<Piece> {
    let mut lines = split_lines(text);
    if lines.last() == Some(&"") {
        lines.pop(); // the final newline
    }
    let count = lines.len();
    const FLAG_BLANK: u8 = 1;
    const FLAG_STARTS_BLOCK: u8 = 2;
    let mut offsets = Vec::with_capacity(count + 1); // characters before each line (each with its newline)
    let mut flags = Vec::with_capacity(count);
    offsets.push(0usize);
    for &line in &lines {
        let len = if line.is_ascii() { line.len() } else { line.chars().count() };
        offsets.push(offsets.last().unwrap() + len + 1);
        let mut flag = 0u8;
        if line.is_ascii() {
            if line.bytes().all(|b| b.is_ascii_whitespace()) {
                flag |= FLAG_BLANK;
            } else {
                let first = line.as_bytes()[0];
                if !first.is_ascii_whitespace()
                    && !matches!(first, b'}' | b')' | b']')
                    && !CLOSERS.contains(&line.trim_matches([' ', '\t']))
                {
                    flag |= FLAG_STARTS_BLOCK;
                }
            }
        } else if line.chars().all(char::is_whitespace) {
            flag |= FLAG_BLANK;
        } else if let Some(first) = line.chars().next() {
            if !first.is_whitespace() && !"}])".contains(first) && !CLOSERS.contains(&line.trim_matches([' ', '\t'])) {
                flag |= FLAG_STARTS_BLOCK;
            }
        }
        flags.push(flag);
    }
    let blank = |index: usize| (flags[index] & FLAG_BLANK) != 0;
    let starts_block = |index: usize| (flags[index] & FLAG_STARTS_BLOCK) != 0;

    let mut pieces = Vec::new();
    let mut start = 0;
    while start < count {
        while start < count && blank(start) {
            start += 1;
        }
        if start >= count {
            break;
        }
        let mut end = start + 1; // the stretch is lines[start..end]
        while end < count && offsets[end + 1] - offsets[start] <= size {
            end += 1;
        }
        let mut natural = end >= count;
        if !natural {
            // Where the code breaks by itself, keeping at least 40% of a stretch: a new block after a blank line
            // first, then any blank line or new block.
            let floor = offsets[start] + size * 2 / 5;
            let last_break = |is_break: &dyn Fn(usize) -> bool| {
                let mut line = end;
                while line > start + 1 && offsets[line] >= floor {
                    if is_break(line) {
                        return Some(line);
                    }
                    line -= 1;
                }
                None
            };
            let cut = last_break(&|line| starts_block(line) && blank(line - 1))
                .or_else(|| last_break(&|line| blank(line - 1) || starts_block(line)));
            if let Some(cut) = cut {
                end = cut;
                natural = true;
            }
        }
        let mut last = end;
        while last > start + 1 && blank(last - 1) {
            last -= 1; // blank lines at its end don't count
        }
        // `offsets[last] - offsets[start] - 1` is the exact character length of `lines[start..last].join("\n")`.
        // Only a single line (`last == start + 1`) can exceed `size`; split it across pieces pointing at that line
        // rather than truncating, so soft-wrapped prose/docs keep all text in FTS5 and semantic embeddings.
        if last == start + 1 && offsets[last] - offsets[start] - 1 > size.max(1) {
            for chunk in split_long_line(lines[start], size) {
                pieces.push(Piece { text: chunk, first: start + 1, last });
            }
        } else {
            pieces.push(Piece { text: lines[start..last].join("\n"), first: start + 1, last });
        }
        start = if natural { end } else { (end.saturating_sub(2)).max(start + 1) };
    }
    pieces
}

/// A stretch in one line, for result lists: its first line that defines something ("def retry_with_backoff(…"),
/// else its first line of code (not a comment, an import or a closing brace).
pub fn summary(text: &str) -> String {
    let lines: Vec<&str> =
        split_lines(text).into_iter().map(|line| line.trim_matches([' ', '\t'])).filter(|line| !line.is_empty()).collect();
    let definition = lines.iter().find(|line| line.split_whitespace().take(4).any(defines_something));
    let code = lines.iter().find(|line| {
        !["//", "#", "/*", "*", "--", "\"\"\"", "import ", "from ", "#include", "using ", "package ", "}", ")", "@"]
            .iter()
            .any(|prefix| line.starts_with(prefix))
    });
    let line = definition.or(code).or(lines.first()).copied().unwrap_or("");
    if line.chars().count() > 160 {
        line.chars().take(160).collect::<String>() + "…"
    } else {
        line.to_string()
    }
}

/// The cells of a Jupyter notebook, code and notes alike, as their text. Outputs (pictures, tables, logs) aren't read:
/// they're results, not what anyone wrote.
pub fn notebook_cells(data: &[u8]) -> Result<Vec<String>> {
    // Deserialize only `cells` / `worksheets` and cell `source` / `input` so multi-MB base64 `outputs` are skipped
    // directly by serde without building a `serde_json::Value` tree.
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum CellSource {
        Text(String),
        Lines(Vec<serde_json::Value>),
        Other(serde::de::IgnoredAny),
    }
    #[derive(serde::Deserialize)]
    struct Cell {
        source: Option<CellSource>,
        input: Option<CellSource>,
    }
    #[derive(serde::Deserialize)]
    struct Worksheet {
        cells: Option<Vec<Cell>>,
    }
    #[derive(serde::Deserialize)]
    struct Notebook {
        cells: Option<Vec<Cell>>,
        worksheets: Option<Vec<Worksheet>>,
    }
    let notebook: Notebook =
        serde_json::from_slice(data).map_err(|_| ExtractError::Unreadable("not a notebook".into()))?;
    // nbformat 4 keeps its cells at the top; nbformat 3 inside worksheets, with code in "input".
    let cells = notebook
        .cells
        .or_else(|| notebook.worksheets.and_then(|mut w| w.drain(..).next()).and_then(|w| w.cells))
        .unwrap_or_default();
    Ok(cells
        .into_iter()
        .map(|cell| match cell.source.or(cell.input) {
            Some(CellSource::Lines(parts)) => parts.iter().filter_map(|part| part.as_str()).collect(),
            Some(CellSource::Text(text)) => text,
            _ => String::new(),
        })
        .collect())
}

/// Whole cells to a stretch, up to `size` characters; a longer cell is cut into stretches of lines that all point at
/// it. Empty cells are passed over.
pub fn cells_to_pieces(cells: &[String], size: usize) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let (mut text, mut first, mut last) = (String::new(), 0, 0);
    for (index, cell) in cells.iter().enumerate() {
        let body = cell.trim();
        if body.is_empty() {
            continue;
        }
        let number = index + 1;
        let length = body.chars().count();
        if length > size {
            if !text.is_empty() {
                pieces.push(Piece { text: std::mem::take(&mut text), first, last });
            }
            pieces.extend(lines(body, size).into_iter().map(|piece| Piece { text: piece.text, first: number, last: number }));
            continue;
        }
        if !text.is_empty() && text.chars().count() + 2 + length > size {
            pieces.push(Piece { text: std::mem::take(&mut text), first, last });
        }
        if text.is_empty() {
            first = number;
            text = body.to_string();
        } else {
            text.push_str("\n\n");
            text.push_str(body);
        }
        last = number;
    }
    if !text.is_empty() {
        pieces.push(Piece { text, first, last });
    }
    pieces
}

/// The repo (or code project) `path` is in, and the file's title: its path from the repo's folder, the repo's name
/// first. Outside any: its folder's name and its own.
pub fn place(path: &str) -> (Option<String>, String) {
    let home = paths::home().to_string_lossy().into_owned();
    let mut folder = folders::parent(path).to_string();
    let mut repo = None;
    while folder.len() > 1 && folder != home {
        if rules::is_project_root(Path::new(&folder)) {
            repo = Some(folder.clone());
            break;
        }
        folder = folders::parent(&folder).to_string();
    }
    if let Some(repo) = repo {
        let parent = folders::parent(&repo);
        let prefix = if parent.ends_with('/') { parent.len() } else { parent.len() + 1 };
        let title = path.get(prefix..).unwrap_or(path).to_string();
        return (Some(repo), title);
    }
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    (None, parts[parts.len().saturating_sub(2)..].join("/"))
}

static LANGUAGES: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| {
    [
        ("py", "Python"), ("pyi", "Python"), ("pyx", "Cython"), ("ipynb", "Notebook"), ("c", "C"), ("h", "C header"),
        ("cc", "C++"), ("cpp", "C++"), ("cxx", "C++"), ("hpp", "C++ header"), ("hh", "C++ header"),
        ("hxx", "C++ header"), ("m", "Objective-C"), ("mm", "Objective-C++"), ("swift", "Swift"),
        ("ts", "TypeScript"), ("tsx", "TypeScript"), ("mts", "TypeScript"), ("cts", "TypeScript"),
        ("js", "JavaScript"), ("jsx", "JavaScript"), ("mjs", "JavaScript"), ("cjs", "JavaScript"), ("go", "Go"),
        ("rs", "Rust"), ("java", "Java"), ("kt", "Kotlin"), ("kts", "Kotlin"), ("scala", "Scala"),
        ("groovy", "Groovy"), ("rb", "Ruby"), ("php", "PHP"), ("cs", "C#"), ("fs", "F#"), ("sh", "Shell"),
        ("bash", "Shell"), ("zsh", "Shell"), ("fish", "Shell"), ("ps1", "PowerShell"), ("lua", "Lua"),
        ("pl", "Perl"), ("pm", "Perl"), ("r", "R"), ("jl", "Julia"), ("dart", "Dart"), ("sql", "SQL"), ("vue", "Vue"),
        ("svelte", "Svelte"), ("astro", "Astro"), ("html", "HTML"), ("htm", "HTML"), ("css", "CSS"),
        ("scss", "SCSS"), ("sass", "Sass"), ("less", "Less"), ("gradle", "Gradle"), ("cmake", "CMake"),
        ("mk", "Makefile"), ("proto", "Protocol Buffers"), ("graphql", "GraphQL"), ("gql", "GraphQL"),
        ("tf", "Terraform"), ("hcl", "HCL"), ("nix", "Nix"), ("zig", "Zig"), ("hs", "Haskell"), ("ex", "Elixir"),
        ("exs", "Elixir"), ("erl", "Erlang"), ("clj", "Clojure"), ("cljs", "ClojureScript"), ("elm", "Elm"),
        ("ml", "OCaml"), ("mli", "OCaml"), ("vim", "Vim script"), ("el", "Emacs Lisp"), ("lisp", "Lisp"),
        ("asm", "Assembly"), ("s", "Assembly"), ("metal", "Metal"), ("glsl", "GLSL"), ("hlsl", "HLSL"),
        ("wgsl", "WGSL"), ("cu", "CUDA"), ("cuh", "CUDA"), ("ino", "Arduino"), ("v", "Verilog"),
        ("sv", "SystemVerilog"), ("tex", "LaTeX"), ("md", "Markdown"), ("markdown", "Markdown"),
        ("rst", "reStructuredText"), ("adoc", "AsciiDoc"), ("org", "Org"), ("txt", "Text"), ("yaml", "YAML"),
        ("yml", "YAML"), ("toml", "TOML"),
    ]
    .into_iter()
    .collect()
});

/// "Swift", "Python", "Markdown": what a file's extension says it's written in.
pub fn language(path: &str) -> String {
    let path = Path::new(path);
    let ext = rules::extension(path);
    if let Some(language) = LANGUAGES.get(ext.as_str()) {
        return language.to_string();
    }
    let name = rules::name(path);
    if rules::is_code_file_name(name) || name.starts_with("Dockerfile") {
        return name.to_string();
    }
    if ext.is_empty() {
        "Text".into()
    } else {
        ext.to_uppercase()
    }
}

// MARK: Names in code

fn is_identifier(name: &str) -> bool {
    let bytes = name.as_bytes();
    let is_start = |b: u8| b.is_ascii_alphabetic() || b == b'_' || b == b'$';
    let is_cont = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
    let mut i = 0;
    loop {
        if !bytes.get(i).copied().is_some_and(is_start) {
            return false;
        }
        i += 1;
        while bytes.get(i).copied().is_some_and(is_cont) {
            i += 1;
        }
        if i == bytes.len() {
            return true;
        }
        if matches!(bytes[i], b'.' | b'#') {
            i += 1;
        } else if bytes[i..].starts_with(b"::") || bytes[i..].starts_with(b"->") {
            i += 2;
        } else {
            return false;
        }
    }
}

/// The words keyword search keeps a name from code as ("quantize_row_q8_0_ref" → quantize row q8 0 ref, as one
/// phrase), when the query is one: snake_case, camelCase, dotted, or with digits. None for words anyone would say
/// ("retry", "Renamer"), which are searched as words and by meaning.
pub fn identifier(query: &str) -> Option<Vec<String>> {
    let mut name = query.trim();
    if let Some(stripped) = name.strip_suffix("()") {
        name = stripped;
    }
    if !is_identifier(name) {
        return None;
    }
    let camel = name.chars().skip(1).any(char::is_uppercase) && name.chars().any(char::is_lowercase);
    if !camel && !name.chars().any(|ch| "_.:#$".contains(ch) || ch.is_numeric()) {
        return None;
    }
    Some(
        name.to_lowercase()
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(String::from)
            .collect(),
    )
}

/// The keyword search pattern for an identifier's words: one phrase, so they match only side by side, as written.
pub fn phrase(words: &[String]) -> String {
    format!("\"{}\"", words.join(" "))
}

static DEFINERS: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    [
        "def", "func", "fn", "fun", "function", "class", "struct", "enum", "protocol", "interface", "trait", "type",
        "typealias", "actor", "extension", "impl", "module", "namespace", "object", "record", "macro", "const", "let",
        "var", "val", "union", "mod", "sub", "@interface", "@implementation", "@protocol", "#define", "function*",
    ]
    .into_iter()
    .collect()
});
/// Words before a name that mean it's being used, not defined ("await name(…)", "return name(…)").
static USERS: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    [
        "return", "await", "yield", "throw", "new", "else", "case", "print", "echo", "assert", "not", "and", "or", "in",
        "is", "do", "go", "defer", "try", "catch", "if", "while", "for", "typeof", "delete", "raise", "import", "from",
    ]
    .into_iter()
    .collect()
});

/// A word that starts a definition ("def", "func", "class", "@implementation"…).
pub fn defines_something(word: &str) -> bool {
    DEFINERS.contains(word) && !["let", "var", "const", "val"].contains(&word)
}

fn definition_strength(before: &str, after: &str, line: &str) -> u8 {
    let previous = before.split_whitespace().last().unwrap_or("");
    if DEFINERS.contains(previous) {
        return 2;
    }
    if before.starts_with("func (") && before.ends_with(')') {
        return 2; // a Go method
    }
    if before.starts_with("- (") || before.starts_with("+ (") {
        // an Objective-C method
        return if after.starts_with(':') || after.is_empty() || after.starts_with('{') || after.starts_with(';') { 2 } else { 0 };
    }
    // C-style: "static void name(…) {", "struct gguf_context * name(…)", not a call or an assignment.
    let Some(last) = before.chars().last() else { return 0 };
    if !after.starts_with('(')
        || USERS.contains(previous)
        || before.chars().any(|ch| "=(,.!?".contains(ch))
        || before.contains("->")
        || !(last.is_alphanumeric() || "*&>_]".contains(last))
    {
        return 0;
    }
    if line.trim_matches([' ', '\t']).ends_with(';') {
        1
    } else {
        2
    }
}

fn is_name_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// Calls `on_match(start, end)` for every whole-name occurrence of `name` (pre-lowercased as `lower_name`) in `line`,
/// stopping early when `on_match` returns `true`. Avoids heap allocation on ASCII lines.
fn for_each_occurrence(
    name: &str,
    lower_name: &str,
    line: &str,
    lower_buf: &mut String,
    mut on_match: impl FnMut(usize, usize) -> bool,
) {
    if lower_name.is_empty() {
        return;
    }
    if name.is_ascii() && line.is_ascii() {
        let hay = line.as_bytes();
        let needle = lower_name.as_bytes();
        if hay.len() < needle.len() {
            return;
        }
        let first = needle[0];
        let mut i = 0;
        let limit = hay.len() - needle.len();
        while i <= limit {
            if hay[i].to_ascii_lowercase() == first && hay[i..i + needle.len()].eq_ignore_ascii_case(needle) {
                let start = i;
                let end = i + needle.len();
                let before_ok = start == 0 || !is_name_byte(hay[start - 1]);
                let after_ok = end == hay.len() || !is_name_byte(hay[end]);
                if before_ok && after_ok && on_match(start, end) {
                    return;
                }
                i = end;
            } else {
                i += 1;
            }
        }
        return;
    }
    lower_buf.clear();
    for ch in line.chars() {
        for lc in ch.to_lowercase() {
            lower_buf.push(lc);
        }
    }
    if lower_buf.len() != line.len() {
        for (at, found) in line.match_indices(name) {
            let end = at + found.len();
            if !line[..at].chars().next_back().is_some_and(is_name_char)
                && !line[end..].chars().next().is_some_and(is_name_char)
                && on_match(at, end)
            {
                return;
            }
        }
        return;
    }
    for (at, found) in lower_buf.match_indices(lower_name) {
        let end = at + found.len();
        if !line[..at].chars().next_back().is_some_and(is_name_char)
            && !line[end..].chars().next().is_some_and(is_name_char)
            && on_match(at, end)
        {
            return;
        }
    }
}

/// Where `name` is defined in `text` (a stretch whose first line is `first`): the line, and how surely. 2 after a word
/// that defines something or as a C-style definition (a type before it, its parameters after it, no "=" or call around
/// it); 1 for a declaration (the same, ending in ";"). None when the stretch only uses it.
pub fn definition(name: &str, text: &str, first: usize) -> Option<(usize, u8)> {
    let lower_name = name.to_lowercase();
    let mut lower_buf = String::new();
    let mut best: Option<(usize, u8)> = None;
    for (offset, raw) in text.split('\n').enumerate() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let mut found_strong = false;
        for_each_occurrence(name, &lower_name, line, &mut lower_buf, |start, end| {
            let before = line[..start].trim_matches([' ', '\t']);
            let after = line[end..].trim_matches([' ', '\t']);
            let strength = definition_strength(before, after, line);
            if strength > best.map(|b| b.1).unwrap_or(0) {
                best = Some((first + offset, strength));
            }
            if strength == 2 {
                found_strong = true;
                return true;
            }
            false
        });
        if found_strong {
            return best;
        }
    }
    best
}

/// How comments and docstrings start.
const COMMENT_STARTS: [&str; 9] = ["//", "#", "/*", "*", "--", "\"\"\"", "'''", "<!--", ";"];

/// Whether `line` (and its pre-lowercased `lower`) has `word` (lowercased) as a word or as the start of a name's part
/// (the "retry" of retryWithBackoff and retry_with_backoff).
fn has(word: &str, line: &str, lower: &str) -> bool {
    let same_length = lower.len() == line.len();
    for (at, _) in lower.match_indices(word) {
        let before = lower[..at].chars().next_back();
        let clear = before.is_none_or(|ch| !ch.is_alphanumeric());
        let capital = same_length && line[at..].chars().next().is_some_and(char::is_uppercase);
        if clear || capital {
            return true;
        }
    }
    false
}

/// The line (from `first`) to open at for `words`: the first line with one of them that defines something, else the
/// first such line of code (not a comment), else the first such line. None when none is there.
pub fn first_line(words: &[String], text: &str, first: usize) -> Option<usize> {
    let words: Vec<String> = words.iter().filter(|w| w.chars().count() >= 2).map(|w| w.to_lowercase()).collect();
    if words.is_empty() {
        return None;
    }
    let mut lower = String::new();
    let (mut first_code, mut first_any) = (None, None);
    for (offset, raw) in text.split('\n').enumerate() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        lower.clear();
        if line.is_ascii() {
            lower.push_str(line);
            lower.make_ascii_lowercase();
        } else {
            for ch in line.chars() {
                for lc in ch.to_lowercase() {
                    lower.push(lc);
                }
            }
        }
        if !words.iter().any(|word| has(word, line, &lower)) {
            continue;
        }
        let trimmed = line.trim_matches([' ', '\t']);
        if trimmed.split_whitespace().take(4).any(defines_something) {
            return Some(first + offset);
        }
        if first_code.is_none() && !COMMENT_STARTS.iter().any(|start| trimmed.starts_with(start)) {
            first_code = Some(offset);
        }
        if first_any.is_none() {
            first_any = Some(offset);
        }
    }
    first_code.or(first_any).map(|offset| first + offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A function of `body` lines, each `width` characters wide.
    fn function(name: &str, body: usize, width: usize) -> String {
        let lines: Vec<String> = (1..=body).map(|n| format!("    let v{n} = \"{}\"", "x".repeat(width))).collect();
        format!("func {name}() {{\n{}\n}}\n", lines.join("\n"))
    }

    // MARK: Stretches of lines

    #[test]
    fn short_file_is_one_stretch() {
        let pieces = lines("import Foundation\n\nfunc a() {}\n", 1800);
        assert_eq!(pieces, [Piece { text: "import Foundation\n\nfunc a() {}".into(), first: 1, last: 3 }]);
    }

    #[test]
    fn stretches_end_where_the_code_does() {
        // Three functions of ~25 lines (~1,000 characters each): a 1,800-character stretch can't hold two, and must
        // end at the blank line between them rather than in the middle of the second.
        let text = [function("first", 22, 40), function("second", 22, 40), function("third", 22, 40)].join("\n");
        let pieces = lines(&text, 1800);
        assert_eq!(pieces.len(), 3);
        let heads: Vec<&str> = pieces.iter().map(|piece| piece.text.split('\n').next().unwrap()).collect();
        assert_eq!(heads, ["func first() {", "func second() {", "func third() {"]);
        assert!(pieces.iter().all(|piece| piece.text.ends_with('}')));
        // Line numbers are the file's, from 1, and stretches don't overlap when they end at a break.
        assert!(pieces[0].first == 1 && pieces[0].last == 24);
        assert!(pieces[1].first == 26 && pieces[1].last == 49);
        let all: Vec<&str> = text.split('\n').collect();
        for piece in &pieces {
            assert_eq!(all[piece.first - 1..piece.last].join("\n"), piece.text);
            assert!(piece.text.chars().count() <= 1800);
        }
    }

    #[test]
    fn a_block_too_long_for_one_stretch_overlaps_by_two_lines() {
        let pieces = lines(&function("huge", 100, 40), 1800);
        assert!(pieces.len() > 2);
        for pair in pieces.windows(2) {
            assert_eq!(pair[1].first, pair[0].last - 1); // the last two lines again
        }
        assert_eq!(pieces.last().unwrap().last, 102);
    }

    #[test]
    fn a_very_long_line_is_split_without_dropping_text() {
        let pieces = lines(&format!("let a = 1\n{}\nlet b = 2\n", "y".repeat(9000)), 1800);
        assert_eq!(pieces.iter().map(|piece| piece.first).collect::<Vec<_>>(), [1, 2, 2, 2, 2, 2, 3]);
        assert_eq!(pieces.iter().map(|piece| piece.last).collect::<Vec<_>>(), [1, 2, 2, 2, 2, 2, 3]);
        let line2: String = pieces.iter().filter(|p| p.first == 2).map(|p| p.text.as_str()).collect();
        assert_eq!(line2.len(), 9000);
        assert!(pieces.iter().all(|p| p.text.chars().count() <= 1800));

        // Soft-wrapped prose paragraph keeps words intact across pieces (including past 4,000 chars).
        let words: Vec<String> = (0..900).map(|i| format!("token{i:04}")).collect();
        let paragraph = words.join(" ");
        assert!(paragraph.len() > 8000);
        let md_pieces = lines(&paragraph, 1800);
        assert!(md_pieces.len() >= 5);
        assert!(md_pieces.iter().all(|p| p.first == 1 && p.last == 1 && p.text.chars().count() <= 1800));
        let reconstructed = md_pieces.iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join(" ");
        assert_eq!(reconstructed, paragraph);
    }

    #[test]
    fn windows_line_endings_and_blank_edges() {
        let pieces = lines("\r\n\r\nfunc a() {\r\n}\r\n\r\n", 1800);
        assert_eq!(pieces, [Piece { text: "func a() {\n}".into(), first: 3, last: 4 }]);
    }

    // MARK: Notebooks

    fn notebook(cells: &[(&str, &str)], outputs: bool) -> Vec<u8> {
        let list: Vec<serde_json::Value> = cells
            .iter()
            .map(|(kind, source)| {
                let lines: Vec<String> = source.split('\n').map(|line| format!("{line}\n")).collect();
                let mut cell = serde_json::json!({"cell_type": kind, "metadata": {}, "source": lines});
                if *kind == "code" && outputs {
                    cell["outputs"] = serde_json::json!([{"output_type": "display_data",
                        "data": {"image/png": "A".repeat(5000), "text/plain": ["<Figure>"]}}]);
                }
                cell
            })
            .collect();
        serde_json::to_vec(&serde_json::json!({"cells": list, "nbformat": 4, "nbformat_minor": 5})).unwrap()
    }

    #[test]
    fn notebook_cells_without_their_outputs() {
        let data = notebook(
            &[("markdown", "# Class balance"), ("code", "counts = df.label.value_counts()"), ("code", ""), ("raw", "notes")],
            true,
        );
        let cells = notebook_cells(&data).unwrap();
        assert_eq!(cells.len(), 4);
        assert!(!cells.concat().contains("AAAA")); // the picture an output holds is never read
        let pieces = cells_to_pieces(&cells, 1800);
        assert_eq!(pieces.len(), 1);
        assert!(pieces[0].first == 1 && pieces[0].last == 4); // the empty cell 3 is passed over, inside the range
        assert!(pieces[0].text.starts_with("# Class balance\n\ncounts"));
    }

    #[test]
    fn notebook_stretches_hold_whole_cells() {
        let cell = "x = 1\n".repeat(100); // 600 characters
        let pieces = cells_to_pieces(&[cell.clone(), cell.clone(), cell, "y = 2\n".repeat(500)], 1800);
        assert_eq!(pieces.iter().map(|piece| piece.first).collect::<Vec<_>>(), [1, 3, 4, 4]);
        assert_eq!(pieces.iter().map(|piece| piece.last).collect::<Vec<_>>(), [2, 3, 4, 4]);
    }

    // MARK: What's read

    #[test]
    fn left_out_once_read() {
        assert!(check("// Code generated by protoc. DO NOT EDIT.\nx", true).is_err());
        assert!(check("KEY = \"\"\"\n-----BEGIN RSA PRIVATE KEY-----\nabc\n\"\"\"", true).is_err());
        let minified = format!("!function(){{{}}}();", "var a=1;".repeat(1000));
        assert!(check(&minified, true).is_err());
        // A repo's notes may say "do not edit" anywhere, and run paragraphs on one line.
        assert!(check("# Notes\n\nDO NOT EDIT the generated files by hand.\n", false).is_ok());
        assert!(check(&"word ".repeat(2000), false).is_ok());
        assert!(check("func a() {}\n", true).is_ok());
    }

    #[test]
    fn place_in_its_repo() {
        let dir = crate::paths::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let repo = folder.join("billing");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("payments")).unwrap();
        let file = repo.join("payments/retry.py");
        std::fs::write(&file, "pass\n").unwrap();
        let (found, title) = place(&file.to_string_lossy());
        assert_eq!(found, Some(repo.to_string_lossy().into_owned()));
        assert_eq!(title, "billing/payments/retry.py");
        std::fs::create_dir_all(folder.join("scripts")).unwrap();
        let loose = folder.join("scripts/backup.sh");
        std::fs::write(&loose, "echo\n").unwrap();
        assert_eq!(place(&loose.to_string_lossy()), (None, "scripts/backup.sh".to_string()));
    }

    // MARK: Names

    #[test]
    fn names_from_code() {
        assert_eq!(identifier("quantize_row_q8_0_ref").unwrap(), ["quantize", "row", "q8", "0", "ref"]);
        assert_eq!(identifier("refreshAccessToken").unwrap(), ["refreshaccesstoken"]);
        assert_eq!(identifier("DuplicateFinder").unwrap(), ["duplicatefinder"]);
        assert_eq!(identifier("os.path.join").unwrap(), ["os", "path", "join"]);
        assert_eq!(identifier("llama_sampler_top_k_impl()").unwrap(), ["llama", "sampler", "top", "k", "impl"]);
        // Words anyone would say are searched as words, and by meaning.
        assert_eq!(identifier("retry"), None);
        assert_eq!(identifier("Renamer"), None);
        assert_eq!(identifier("retry with backoff"), None);
        assert_eq!(identifier("hamming distance"), None);
    }

    #[test]
    fn definitions_over_uses() {
        let defined = |name: &str, text: &str| definition(name, text, 10).map(|(line, _)| line);
        assert_eq!(defined("retry_with_backoff", "x = retry_with_backoff(f)\n\ndef retry_with_backoff(attempts=5):"), Some(12));
        assert_eq!(defined("isMPEGTransportStream", "    static func isMPEGTransportStream(_ url: URL) -> Bool {"), Some(10));
        assert_eq!(
            defined("refreshAccessToken", "  token = await refreshAccessToken();\nexport async function refreshAccessToken() {"),
            Some(11)
        );
        let gguf = "struct gguf_context * result = gguf_init_from_reader(gr, params);\n\
                    static struct gguf_context * gguf_init_from_reader(const struct gguf_reader & gr, struct gguf_init_params p) {";
        assert_eq!(defined("gguf_init_from_reader", gguf), Some(11));
        assert_eq!(defined("llama_sampler_top_k_impl", "    llama_sampler_top_k_impl(cur_p, ctx->k);\n    return;"), None);
        assert_eq!(defined("SUStandardVersionComparator", "@implementation SUStandardVersionComparator"), Some(10));
        assert_eq!(defined("Name", "func (s *Server) Name() string {"), Some(10));
        // A declaration counts less than a definition, more than a use.
        let header = "GGML_API void quantize_row_q8_0_ref(const float * x, block_q8_0 * y, int64_t k);";
        assert_eq!(definition("quantize_row_q8_0_ref", header, 1).map(|(_, strength)| strength), Some(1));
    }

    #[test]
    fn the_line_to_open_at() {
        let words = |list: &[&str]| list.iter().map(|word| word.to_string()).collect::<Vec<_>>();
        let text = "import time\n\n\ndef retry_with_backoff(attempts=5):\n    pass\n";
        assert_eq!(first_line(&words(&["retry"]), text, 40), Some(43));
        assert_eq!(first_line(&words(&["backoff"]), "let a = 1\nfunc retryWithBackoff() {}", 1), Some(2));
        assert_eq!(first_line(&words(&["zebra"]), text, 1), None);
        // A definition with the words beats a docstring or a comment that has them first.
        let module = "\"\"\"Retrying calls to flaky services.\"\"\"\n\nimport random\n\ndef retry_with_backoff(f):\n    pass\n";
        assert_eq!(first_line(&words(&["retry", "backoff"]), module, 1), Some(5));
        assert_eq!(first_line(&words(&["calls"]), &format!("{module}x = calls()\n"), 1), Some(7));
    }

    #[test]
    fn a_stretch_in_one_line() {
        assert_eq!(
            summary("import os\n\n# Retry things\ndef retry_with_backoff(attempts=5):\n    pass"),
            "def retry_with_backoff(attempts=5):"
        );
        assert_eq!(summary("// header\nlet total = items.reduce(0, +)\n"), "let total = items.reduce(0, +)");
    }
}
