use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use chrono::Local;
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

/// Streams `path` in 512 KiB chunks, computing per-chunk BLAKE3 hashes and the root hash.
pub fn hash_file_chunks(
    path: &Path,
    rel_path: &str,
    revision: u64,
) -> Result<FileManifest, SyncError> {
    let meta = std::fs::metadata(path)?;
    let size = meta.len();
    let mtime_unix_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let mut file = File::open(path)?;
    let mut chunks = Vec::new();
    let mut root_hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; DEFAULT_CHUNK_SIZE];
    let mut offset = 0u64;
    let mut index = 0u32;

    loop {
        let n = read_full_chunk(&mut file, &mut buf)?;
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

/// Reads a single chunk slice from `path` at `offset` and `len`.
pub fn read_chunk_slice(path: &Path, offset: u64, len: u32) -> Result<Vec<u8>, SyncError> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf)?;
    Ok(buf)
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
pub fn atomic_replace_file(tmp_path: &Path, dest_path: &Path) -> Result<(), SyncError> {
    if let Some(parent) = dest_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if dest_path.exists() {
        let dest_w = HSTRING::from(dest_path.as_os_str());
        let tmp_w = HSTRING::from(tmp_path.as_os_str());
        unsafe {
            ReplaceFileW(&dest_w, &tmp_w, None, REPLACE_FILE_FLAGS(0), None, None)
                .map_err(|e| std::io::Error::other(format!("ReplaceFileW failed: {e}")))?;
        }
    } else {
        std::fs::rename(tmp_path, dest_path)?;
    }
    Ok(())
}

/// Builds a Pitfall 5 conflict copy path: `<stem>.sync-conflict-<YYYYMMDD-HHMMSS>-<peer>.<ext>`.
pub fn conflict_copy_path(dest: &Path, peer_name: &str) -> PathBuf {
    let ts = Local::now().format("%Y%m%d-%H%M%S");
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
