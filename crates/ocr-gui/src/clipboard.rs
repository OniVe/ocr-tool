//! Clipboard image paste.
//!
//! The rest of the job pipeline works with file paths, so an image copied to
//! the system clipboard is validated, written as a temporary PNG and then
//! added through the regular [`crate::OcrApp::add_paths`] path.
//!
//! Lifecycle: a pasted file stays in the session list until the window closes,
//! so saving never removes old clipboard files. Files older than 24 hours are
//! removed once when the real GUI starts ([`cleanup_old`]), and files pasted
//! during the session are removed by [`crate::OcrApp`]'s `Drop` through
//! [`remove_files`]. On Unix the folder is `0700` and the files are `0600`.
//!
//! Only [`read_clipboard_image`] touches the OS clipboard; it is called from
//! runtime code and never from tests (headless CI has no clipboard).
//!
//! The Ctrl+V key press itself is consumed by `egui-winit` when the clipboard
//! holds an image, so the GUI detects the key release in
//! [`crate::OcrApp::raw_input_hook`] instead of a regular shortcut.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};

/// Files older than this are removed once at GUI startup.
const MAX_AGE_MS: u64 = 24 * 60 * 60 * 1000;
const PREFIX: &str = "clipboard-";
const EXTENSION: &str = "png";
/// Upper bound for the collision suffix loop; a thousand pastes into the same
/// millisecond cannot happen in practice.
const MAX_NAME_ATTEMPTS: u32 = 1000;

/// Raw RGBA8 pixels returned by the clipboard backend.
pub(crate) struct ClipboardImage {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) rgba: Vec<u8>,
}

/// Folder for pasted images: `%TEMP%/ocr-tool/clipboard` on Windows.
pub(crate) fn clipboard_dir() -> PathBuf {
    std::env::temp_dir().join("ocr-tool").join("clipboard")
}

/// Current Unix time in milliseconds, clamped to `u64`.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// Read the current clipboard image. `Ok(None)` means the clipboard is empty
/// or holds text/another unsupported format.
pub(crate) fn read_clipboard_image() -> Result<Option<ClipboardImage>> {
    let mut clipboard = arboard::Clipboard::new().context("cannot open the system clipboard")?;
    match clipboard.get_image() {
        Ok(image) => Ok(Some(ClipboardImage {
            width: image.width,
            height: image.height,
            rgba: image.bytes.into_owned(),
        })),
        Err(arboard::Error::ContentNotAvailable) => Ok(None),
        Err(error) => {
            let error = anyhow::Error::new(error);
            Err(error.context("cannot read an image from the system clipboard"))
        }
    }
}

/// `arboard` documents RGBA8 data, but the platform backends can return a
/// buffer whose length does not match `width * height * 4`. Reject it before
/// `image` sees it so the failure is a normal `anyhow` error.
pub(crate) fn validate_rgba(width: usize, height: usize, bytes: &[u8]) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("clipboard image has an empty size: {width}x{height}");
    }
    let expected = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .context("clipboard image dimensions overflow")?;
    if bytes.len() != expected {
        bail!(
            "clipboard image has {} bytes, expected {expected} for {width}x{height} RGBA8",
            bytes.len()
        );
    }
    Ok(())
}

/// Save validated RGBA8 pixels as `clipboard-<now_ms>.png` in `dir`. The name
/// is reserved atomically (`create_new`), so two pastes in the same
/// millisecond get distinct files instead of truncating each other; a
/// collision gets a `-<n>` suffix. Old files are deliberately left alone:
/// they can still be in the session list (cleanup happens at GUI startup).
/// `now_ms` is explicit so tests control the clock.
pub(crate) fn save_clipboard_png(
    dir: &Path,
    width: usize,
    height: usize,
    rgba: &[u8],
    now_ms: u64,
) -> Result<PathBuf> {
    validate_rgba(width, height, rgba)?;
    std::fs::create_dir_all(dir)
        .with_context(|| format!("cannot create the clipboard folder {}", dir.display()))?;
    restrict_dir_permissions(dir);

    let width = u32::try_from(width).context("clipboard image is too wide")?;
    let height = u32::try_from(height).context("clipboard image is too tall")?;
    let buffer = image::RgbaImage::from_raw(width, height, rgba.to_vec())
        .context("clipboard image buffer does not match its dimensions")?;

    for attempt in 0..MAX_NAME_ATTEMPTS {
        let name = if attempt == 0 {
            format!("{PREFIX}{now_ms}.{EXTENSION}")
        } else {
            format!("{PREFIX}{now_ms}-{attempt}.{EXTENSION}")
        };
        let path = dir.join(name);
        // Reserve the name before writing: `path.exists()` followed by a
        // separate open is a race that lets two pastes open the same file.
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = match options.open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(anyhow::Error::new(error).context(format!(
                    "cannot create the clipboard image file {}",
                    path.display()
                )));
            }
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        if let Err(error) = buffer.write_to(&mut file, image::ImageFormat::Png) {
            // The name was reserved by this call, so a failed write must not
            // leave an empty or truncated file behind.
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(anyhow::Error::new(error).context(format!(
                "cannot save the clipboard image to {}",
                path.display()
            )));
        }
        return Ok(path);
    }
    bail!(
        "cannot find a free clipboard image file name in {}",
        dir.display()
    )
}

/// Make the clipboard folder private on Unix. Best-effort: a filesystem may
/// not support permissions, and the caller still needs the paste to work.
fn restrict_dir_permissions(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Best-effort removal of the files pasted during this session. Used when the
/// window closes so pasted PII does not stay in the temp folder. Only the
/// listed paths are touched; a file that is already gone is not an error.
pub(crate) fn remove_files(paths: &[PathBuf]) -> usize {
    let mut removed = 0;
    for path in paths {
        match std::fs::remove_file(path) {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
    }
    removed
}

/// Best-effort removal of `clipboard-<unix_ms>[-<n>].png` files older than
/// 24 hours. Called once when the GUI starts, never from a paste: a file that
/// is still in the session list must not disappear mid-session. Names without
/// a numeric timestamp (other programs, or another extension) are never
/// touched.
pub(crate) fn cleanup_old(dir: &Path, now_ms: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(timestamp) = timestamp_of(name) else {
            continue;
        };
        if now_ms.saturating_sub(timestamp) <= MAX_AGE_MS {
            continue;
        }
        if path.is_file() && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Timestamp encoded in a pasted-image file name, if it matches the pattern.
fn timestamp_of(name: &str) -> Option<u64> {
    let stem = name.strip_prefix(PREFIX)?.strip_suffix(".png")?;
    stem.split('-').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;

    fn rgba(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                bytes.extend_from_slice(&[(x * 60) as u8, (y * 60) as u8, 0x80, 0xFF]);
            }
        }
        bytes
    }

    #[test]
    fn saves_rgba_as_png_with_unique_names() {
        let tmp = tempfile::tempdir().unwrap();
        let bytes = rgba(4, 4);
        let first = save_clipboard_png(tmp.path(), 4, 4, &bytes, 1_700_000_000_000).unwrap();
        let second = save_clipboard_png(tmp.path(), 4, 4, &bytes, 1_700_000_000_000).unwrap();

        assert_ne!(
            first, second,
            "the second paste must not overwrite the first"
        );
        assert!(first.exists() && second.exists());
        let opened = image::open(&first).unwrap();
        assert_eq!(opened.dimensions(), (4, 4));
        assert_eq!(opened.to_rgba8().into_raw(), bytes);
    }

    #[test]
    fn concurrent_saves_never_share_a_file() {
        use std::sync::{Arc, Barrier};

        const THREADS: usize = 16;
        let tmp = tempfile::tempdir().unwrap();
        let dir = Arc::new(tmp.path().to_path_buf());
        let barrier = Arc::new(Barrier::new(THREADS));
        let now = 1_700_000_000_000u64;

        let handles: Vec<_> = (0..THREADS)
            .map(|index| {
                let dir = Arc::clone(&dir);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    // Every thread brings a different image, so a truncated or
                    // shared file shows up in the bytes, not only in the name.
                    let pixel = [(index * 16) as u8, 0x40, 0x80, 0xFF];
                    let bytes: Vec<u8> = pixel.iter().copied().cycle().take(4 * 4 * 4).collect();
                    barrier.wait();
                    let path = save_clipboard_png(&dir, 4, 4, &bytes, now).unwrap();
                    (path, bytes)
                })
            })
            .collect();

        let saved: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        let unique: std::collections::HashSet<_> = saved.iter().map(|(path, _)| path).collect();
        assert_eq!(
            unique.len(),
            THREADS,
            "every concurrent paste must get its own file"
        );
        for (path, bytes) in &saved {
            let opened = image::open(path)
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
            assert_eq!(opened.dimensions(), (4, 4));
            assert_eq!(
                opened.to_rgba8().into_raw(),
                *bytes,
                "{} was overwritten by another paste",
                path.display()
            );
        }
    }

    #[test]
    fn saving_never_removes_an_existing_clipboard_file() {
        let tmp = tempfile::tempdir().unwrap();
        let now = 1_700_000_000_000u64;
        let old = tmp
            .path()
            .join(format!("clipboard-{}.png", now - 25 * 60 * 60 * 1000));
        std::fs::write(&old, b"x").unwrap();

        save_clipboard_png(tmp.path(), 4, 4, &rgba(4, 4), now).unwrap();

        assert!(
            old.exists(),
            "a paste must not delete a file that can still be in the session list"
        );
    }

    #[test]
    fn remove_files_removes_only_the_listed_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let listed: Vec<PathBuf> = (0..2)
            .map(|index| tmp.path().join(format!("listed-{index}.png")))
            .collect();
        let kept = tmp.path().join("kept.png");
        for path in listed.iter().chain(std::iter::once(&kept)) {
            std::fs::write(path, b"x").unwrap();
        }

        let missing = tmp.path().join("missing.png");
        let mut paths = listed.clone();
        paths.push(missing);

        assert_eq!(remove_files(&paths), 2);
        assert!(!listed[0].exists() && !listed[1].exists());
        assert!(kept.exists(), "an unlisted file must not be removed");
    }

    #[cfg(unix)]
    #[test]
    fn clipboard_dir_and_files_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("clipboard");
        let path = save_clipboard_png(&dir, 4, 4, &rgba(4, 4), 1_700_000_000_000).unwrap();

        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "the clipboard folder must be private");
        assert_eq!(file_mode, 0o600, "a pasted file must be private");
    }

    #[test]
    fn cleanup_removes_only_old_clipboard_files() {
        let tmp = tempfile::tempdir().unwrap();
        let now = 1_700_000_000_000u64;
        let old = now - 25 * 60 * 60 * 1000;
        let fresh = now - 60 * 60 * 1000;
        let old_path = tmp.path().join(format!("clipboard-{old}.png"));
        let fresh_path = tmp.path().join(format!("clipboard-{fresh}.png"));
        let foreign = tmp.path().join("notes.png");
        let foreign_clipboard = tmp.path().join("clipboard-notes.png");
        for path in [&old_path, &fresh_path, &foreign, &foreign_clipboard] {
            std::fs::write(path, b"x").unwrap();
        }

        assert_eq!(cleanup_old(tmp.path(), now), 1);
        assert!(
            !old_path.exists(),
            "a pasted file older than 24 h is removed"
        );
        assert!(fresh_path.exists(), "a fresh pasted file is kept");
        assert!(foreign.exists(), "a foreign file is kept");
        assert!(
            foreign_clipboard.exists(),
            "a foreign file with our prefix is kept when its name has no timestamp"
        );
    }

    #[test]
    fn rejects_buffers_that_do_not_match_the_dimensions() {
        let tmp = tempfile::tempdir().unwrap();
        let error = save_clipboard_png(tmp.path(), 2, 2, &[0u8; 15], 1).unwrap_err();
        assert!(error.to_string().contains("expected 16"), "{error}");
        assert_eq!(
            tmp.path().read_dir().unwrap().count(),
            0,
            "an invalid buffer must not create a file"
        );

        assert!(validate_rgba(2, 2, &[0u8; 16]).is_ok());
        assert!(validate_rgba(0, 2, &[]).is_err());
        assert!(validate_rgba(2, 2, &[0u8; 17]).is_err());
    }
}
