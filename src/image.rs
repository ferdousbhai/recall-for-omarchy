//! Pictures for the model: a downscaled copy, with the EXIF orientation applied, and what's known about the original.

use std::path::Path;

use serde::Deserialize;

use crate::paths;
use crate::tools::{self, ExtractError, Result};

pub struct Prepared {
    pub path: String,
    pub width: u32,
    pub height: u32,
    /// EXIF DateTimeOriginal, as written by the camera.
    pub taken: Option<String>,
}

/// Parses "4032x3024" from `vipsheader` output like "photo.jpg: 4032x3024 uchar, ...".
fn parse_vips_size(text: &str) -> Option<(u32, u32)> {
    let mut rest = text;
    while let Some(pos) = rest.find(": ") {
        rest = &rest[pos + 2..];
        let w_end = rest.bytes().take_while(u8::is_ascii_digit).count();
        if w_end > 0 && rest.as_bytes().get(w_end) == Some(&b'x') {
            let after_x = &rest[w_end + 1..];
            let h_end = after_x.bytes().take_while(u8::is_ascii_digit).count();
            if h_end > 0 && after_x[h_end..].chars().next().is_some_and(char::is_whitespace) {
                return Some((rest[..w_end].parse().ok()?, after_x[..h_end].parse().ok()?));
            }
        }
    }
    None
}

/// Matches leading "YYYY:MM:DD HH:MM:SS" from `vipsheader -f exif-ifd2-DateTimeOriginal`.
fn parse_exif_date(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let ok = [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18].into_iter().all(|i| bytes[i].is_ascii_digit())
        && bytes[4] == b':' && bytes[7] == b':' && bytes[10] == b' ' && bytes[13] == b':' && bytes[16] == b':';
    ok.then(|| text[..19].to_string())
}

/// Parses `(width, height)` from line 1 and EXIF `DateTimeOriginal` from `vipsheader -a` output in one pass.
fn parse_vips_header(text: &str) -> (Option<(u32, u32)>, Option<String>) {
    let mut lines = text.lines();
    let size = lines.next().and_then(parse_vips_size);
    let taken = lines
        .find_map(|line| line.strip_prefix("exif-ifd2-DateTimeOriginal: "))
        .and_then(parse_exif_date);
    (size, taken)
}

/// An ffmpeg filter that fits a picture into a square of `side`, never enlarging it.
pub fn fit(side: u32) -> String {
    format!("scale=w='min({side},iw)':h='min({side},ih)':force_original_aspect_ratio=decrease")
}

/// Writes a downscaled copy for the model into `folder` (PNG for screenshots, JPEG for photos). vips decodes straight
/// to the thumbnail size and applies the EXIF orientation (and reads HEIC through libheif); without it, ffmpeg does.
pub fn prepare(path: &Path, max_pixel: u32, min_side: u32, folder: &Path, png: bool) -> Result<Prepared> {
    let out = folder.join(format!("{}.{}", paths::unique_name(), if png { "png" } else { "jpg" }));
    let out_text = out.to_string_lossy().into_owned();
    let source = path.to_string_lossy().into_owned();
    if let (Some(vipsthumbnail), Some(vipsheader)) = (tools::path("vipsthumbnail"), tools::path("vipsheader")) {
        // One `vipsheader -a` invocation returns both "photo.jpg: 4032x3024 uchar, ..." and any
        // "exif-ifd2-DateTimeOriginal: 2024:06:01 18:22:05 (...)" header without spawning twice.
        let header = tools::run_exe(&vipsheader, "vipsheader", &["-a", &source])?;
        let (size, taken) = if header.ok() { parse_vips_header(&header.text()) } else { (None, None) };
        let (width, height) = size.ok_or_else(|| ExtractError::Unreadable("not an image".into()))?;
        if width.max(height) < min_side {
            return Err(ExtractError::TooSmall(width, height));
        }
        let target = if png { out_text.clone() } else { format!("{out_text}[Q=90]") };
        let made = tools::run_exe(
            &vipsthumbnail,
            "vipsthumbnail",
            &[source.as_str(), "--size", &format!("{max_pixel}x{max_pixel}>"), "-o", &target],
        )?;
        if !made.ok() {
            return Err(ExtractError::Unreadable(format!("can't decode image: {}", made.complaint())));
        }
        return Ok(Prepared { path: out_text, width, height, taken });
    }
    #[derive(Deserialize)]
    struct Stream {
        width: Option<u32>,
        height: Option<u32>,
        tags: Option<std::collections::HashMap<String, String>>,
    }
    #[derive(Deserialize)]
    struct Probe {
        streams: Option<Vec<Stream>>,
    }
    let probe = tools::run(
        "ffprobe",
        &["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height:stream_tags=DateTimeOriginal",
          "-of", "json", &source],
    )?;
    let stream = probe
        .ok()
        .then(|| serde_json::from_slice::<Probe>(&probe.stdout).ok())
        .flatten()
        .and_then(|probe| probe.streams)
        .and_then(|streams| streams.into_iter().next())
        .ok_or_else(|| ExtractError::Unreadable("not an image".into()))?;
    let (Some(width), Some(height)) = (stream.width, stream.height) else {
        return Err(ExtractError::Unreadable("not an image".into()));
    };
    if width.max(height) < min_side {
        return Err(ExtractError::TooSmall(width, height));
    }
    let made = tools::run(
        "ffmpeg",
        &["-nostdin", "-v", "error", "-y", "-i", &source, "-frames:v", "1", "-vf", &fit(max_pixel), "-q:v", "2",
          "-update", "1", &out_text],
    )?;
    if !made.ok() {
        return Err(ExtractError::Unreadable(format!("can't decode image: {}", made.complaint())));
    }
    let taken = stream.tags.and_then(|tags| tags.get("DateTimeOriginal").cloned());
    Ok(Prepared { path: out_text, width, height, taken })
}

/// Puts a picture made in the scratch folder (a rendered PDF page) where it's wanted, as PNG or JPEG.
pub fn write(image: &Path, to: &Path, png: bool) -> Result<()> {
    let is_png = image.extension().is_some_and(|ext| ext == "png");
    if png == is_png {
        return std::fs::rename(image, to).map_err(|error| ExtractError::Unreadable(error.to_string()));
    }
    let made = tools::run(
        "ffmpeg",
        &["-nostdin", "-v", "error", "-y", "-i", &image.to_string_lossy(), "-q:v", "2", "-update", "1",
          &to.to_string_lossy()],
    )?;
    if !made.ok() {
        return Err(ExtractError::Unreadable(format!("can't encode image: {}", made.complaint())));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vipsheader_all_with_and_without_exif_date() {
        let with_exif = "/tmp/a:b/photo.jpg: 4032x3024 uchar, 3 bands, srgb, jpegload\n\
            width: 4032\n\
            height: 3024\n\
            exif-ifd2-DateTimeOriginal: 2024:06:01 18:22:05 (2024:06:01 18:22:05, ASCII, 20 components, 20 bytes)\n";
        assert_eq!(parse_vips_header(with_exif), (Some((4032, 3024)), Some("2024:06:01 18:22:05".into())));

        let no_exif = "screen.png: 1440x900 uchar, 3 bands, srgb, pngload\nwidth: 1440\nheight: 900\n";
        assert_eq!(parse_vips_header(no_exif), (Some((1440, 900)), None));

        assert_eq!(parse_vips_header("not an image\nwidth: 100\n"), (None, None));
    }
}
