//! Album art for the terminal.
//!
//! Cover URLs come from metadata plugins as ordinary JPEG/PNG/WebP files. We
//! cache the bytes, decode them with the `image` crate, and let the UI paint
//! them with truecolor half-blocks (`▀`) — no sixel, no Kitty protocol, works
//! in any modern terminal.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use anyhow::{anyhow, Context, Result};

use crate::config;

#[derive(Debug)]
pub struct Artwork {
    pub width: usize,
    pub height: usize,
    /// Row-major RGB pixels, already downscaled to a sane size.
    pub pixels: Vec<[u8; 3]>,
    /// Cached high-quality resize keyed by (width, height). The terminal
    /// redraws artwork every frame; without this, Lanczos3 would re-run on the
    /// full cover 30x/second and stutter every tab switch.
    resized_cache: std::sync::Mutex<Option<(u32, u32, Box<Artwork>)>>,
}

impl Clone for Artwork {
    fn clone(&self) -> Self {
        Self {
            width: self.width,
            height: self.height,
            pixels: self.pixels.clone(),
            resized_cache: std::sync::Mutex::new(None),
        }
    }
}

impl Artwork {
    /// The cover's identity colour, used by the opt-in ambient tint.
    pub fn dominant(&self) -> Option<[u8; 3]> {
        crate::wallpaper::dominant_from_pixels(&self.pixels)
    }

    pub fn pixel(&self, x: usize, y: usize) -> [u8; 3] {
        let x = x.min(self.width.saturating_sub(1));
        let y = y.min(self.height.saturating_sub(1));
        self.pixels[y * self.width + x]
    }

    /// Downscale to exactly `(width, height)` with a high-quality Lanczos3
    /// filter. Terminal halfblocks map each cell to two vertical pixels, so
    /// resizing the cover to the exact cell grid first gives crisp, clean art
    /// with no blocky nearest-neighbour artifacts. Results are cached by target
    /// size so the 30 fps redraw loop doesn't re-resize the cover every frame.
    pub fn resized_lanczos(&self, width: u32, height: u32) -> Artwork {
        let width = width.max(1);
        let height = height.max(1);
        if let Ok(cache) = self.resized_cache.lock() {
            if let Some((w, h, art)) = cache.as_ref() {
                if *w == width && *h == height {
                    return (**art).clone();
                }
            }
        }

        let raw: Vec<u8> = self.pixels.iter().flatten().copied().collect();
        let src = match image::RgbImage::from_raw(self.width as u32, self.height as u32, raw) {
            Some(img) => img,
            None => return self.clone(),
        };
        let out = image::imageops::resize(
            &src,
            width,
            height,
            image::imageops::FilterType::Lanczos3,
        );
        let (w, h) = out.dimensions();
        let mut pixels = Vec::with_capacity((w * h) as usize);
        for p in out.pixels() {
            pixels.push([p[0], p[1], p[2]]);
        }
        let result = Artwork {
            width: w as usize,
            height: h as usize,
            pixels,
            resized_cache: std::sync::Mutex::new(None),
        };
        if let Ok(mut cache) = self.resized_cache.lock() {
            *cache = Some((width, height, Box::new(result.clone())));
        }
        result
    }
}

fn hash(input: &str) -> String {
    let mut value: u64 = 0xcbf29ce484222325;
    for byte in input.as_bytes() {
        value ^= u64::from(*byte);
        value = value.wrapping_mul(0x100000001b3);
    }
    format!("{value:016x}")
}

fn cached(url: &str) -> PathBuf {
    config::artwork_dir().join(hash(url))
}

/// Return a `file://` URL for an already-cached cover, converted to a real
/// JPEG for MPRIS consumers.
///
/// Several desktop widgets only ship Qt image readers for JPEG/PNG. Simply
/// renaming a WebP/PNG cover to `.jpg`, or handing over an extensionless cache
/// file, makes those consumers report `Unsupported image format`. Keep the
/// original cached artwork for mfe itself and lazily create a separate,
/// high-quality JPEG copy for MPRIS. We only advertise local art once it
/// exists, leaving remote artwork as a fallback for consumers and for the
/// period before mfe's download finishes.
pub fn cached_file_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = cached(trimmed);
    let size = fs::metadata(&path).ok()?.len();
    if size <= 64 {
        return None;
    }

    let mpris_jpeg = path.with_extension("mpris.jpg");
    let mpris_size = fs::metadata(&mpris_jpeg).map(|m| m.len()).unwrap_or(0);
    if mpris_size <= 64 {
        let bytes = fs::read(&path).ok()?;
        let image = decode(&bytes).ok()?.to_rgb8();
        let mut encoded = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, 92);
        encoder.encode_image(&image).ok()?;
        fs::write(&mpris_jpeg, encoded).ok()?;
    }

    let absolute = mpris_jpeg.canonicalize().ok()?;
    Some(file_url(&absolute))
}

fn file_url(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        match *byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'.'
            | b'_'
            | b'~'
            | b'/' => encoded.push(*byte as char),
            byte => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        // Windows drive letters need a leading slash before `C:`.
        format!("file:///{encoded}")
    }
}

/// Covers are small, but a library can add up. Keep the cache useful instead
/// of letting it grow forever; override with MFE_ARTWORK_CACHE_MB.
const DEFAULT_CACHE_MB: u64 = 128;

/// Hard ceiling for one cover file. Anything larger is a scan or a mistake,
/// and decoding it would only cost memory.
const MAX_COVER_BYTES: u64 = 24 * 1024 * 1024;
/// Covers are rendered at 160px; 4096 is already generous for a source image.
const MAX_COVER_EDGE: u32 = 4096;
const MAX_DECODE_ALLOC: u64 = 96 * 1024 * 1024;

pub fn cache_limit() -> u64 {
    std::env::var("MFE_ARTWORK_CACHE_MB")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_CACHE_MB)
        * 1024
        * 1024
}

fn touch(path: &Path) {
    if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

fn enforce_limit() {
    let _ = evict(&config::artwork_dir(), cache_limit());
}

/// Trim the on-disk cover cache back under its limit. Public so the library
/// scanner can call it after writing embedded art for a whole folder.
pub fn enforce_cache_limit() {
    enforce_limit();
}

/// Delete the oldest files until the directory is back under 90% of `limit`.
/// Returns the number of bytes freed. Best effort: a file that cannot be
/// removed is skipped rather than failing playback.
fn evict(dir: &Path, limit: u64) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let age = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            Some((age, meta.len(), path))
        })
        .collect();

    let mut total: u64 = files.iter().map(|(_, size, _)| *size).sum();
    if total <= limit {
        return 0;
    }

    files.sort_by_key(|(age, _, _)| *age);
    let target = limit / 10 * 9;
    let mut freed = 0;
    for (_, size, path) in files {
        if total <= target {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
            freed += size;
        }
    }
    freed
}

fn fetch(url: &str, target: &PathBuf) -> Result<bool> {
    if target.exists() && fs::metadata(target).map(|m| m.len() > 64).unwrap_or(false) {
        return Ok(false);
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        let local = url.strip_prefix("file://").unwrap_or(url);
        if std::path::Path::new(local).exists() {
            fs::copy(local, target)?;
            return Ok(true);
        }
        return Err(anyhow!("unsupported artwork source"));
    }
    let status = Command::new("curl")
        .arg("-fsSL")
        .arg("--max-time")
        .arg("12")
        .arg("--retry")
        .arg("1")
        .arg("--max-filesize")
        .arg(MAX_COVER_BYTES.to_string())
        .arg("-o")
        .arg(target)
        .arg(url)
        .status()
        .context("running curl for artwork")?;
    if !status.success() {
        return Err(anyhow!("artwork download failed"));
    }
    Ok(true)
}

/// Decode image bytes with hard limits so a decompression bomb (or a bound
/// 10000x10000 booklet scan) cannot allocate gigabytes behind our back.
fn decode(bytes: &[u8]) -> Result<image::DynamicImage> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .context("guessing artwork format")?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_COVER_EDGE);
    limits.max_image_height = Some(MAX_COVER_EDGE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    reader.decode().context("decoding artwork")
}

/// Downscale embedded library art before caching it, so a 5000px booklet scan
/// does not sit on disk (or get decoded) at full size. `None` means the bytes
/// were not a decodable image; callers then keep their own fallback.
pub fn shrink_for_cache(bytes: &[u8], edge: u32) -> Option<Vec<u8>> {
    let image = decode(bytes).ok()?;
    let image = if image.width() > edge || image.height() > edge {
        image.thumbnail(edge, edge)
    } else {
        image
    };
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

/// Download (or reuse) and decode the artwork behind `url`.
pub fn load(url: &str) -> Result<Artwork> {
    let path = cached(url);
    if fetch(url, &path)? {
        enforce_limit();
    }
    let size = fs::metadata(&path)
        .map(|meta| meta.len())
        .map_err(|err| anyhow!("reading cached artwork: {err}"))?;
    if size < 64 {
        return Err(anyhow!("artwork file is empty"));
    }
    if size > MAX_COVER_BYTES {
        // Don't even read a pathological file into memory.
        let _ = fs::remove_file(&path);
        return Err(anyhow!("artwork is too large ({size} bytes)"));
    }
    let bytes = fs::read(&path).context("reading cached artwork")?;
    touch(&path);
    let image = decode(&bytes)?;
    let image = if image.width() > 320 || image.height() > 320 {
        image.thumbnail(320, 320)
    } else {
        image
    }
    .to_rgb8();
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return Err(anyhow!("artwork has no pixels"));
    }
    let mut pixels = Vec::with_capacity((width * height) as usize);
    for pixel in image.pixels() {
        pixels.push([pixel[0], pixel[1], pixel[2]]);
    }
    Ok(Artwork {
        width: width as usize,
        height: height as usize,
        pixels,
        resized_cache: std::sync::Mutex::new(None),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn aged_file(path: &Path, bytes: usize, seconds_ago: u64) {
        fs::write(path, vec![7u8; bytes]).unwrap();
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(seconds_ago))
            .unwrap();
    }

    #[test]
    fn evicts_the_least_recently_used_artwork_first() {
        let dir = std::env::temp_dir().join(format!("mfe-artwork-lru-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        aged_file(&dir.join("oldest"), 600, 300);
        aged_file(&dir.join("middle"), 600, 200);
        aged_file(&dir.join("newest"), 600, 100);

        let freed = evict(&dir, 1000);
        assert_eq!(freed, 1200, "should drop the two oldest files");
        assert!(!dir.join("oldest").exists());
        assert!(!dir.join("middle").exists());
        assert!(dir.join("newest").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeps_everything_under_the_limit() {
        let dir = std::env::temp_dir().join(format!("mfe-artwork-keep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        aged_file(&dir.join("one"), 100, 20);
        assert_eq!(evict(&dir, 4096), 0);
        assert!(dir.join("one").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_urls_are_absolute_and_percent_encoded() {
        let url = file_url(Path::new("/tmp/MFE Cover/cover image.jpg"));
        assert_eq!(url, "file:///tmp/MFE%20Cover/cover%20image.jpg");
    }

    #[test]
    fn cached_file_url_only_advertises_real_cached_covers_and_converts_to_jpeg() {
        let source = format!(
            "https://example.invalid/mfe-cached-file-url-{}.png",
            std::process::id()
        );
        let path = cached(&source);
        assert_eq!(cached_file_url(&source), None);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let image = image::RgbImage::from_fn(32, 32, |x, y| {
            image::Rgb([(x * 4) as u8, (y * 4) as u8, 120])
        });
        image
            .save_with_format(&path, image::ImageFormat::Png)
            .unwrap();

        let url = cached_file_url(&source).expect("cached cover has a file URL");
        assert!(url.starts_with("file://"), "{url}");
        assert!(!url.contains(' '), "{url}");
        let local = url.strip_prefix("file://").unwrap();
        assert!(local.ends_with(".mpris.jpg"), "{local}");
        let jpeg = fs::read(local).unwrap();
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("mpris.jpg"));
    }

    #[test]
    fn cached_file_url_converts_webp_to_renderable_jpeg() {
        let source = format!(
            "https://example.invalid/mfe-cached-webp-{}.webp",
            std::process::id()
        );
        let path = cached(&source);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let image = image::RgbImage::from_fn(32, 32, |x, y| {
            image::Rgb([(x * 4) as u8, (y * 4) as u8, 120])
        });
        image
            .save_with_format(&path, image::ImageFormat::WebP)
            .unwrap();

        let url = cached_file_url(&source).expect("WebP cover has a JPEG file URL");
        let local = url.strip_prefix("file://").unwrap();
        let jpeg = fs::read(local).unwrap();
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("mpris.jpg"));
    }

    #[test]
    fn lanczos_resize_matches_target_grid() {
        // A tiny 2x2 checkerboard resized to the halfblock grid must produce
        // exactly the requested dimensions so draw_art can read it directly.
        let art = Artwork {
            width: 2,
            height: 2,
            pixels: vec![
                [255, 0, 0],
                [0, 255, 0],
                [0, 0, 255],
                [255, 255, 255],
            ],
            resized_cache: std::sync::Mutex::new(None),
        };
        let scaled = art.resized_lanczos(8, 12);
        assert_eq!(scaled.width, 8);
        assert_eq!(scaled.height, 12);
        assert_eq!(scaled.pixels.len(), 8 * 12);
    }

    #[test]
    fn decodes_a_local_cover() {
        let path = std::env::temp_dir().join("mfe-artwork-test.png");
        let image = image::RgbImage::from_fn(24, 16, |x, y| {
            image::Rgb([(x * 8) as u8, (y * 8) as u8, 120])
        });
        image.save(&path).unwrap();
        let art = load(path.to_str().unwrap()).expect("local artwork loads");
        assert_eq!((art.width, art.height), (24, 16));
        assert_eq!(art.pixels.len(), 24 * 16);
        let _ = std::fs::remove_file(path);
    }
}
