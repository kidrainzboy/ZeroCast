use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use windows::Win32::Storage::FileSystem::{REPLACE_FILE_FLAGS, ReplaceFileW};
use windows_core::HSTRING;

use crate::SyncError;

/// Fixed 512 KiB chunk size for resumable transfers and BLAKE3 delta sync.
pub const DEFAULT_CHUNK_SIZE: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkInfo {
    pub index: u32,
    pub offset: u64,
    pub len: u32,
    pub blake3_hash: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileManifest {
    pub rel_path: String,
    pub size: u64,
    pub mtime_unix_ms: i64,
    pub blake3_root: [u8; 32],
    pub chunks: Vec<ChunkInfo>,
    pub revision: u64,
    pub deleted: bool,
}

/// Extracts millisecond-precision Unix modification time from file metadata.
pub(crate) fn metadata_mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Returns `true` when an I/O error represents a Windows sharing or byte-range lock violation.
pub fn is_sharing_or_lock_io_error(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(err.raw_os_error(), Some(32 | 33))
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}

#[cfg(windows)]
fn is_replace_lock_win32_code(code: u32) -> bool {
    matches!(code, 32 | 33 | 1175 | 1176 | 1177)
}

#[cfg(windows)]
fn win32_code_from_windows_err(err: &windows_core::Error) -> Option<u32> {
    let hr = err.code().0 as u32;
    if (hr & 0xFFFF_0000) == 0x8007_0000 {
        Some(hr & 0xFFFF)
    } else {
        None
    }
}

/// Opens `path` for reading with full Windows sharing (`FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`).
pub fn open_shared_read(path: &Path) -> std::io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ (1) | FILE_SHARE_WRITE (2) | FILE_SHARE_DELETE (4)
        OpenOptions::new().read(true).share_mode(7).open(path)
    }
    #[cfg(not(windows))]
    {
        File::open(path)
    }
}

/// Probes whether an existing `path` is currently locked against replacement without modifying its contents or mtime.
pub fn is_file_locked_for_replace(path: &Path) -> bool {
    #[cfg(windows)]
    {
        if !path.exists() {
            return false;
        }
        match OpenOptions::new().write(true).open(path) {
            Ok(_) => false,
            Err(err) => is_sharing_or_lock_io_error(&err),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Streams `path` in 512 KiB chunks using a reusable scratch buffer, computing per-chunk BLAKE3 hashes and the root hash.
pub fn hash_file_chunks_with_buf(
    path: &Path,
    rel_path: &str,
    revision: u64,
    buf: &mut Vec<u8>,
) -> Result<FileManifest, SyncError> {
    let mut file = open_shared_read(path).map_err(|err| {
        if is_sharing_or_lock_io_error(&err) {
            SyncError::FileLocked {
                path: rel_path.to_string(),
                reason: err.to_string(),
            }
        } else {
            SyncError::Io(err)
        }
    })?;
    let meta = file.metadata()?;
    let size = meta.len();
    let mtime_unix_ms = metadata_mtime_ms(&meta);

    if buf.len() != DEFAULT_CHUNK_SIZE {
        buf.resize(DEFAULT_CHUNK_SIZE, 0);
    }
    let est_chunks = (size as usize).div_ceil(DEFAULT_CHUNK_SIZE);
    let mut chunks = Vec::with_capacity(est_chunks);
    let mut root_hasher = blake3::Hasher::new();
    let mut offset = 0u64;
    let mut index = 0u32;

    loop {
        let n = read_full_chunk(&mut file, buf).map_err(|err| {
            if is_sharing_or_lock_io_error(&err) {
                SyncError::FileLocked {
                    path: rel_path.to_string(),
                    reason: err.to_string(),
                }
            } else {
                SyncError::Io(err)
            }
        })?;
        if n == 0 {
            break;
        }
        let chunk_hash = *blake3::hash(&buf[..n]).as_bytes();
        root_hasher.update(&chunk_hash);
        chunks.push(ChunkInfo {
            index,
            offset,
            len: n as u32,
            blake3_hash: chunk_hash,
        });
        offset += n as u64;
        index += 1;
    }

    let meta_after = file.metadata()?;
    if offset != size || meta_after.len() != size || metadata_mtime_ms(&meta_after) != mtime_unix_ms {
        return Err(SyncError::FileChangedDuringRead(rel_path.to_string()));
    }

    let blake3_root = *root_hasher.finalize().as_bytes();
    Ok(FileManifest {
        rel_path: rel_path.to_string(),
        size,
        mtime_unix_ms,
        blake3_root,
        chunks,
        revision,
        deleted: false,
    })
}

/// Streams `path` in 512 KiB chunks, computing per-chunk BLAKE3 hashes and the root hash.
pub fn hash_file_chunks(
    path: &Path,
    rel_path: &str,
    revision: u64,
) -> Result<FileManifest, SyncError> {
    let mut buf = Vec::new();
    hash_file_chunks_with_buf(path, rel_path, revision, &mut buf)
}

fn read_full_chunk(file: &mut File, buf: &mut [u8]) -> Result<usize, std::io::Error> {
    let mut total = 0usize;
    while total < buf.len() {
        let n = file.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

/// Reads a single chunk slice from an open `file` at `offset` and `len` into a reusable `buf`.
pub fn read_chunk_into(
    file: &mut File,
    offset: u64,
    len: u32,
    buf: &mut Vec<u8>,
) -> Result<(), SyncError> {
    if len == 0 || len as usize > DEFAULT_CHUNK_SIZE {
        return Err(SyncError::TransferFailed(format!(
            "invalid chunk length {len} (expected 1..={DEFAULT_CHUNK_SIZE})"
        )));
    }
    buf.resize(len as usize, 0);
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)?;
    Ok(())
}

/// Verifies that `manifest.chunks` covers `[0..manifest.size)` contiguously and matches `manifest.blake3_root`.
pub(crate) fn verify_manifest_chunks_contiguous(manifest: &FileManifest) -> bool {
    if manifest.deleted {
        return false;
    }
    let mut expected_offset = 0u64;
    let mut root_hasher = blake3::Hasher::new();
    for (idx, chunk) in manifest.chunks.iter().enumerate() {
        if chunk.len == 0
            || chunk.len as usize > DEFAULT_CHUNK_SIZE
            || chunk.index as usize != idx
            || chunk.offset != expected_offset
        {
            return false;
        }
        expected_offset = match expected_offset.checked_add(chunk.len as u64) {
            Some(next) => next,
            None => return false,
        };
        root_hasher.update(&chunk.blake3_hash);
    }
    expected_offset == manifest.size && *root_hasher.finalize().as_bytes() == manifest.blake3_root
}

/// Returns `true` when `meta` represents a symlink or (on Windows) any reparse point such as a junction.
pub(crate) fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Validates a single relative filename or directory component for cross-platform and Windows safety.
pub(crate) fn validate_path_component(comp: &str) -> bool {
    if comp.is_empty() || comp == "." || comp == ".." {
        return false;
    }
    if comp.ends_with(' ') || comp.ends_with('.') {
        return false;
    }
    if comp.chars().any(|c| {
        (c as u32) < 0x20
            || matches!(
                c,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
            )
    }) {
        return false;
    }
    let stem = comp.split('.').next().unwrap_or(comp).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    if let Some(rest) = upper.strip_prefix("COM").or_else(|| upper.strip_prefix("LPT"))
        && rest.len() == 1
        && rest.as_bytes()[0].is_ascii_digit()
    {
        return false;
    }
    true
}

/// Validates the syntax of a `/`-delimited relative sync path without touching the filesystem.
pub(crate) fn validate_rel_path_syntax(rel_path: &str) -> Result<(), SyncError> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.ends_with('/')
        || rel_path.contains('\\')
    {
        return Err(SyncError::InvalidPath(rel_path.to_string()));
    }
    for comp in rel_path.split('/') {
        if !validate_path_component(comp) {
            return Err(SyncError::InvalidPath(rel_path.to_string()));
        }
    }
    Ok(())
}

/// Validates `rel_path` syntax and rejects any existing symlink or reparse-point ancestor/target under `root`.
pub(crate) fn validate_and_resolve_rel_path(
    root: &Path,
    rel_path: &str,
) -> Result<PathBuf, SyncError> {
    validate_rel_path_syntax(rel_path)?;
    let mut cur = root.to_path_buf();
    let mut check_fs = true;
    for comp in rel_path.split('/') {
        cur.push(comp);
        if check_fs {
            match std::fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if is_symlink_or_reparse(&meta) {
                        return Err(SyncError::InvalidPath(rel_path.to_string()));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    check_fs = false;
                }
                Err(e) => return Err(SyncError::Io(e)),
            }
        }
    }
    Ok(cur)
}

/// Returns indices of `remote` chunks that differ from or are missing in `local`.
pub fn diff_missing_chunks(local: &[ChunkInfo], remote: &[ChunkInfo]) -> Vec<u32> {
    remote
        .iter()
        .filter(|rc| {
            local
                .get(rc.index as usize)
                .is_none_or(|lc| lc.len != rc.len || lc.blake3_hash != rc.blake3_hash)
        })
        .map(|rc| rc.index)
        .collect()
}

/// Atomically swaps `tmp_path` into `dest_path` using Win32 `ReplaceFileW` when `dest_path` exists.
/// Retries briefly on transient sharing/lock violations before returning [`SyncError::FileLocked`].
pub fn atomic_replace_file(tmp_path: &Path, dest_path: &Path) -> Result<(), SyncError> {
    if let Some(parent) = dest_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    const BACKOFF_MS: [u64; 3] = [50, 150, 300];
    let mut attempt = 0usize;
    loop {
        if dest_path.exists() {
            let dest_w = HSTRING::from(dest_path.as_os_str());
            let tmp_w = HSTRING::from(tmp_path.as_os_str());
            let res = unsafe {
                ReplaceFileW(&dest_w, &tmp_w, None, REPLACE_FILE_FLAGS(0), None, None)
            };
            match res {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let is_locked = win32_code_from_windows_err(&err).is_some_and(|code| {
                        is_replace_lock_win32_code(code)
                            || (code == 5 && is_file_locked_for_replace(dest_path))
                    });
                    if is_locked {
                        if let Some(&delay_ms) = BACKOFF_MS.get(attempt) {
                            attempt += 1;
                            std::thread::sleep(Duration::from_millis(delay_ms));
                            continue;
                        }
                        return Err(SyncError::FileLocked {
                            path: dest_path.display().to_string(),
                            reason: format!("ReplaceFileW failed: {err}"),
                        });
                    }
                    return Err(std::io::Error::other(format!("ReplaceFileW failed: {err}")).into());
                }
            }
        } else {
            match std::fs::rename(tmp_path, dest_path) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    if is_sharing_or_lock_io_error(&err) {
                        if let Some(&delay_ms) = BACKOFF_MS.get(attempt) {
                            attempt += 1;
                            std::thread::sleep(Duration::from_millis(delay_ms));
                            continue;
                        }
                        return Err(SyncError::FileLocked {
                            path: dest_path.display().to_string(),
                            reason: err.to_string(),
                        });
                    }
                    return Err(err.into());
                }
            }
        }
    }
}

/// Formats a Unix epoch timestamp (seconds) in UTC as `YYYYMMDD-HHMMSS`.
fn format_utc_timestamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let day_secs = secs % 86_400;
    let hour = day_secs / 3_600;
    let min = (day_secs % 3_600) / 60;
    let sec = day_secs % 60;

    // Howard Hinnant civil-from-days algorithm (0 = 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!("{y:04}{m:02}{d:02}-{hour:02}{min:02}{sec:02}")
}

/// Builds a Pitfall 5 conflict copy path: `<stem>.sync-conflict-<YYYYMMDD-HHMMSS>-<peer>.<ext>`.
pub fn conflict_copy_path(dest: &Path, peer_name: &str) -> PathBuf {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let ts = format_utc_timestamp(secs);
    let sanitized_peer: String = peer_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let peer_tag = if sanitized_peer.is_empty() {
        "peer"
    } else {
        sanitized_peer.as_str()
    };

    let stem = dest
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let new_name = match dest.extension().and_then(|e| e.to_str()) {
        Some(ext) if !ext.is_empty() => format!("{stem}.sync-conflict-{ts}-{peer_tag}.{ext}"),
        _ => format!("{stem}.sync-conflict-{ts}-{peer_tag}"),
    };
    dest.with_file_name(new_name)
}

/// Builds a unique conflict copy path, appending `-1`, `-2`, ... if the base timestamped name already exists.
pub(crate) fn unique_conflict_copy_path(dest: &Path, peer_name: &str) -> PathBuf {
    let base = conflict_copy_path(dest, peer_name);
    if std::fs::symlink_metadata(&base).is_err() {
        return base;
    }
    let stem = base
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = base.extension().and_then(|e| e.to_str());
    for n in 1u32..=10_000 {
        let name = match ext {
            Some(ext) if !ext.is_empty() => format!("{stem}-{n}.{ext}"),
            _ => format!("{stem}-{n}"),
        };
        let candidate = base.with_file_name(name);
        if std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    base
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_timestamp_formatting_matches_epoch_and_modern_date() {
        assert_eq!(format_utc_timestamp(0), "19700101-000000");
        assert_eq!(format_utc_timestamp(1_700_000_000), "20231114-221320");
    }

    #[test]
    fn verify_manifest_contiguity_checks() {
        let h0 = *blake3::hash(b"abc").as_bytes();
        let h1 = *blake3::hash(b"de").as_bytes();
        let mut root_hasher = blake3::Hasher::new();
        root_hasher.update(&h0);
        root_hasher.update(&h1);
        let root = *root_hasher.finalize().as_bytes();

        let valid = FileManifest {
            rel_path: "f.bin".into(),
            size: 5,
            mtime_unix_ms: 0,
            blake3_root: root,
            chunks: vec![
                ChunkInfo {
                    index: 0,
                    offset: 0,
                    len: 3,
                    blake3_hash: h0,
                },
                ChunkInfo {
                    index: 1,
                    offset: 3,
                    len: 2,
                    blake3_hash: h1,
                },
            ],
            revision: 1,
            deleted: false,
        };
        assert!(verify_manifest_chunks_contiguous(&valid));

        let empty = FileManifest {
            rel_path: "empty.bin".into(),
            size: 0,
            mtime_unix_ms: 0,
            blake3_root: *blake3::Hasher::new().finalize().as_bytes(),
            chunks: Vec::new(),
            revision: 1,
            deleted: false,
        };
        assert!(verify_manifest_chunks_contiguous(&empty));

        let mut gapped = valid.clone();
        gapped.chunks[1].offset = 4;
        assert!(!verify_manifest_chunks_contiguous(&gapped));

        let mut bad_root = valid.clone();
        bad_root.blake3_root[0] ^= 0xFF;
        assert!(!verify_manifest_chunks_contiguous(&bad_root));

        let mut deleted = valid.clone();
        deleted.deleted = true;
        assert!(!verify_manifest_chunks_contiguous(&deleted));

        let zero_len_hash = [1u8; 32];
        let zero_chunk = FileManifest {
            rel_path: "z.bin".into(),
            size: 0,
            mtime_unix_ms: 0,
            blake3_root: *blake3::hash(&zero_len_hash).as_bytes(),
            chunks: vec![ChunkInfo {
                index: 0,
                offset: 0,
                len: 0,
                blake3_hash: zero_len_hash,
            }],
            revision: 1,
            deleted: false,
        };
        assert!(!verify_manifest_chunks_contiguous(&zero_chunk));

        for bad_len in [DEFAULT_CHUNK_SIZE as u32 + 1, u32::MAX] {
            let h = [2u8; 32];
            let huge = FileManifest {
                rel_path: "huge.bin".into(),
                size: bad_len as u64,
                mtime_unix_ms: 0,
                blake3_root: *blake3::hash(&h).as_bytes(),
                chunks: vec![ChunkInfo {
                    index: 0,
                    offset: 0,
                    len: bad_len,
                    blake3_hash: h,
                }],
                revision: 1,
                deleted: false,
            };
            assert!(!verify_manifest_chunks_contiguous(&huge));
        }

        let dir = tempfile::TempDir::new().unwrap();
        let f = dir.path().join("tiny.bin");
        std::fs::write(&f, b"hi").unwrap();
        let mut file = File::open(&f).unwrap();
        let mut buf = Vec::new();
        assert!(matches!(
            read_chunk_into(&mut file, 0, 0, &mut buf),
            Err(SyncError::TransferFailed(_))
        ));
        assert!(matches!(
            read_chunk_into(&mut file, 0, DEFAULT_CHUNK_SIZE as u32 + 1, &mut buf),
            Err(SyncError::TransferFailed(_))
        ));
        assert!(matches!(
            read_chunk_into(&mut file, 0, u32::MAX, &mut buf),
            Err(SyncError::TransferFailed(_))
        ));
    }

    #[test]
    fn validate_and_resolve_rel_path_blocks_traversal_ads_devices_and_junctions() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        for bad in [
            "",
            ".",
            "./a",
            "a/../b",
            "a\\b",
            "/abs.txt",
            "dir/",
            "foo:ads",
            "CON",
            "nul.txt",
            "COM1",
            "LPT9.log",
            "foo.",
            "foo ",
            "CON .txt",
            "sub/CON .txt",
            "a\0b",
            "bad*name.txt",
        ] {
            assert!(
                matches!(
                    validate_and_resolve_rel_path(root, bad),
                    Err(SyncError::InvalidPath(_))
                ),
                "expected '{bad}' to be rejected"
            );
        }

        let ok = validate_and_resolve_rel_path(root, "docs/sub/report.pptx").unwrap();
        assert_eq!(ok, root.join("docs").join("sub").join("report.pptx"));

        #[cfg(windows)]
        {
            let target_dir = tempfile::TempDir::new().unwrap();
            let link_path = root.join("junc");
            let status = std::process::Command::new("cmd")
                .args([
                    "/c",
                    "mklink",
                    "/J",
                    &link_path.to_string_lossy(),
                    &target_dir.path().to_string_lossy(),
                ])
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
            assert!(matches!(
                validate_and_resolve_rel_path(root, "junc/secret.txt"),
                Err(SyncError::InvalidPath(_))
            ));
        }
    }

    #[test]
    fn hash_file_chunks_reuses_buffer() {
        let dir = tempfile::TempDir::new().unwrap();
        let f1 = dir.path().join("f1.bin");
        let f2 = dir.path().join("f2.bin");
        std::fs::write(&f1, vec![1u8; DEFAULT_CHUNK_SIZE + 10]).unwrap();
        std::fs::write(&f2, b"small").unwrap();

        let mut buf = Vec::new();
        let m1 = hash_file_chunks_with_buf(&f1, "f1.bin", 1, &mut buf).unwrap();
        let cap_after_first = buf.capacity();
        assert!(cap_after_first >= DEFAULT_CHUNK_SIZE);
        assert_eq!(m1.chunks.len(), 2);

        let m2 = hash_file_chunks_with_buf(&f2, "f2.bin", 1, &mut buf).unwrap();
        assert_eq!(buf.capacity(), cap_after_first);
        assert_eq!(m2.chunks.len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn exclusive_lock_returns_file_locked_error() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let target = dir.path().join("slides.pptx");
        let tmp = dir.path().join("slides.pptx.zerocast.tmp");
        std::fs::write(&target, b"old-content").unwrap();
        std::fs::write(&tmp, b"new-content").unwrap();

        let _lock = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&target)
            .unwrap();

        assert!(is_file_locked_for_replace(&target));
        let mut buf = Vec::new();
        assert!(matches!(
            hash_file_chunks_with_buf(&target, "slides.pptx", 1, &mut buf),
            Err(SyncError::FileLocked { .. })
        ));
        assert!(matches!(
            atomic_replace_file(&tmp, &target),
            Err(SyncError::FileLocked { .. })
        ));
    }

    #[cfg(windows)]
    #[test]
    fn atomic_replace_readonly_and_directory_are_not_file_locked() {
        let dir = tempfile::TempDir::new().unwrap();

        let ro_target = dir.path().join("readonly.txt");
        let ro_tmp = dir.path().join("readonly.txt.zerocast.tmp");
        std::fs::write(&ro_target, b"old").unwrap();
        std::fs::write(&ro_tmp, b"new").unwrap();
        let mut perms = std::fs::metadata(&ro_target).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&ro_target, perms).unwrap();
        assert!(!is_file_locked_for_replace(&ro_target));
        let ro_res = atomic_replace_file(&ro_tmp, &ro_target);
        assert!(matches!(ro_res, Err(SyncError::Io(_))), "got {ro_res:?}");

        let dir_target = dir.path().join("folder_dest");
        let dir_tmp = dir.path().join("folder_dest.zerocast.tmp");
        std::fs::create_dir(&dir_target).unwrap();
        std::fs::write(&dir_tmp, b"new").unwrap();
        let dir_res = atomic_replace_file(&dir_tmp, &dir_target);
        assert!(matches!(dir_res, Err(SyncError::Io(_))), "got {dir_res:?}");
    }

    #[test]
    fn validate_path_component_blocks_windows_device_aliases_and_trailing_space_stems() {
        for bad in [
            "CON .txt",
            "nul  .log",
            "CONIN$",
            "CONOUT$",
            "CONIN$.txt",
            "com1 .bin",
            "lpt9 .dat",
        ] {
            assert!(!validate_path_component(bad), "expected '{bad}' to be rejected");
        }
        assert!(validate_path_component("console.txt"));
        assert!(validate_path_component("notes.txt"));
    }
}
