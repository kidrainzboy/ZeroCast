use std::{collections::HashMap, path::Path};

use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};

use crate::{ChunkInfo, FileManifest, SyncError};

/// Stored metadata record for a tracked file in SQLite.
#[derive(Debug, Clone)]
pub struct IndexedFile {
    pub manifest: FileManifest,
    pub synced_base_root: Option<[u8; 32]>,
}

/// Persistent SQLite index tracking per-folder file manifests, chunk hashes, and sync baselines.
pub struct SyncIndex {
    conn: Mutex<Connection>,
}

impl SyncIndex {
    pub fn open(db_path: &Path) -> Result<Self, SyncError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        let idx = Self {
            conn: Mutex::new(conn),
        };
        idx.init_schema()?;
        Ok(idx)
    }

    pub fn open_in_memory() -> Result<Self, SyncError> {
        let conn = Connection::open_in_memory()?;
        let idx = Self {
            conn: Mutex::new(conn),
        };
        idx.init_schema()?;
        Ok(idx)
    }

    fn init_schema(&self) -> Result<(), SyncError> {
        let conn = self.conn.lock();
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            CREATE TABLE IF NOT EXISTS files (
                folder_id TEXT NOT NULL,
                rel_path TEXT NOT NULL,
                size INTEGER NOT NULL,
                mtime_ms INTEGER NOT NULL,
                blake3_root BLOB NOT NULL,
                revision INTEGER NOT NULL,
                deleted INTEGER NOT NULL,
                chunks_json TEXT NOT NULL,
                synced_base_root BLOB,
                PRIMARY KEY (folder_id, rel_path)
            );
            CREATE TABLE IF NOT EXISTS peer_baselines (
                folder_id TEXT NOT NULL,
                peer_key TEXT NOT NULL,
                rel_path TEXT NOT NULL,
                synced_base_root BLOB NOT NULL,
                PRIMARY KEY (folder_id, peer_key, rel_path)
            );
            ",
        )?;
        Ok(())
    }

    pub fn list_peer_baselines(
        &self,
        folder_id: &str,
        peer_key: &str,
    ) -> Result<HashMap<String, [u8; 32]>, SyncError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT rel_path, synced_base_root FROM peer_baselines WHERE folder_id = ?1 AND peer_key = ?2",
        )?;
        let rows = stmt.query_map(params![folder_id, peer_key], |r| {
            let rel_path: String = r.get(0)?;
            let vec: Vec<u8> = r.get(1)?;
            Ok((rel_path, vec))
        })?;
        let mut out = HashMap::new();
        for item in rows {
            let (rel_path, vec) = item?;
            if vec.len() == 32 {
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&vec);
                out.insert(rel_path, arr);
            }
        }
        Ok(out)
    }

    pub fn set_peer_baseline(
        &self,
        folder_id: &str,
        peer_key: &str,
        rel_path: &str,
        root: [u8; 32],
    ) -> Result<(), SyncError> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO peer_baselines (folder_id, peer_key, rel_path, synced_base_root)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(folder_id, peer_key, rel_path) DO UPDATE SET
               synced_base_root = excluded.synced_base_root",
            params![folder_id, peer_key, rel_path, root.as_slice()],
        )?;
        Ok(())
    }

    pub fn clear_peer_baseline(
        &self,
        folder_id: &str,
        peer_key: &str,
        rel_path: &str,
    ) -> Result<(), SyncError> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM peer_baselines WHERE folder_id = ?1 AND peer_key = ?2 AND rel_path = ?3",
            params![folder_id, peer_key, rel_path],
        )?;
        Ok(())
    }

    pub fn delete_folder(&self, folder_id: &str) -> Result<(), SyncError> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM files WHERE folder_id = ?1", params![folder_id])?;
        conn.execute(
            "DELETE FROM peer_baselines WHERE folder_id = ?1",
            params![folder_id],
        )?;
        Ok(())
    }

    pub fn get_file(
        &self,
        folder_id: &str,
        rel_path: &str,
    ) -> Result<Option<IndexedFile>, SyncError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT size, mtime_ms, blake3_root, revision, deleted, chunks_json, synced_base_root
             FROM files WHERE folder_id = ?1 AND rel_path = ?2",
        )?;

        let row = stmt
            .query_row(params![folder_id, rel_path], |r| {
                let size: i64 = r.get(0)?;
                let mtime_ms: i64 = r.get(1)?;
                let root_vec: Vec<u8> = r.get(2)?;
                let revision: i64 = r.get(3)?;
                let deleted: i64 = r.get(4)?;
                let chunks_json: String = r.get(5)?;
                let base_vec: Option<Vec<u8>> = r.get(6)?;
                Ok((
                    size as u64,
                    mtime_ms,
                    root_vec,
                    revision as u64,
                    deleted != 0,
                    chunks_json,
                    base_vec,
                ))
            })
            .optional()?;

        let Some((size, mtime_unix_ms, root_vec, revision, deleted, chunks_json, base_vec)) = row
        else {
            return Ok(None);
        };

        let mut blake3_root = [0u8; 32];
        if root_vec.len() == 32 {
            blake3_root.copy_from_slice(&root_vec);
        }
        let synced_base_root = base_vec.and_then(|v| {
            if v.len() == 32 {
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&v);
                Some(arr)
            } else {
                None
            }
        });
        let chunks: Vec<ChunkInfo> =
            serde_json::from_str(&chunks_json).map_err(|e| SyncError::Serialization(e.to_string()))?;

        Ok(Some(IndexedFile {
            manifest: FileManifest {
                rel_path: rel_path.to_string(),
                size,
                mtime_unix_ms,
                blake3_root,
                chunks,
                revision,
                deleted,
            },
            synced_base_root,
        }))
    }

    pub fn upsert_file(
        &self,
        folder_id: &str,
        manifest: &FileManifest,
        synced_base_root: Option<[u8; 32]>,
    ) -> Result<(), SyncError> {
        let chunks_json = serde_json::to_string(&manifest.chunks)
            .map_err(|e| SyncError::Serialization(e.to_string()))?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO files (folder_id, rel_path, size, mtime_ms, blake3_root, revision, deleted, chunks_json, synced_base_root)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(folder_id, rel_path) DO UPDATE SET
               size = excluded.size,
               mtime_ms = excluded.mtime_ms,
               blake3_root = excluded.blake3_root,
               revision = excluded.revision,
               deleted = excluded.deleted,
               chunks_json = excluded.chunks_json,
               synced_base_root = excluded.synced_base_root",
            params![
                folder_id,
                manifest.rel_path,
                manifest.size as i64,
                manifest.mtime_unix_ms,
                manifest.blake3_root.as_slice(),
                manifest.revision as i64,
                if manifest.deleted { 1i64 } else { 0i64 },
                chunks_json,
                synced_base_root.as_ref().map(|b| b.as_slice()),
            ],
        )?;
        Ok(())
    }

    pub fn list_files(&self, folder_id: &str) -> Result<Vec<IndexedFile>, SyncError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT rel_path, size, mtime_ms, blake3_root, revision, deleted, chunks_json, synced_base_root
             FROM files WHERE folder_id = ?1 ORDER BY rel_path",
        )?;
        let rows = stmt.query_map(params![folder_id], |r| {
            let rel_path: String = r.get(0)?;
            let size: i64 = r.get(1)?;
            let mtime_ms: i64 = r.get(2)?;
            let root_vec: Vec<u8> = r.get(3)?;
            let revision: i64 = r.get(4)?;
            let deleted: i64 = r.get(5)?;
            let chunks_json: String = r.get(6)?;
            let base_vec: Option<Vec<u8>> = r.get(7)?;
            Ok((
                rel_path,
                size as u64,
                mtime_ms,
                root_vec,
                revision as u64,
                deleted != 0,
                chunks_json,
                base_vec,
            ))
        })?;

        let mut out = Vec::new();
        for item in rows {
            let (rel_path, size, mtime_unix_ms, root_vec, revision, deleted, chunks_json, base_vec) =
                item?;
            let mut blake3_root = [0u8; 32];
            if root_vec.len() == 32 {
                blake3_root.copy_from_slice(&root_vec);
            }
            let synced_base_root = base_vec.and_then(|v| {
                if v.len() == 32 {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&v);
                    Some(arr)
                } else {
                    None
                }
            });
            let chunks: Vec<ChunkInfo> = serde_json::from_str(&chunks_json)
                .map_err(|e| SyncError::Serialization(e.to_string()))?;
            out.push(IndexedFile {
                manifest: FileManifest {
                    rel_path,
                    size,
                    mtime_unix_ms,
                    blake3_root,
                    chunks,
                    revision,
                    deleted,
                },
                synced_base_root,
            });
        }
        Ok(out)
    }
}
