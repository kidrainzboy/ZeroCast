use std::{
    collections::{HashMap, HashSet},
    fs::OpenOptions,
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use zerocast_net::BandwidthGovernor;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use tracing::{debug, info, warn};

use crate::{
    FileManifest, FolderIgnoreMatcher, SYNC_STREAM_MAGIC, SyncError, SyncIndex, SyncMessage,
    SyncMode, atomic_replace_file,
    chunker::read_chunk_slice,
    conflict_copy_path, diff_missing_chunks, hash_file_chunks,
    wire::{recv_sync_frame, send_sync_frame},
};

#[derive(Debug, Clone)]
pub struct SyncFolderConfig {
    pub folder_id: String,
    pub root_dir: PathBuf,
    pub mode: SyncMode,
    pub peer_name: String,
}

/// Tracks canonical paths actively being materialized so `notify` ignores self-writes.
#[derive(Debug, Default, Clone)]
pub struct InFlightWrites {
    active: Arc<Mutex<HashSet<PathBuf>>>,
}

impl InFlightWrites {
    pub fn mark(&self, path: &Path) {
        self.active.lock().insert(normalize_path(path));
    }

    pub fn unmark(&self, path: &Path) {
        self.active.lock().remove(&normalize_path(path));
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.active.lock().contains(&normalize_path(path))
    }
}

fn normalize_path(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

#[derive(Debug, Clone, Default)]
pub struct SyncStats {
    pub downloaded_files: usize,
    pub uploaded_files: usize,
    pub deleted_files: usize,
    pub conflicts: usize,
    pub chunks_transferred: usize,
}

/// Continuous background folder sync engine (Mode 2) with SQLite index, BLAKE3 delta, and conflict copies.
pub struct FolderSyncEngine {
    pub config: SyncFolderConfig,
    pub index: Arc<SyncIndex>,
    pub in_flight: InFlightWrites,
}

impl FolderSyncEngine {
    pub fn new(config: SyncFolderConfig, index: Arc<SyncIndex>) -> Result<Self, SyncError> {
        std::fs::create_dir_all(&config.root_dir)?;
        Ok(Self {
            config,
            index,
            in_flight: InFlightWrites::default(),
        })
    }

    pub fn scan_local(&self) -> Result<Vec<FileManifest>, SyncError> {
        let matcher = FolderIgnoreMatcher::load(&self.config.root_dir);
        let mut disk_files: HashMap<String, PathBuf> = HashMap::new();
        collect_files_recursive(&self.config.root_dir, &self.config.root_dir, &matcher, &mut disk_files)?;

        let existing = self.index.list_files(&self.config.folder_id)?;
        let existing_map: HashMap<String, _> = existing
            .into_iter()
            .map(|e| (e.manifest.rel_path.clone(), e))
            .collect();

        // Update created/modified files.
        for (rel_path, abs_path) in &disk_files {
            let meta = std::fs::metadata(abs_path)?;
            let size = meta.len();
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);

            if let Some(prev) = existing_map.get(rel_path)
                && !prev.manifest.deleted
                && prev.manifest.size == size
                && prev.manifest.mtime_unix_ms == mtime_ms
            {
                continue;
            }

            let next_rev = existing_map
                .get(rel_path)
                .map_or(1, |p| p.manifest.revision + 1);
            let mut manifest = hash_file_chunks(abs_path, rel_path, next_rev)?;
            let prev_base = existing_map.get(rel_path).and_then(|p| p.synced_base_root);
            if let Some(prev) = existing_map.get(rel_path)
                && !prev.manifest.deleted
                && prev.manifest.blake3_root == manifest.blake3_root
            {
                // Content unchanged despite mtime touch: preserve revision.
                manifest.revision = prev.manifest.revision;
            }
            self.index
                .upsert_file(&self.config.folder_id, &manifest, prev_base)?;
        }

        // Mark vanished files as deleted.
        for (rel_path, prev) in &existing_map {
            if !prev.manifest.deleted && !disk_files.contains_key(rel_path) {
                let tombstone = FileManifest {
                    rel_path: rel_path.clone(),
                    size: 0,
                    mtime_unix_ms: 0,
                    blake3_root: [0u8; 32],
                    chunks: Vec::new(),
                    revision: prev.manifest.revision + 1,
                    deleted: true,
                };
                self.index.upsert_file(
                    &self.config.folder_id,
                    &tombstone,
                    prev.synced_base_root,
                )?;
            }
        }

        let updated = self.index.list_files(&self.config.folder_id)?;
        Ok(updated.into_iter().map(|e| e.manifest).collect())
    }

    /// Spawns a debounced filesystem watcher suppressing self-writes and ignored files.
    pub fn spawn_watcher<F>(&self, on_change: F) -> Result<RecommendedWatcher, SyncError>
    where
        F: Fn() + Send + Sync + 'static,
    {
        let root = self.config.root_dir.clone();
        let in_flight = self.in_flight.clone();
        let (tx, rx) = std::sync::mpsc::channel::<()>();

        let mut watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
            if let Ok(ev) = res {
                let matcher = FolderIgnoreMatcher::load(&root);
                let relevant = ev.paths.iter().any(|p| {
                    !in_flight.contains(p) && !matcher.is_ignored(p, p.is_dir())
                });
                if relevant {
                    let _ = tx.send(());
                }
            }
        })
        .map_err(|e| SyncError::TransferFailed(format!("notify watcher init failed: {e}")))?;

        watcher
            .watch(&self.config.root_dir, RecursiveMode::Recursive)
            .map_err(|e| SyncError::TransferFailed(format!("notify watch failed: {e}")))?;

        std::thread::Builder::new()
            .name(format!("zerocast-sync-watch-{}", self.config.folder_id))
            .spawn(move || {
                while rx.recv().is_ok() {
                    // Debounce bursty FS events.
                    std::thread::sleep(Duration::from_millis(250));
                    while rx.try_recv().is_ok() {}
                    on_change();
                }
            })?;

        Ok(watcher)
    }

    /// Initiates a full folder sync reconciliation session over QUIC.
    pub async fn sync_as_initiator(
        &self,
        conn: &quinn::Connection,
        governor: &Arc<BandwidthGovernor>,
    ) -> Result<SyncStats, SyncError> {
        self.sync_as_initiator_for_peer(conn, "default", governor)
            .await
    }

    /// Initiates a full folder sync reconciliation session over QUIC against a specific `peer_key`.
    pub async fn sync_as_initiator_for_peer(
        &self,
        conn: &quinn::Connection,
        peer_key: &str,
        governor: &Arc<BandwidthGovernor>,
    ) -> Result<SyncStats, SyncError> {
        let local_entries = self.scan_local()?;
        let (mut send, mut recv) = conn
            .open_bi()
            .await
            .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;
        send.write_all(&[SYNC_STREAM_MAGIC])
            .await
            .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;

        send_sync_frame(
            &mut send,
            &SyncMessage::Hello {
                folder_id: self.config.folder_id.clone(),
                peer_name: self.config.peer_name.clone(),
                mode: self.config.mode,
            },
            governor,
        )
        .await?;

        let remote_entries = match recv_sync_frame::<SyncMessage>(&mut recv).await? {
            SyncMessage::IndexSnapshot { entries, .. } => entries,
            SyncMessage::Error { reason, .. } => {
                return Err(SyncError::TransferFailed(reason));
            }
            other => {
                return Err(SyncError::TransferFailed(format!(
                    "expected IndexSnapshot, got {other:?}"
                )));
            }
        };

        send_sync_frame(
            &mut send,
            &SyncMessage::IndexSnapshot {
                folder_id: self.config.folder_id.clone(),
                entries: local_entries,
            },
            governor,
        )
        .await?;

        let can_receive = self.config.mode != SyncMode::SendOnly;
        let (mut stats, converged) = self
            .apply_remote_snapshot(
                &mut send,
                &mut recv,
                &remote_entries,
                peer_key,
                can_receive,
                governor,
            )
            .await?;

        send_sync_frame(&mut send, &SyncMessage::ApplyComplete { converged }, governor).await?;
        let (uploaded, peer_converged) =
            self.serve_chunk_requests(&mut send, &mut recv, governor).await?;
        self.apply_peer_converged(peer_key, peer_converged);
        stats.uploaded_files = uploaded;
        let _ = send.finish();

        Ok(stats)
    }

    /// Handles an incoming folder sync session opened by a peer.
    pub async fn handle_sync_responder(
        &self,
        send: &mut quinn::SendStream,
        recv: &mut quinn::RecvStream,
        remote_peer_name: &str,
        initiator_mode: SyncMode,
        governor: &Arc<BandwidthGovernor>,
    ) -> Result<SyncStats, SyncError> {
        self.handle_sync_responder_for_peer(
            send,
            recv,
            remote_peer_name,
            remote_peer_name,
            initiator_mode,
            governor,
        )
        .await
    }

    /// Handles an incoming folder sync session opened by a peer with an explicit `peer_key`.
    pub async fn handle_sync_responder_for_peer(
        &self,
        send: &mut quinn::SendStream,
        recv: &mut quinn::RecvStream,
        remote_peer_name: &str,
        peer_key: &str,
        initiator_mode: SyncMode,
        governor: &Arc<BandwidthGovernor>,
    ) -> Result<SyncStats, SyncError> {
        let local_entries = self.scan_local()?;
        send_sync_frame(
            send,
            &SyncMessage::IndexSnapshot {
                folder_id: self.config.folder_id.clone(),
                entries: local_entries,
            },
            governor,
        )
        .await?;

        let remote_entries = match recv_sync_frame::<SyncMessage>(recv).await? {
            SyncMessage::IndexSnapshot { entries, .. } => entries,
            SyncMessage::Error { reason, .. } => {
                return Err(SyncError::TransferFailed(reason));
            }
            other => {
                return Err(SyncError::TransferFailed(format!(
                    "expected IndexSnapshot, got {other:?}"
                )));
            }
        };

        let (uploaded, peer_converged) = self.serve_chunk_requests(send, recv, governor).await?;

        let responder_can_receive =
            initiator_mode != SyncMode::ReceiveOnly && self.config.mode != SyncMode::SendOnly;

        // Temporarily honor the remote peer name for any conflict copies.
        let engine_view = FolderSyncEngine {
            config: SyncFolderConfig {
                peer_name: remote_peer_name.to_string(),
                ..self.config.clone()
            },
            index: self.index.clone(),
            in_flight: self.in_flight.clone(),
        };
        let (mut stats, converged) = engine_view
            .apply_remote_snapshot(
                send,
                recv,
                &remote_entries,
                peer_key,
                responder_can_receive,
                governor,
            )
            .await?;
        self.apply_peer_converged(peer_key, peer_converged);
        stats.uploaded_files = uploaded;
        send_sync_frame(send, &SyncMessage::ApplyComplete { converged }, governor).await?;
        Ok(stats)
    }

    fn apply_peer_converged(&self, peer_key: &str, converged: Vec<(String, [u8; 32])>) {
        for (rel_path, root) in converged {
            if let Ok(Some(cur)) = self.index.get_file(&self.config.folder_id, &rel_path)
                && !cur.manifest.deleted
                && cur.manifest.blake3_root == root
            {
                let _ = self
                    .index
                    .set_peer_baseline(&self.config.folder_id, peer_key, &rel_path, root);
                if cur.synced_base_root != Some(root) {
                    let _ =
                        self.index
                            .upsert_file(&self.config.folder_id, &cur.manifest, Some(root));
                }
            }
        }
    }

    async fn serve_chunk_requests(
        &self,
        send: &mut quinn::SendStream,
        recv: &mut quinn::RecvStream,
        governor: &Arc<BandwidthGovernor>,
    ) -> Result<(usize, Vec<(String, [u8; 32])>), SyncError> {
        let mut files_served = HashSet::new();
        let peer_converged = loop {
            match recv_sync_frame::<SyncMessage>(recv).await? {
                SyncMessage::RequestChunks {
                    folder_id,
                    rel_path,
                    chunk_indices,
                } => {
                    let abs = resolve_rel_path(&self.config.root_dir, &rel_path)?;
                    let indexed = self.index.get_file(&self.config.folder_id, &rel_path)?;
                    let chunks_meta = indexed.map(|i| i.manifest.chunks).unwrap_or_default();

                    for idx in chunk_indices {
                        let meta = chunks_meta.get(idx as usize).ok_or_else(|| {
                            SyncError::TransferFailed(format!("missing chunk {idx} for {rel_path}"))
                        })?;
                        let data = read_chunk_slice(&abs, meta.offset, meta.len)?;
                        send_sync_frame(
                            send,
                            &SyncMessage::ChunkResponse {
                                folder_id: folder_id.clone(),
                                rel_path: rel_path.clone(),
                                chunk_index: idx,
                                data,
                            },
                            governor,
                        )
                        .await?;
                    }
                    files_served.insert(rel_path);
                }
                SyncMessage::ApplyComplete { converged } => break converged,
                other => {
                    return Err(SyncError::TransferFailed(format!(
                        "unexpected sync message while serving chunks: {other:?}"
                    )));
                }
            }
        };
        Ok((files_served.len(), peer_converged))
    }

    async fn apply_remote_snapshot(
        &self,
        send: &mut quinn::SendStream,
        recv: &mut quinn::RecvStream,
        remote_entries: &[FileManifest],
        peer_key: &str,
        can_receive: bool,
        governor: &Arc<BandwidthGovernor>,
    ) -> Result<(SyncStats, Vec<(String, [u8; 32])>), SyncError> {
        let mut stats = SyncStats::default();
        let mut converged = Vec::new();
        if !can_receive {
            return Ok((stats, converged));
        }

        let local_list = self.index.list_files(&self.config.folder_id)?;
        let local_map: HashMap<String, _> = local_list
            .into_iter()
            .map(|e| (e.manifest.rel_path.clone(), e))
            .collect();
        let peer_baselines = self
            .index
            .list_peer_baselines(&self.config.folder_id, peer_key)?;

        for remote in remote_entries {
            let local_opt = local_map.get(&remote.rel_path);
            let peer_base = peer_baselines.get(&remote.rel_path).copied().or_else(|| {
                if peer_key == "default" {
                    local_opt.and_then(|l| l.synced_base_root)
                } else {
                    None
                }
            });

            if remote.deleted {
                if let Some(local) = local_opt
                    && !local.manifest.deleted
                {
                    let local_dirty = peer_base != Some(local.manifest.blake3_root);
                    if !local_dirty {
                        let abs = resolve_rel_path(&self.config.root_dir, &remote.rel_path)?;
                        self.in_flight.mark(&abs);
                        if abs.exists() {
                            let _ = std::fs::remove_file(&abs);
                        }
                        self.in_flight.unmark(&abs);
                        self.index
                            .upsert_file(&self.config.folder_id, remote, None)?;
                        let _ = self.index.clear_peer_baseline(
                            &self.config.folder_id,
                            peer_key,
                            &remote.rel_path,
                        );
                        stats.deleted_files += 1;
                    }
                }
                continue;
            }

            if let Some(local) = local_opt
                && !local.manifest.deleted
                && local.manifest.blake3_root == remote.blake3_root
            {
                if peer_base != Some(remote.blake3_root) {
                    self.index.set_peer_baseline(
                        &self.config.folder_id,
                        peer_key,
                        &remote.rel_path,
                        remote.blake3_root,
                    )?;
                }
                if local.synced_base_root != Some(remote.blake3_root) {
                    self.index.upsert_file(
                        &self.config.folder_id,
                        &local.manifest,
                        Some(remote.blake3_root),
                    )?;
                }
                continue;
            }

            let (local_dirty, remote_dirty) = if let Some(local) = local_opt {
                let ld = if local.manifest.deleted {
                    peer_base.is_some()
                } else {
                    peer_base != Some(local.manifest.blake3_root)
                };
                let rd = peer_base != Some(remote.blake3_root);
                (ld, rd)
            } else {
                (false, true)
            };

            if local_dirty && !remote_dirty {
                // Local modified or deleted while remote stayed at baseline; do not overwrite local.
                continue;
            }
            let is_conflict = local_opt.is_some_and(|l| !l.manifest.deleted) && local_dirty && remote_dirty;

            let abs_dest = resolve_rel_path(&self.config.root_dir, &remote.rel_path)?;
            let target_path = if is_conflict {
                conflict_copy_path(&abs_dest, &self.config.peer_name)
            } else {
                abs_dest.clone()
            };

            let local_chunks = if !is_conflict {
                local_opt
                    .filter(|l| !l.manifest.deleted)
                    .map(|l| l.manifest.chunks.as_slice())
                    .unwrap_or(&[])
            } else {
                &[]
            };
            let missing = diff_missing_chunks(local_chunks, &remote.chunks);
            let missing_set: HashSet<u32> = missing.iter().copied().collect();

            if let Some(parent) = target_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let tmp_name = format!(
                "{}.zerocast.tmp",
                target_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file")
            );
            let tmp_path = target_path.with_file_name(tmp_name);
            self.in_flight.mark(&target_path);
            self.in_flight.mark(&tmp_path);

            {
                let mut tmp_file = OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .read(true)
                    .write(true)
                    .open(&tmp_path)?;
                tmp_file.set_len(remote.size)?;

                // Copy any matching unmodified chunks from the local file on disk first.
                if !is_conflict && abs_dest.exists() {
                    for chunk in &remote.chunks {
                        if !missing_set.contains(&chunk.index) {
                            let reused = read_chunk_slice(&abs_dest, chunk.offset, chunk.len)?;
                            tmp_file.seek(SeekFrom::Start(chunk.offset))?;
                            tmp_file.write_all(&reused)?;
                        }
                    }
                }

                if !missing.is_empty() {
                    send_sync_frame(
                        send,
                        &SyncMessage::RequestChunks {
                            folder_id: self.config.folder_id.clone(),
                            rel_path: remote.rel_path.clone(),
                            chunk_indices: missing.clone(),
                        },
                        governor,
                    )
                    .await?;

                    for _ in 0..missing.len() {
                        match recv_sync_frame::<SyncMessage>(recv).await? {
                            SyncMessage::ChunkResponse {
                                chunk_index, data, ..
                            } => {
                                let meta =
                                    remote.chunks.get(chunk_index as usize).ok_or_else(|| {
                                        SyncError::TransferFailed(format!(
                                            "unknown chunk {chunk_index}"
                                        ))
                                    })?;
                                if data.len() != meta.len as usize
                                    || *blake3::hash(&data).as_bytes() != meta.blake3_hash
                                {
                                    return Err(SyncError::IntegrityMismatch(
                                        remote.rel_path.clone(),
                                    ));
                                }
                                tmp_file.seek(SeekFrom::Start(meta.offset))?;
                                tmp_file.write_all(&data)?;
                                stats.chunks_transferred += 1;
                            }
                            other => {
                                return Err(SyncError::TransferFailed(format!(
                                    "expected ChunkResponse, got {other:?}"
                                )));
                            }
                        }
                    }
                }
                tmp_file.flush()?;
            }

            let verified = hash_file_chunks(&tmp_path, &remote.rel_path, remote.revision)?;
            if verified.blake3_root != remote.blake3_root {
                let _ = std::fs::remove_file(&tmp_path);
                self.in_flight.unmark(&tmp_path);
                self.in_flight.unmark(&target_path);
                return Err(SyncError::IntegrityMismatch(remote.rel_path.clone()));
            }

            atomic_replace_file(&tmp_path, &target_path)?;
            self.in_flight.unmark(&tmp_path);
            self.in_flight.unmark(&target_path);

            if is_conflict {
                warn!(path = %remote.rel_path, conflict = %target_path.display(), "sync conflict materialized");
                stats.conflicts += 1;
                if let Some(local) = local_opt {
                    self.index.upsert_file(
                        &self.config.folder_id,
                        &local.manifest,
                        Some(local.manifest.blake3_root),
                    )?;
                    self.index.set_peer_baseline(
                        &self.config.folder_id,
                        peer_key,
                        &remote.rel_path,
                        local.manifest.blake3_root,
                    )?;
                }
            } else {
                let updated = hash_file_chunks(&target_path, &remote.rel_path, remote.revision)?;
                self.index.upsert_file(
                    &self.config.folder_id,
                    &updated,
                    Some(remote.blake3_root),
                )?;
                self.index.set_peer_baseline(
                    &self.config.folder_id,
                    peer_key,
                    &remote.rel_path,
                    remote.blake3_root,
                )?;
                converged.push((remote.rel_path.clone(), remote.blake3_root));
                stats.downloaded_files += 1;
                debug!(path = %remote.rel_path, chunks = missing.len(), "applied remote file delta");
            }
        }

        info!(
            folder = %self.config.folder_id,
            downloaded = stats.downloaded_files,
            deleted = stats.deleted_files,
            conflicts = stats.conflicts,
            chunks = stats.chunks_transferred,
            "folder sync pass applied"
        );
        Ok((stats, converged))
    }
}

fn collect_files_recursive(
    root: &Path,
    dir: &Path,
    matcher: &FolderIgnoreMatcher,
    out: &mut HashMap<String, PathBuf>,
) -> Result<(), SyncError> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        let is_dir = file_type.is_dir();

        if matcher.is_ignored(&path, is_dir) {
            continue;
        }
        if is_dir {
            collect_files_recursive(root, &path, matcher, out)?;
        } else if file_type.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            let rel_norm = rel.to_string_lossy().replace('\\', "/");
            out.insert(rel_norm, path);
        }
    }
    Ok(())
}

fn resolve_rel_path(root: &Path, rel_path: &str) -> Result<PathBuf, SyncError> {
    let rel = Path::new(rel_path);
    for comp in rel.components() {
        if matches!(
            comp,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        ) {
            return Err(SyncError::InvalidPath(rel_path.to_string()));
        }
    }
    Ok(root.join(rel))
}
