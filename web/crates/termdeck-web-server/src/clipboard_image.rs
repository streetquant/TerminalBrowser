use getrandom::fill;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

pub(crate) const MAX_CLIPBOARD_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_CLIPBOARD_IMAGE_CHUNK_BYTES: usize = 1024 * 1024;
const MAX_CLIPBOARD_IMAGE_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CLIPBOARD_IMAGE_FILES: usize = 64;
const CLIPBOARD_IMAGE_TTL_MS: u64 = 24 * 60 * 60 * 1_000;
const MAX_ACTIVE_PARTIAL_UPLOADS: usize = 8;
const PARTIAL_UPLOAD_TTL_MS: u64 = 5 * 60 * 1_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SavedImage {
    pub path: PathBuf,
    pub bytes: u64,
    pub media_type: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ChunkOutcome {
    Pending { received: u64 },
    Complete(SavedImage),
}

#[derive(Debug)]
pub(crate) enum ClipboardImageError {
    Empty,
    UnsupportedFormat,
    TooLarge,
    InvalidUploadId,
    OffsetMismatch { expected: u64, actual: u64 },
    UploadNotFound,
    TooManyUploads,
    Io(std::io::Error),
}

impl fmt::Display for ClipboardImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("image payload is empty"),
            Self::UnsupportedFormat => f.write_str("unsupported image format"),
            Self::TooLarge => f.write_str("image exceeds size limit"),
            Self::InvalidUploadId => f.write_str("invalid upload identifier"),
            Self::OffsetMismatch { expected, actual } => {
                write!(
                    f,
                    "upload offset mismatch: expected {expected}, got {actual}"
                )
            }
            Self::UploadNotFound => f.write_str("partial upload not found"),
            Self::TooManyUploads => f.write_str("too many concurrent image uploads"),
            Self::Io(err) => write!(f, "clipboard image I/O failed: {err}"),
        }
    }
}

impl From<std::io::Error> for ClipboardImageError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

pub(crate) fn detect_image_format(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some(("png", "image/png"));
    }
    if bytes.len() >= 3 && &bytes[..3] == b"\xff\xd8\xff" {
        return Some(("jpg", "image/jpeg"));
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(("webp", "image/webp"));
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some(("gif", "image/gif"));
    }
    None
}

pub(crate) fn valid_upload_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

struct PartialUpload {
    owner_scope: String,
    temp_path: PathBuf,
    ext: &'static str,
    media_type: &'static str,
    written: u64,
    updated_ms: u64,
}

pub(crate) struct ClipboardImageStore {
    root: PathBuf,
    partials: Mutex<BTreeMap<String, PartialUpload>>,
}

impl ClipboardImageStore {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            root,
            partials: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn save_single(
        &self,
        bytes: &[u8],
        now_ms: u64,
    ) -> Result<SavedImage, ClipboardImageError> {
        if bytes.is_empty() {
            return Err(ClipboardImageError::Empty);
        }
        if bytes.len() > MAX_CLIPBOARD_IMAGE_CHUNK_BYTES {
            return Err(ClipboardImageError::TooLarge);
        }
        let (ext, media_type) =
            detect_image_format(bytes).ok_or(ClipboardImageError::UnsupportedFormat)?;
        self.ensure_root()?;
        let suffix = random_hex(8)?;
        let temp_path = self.root.join(format!(".tmp-{now_ms}-{suffix}"));
        let final_path = self.root.join(format!("clip-{now_ms}-{suffix}.{ext}"));

        let write_result = (|| -> std::io::Result<()> {
            let mut file = create_private_file(&temp_path)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&temp_path, &final_path)?;
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = fs::remove_file(&temp_path);
            return Err(ClipboardImageError::Io(err));
        }
        self.prune(now_ms, Some(&final_path));
        Ok(SavedImage {
            path: final_path,
            bytes: bytes.len() as u64,
            media_type,
        })
    }

    pub(crate) fn append_chunk(
        &self,
        owner_scope: &str,
        upload_id: &str,
        offset: u64,
        is_final: bool,
        chunk: &[u8],
        now_ms: u64,
    ) -> Result<ChunkOutcome, ClipboardImageError> {
        if !valid_upload_id(upload_id) {
            return Err(ClipboardImageError::InvalidUploadId);
        }
        if chunk.len() > MAX_CLIPBOARD_IMAGE_CHUNK_BYTES {
            return Err(ClipboardImageError::TooLarge);
        }
        if chunk.is_empty() && !is_final {
            return Err(ClipboardImageError::Empty);
        }

        let mut partials = self
            .partials
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune_expired_partials(&mut partials, now_ms);

        if offset == 0 {
            if chunk.is_empty() {
                return Err(ClipboardImageError::Empty);
            }
            if partials.contains_key(upload_id) {
                return Err(ClipboardImageError::OffsetMismatch {
                    expected: partials[upload_id].written,
                    actual: 0,
                });
            }
            if partials.len() >= MAX_ACTIVE_PARTIAL_UPLOADS {
                return Err(ClipboardImageError::TooManyUploads);
            }
            let (ext, media_type) =
                detect_image_format(chunk).ok_or(ClipboardImageError::UnsupportedFormat)?;
            self.ensure_root()?;
            let temp_path = self.root.join(format!(".partial-{upload_id}"));
            let _ = fs::remove_file(&temp_path);
            let mut file = create_private_file(&temp_path)?;
            if let Err(err) = file.write_all(chunk) {
                let _ = fs::remove_file(&temp_path);
                return Err(ClipboardImageError::Io(err));
            }
            let written = chunk.len() as u64;
            if is_final {
                let saved =
                    self.finalize_partial(file, &temp_path, ext, media_type, written, now_ms)?;
                return Ok(ChunkOutcome::Complete(saved));
            }
            partials.insert(
                upload_id.to_owned(),
                PartialUpload {
                    owner_scope: owner_scope.to_owned(),
                    temp_path,
                    ext,
                    media_type,
                    written,
                    updated_ms: now_ms,
                },
            );
            return Ok(ChunkOutcome::Pending { received: written });
        }

        let Some(entry) = partials.get_mut(upload_id) else {
            return Err(ClipboardImageError::UploadNotFound);
        };
        if entry.owner_scope != owner_scope {
            return Err(ClipboardImageError::UploadNotFound);
        }
        if entry.written != offset {
            return Err(ClipboardImageError::OffsetMismatch {
                expected: entry.written,
                actual: offset,
            });
        }
        let next_written = entry
            .written
            .checked_add(chunk.len() as u64)
            .ok_or(ClipboardImageError::TooLarge)?;
        if next_written > MAX_CLIPBOARD_IMAGE_BYTES as u64 {
            let removed = partials.remove(upload_id);
            if let Some(item) = removed {
                let _ = fs::remove_file(&item.temp_path);
            }
            return Err(ClipboardImageError::TooLarge);
        }

        let mut file = OpenOptions::new().append(true).open(&entry.temp_path)?;
        if !chunk.is_empty() {
            if let Err(err) = file.write_all(chunk) {
                let removed = partials.remove(upload_id);
                if let Some(item) = removed {
                    let _ = fs::remove_file(&item.temp_path);
                }
                return Err(ClipboardImageError::Io(err));
            }
        }
        entry.written = next_written;
        entry.updated_ms = now_ms;

        if is_final {
            let removed = partials
                .remove(upload_id)
                .ok_or(ClipboardImageError::UploadNotFound)?;
            let saved = self.finalize_partial(
                file,
                &removed.temp_path,
                removed.ext,
                removed.media_type,
                removed.written,
                now_ms,
            )?;
            Ok(ChunkOutcome::Complete(saved))
        } else {
            Ok(ChunkOutcome::Pending {
                received: next_written,
            })
        }
    }

    fn finalize_partial(
        &self,
        file: File,
        temp_path: &Path,
        ext: &'static str,
        media_type: &'static str,
        bytes: u64,
        now_ms: u64,
    ) -> Result<SavedImage, ClipboardImageError> {
        let suffix = random_hex(8)?;
        let final_path = self.root.join(format!("clip-{now_ms}-{suffix}.{ext}"));
        let result = (|| -> std::io::Result<()> {
            file.sync_all()?;
            drop(file);
            fs::rename(temp_path, &final_path)?;
            Ok(())
        })();
        if let Err(err) = result {
            let _ = fs::remove_file(temp_path);
            return Err(ClipboardImageError::Io(err));
        }
        self.prune(now_ms, Some(&final_path));
        Ok(SavedImage {
            path: final_path,
            bytes,
            media_type,
        })
    }

    fn ensure_root(&self) -> Result<(), ClipboardImageError> {
        match fs::symlink_metadata(&self.root) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(ClipboardImageError::Io(std::io::Error::other(
                        "clipboard image root must be a real directory",
                    )));
                }
                Ok(())
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut builder = DirBuilder::new();
                #[cfg(unix)]
                builder.mode(0o700);
                builder.recursive(true).create(&self.root)?;
                Ok(())
            }
            Err(err) => Err(ClipboardImageError::Io(err)),
        }
    }

    fn prune(&self, now_ms: u64, keep: Option<&Path>) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        let mut retained: Vec<(u64, String, PathBuf, u64)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("clip-") {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let ts = parse_clip_timestamp(&name).unwrap_or(0);
            if keep != Some(path.as_path()) && now_ms.saturating_sub(ts) > CLIPBOARD_IMAGE_TTL_MS {
                let _ = fs::remove_file(&path);
                continue;
            }
            retained.push((ts, name, path, meta.len()));
        }
        // Oldest first so we prune from index 0 while preserving newest files.
        retained.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut total_bytes: u64 = retained.iter().map(|item| item.3).sum();
        let mut total_count = retained.len();
        for (_, _, path, size) in retained {
            if total_count <= MAX_CLIPBOARD_IMAGE_FILES
                && total_bytes <= MAX_CLIPBOARD_IMAGE_TOTAL_BYTES
            {
                break;
            }
            if keep == Some(path.as_path()) {
                continue;
            }
            if fs::remove_file(&path).is_ok() {
                total_count = total_count.saturating_sub(1);
                total_bytes = total_bytes.saturating_sub(size);
            }
        }
    }
}

fn parse_clip_timestamp(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("clip-")?;
    let ts = rest.split('-').next()?;
    ts.parse::<u64>().ok()
}

fn prune_expired_partials(partials: &mut BTreeMap<String, PartialUpload>, now_ms: u64) {
    let expired: Vec<String> = partials
        .iter()
        .filter(|(_, item)| now_ms.saturating_sub(item.updated_ms) > PARTIAL_UPLOAD_TTL_MS)
        .map(|(key, _)| key.clone())
        .collect();
    for key in expired {
        if let Some(item) = partials.remove(&key) {
            let _ = fs::remove_file(&item.temp_path);
        }
    }
}

fn create_private_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

fn random_hex(byte_len: usize) -> Result<String, ClipboardImageError> {
    let mut bytes = vec![0_u8; byte_len];
    fill(&mut bytes).map_err(|err| {
        ClipboardImageError::Io(std::io::Error::other(format!("random failed: {err}")))
    })?;
    let mut out = String::with_capacity(byte_len * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempRoot(PathBuf);
    impl TempRoot {
        fn new(label: &str) -> Self {
            let mut rand = [0_u8; 8];
            let _ = fill(&mut rand);
            let hex: String = rand.iter().map(|b| format!("{b:02x}")).collect();
            let path = std::env::temp_dir().join(format!("termdeck-clip-img-{label}-{hex}"));
            Self(path)
        }
    }
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1_700_000_000_000)
    }

    #[test]
    fn saves_all_supported_magic_formats_with_private_permissions()
    -> Result<(), ClipboardImageError> {
        let dir = TempRoot::new("formats");
        let store = ClipboardImageStore::new(dir.0.clone());
        let samples: &[(&[u8], &str, &str)] = &[
            (b"\x89PNG\r\n\x1a\nhello", "png", "image/png"),
            (b"\xff\xd8\xff\xe0jpegdata", "jpg", "image/jpeg"),
            (b"RIFF\x00\x00\x00\x00WEBPvp8", "webp", "image/webp"),
            (b"GIF89a\x01\x00", "gif", "image/gif"),
        ];
        for (i, (bytes, ext, mime)) in samples.iter().enumerate() {
            let saved = store.save_single(bytes, now_ms() + i as u64)?;
            assert_eq!(saved.media_type, *mime);
            assert_eq!(saved.path.extension().and_then(|s| s.to_str()), Some(*ext));
            assert_eq!(fs::read(&saved.path)?, *bytes);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&saved.path)?.permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }
        }
        Ok(())
    }

    #[test]
    fn rejects_empty_invalid_magic_and_oversized_single_shot() {
        let dir = TempRoot::new("reject");
        let store = ClipboardImageStore::new(dir.0.clone());
        assert!(matches!(
            store.save_single(b"", now_ms()),
            Err(ClipboardImageError::Empty)
        ));
        assert!(matches!(
            store.save_single(b"<html>not an image</html>", now_ms()),
            Err(ClipboardImageError::UnsupportedFormat)
        ));
        let mut big = vec![0_u8; MAX_CLIPBOARD_IMAGE_CHUNK_BYTES + 1];
        big[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        assert!(matches!(
            store.save_single(&big, now_ms()),
            Err(ClipboardImageError::TooLarge)
        ));
    }

    #[test]
    fn chunked_upload_assembles_exact_bytes_and_enforces_scope_and_offsets()
    -> Result<(), ClipboardImageError> {
        let dir = TempRoot::new("chunked");
        let store = ClipboardImageStore::new(dir.0.clone());
        let upload_id = "0123456789abcdef0123456789abcdef";
        let mut full = vec![0x5a_u8; 1_500_000];
        full[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");

        let c1 = &full[..1_000_000];
        let c2 = &full[1_000_000..];
        let ts = now_ms();

        assert_eq!(
            store.append_chunk("sessA:pane1", upload_id, 0, false, c1, ts)?,
            ChunkOutcome::Pending {
                received: 1_000_000
            }
        );
        // Different session/pane cannot append to someone else's upload.
        assert!(matches!(
            store.append_chunk("sessB:pane1", upload_id, 1_000_000, true, c2, ts + 1),
            Err(ClipboardImageError::UploadNotFound)
        ));
        // Wrong offset rejected.
        assert!(matches!(
            store.append_chunk("sessA:pane1", upload_id, 500, true, c2, ts + 1),
            Err(ClipboardImageError::OffsetMismatch {
                expected: 1_000_000,
                actual: 500
            })
        ));
        // Exact offset finalizes cleanly.
        let outcome = store.append_chunk("sessA:pane1", upload_id, 1_000_000, true, c2, ts + 2)?;
        let ChunkOutcome::Complete(saved) = outcome else {
            panic!("expected completed image");
        };
        assert_eq!(saved.bytes, 1_500_000);
        assert_eq!(fs::read(&saved.path)?, full);
        Ok(())
    }

    #[test]
    fn chunked_upload_rejects_over_total_limit_and_cleans_partial()
    -> Result<(), ClipboardImageError> {
        let dir = TempRoot::new("limit");
        let store = ClipboardImageStore::new(dir.0.clone());
        let upload_id = "abcdef0123456789abcdef0123456789";
        let mut first = vec![0x11_u8; MAX_CLIPBOARD_IMAGE_CHUNK_BYTES];
        first[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        let chunk = vec![0x22_u8; MAX_CLIPBOARD_IMAGE_CHUNK_BYTES];
        let ts = now_ms();

        store.append_chunk("s:p", upload_id, 0, false, &first, ts)?;
        let mut offset = first.len() as u64;
        for i in 1..16 {
            store.append_chunk("s:p", upload_id, offset, false, &chunk, ts + i)?;
            offset += chunk.len() as u64;
        }
        // 17th MiB exceeds 16 MiB bound.
        assert!(matches!(
            store.append_chunk("s:p", upload_id, offset, true, b"X", ts + 20),
            Err(ClipboardImageError::TooLarge)
        ));
        assert!(!dir.0.join(format!(".partial-{upload_id}")).exists());
        Ok(())
    }

    #[test]
    fn prunes_beyond_file_count_bound() -> Result<(), ClipboardImageError> {
        let dir = TempRoot::new("prune");
        let store = ClipboardImageStore::new(dir.0.clone());
        let base = now_ms();
        let mut payload = b"\x89PNG\r\n\x1a\n".to_vec();
        payload.extend_from_slice(&[0u8; 32]);
        for i in 0..70_u64 {
            store.save_single(&payload, base + i)?;
        }
        let count = fs::read_dir(&dir.0)?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("clip-"))
            .count();
        assert_eq!(count, MAX_CLIPBOARD_IMAGE_FILES);
        Ok(())
    }
}
