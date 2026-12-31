//! OCR through Omarchy's system Tesseract. No helper environment or downloaded models.
use std::ffi::OsStr;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use crate::tools;

const LIMIT: usize = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);

/// Separate invocations recover naturally after an image fails. Bound time and both output pipes,
/// and always reap the child, including on timeout or an OS error. An error says why there is no text.
fn run(executable: &Path, arguments: &[&OsStr], timeout: Duration) -> Result<String, String> {
    let mut child = Command::new(executable)
        .args(arguments)
        .env("OMP_THREAD_LIMIT", "2")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("OCR couldn't start: {error}"))?;
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let out = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout
            .take((LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() <= LIMIT).then_some(bytes)
    });
    let err = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr
            .take((LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .is_ok()
            && bytes.len() <= LIMIT
    });
    let started = Instant::now();
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break Ok(()),
            Ok(Some(status)) => break Err(format!("OCR failed: {status}")),
            Ok(None) if started.elapsed() < timeout => {
                let elapsed = started.elapsed();
                let wait = if elapsed < Duration::from_millis(20) {
                    Duration::from_millis(2)
                } else if elapsed < Duration::from_millis(100) {
                    Duration::from_millis(5)
                } else {
                    Duration::from_millis(20)
                };
                thread::sleep(wait);
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break Err("OCR timed out".to_string());
            }
        }
    };
    let bytes = out.join().ok().flatten();
    let errors_ok = err.join().unwrap_or(false);
    ended?;
    match bytes {
        Some(bytes) if errors_ok => Ok(String::from_utf8_lossy(&bytes).trim().to_string()),
        _ => Err("OCR printed too much".into()),
    }
}

fn executable() -> Result<std::path::PathBuf, String> {
    tools::path("tesseract").ok_or_else(|| "OCR needs tesseract, which isn't installed".into())
}

/// The installed languages. Only an answer is remembered: one failed look must not switch OCR off for good.
fn languages() -> Result<&'static [String], String> {
    static LANGUAGES: OnceLock<Vec<String>> = OnceLock::new();
    if let Some(languages) = LANGUAGES.get() {
        return Ok(languages);
    }
    let mut languages: Vec<String> = run(&executable()?, &[OsStr::new("--list-langs")], TIMEOUT)?
        .lines()
        .skip(1)
        .filter(|language| *language != "osd")
        .map(str::to_owned)
        .collect();
    if languages.is_empty() {
        return Err("OCR has no language pack installed".into());
    }
    languages.sort_by_key(|language| language != "eng");
    Ok(LANGUAGES.get_or_init(|| languages))
}

/// Recognize all installed languages, English first when available. Additional system language
/// packs work without a Recall-specific configuration or download step.
pub fn text(image: &Path) -> Result<String, String> {
    let languages = languages()?.join("+");
    run(
        &executable()?,
        &[
            image.as_os_str(),
            OsStr::new("stdout"),
            OsStr::new("-l"),
            OsStr::new(&languages),
        ],
        TIMEOUT,
    )
}

pub fn reads_arabic() -> Result<bool, String> {
    Ok(languages()?
        .iter()
        .any(|language| language == "ara" || language == "script/Arabic"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(body: &str) -> (crate::paths::TempDir, std::path::PathBuf) {
        let directory = crate::paths::tempdir().unwrap();
        let file = directory.path().join("ocr");
        std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        (directory, file)
    }

    #[test]
    fn bounds_runtime_and_recovers() {
        let (_slow_dir, slow) = script("exec sleep 5");
        let started = Instant::now();
        assert!(run(&slow, &[], Duration::from_millis(50)).unwrap_err().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(2));
        let (_good_dir, good) = script("printf 'recognized text\\n'");
        assert_eq!(run(&good, &[], TIMEOUT).as_deref(), Ok("recognized text"));
    }

    #[test]
    fn rejects_failure_and_excessive_output() {
        let (_bad_dir, bad) = script("printf partial; exit 1");
        assert!(run(&bad, &[], TIMEOUT).is_err());
        let (_large_dir, large) = script("exec head -c 2097152 /dev/zero");
        assert!(run(&large, &[], TIMEOUT).is_err());
        let (_errors_dir, errors) = script("head -c 2097152 /dev/zero >&2");
        assert!(run(&errors, &[], TIMEOUT).is_err());
    }
}
