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

/// Batched index mutation applied inside a single SQLite transaction.
#[derive(Debug, Clone)]
pub enum IndexBatchOp {
    UpsertFile {
        manifest: FileManifest,
        synced_base_root: Option<[u8; 32]>,
    },
    SetPeerBaseline {
        peer_key: String,
        rel_path: String,
        root: [u8; 32],
    },
    ClearPeerBaseline {
        peer_key: String,
        rel_path: String,
    },
}

const UPSERT_FILE_SQL: &str = "INSERT INTO files (folder_id, rel_path, size, mtime_ms, blake3_root, revision, deleted, chunks_json, chunks_blob, synced_base_root)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(folder_id, rel_path) DO UPDATE SET
               size = excluded.size,
               mtime_ms = excluded.mtime_ms,
               blake3_root = excluded.blake3_root,
               revision = excluded.revision,
               deleted = excluded.deleted,
               chunks_json = excluded.chunks_json,
               chunks_blob = excluded.chunks_blob,
               synced_base_root = excluded.synced_base_root";

const UPSERT_PEER_BASELINE_SQL: &str = "INSERT INTO peer_baselines (folder_id, peer_key, rel_path, synced_base_root)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(folder_id, peer_key, rel_path) DO UPDATE SET
               synced_base_root = excluded.synced_base_root";

const DELETE_PEER_BASELINE_SQL: &str =
    "DELETE FROM peer_baselines WHERE folder_id = ?1 AND peer_key = ?2 AND rel_path = ?3";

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
            PRAGMA synchronous = NORMAL;
            PRAGMA temp_store = MEMORY;
            PRAGMA busy_timeout = 5000;
            CREATE TABLE IF NOT EXISTS files (
                folder_id TEXT NOT NULL,
                rel_path TEXT NOT NULL,
                size INTEGER NOT NULL,
                mtime_ms INTEGER NOT NULL,
                blake3_root BLOB NOT NULL,
                revision INTEGER NOT NULL,
                deleted INTEGER NOT NULL,
                chunks_json TEXT NOT NULL,
                chunks_blob BLOB,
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
        let has_chunks_blob = {
            let mut stmt = conn.prepare("PRAGMA table_info(files)")?;
            let cols = stmt.query_map([], |r| r.get::<_, String>(1))?;
            let mut found = false;
            for col in cols {
                if col? == "chunks_blob" {
                    found = true;
                    break;
                }
            }
            found
        };
        if !has_chunks_blob {
            conn.execute("ALTER TABLE files ADD COLUMN chunks_blob BLOB", [])?;
        }
        Ok(())
    }

    pub fn list_peer_baselines(
        &self,
        folder_id: &str,
        peer_key: &str,
    ) -> Result<HashMap<String, [u8; 32]>, SyncError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(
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

    pub fn delete_folder(&self, folder_id: &str) -> Result<(), SyncError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        {
            let mut del_files = tx.prepare_cached("DELETE FROM files WHERE folder_id = ?1")?;
            del_files.execute(params![folder_id])?;
            let mut del_baselines =
                tx.prepare_cached("DELETE FROM peer_baselines WHERE folder_id = ?1")?;
            del_baselines.execute(params![folder_id])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Removes tombstone rows (and their peer baselines) older than `older_than_ms`.
    pub fn prune_old_tombstones(
        &self,
        folder_id: &str,
        older_than_ms: i64,
    ) -> Result<usize, SyncError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let removed = {
            let mut del_baselines = tx.prepare_cached(
                "DELETE FROM peer_baselines
                 WHERE folder_id = ?1 AND rel_path IN (
                     SELECT rel_path FROM files
                     WHERE folder_id = ?1 AND deleted = 1 AND mtime_ms > 0 AND mtime_ms < ?2
                 )",
            )?;
            del_baselines.execute(params![folder_id, older_than_ms])?;
            let mut del_files = tx.prepare_cached(
                "DELETE FROM files
                 WHERE folder_id = ?1 AND deleted = 1 AND mtime_ms > 0 AND mtime_ms < ?2",
            )?;
            del_files.execute(params![folder_id, older_than_ms])?
        };
        tx.commit()?;
        Ok(removed)
    }

    pub fn count_active_files(&self, folder_id: &str) -> Result<usize, SyncError> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare_cached("SELECT COUNT(*) FROM files WHERE folder_id = ?1 AND deleted = 0")?;
        let count: i64 = stmt.query_row(params![folder_id], |r| r.get(0))?;
        Ok(count.max(0) as usize)
    }

    pub fn get_file(
        &self,
        folder_id: &str,
        rel_path: &str,
    ) -> Result<Option<IndexedFile>, SyncError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT size, mtime_ms, blake3_root, revision, deleted, chunks_json, chunks_blob, synced_base_root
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
                let chunks_blob: Option<Vec<u8>> = r.get(6)?;
                let base_vec: Option<Vec<u8>> = r.get(7)?;
                Ok((
                    size as u64,
                    mtime_ms,
                    root_vec,
                    revision as u64,
                    deleted != 0,
                    chunks_json,
                    chunks_blob,
                    base_vec,
                ))
            })
            .optional()?;

        let Some((
            size,
            mtime_unix_ms,
            root_vec,
            revision,
            deleted,
            chunks_json,
            chunks_blob,
            base_vec,
        )) = row
        else {
            return Ok(None);
        };

        decode_indexed_file(
            rel_path.to_string(),
            size,
            mtime_unix_ms,
            &root_vec,
            revision,
            deleted,
            &chunks_json,
            chunks_blob.as_deref(),
            base_vec.as_deref(),
        )
        .map(Some)
    }

    pub fn upsert_file(
        &self,
        folder_id: &str,
        manifest: &FileManifest,
        synced_base_root: Option<[u8; 32]>,
    ) -> Result<(), SyncError> {
        let chunks_blob = encode_chunks_blob(&manifest.chunks)?;
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(UPSERT_FILE_SQL)?;
        stmt.execute(params![
            folder_id,
            manifest.rel_path,
            manifest.size as i64,
            manifest.mtime_unix_ms,
            manifest.blake3_root.as_slice(),
            manifest.revision as i64,
            if manifest.deleted { 1i64 } else { 0i64 },
            "",
            chunks_blob.as_slice(),
            synced_base_root.as_ref().map(|b| b.as_slice()),
        ])?;
        Ok(())
    }

    /// Upserts multiple file manifests for `folder_id` inside a single SQLite transaction.
    pub fn upsert_files_batch(
        &self,
        folder_id: &str,
        items: &[(FileManifest, Option<[u8; 32]>)],
    ) -> Result<(), SyncError> {
        if items.is_empty() {
            return Ok(());
        }
        let mut serialized = Vec::with_capacity(items.len());
        for (manifest, base_root) in items {
            let chunks_blob = encode_chunks_blob(&manifest.chunks)?;
            serialized.push((manifest, *base_root, chunks_blob));
        }

        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(UPSERT_FILE_SQL)?;
            for (manifest, base_root, chunks_blob) in &serialized {
                stmt.execute(params![
                    folder_id,
                    manifest.rel_path,
                    manifest.size as i64,
                    manifest.mtime_unix_ms,
                    manifest.blake3_root.as_slice(),
                    manifest.revision as i64,
                    if manifest.deleted { 1i64 } else { 0i64 },
                    "",
                    chunks_blob.as_slice(),
                    base_root.as_ref().map(|b| b.as_slice()),
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Applies mixed file upserts and peer baseline updates inside a single SQLite transaction.
    pub fn apply_batch(&self, folder_id: &str, ops: &[IndexBatchOp]) -> Result<(), SyncError> {
        if ops.is_empty() {
            return Ok(());
        }
        enum PreparedOp<'a> {
            Upsert(&'a FileManifest, Option<[u8; 32]>, Vec<u8>),
            SetBaseline(&'a str, &'a str, &'a [u8; 32]),
            ClearBaseline(&'a str, &'a str),
        }

        let mut prepared = Vec::with_capacity(ops.len());
        for op in ops {
            match op {
                IndexBatchOp::UpsertFile {
                    manifest,
                    synced_base_root,
                } => {
                    let chunks_blob = encode_chunks_blob(&manifest.chunks)?;
                    prepared.push(PreparedOp::Upsert(manifest, *synced_base_root, chunks_blob));
                }
                IndexBatchOp::SetPeerBaseline {
                    peer_key,
                    rel_path,
                    root,
                } => {
                    prepared.push(PreparedOp::SetBaseline(peer_key, rel_path, root));
                }
                IndexBatchOp::ClearPeerBaseline { peer_key, rel_path } => {
                    prepared.push(PreparedOp::ClearBaseline(peer_key, rel_path));
                }
            }
        }

        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        {
            let mut upsert_stmt = tx.prepare_cached(UPSERT_FILE_SQL)?;
            let mut set_base_stmt = tx.prepare_cached(UPSERT_PEER_BASELINE_SQL)?;
            let mut clear_base_stmt = tx.prepare_cached(DELETE_PEER_BASELINE_SQL)?;

            for op in &prepared {
                match op {
                    PreparedOp::Upsert(manifest, base_root, chunks_blob) => {
                        upsert_stmt.execute(params![
                            folder_id,
                            manifest.rel_path,
                            manifest.size as i64,
                            manifest.mtime_unix_ms,
                            manifest.blake3_root.as_slice(),
                            manifest.revision as i64,
                            if manifest.deleted { 1i64 } else { 0i64 },
                            "",
                            chunks_blob.as_slice(),
                            base_root.as_ref().map(|b| b.as_slice()),
                        ])?;
                    }
                    PreparedOp::SetBaseline(peer_key, rel_path, root) => {
                        set_base_stmt.execute(params![
                            folder_id,
                            *peer_key,
                            *rel_path,
                            root.as_slice(),
                        ])?;
                    }
                    PreparedOp::ClearBaseline(peer_key, rel_path) => {
                        clear_base_stmt.execute(params![folder_id, *peer_key, *rel_path])?;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Updates `peer_baselines` and `files.synced_base_root` for converged files in one transaction.
    pub fn apply_peer_converged_batch(
        &self,
        folder_id: &str,
        peer_key: &str,
        converged: &[(String, [u8; 32])],
    ) -> Result<(), SyncError> {
        if converged.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        {
            let mut check_stmt = tx.prepare_cached(
                "SELECT blake3_root, deleted, synced_base_root
                 FROM files WHERE folder_id = ?1 AND rel_path = ?2",
            )?;
            let mut set_base_stmt = tx.prepare_cached(UPSERT_PEER_BASELINE_SQL)?;
            let mut update_base_stmt = tx.prepare_cached(
                "UPDATE files SET synced_base_root = ?1 WHERE folder_id = ?2 AND rel_path = ?3",
            )?;

            for (rel_path, root) in converged {
                let row = check_stmt
                    .query_row(params![folder_id, rel_path], |r| {
                        let root_vec: Vec<u8> = r.get(0)?;
                        let deleted: i64 = r.get(1)?;
                        let base_vec: Option<Vec<u8>> = r.get(2)?;
                        Ok((root_vec, deleted != 0, base_vec))
                    })
                    .optional()?;

                if let Some((root_vec, deleted, base_vec)) = row
                    && !deleted
                    && root_vec.as_slice() == root.as_slice()
                {
                    set_base_stmt.execute(params![
                        folder_id,
                        peer_key,
                        rel_path,
                        root.as_slice(),
                    ])?;
                    if base_vec.as_deref() != Some(root.as_slice()) {
                        update_base_stmt.execute(params![root.as_slice(), folder_id, rel_path])?;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_files(&self, folder_id: &str) -> Result<Vec<IndexedFile>, SyncError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT rel_path, size, mtime_ms, blake3_root, revision, deleted, chunks_json, chunks_blob, synced_base_root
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
            let chunks_blob: Option<Vec<u8>> = r.get(7)?;
            let base_vec: Option<Vec<u8>> = r.get(8)?;
            Ok((
                rel_path,
                size as u64,
                mtime_ms,
                root_vec,
                revision as u64,
                deleted != 0,
                chunks_json,
                chunks_blob,
                base_vec,
            ))
        })?;

        let mut out = Vec::new();
        for item in rows {
            let (
                rel_path,
                size,
                mtime_unix_ms,
                root_vec,
                revision,
                deleted,
                chunks_json,
                chunks_blob,
                base_vec,
            ) = item?;
            out.push(decode_indexed_file(
                rel_path,
                size,
                mtime_unix_ms,
                &root_vec,
                revision,
                deleted,
                &chunks_json,
                chunks_blob.as_deref(),
                base_vec.as_deref(),
            )?);
        }
        Ok(out)
    }
}

fn encode_chunks_blob(chunks: &[ChunkInfo]) -> Result<Vec<u8>, SyncError> {
    if chunks.is_empty() {
        return Ok(Vec::new());
    }
    postcard::to_allocvec(chunks).map_err(|e| SyncError::Serialization(e.to_string()))
}

#[allow(clippy::too_many_arguments)]
fn decode_indexed_file(
    rel_path: String,
    size: u64,
    mtime_unix_ms: i64,
    root_vec: &[u8],
    revision: u64,
    deleted: bool,
    chunks_json: &str,
    chunks_blob: Option<&[u8]>,
    base_vec: Option<&[u8]>,
) -> Result<IndexedFile, SyncError> {
    let mut blake3_root = [0u8; 32];
    if root_vec.len() == 32 {
        blake3_root.copy_from_slice(root_vec);
    }
    let synced_base_root = base_vec.and_then(|v| {
        if v.len() == 32 {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(v);
            Some(arr)
        } else {
            None
        }
    });
    let chunks: Vec<ChunkInfo> = if let Some(blob) = chunks_blob
        && !blob.is_empty()
    {
        postcard::from_bytes(blob).map_err(|e| SyncError::Serialization(e.to_string()))?
    } else if !chunks_json.is_empty() {
        serde_json::from_str(chunks_json).map_err(|e| SyncError::Serialization(e.to_string()))?
    } else {
        Vec::new()
    };
    Ok(IndexedFile {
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest(rel_path: &str, root_byte: u8, revision: u64, deleted: bool) -> FileManifest {
        FileManifest {
            rel_path: rel_path.to_string(),
            size: if deleted { 0 } else { 128 },
            mtime_unix_ms: 1_700_000_000_000,
            blake3_root: [root_byte; 32],
            chunks: Vec::new(),
            revision,
            deleted,
        }
    }

    #[test]
    fn sqlite_pragmas_configured() {
        let idx = SyncIndex::open_in_memory().unwrap();
        let conn = idx.conn.lock();
        let temp_store: i64 = conn
            .pragma_query_value(None, "temp_store", |r| r.get(0))
            .unwrap();
        let synchronous: i64 = conn
            .pragma_query_value(None, "synchronous", |r| r.get(0))
            .unwrap();
        assert_eq!(temp_store, 2, "expected temp_store=MEMORY (2)");
        assert_eq!(synchronous, 1, "expected synchronous=NORMAL (1)");
    }

    #[test]
    fn batch_operations_and_active_count() {
        let idx = SyncIndex::open_in_memory().unwrap();
        let items = vec![
            (sample_manifest("a.txt", 1, 1, false), None),
            (sample_manifest("b.txt", 2, 1, false), Some([2u8; 32])),
            (sample_manifest("c.txt", 3, 2, true), None),
        ];
        idx.upsert_files_batch("f1", &items).unwrap();
        assert_eq!(idx.count_active_files("f1").unwrap(), 2);

        idx.apply_batch(
            "f1",
            &[
                IndexBatchOp::SetPeerBaseline {
                    peer_key: "p1".into(),
                    rel_path: "a.txt".into(),
                    root: [1u8; 32],
                },
                IndexBatchOp::SetPeerBaseline {
                    peer_key: "p1".into(),
                    rel_path: "b.txt".into(),
                    root: [2u8; 32],
                },
                IndexBatchOp::ClearPeerBaseline {
                    peer_key: "p1".into(),
                    rel_path: "b.txt".into(),
                },
                IndexBatchOp::UpsertFile {
                    manifest: sample_manifest("d.txt", 4, 1, false),
                    synced_base_root: None,
                },
            ],
        )
        .unwrap();

        assert_eq!(idx.count_active_files("f1").unwrap(), 3);
        let baselines = idx.list_peer_baselines("f1", "p1").unwrap();
        assert_eq!(baselines.get("a.txt"), Some(&[1u8; 32]));
        assert!(!baselines.contains_key("b.txt"));

        idx.apply_peer_converged_batch(
            "f1",
            "p2",
            &[
                ("a.txt".into(), [1u8; 32]),
                ("d.txt".into(), [99u8; 32]), // hash mismatch -> skipped
                ("c.txt".into(), [3u8; 32]),  // deleted -> skipped
            ],
        )
        .unwrap();

        let p2 = idx.list_peer_baselines("f1", "p2").unwrap();
        assert_eq!(p2.get("a.txt"), Some(&[1u8; 32]));
        assert!(!p2.contains_key("d.txt"));
        assert!(!p2.contains_key("c.txt"));
        assert_eq!(
            idx.get_file("f1", "a.txt").unwrap().unwrap().synced_base_root,
            Some([1u8; 32])
        );
    }

    #[test]
    fn chunks_blob_roundtrip_legacy_json_fallback_and_tombstone_pruning() {
        let idx = SyncIndex::open_in_memory().unwrap();
        let chunk = ChunkInfo {
            index: 0,
            offset: 0,
            len: 42,
            blake3_hash: [0xAB; 32],
        };
        let mut m = sample_manifest("bin.dat", 7, 1, false);
        m.size = 42;
        m.chunks = vec![chunk.clone()];
        idx.upsert_file("f1", &m, Some([7u8; 32])).unwrap();

        let loaded = idx.get_file("f1", "bin.dat").unwrap().unwrap();
        assert_eq!(loaded.manifest.chunks, vec![chunk.clone()]);

        // Verify postcard blob is stored and chunks_json is empty for new rows.
        {
            let conn = idx.conn.lock();
            let (json_val, blob_val): (String, Vec<u8>) = conn
                .query_row(
                    "SELECT chunks_json, chunks_blob FROM files WHERE folder_id = 'f1' AND rel_path = 'bin.dat'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert!(json_val.is_empty());
            assert!(!blob_val.is_empty());

            // Simulate a legacy row with chunks_json only and NULL chunks_blob.
            let legacy_json = serde_json::to_string(&vec![chunk.clone()]).unwrap();
            conn.execute(
                "INSERT INTO files (folder_id, rel_path, size, mtime_ms, blake3_root, revision, deleted, chunks_json, chunks_blob, synced_base_root)
                 VALUES ('f1', 'legacy.dat', 42, 1000, ?1, 1, 0, ?2, NULL, NULL)",
                params![[8u8; 32].as_slice(), legacy_json],
            )
            .unwrap();
        }
        let legacy = idx.get_file("f1", "legacy.dat").unwrap().unwrap();
        assert_eq!(legacy.manifest.chunks, vec![chunk]);

        // Tombstone pruning removes expired tombstones and their baselines only.
        let mut old_tomb = sample_manifest("old-del.txt", 0, 2, true);
        old_tomb.mtime_unix_ms = 1_000;
        let mut new_tomb = sample_manifest("new-del.txt", 0, 2, true);
        new_tomb.mtime_unix_ms = 9_000;
        let mut zero_tomb = sample_manifest("zero-del.txt", 0, 2, true);
        zero_tomb.mtime_unix_ms = 0;

        idx.apply_batch(
            "f1",
            &[
                IndexBatchOp::UpsertFile {
                    manifest: old_tomb,
                    synced_base_root: None,
                },
                IndexBatchOp::UpsertFile {
                    manifest: new_tomb,
                    synced_base_root: None,
                },
                IndexBatchOp::UpsertFile {
                    manifest: zero_tomb,
                    synced_base_root: None,
                },
                IndexBatchOp::SetPeerBaseline {
                    peer_key: "p1".into(),
                    rel_path: "old-del.txt".into(),
                    root: [1u8; 32],
                },
                IndexBatchOp::SetPeerBaseline {
                    peer_key: "p1".into(),
                    rel_path: "new-del.txt".into(),
                    root: [2u8; 32],
                },
            ],
        )
        .unwrap();

        let pruned = idx.prune_old_tombstones("f1", 5_000).unwrap();
        assert_eq!(pruned, 1);
        assert!(idx.get_file("f1", "old-del.txt").unwrap().is_none());
        assert!(idx.get_file("f1", "new-del.txt").unwrap().is_some());
        assert!(idx.get_file("f1", "zero-del.txt").unwrap().is_some());
        assert!(idx.get_file("f1", "bin.dat").unwrap().is_some());
        let p1 = idx.list_peer_baselines("f1", "p1").unwrap();
        assert!(!p1.contains_key("old-del.txt"));
        assert!(p1.contains_key("new-del.txt"));
    }
}
