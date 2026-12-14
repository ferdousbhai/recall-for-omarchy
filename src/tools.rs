//! Running the system's tools that read files: vips or ffmpeg for pictures, poppler for PDFs,
//! catdoc or antiword for old .doc files, ffmpeg for sound and video.

use std::env;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Why a file couldn't be read.
#[derive(Clone, Debug)]
pub enum ExtractError {
    Unreadable(String),
    TooSmall(u32, u32),
    Locked,
    Empty(String),
    /// Not for the index after all, once read (code that a program made, or that holds a private key).
    LeftOut(String),
}

impl fmt::Display for ExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(why) => write!(f, "unreadable: {why}"),
            Self::TooSmall(width, height) => write!(f, "small image {width}×{height}"),
            Self::Locked => f.write_str("password-protected"),
            Self::Empty(why) | Self::LeftOut(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for ExtractError {}

pub type Result<T> = std::result::Result<T, ExtractError>;

/// `name` on $PATH, or in the usual places (a helper launched by a desktop session may get a short PATH).
pub fn path(name: &str) -> Option<PathBuf> {
    let paths = env::var("PATH").unwrap_or_default();
    let found = paths
        .split(':')
        .filter(|dir| !dir.is_empty())
        .chain(["/usr/bin", "/usr/local/bin", "/bin", "/snap/bin"])
        .map(|dir| Path::new(dir).join(name))
        .find(|candidate| is_executable(candidate));
    found
}

/// The tools that read files, as they are now: this version of Recall, and which of them are installed and when each
/// was. When it changes (a newer ffmpeg, catdoc installed since), a file that couldn't be read may be readable.
pub fn fingerprint() -> String {
    use std::os::unix::fs::MetadataExt;
    let mut text = String::from(env!("CARGO_PKG_VERSION"));
    for name in ["ffmpeg", "ffprobe", "vipsheader", "vipsthumbnail", "pdfinfo", "pdftotext", "pdftoppm", "tesseract",
                 "catdoc", "antiword"] {
        let installed = path(name).and_then(|tool| tool.metadata().ok()).map(|meta| meta.mtime());
        text.push_str(&format!(" {name}={}", installed.map_or_else(|| "-".into(), |at| at.to_string())));
    }
    text
}

pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

pub struct Output {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.status == 0
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// The last line of a tool's complaint, for an error message.
    pub fn complaint(&self) -> String {
        self.stderr.lines().rev().find(|line| !line.trim().is_empty()).map(String::from)
            .unwrap_or_else(|| format!("exit status {}", self.status))
    }
}

/// Runs `executable` (already resolved via `path`) and collects both pipes.
pub fn run_exe<S: AsRef<std::ffi::OsStr>>(executable: &Path, name: &str, arguments: &[S]) -> Result<Output> {
    let output = Command::new(executable)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| ExtractError::Unreadable(format!("can't run {name}: {error}")))?;
    let status = output.status.code().unwrap_or(-1);
    Ok(Output { status, stdout: output.stdout, stderr: String::from_utf8_lossy(&output.stderr).trim().to_string() })
}

/// Runs `name` and collects what it prints (both pipes at once, so neither fills up and stalls the tool).
pub fn run<S: AsRef<std::ffi::OsStr>>(name: &str, arguments: &[S]) -> Result<Output> {
    let executable =
        path(name).ok_or_else(|| ExtractError::Unreadable(format!("needs {name}, which isn't installed")))?;
    run_exe(&executable, name, arguments)
}
