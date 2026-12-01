//! Clipboard image paste.
//!
//! The rest of the job pipeline works with file paths, so an image copied to
//! the system clipboard is validated, written as a temporary PNG and then
//! added through the regular [`crate::OcrApp::add_paths`] path.
//!
//! Lifecycle: every GUI instance owns a private `session-<pid>-<ms>` folder
//! under the per-user cache directory (`base_dir`), so one instance can never
//! delete another one's pasted file. A `.lock` in the session folder is held
//! for the process lifetime; [`cleanup_sessions`] only removes sessions older
//! than 24 hours whose lock can be acquired, and [`cleanup_legacy_files`]
//! removes stale root-level PNGs from the pre-session layout. A pasted file
//! stays in the session list until the window closes, and [`crate::OcrApp`]'s
//! `Drop` removes it through [`remove_files`] only when the worker has actually
//! finished. On Unix the directories are `0700` and the files are `0600`.
//!
//! Only [`read_clipboard_image`] touches the OS clipboard; it is called from
//! runtime code and never from tests (headless CI has no clipboard).
//!
//! The Ctrl+V key press itself is consumed by `egui-winit` when the clipboard
//! holds an image, so the GUI detects the key release in
//! [`crate::OcrApp::raw_input_hook`] instead of a regular shortcut.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use fs2::FileExt;

/// Sessions older than this are removed once at GUI startup, unless their
/// `.lock` is still held by a live process.
const MAX_AGE_MS: u64 = 24 * 60 * 60 * 1000;
const PREFIX: &str = "clipboard-";
const SESSION_PREFIX: &str = "session-";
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

/// Root folder for clipboard sessions: `<cache>/ocr-tool/clipboard`
/// (`%LOCALAPPDATA%` on Windows, `~/.cache` on Unix). The fallback to the
/// system temp folder only happens when the platform cache directory is not
/// known.
pub(crate) fn base_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ocr-tool")
        .join("clipboard")
}

/// One GUI process's private clipboard folder. The lock file is held for the
/// whole process lifetime and tells the startup cleaner that the session is
/// alive.
pub(crate) struct Session {
    pub(crate) dir: PathBuf,
    pub(crate) lock: File,
}

/// Create the private session folder for this process and lock it. The GUI
/// falls back to refusing paste when this fails; it must never write through a
/// symlinked path.
pub(crate) fn start_session() -> Result<Session> {
    start_session_in(base_dir())
}

/// Testable core of [`start_session`]. Checks the cache root (`.../ocr-tool`)
/// and the clipboard root, then cleans stale sessions, then creates and locks
/// the new session folder. Cleanup runs only after the symlink checks so it can
/// never read or remove session folders through a symlinked base.
pub(crate) fn start_session_in(base: PathBuf) -> Result<Session> {
    if let Some(root) = base.parent() {
        ensure_private_dir(root)?;
    }
    ensure_private_dir(&base)?;

    let stamp = now_ms();
    cleanup_legacy_files(&base, stamp);
    // Tests call `start_session_in` with temporary bases; never touch the
    // developer's real %TEMP% from a test. The helper above is tested directly.
    if !cfg!(test) {
        cleanup_legacy_temp_root(stamp);
    }
    cleanup_sessions(&base, stamp);

    let pid = std::process::id();
    let mut last_error = None;
    for attempt in 0..MAX_NAME_ATTEMPTS {
        let name = if attempt == 0 {
            format!("{SESSION_PREFIX}{pid}-{stamp}")
        } else {
            format!("{SESSION_PREFIX}{pid}-{stamp}-{attempt}")
        };
        let dir = base.join(name);
        ensure_private_dir(&dir)?;
        let lock_path = dir.join(".lock");
        match open_lock(&lock_path).and_then(|file| {
            file.try_lock_exclusive().with_context(|| {
                format!("cannot lock the clipboard session {}", lock_path.display())
            })?;
            Ok(file)
        }) {
            Ok(lock) => return Ok(Session { dir, lock }),
            // The name can only collide with another session created in the
            // same millisecond; try the next suffix instead of sharing a folder.
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        anyhow::anyhow!("cannot create a clipboard session in {}", base.display())
    }))
}

fn open_lock(path: &Path) -> Result<File> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!(
                "refusing to use symlinked clipboard lock {}",
                path.display()
            );
        }
        Ok(metadata) if !metadata.is_file() => {
            bail!("clipboard lock is not a file: {}", path.display());
        }
        _ => {}
    }
    let mut options = OpenOptions::new();
    options.write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .with_context(|| format!("cannot create the clipboard lock {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("cannot restrict permissions of {}", path.display()))?;
    }
    Ok(file)
}

/// Create `path` if needed and make it private. A symlink is rejected at every
/// component the caller asks about; a non-directory is rejected too, so a paste
/// can never follow an attacker-controlled link out of the clipboard tree.
pub(crate) fn ensure_private_dir(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                bail!(
                    "refusing to use symlinked clipboard path {}",
                    path.display()
                );
            }
            if !metadata.is_dir() {
                bail!("clipboard path is not a directory: {}", path.display());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path).with_context(|| {
                format!("cannot create the clipboard folder {}", path.display())
            })?;
            // Re-check after creation: another process could have replaced the
            // new path with a symlink between the two calls.
            let metadata = std::fs::symlink_metadata(path)
                .with_context(|| format!("cannot inspect {}", path.display()))?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                bail!("refusing to use unsafe clipboard path {}", path.display());
            }
        }
        Err(error) => {
            return Err(anyhow::Error::new(error).context(format!(
                "cannot inspect the clipboard folder {}",
                path.display()
            )));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("cannot restrict permissions of {}", path.display()))?;
    }
    Ok(())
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
/// window closes so pasted PII does not stay in the session folder. Only the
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

/// Best-effort removal of root-level `clipboard-<unix_ms>[-<n>].png` files
/// older than 24 hours from the pre-session layout. Only regular files are
/// touched; symlinks, directories and session folders are skipped. Called once
/// at startup, after the clipboard root passed the symlink checks.
pub(crate) fn cleanup_legacy_files(base: &Path, now_ms: u64) -> usize {
    cleanup_root_files(base, now_ms)
}

/// Best-effort cleanup of the pre-X3 `%TEMP%/ocr-tool/clipboard` folder. The
/// path is best-effort: a missing directory, a symlink or an unreadable path is
/// ignored.
pub(crate) fn cleanup_legacy_temp_root(now_ms: u64) -> usize {
    cleanup_legacy_temp_root_in(&std::env::temp_dir().join("ocr-tool"), now_ms)
}

/// Testable core of [`cleanup_legacy_temp_root`]. Checks both the `ocr-tool`
/// root and its `clipboard` child for symlinks or non-directories before
/// touching any entry.
pub(crate) fn cleanup_legacy_temp_root_in(root: &Path, now_ms: u64) -> usize {
    if !is_safe_dir(root) {
        return 0;
    }
    let base = root.join("clipboard");
    if !is_safe_dir(&base) {
        return 0;
    }
    cleanup_root_files(&base, now_ms)
}

fn is_safe_dir(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => !metadata.file_type().is_symlink() && metadata.is_dir(),
        Err(_) => false,
    }
}

fn cleanup_root_files(dir: &Path, now_ms: u64) -> usize {
    if !is_safe_dir(dir) {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(timestamp) = legacy_timestamp_of(name) else {
            continue;
        };
        if now_ms.saturating_sub(timestamp) <= MAX_AGE_MS {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Timestamp encoded in a legacy file name (`clipboard-<unix_ms>[-<n>].png`).
fn legacy_timestamp_of(name: &str) -> Option<u64> {
    let stem = name.strip_prefix(PREFIX)?.strip_suffix(".png")?;
    stem.split('-').next()?.parse().ok()
}

/// Best-effort removal of `session-<pid>-<unix_ms>` folders older than 24
/// hours whose `.lock` is not held by a live process. A locked session is left
/// alone even when its timestamp is old: only the startup cleaner of another
/// instance can see it, and that instance may still be running. Root-level
/// `clipboard-*.png` files from the pre-session layout are handled by
/// [`cleanup_legacy_files`].
pub(crate) fn cleanup_sessions(base: &Path, now_ms: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(base) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(timestamp) = session_timestamp_of(name) else {
            continue;
        };
        if now_ms.saturating_sub(timestamp) <= MAX_AGE_MS {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }
        let Ok(lock) = open_lock(&path.join(".lock")) else {
            continue;
        };
        if lock.try_lock_exclusive().is_err() {
            // A live instance owns this session.
            continue;
        }
        drop(lock);
        if std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Timestamp encoded in a session folder name (`session-<pid>-<unix_ms>[-<n>]`).
fn session_timestamp_of(name: &str) -> Option<u64> {
    let rest = name.strip_prefix(SESSION_PREFIX)?;
    rest.split('-').nth(1)?.parse().ok()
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
        let base = tmp.path().join("ocr-tool").join("clipboard");
        let session = start_session_in(base.clone()).unwrap();
        let path = save_clipboard_png(&session.dir, 4, 4, &rgba(4, 4), 1_700_000_000_000).unwrap();

        let base_mode = std::fs::metadata(&base).unwrap().permissions().mode() & 0o777;
        let session_mode = std::fs::metadata(&session.dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let lock_mode = std::fs::metadata(session.dir.join(".lock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(base_mode, 0o700, "the clipboard root must be private");
        assert_eq!(session_mode, 0o700, "the session folder must be private");
        assert_eq!(lock_mode, 0o600, "the session lock must be private");
        assert_eq!(file_mode, 0o600, "a pasted file must be private");
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_dir_and_start_session_reject_symlinks() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        symlink(&real, &link).unwrap();
        assert!(
            ensure_private_dir(&link).is_err(),
            "ensure_private_dir must refuse a symlink"
        );

        let root = tmp.path().join("cache").join("ocr-tool");
        std::fs::create_dir_all(&root).unwrap();
        let target = tmp.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        let old_session = target.join(format!("session-1-{}", now_ms() - 25 * 60 * 60 * 1000));
        std::fs::create_dir(&old_session).unwrap();
        std::fs::write(old_session.join(".lock"), b"").unwrap();
        let base = root.join("clipboard");
        symlink(&target, &base).unwrap();
        assert!(
            start_session_in(base).is_err(),
            "start_session must refuse a symlinked clipboard root"
        );
        assert!(
            old_session.exists(),
            "cleanup must not run through a symlinked clipboard root"
        );
    }

    #[test]
    fn session_directories_are_unique() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("ocr-tool").join("clipboard");
        let first = start_session_in(base.clone()).unwrap();
        let second = start_session_in(base).unwrap();

        assert_ne!(first.dir, second.dir);
        assert!(first.dir.is_dir() && second.dir.is_dir());
        assert!(
            first.dir.join(".lock").exists() && second.dir.join(".lock").exists(),
            "every session must have a lock file"
        );
    }

    #[test]
    fn cleanup_sessions_skips_locked_and_removes_stale_sessions() {
        use fs2::FileExt;

        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let now = 1_700_000_000_000u64;
        let old = now - 25 * 60 * 60 * 1000;
        let locked = base.join(format!("session-1-{old}"));
        let unlocked = base.join(format!("session-1-{old}-1"));
        let fresh = base.join(format!("session-2-{}", now - 60 * 60 * 1000));
        let legacy = base.join(format!("clipboard-{old}.png"));
        for dir in [&locked, &unlocked, &fresh] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("clipboard-1.png"), b"x").unwrap();
        }
        std::fs::write(&legacy, b"x").unwrap();

        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .open(locked.join(".lock"))
            .unwrap();
        lock.try_lock_exclusive().unwrap();

        assert_eq!(cleanup_sessions(base, now), 1);
        assert!(locked.exists(), "a live locked session must be kept");
        assert!(!unlocked.exists(), "a stale unlocked session is removed");
        assert!(fresh.exists(), "a fresh session is kept");
        assert!(
            legacy.exists(),
            "cleanup_sessions itself must not touch legacy clipboard files"
        );
        drop(lock);
    }

    #[test]
    fn cleanup_legacy_files_removes_only_old_regular_files() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let now = 1_700_000_000_000u64;
        let old = now - 25 * 60 * 60 * 1000;
        let old_path = base.join(format!("clipboard-{old}.png"));
        let old_suffix = base.join(format!("clipboard-{old}-1.png"));
        let fresh = base.join(format!("clipboard-{}.png", now - 60 * 60 * 1000));
        let foreign = base.join("notes.png");
        let foreign_clipboard = base.join("clipboard-notes.png");
        let session = base.join(format!("session-1-{now}"));
        for path in [&old_path, &old_suffix, &fresh, &foreign, &foreign_clipboard] {
            std::fs::write(path, b"x").unwrap();
        }
        std::fs::create_dir(&session).unwrap();

        #[cfg(unix)]
        let symlink_path = {
            use std::os::unix::fs::symlink;
            let path = base.join(format!("clipboard-{old}-2.png"));
            symlink(&fresh, &path).unwrap();
            path
        };

        assert_eq!(cleanup_legacy_files(base, now), 2);
        assert!(!old_path.exists() && !old_suffix.exists());
        assert!(fresh.exists(), "a fresh legacy file is kept");
        assert!(foreign.exists(), "a foreign file is kept");
        assert!(
            foreign_clipboard.exists(),
            "a clipboard-prefixed file without a timestamp is kept"
        );
        assert!(session.exists(), "session folders are not legacy files");
        #[cfg(unix)]
        assert!(
            symlink_path.exists(),
            "a legacy symlink must never be followed or removed"
        );
    }

    #[test]
    fn cleanup_root_files_cleans_the_pre_x3_temp_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let now = 1_700_000_000_000u64;
        let old = now - 25 * 60 * 60 * 1000;
        let old_path = base.join(format!("clipboard-{old}.png"));
        let fresh = base.join(format!("clipboard-{}.png", now - 60 * 60 * 1000));
        let foreign = base.join("notes.png");
        let old_dir = base.join(format!("clipboard-{old}-1.png"));
        std::fs::write(&old_path, b"x").unwrap();
        std::fs::write(&fresh, b"x").unwrap();
        std::fs::write(&foreign, b"x").unwrap();
        std::fs::create_dir(&old_dir).unwrap();

        #[cfg(unix)]
        let symlink_path = {
            use std::os::unix::fs::symlink;
            let path = base.join(format!("clipboard-{old}-2.png"));
            symlink(&fresh, &path).unwrap();
            path
        };

        assert_eq!(cleanup_root_files(base, now), 1);
        assert!(!old_path.exists());
        assert!(fresh.exists(), "a fresh clipboard file is kept");
        assert!(foreign.exists(), "a foreign file is kept");
        assert!(old_dir.exists(), "a directory is not a legacy file");
        #[cfg(unix)]
        assert!(
            symlink_path.exists(),
            "a symlinked legacy file is not followed or removed"
        );
    }

    #[test]
    fn cleanup_legacy_temp_root_checks_parent_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let now = 1_700_000_000_000u64;
        let old_ts = now - 25 * 60 * 60 * 1000;

        let root = tmp.path().join("ocr-tool");
        let base = root.join("clipboard");
        std::fs::create_dir_all(&base).unwrap();
        let old = base.join(format!("clipboard-{old_ts}.png"));
        let fresh = base.join(format!("clipboard-{}.png", now - 60 * 60 * 1000));
        let foreign = base.join("notes.png");
        std::fs::write(&old, b"x").unwrap();
        std::fs::write(&fresh, b"x").unwrap();
        std::fs::write(&foreign, b"x").unwrap();

        assert_eq!(cleanup_legacy_temp_root_in(&root, now), 1);
        assert!(!old.exists());
        assert!(fresh.exists(), "a fresh temp-root clipboard file is kept");
        assert!(foreign.exists(), "a foreign temp-root file is kept");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // A symlinked clipboard child must be skipped.
            let target = tmp.path().join("target-clipboard");
            std::fs::create_dir_all(&target).unwrap();
            let target_old = target.join(format!("clipboard-{old_ts}.png"));
            std::fs::write(&target_old, b"x").unwrap();
            let linked_base_root = tmp.path().join("ocr-tool-linked-base");
            std::fs::create_dir_all(&linked_base_root).unwrap();
            symlink(&target, &linked_base_root.join("clipboard")).unwrap();
            assert_eq!(
                cleanup_legacy_temp_root_in(&linked_base_root, now),
                0,
                "a symlinked clipboard child must be skipped"
            );
            assert!(target_old.exists());

            // A symlinked ocr-tool root must be skipped as well.
            let real_root = tmp.path().join("real-root");
            let real_base = real_root.join("clipboard");
            std::fs::create_dir_all(&real_base).unwrap();
            let real_old = real_base.join(format!("clipboard-{old_ts}.png"));
            std::fs::write(&real_old, b"x").unwrap();
            let linked_root = tmp.path().join("linked-root");
            symlink(&real_root, &linked_root).unwrap();
            assert_eq!(
                cleanup_legacy_temp_root_in(&linked_root, now),
                0,
                "a symlinked ocr-tool root must be skipped"
            );
            assert!(real_old.exists());
        }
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
