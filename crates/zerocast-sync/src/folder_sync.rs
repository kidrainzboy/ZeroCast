use std::{
    collections::{HashMap, HashSet},
    fs::OpenOptions,
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use zerocast_net::BandwidthGovernor;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use tracing::{debug, info, warn};

use crate::{
    DEFAULT_CHUNK_SIZE, FileManifest, FolderIgnoreMatcher, IndexBatchOp, IndexedFile,
    SYNC_STREAM_MAGIC, SyncError, SyncIndex, SyncMessage, SyncMode, atomic_replace_file,
    chunker::{
        hash_file_chunks_with_buf, is_file_locked_for_replace, is_sharing_or_lock_io_error,
        is_symlink_or_reparse, metadata_mtime_ms, open_shared_read, read_chunk_into,
        unique_conflict_copy_path, validate_and_resolve_rel_path, validate_rel_path_syntax,
        verify_manifest_chunks_contiguous,
    },
    diff_missing_chunks,
    wire::{
        recv_index_snapshot, recv_sync_frame_with_buf, send_index_snapshot,
        send_sync_frame_with_buf,
    },
};

const DEFAULT_IN_FLIGHT_COOLDOWN: Duration = Duration::from_millis(1800);
const WATCHER_IDLE_DEBOUNCE: Duration = Duration::from_millis(1500);
const WATCHER_MAX_WAIT: Duration = Duration::from_millis(6000);
const TOMBSTONE_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn remote_wins_conflict(local: &FileManifest, remote: &FileManifest) -> bool {
    (remote.mtime_unix_ms, remote.blake3_root) > (local.mtime_unix_ms, local.blake3_root)
}

#[derive(Debug, Clone)]
pub struct SyncFolderConfig {
    pub folder_id: String,
    pub root_dir: PathBuf,
    pub mode: SyncMode,
    pub peer_name: String,
}

/// Tracks normalized relative paths actively being materialized (plus a cooldown TTL after completion)
/// so `notify` ignores self-writes and echo events without per-event `canonicalize`.
#[derive(Debug, Clone)]
pub struct InFlightWrites {
    root_prefixes: Arc<Vec<String>>,
    active: Arc<Mutex<HashMap<String, usize>>>,
    cooldowns: Arc<Mutex<HashMap<String, Instant>>>,
    cooldown: Duration,
}

impl Default for InFlightWrites {
    fn default() -> Self {
        Self {
            root_prefixes: Arc::new(Vec::new()),
            active: Arc::new(Mutex::new(HashMap::new())),
            cooldowns: Arc::new(Mutex::new(HashMap::new())),
            cooldown: DEFAULT_IN_FLIGHT_COOLDOWN,
        }
    }
}

/// RAII guard that unmarks tracked paths on drop so `InFlightWrites` never leaks on error or early return.
pub struct InFlightGuard {
    tracker: InFlightWrites,
    keys: Vec<String>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        for key in &self.keys {
            self.tracker.unmark_key(key);
        }
    }
}

impl InFlightWrites {
    pub fn with_root(root_dir: &Path) -> Self {
        Self::with_root_and_cooldown(root_dir, DEFAULT_IN_FLIGHT_COOLDOWN)
    }

    pub fn with_root_and_cooldown(root_dir: &Path, cooldown: Duration) -> Self {
        let mut prefixes = Vec::new();
        let raw = lexical_normalize_path(root_dir);
        if !raw.is_empty() {
            prefixes.push(raw);
        }
        if let Ok(canon) = std::fs::canonicalize(root_dir) {
            let canon_norm = lexical_normalize_path(&canon);
            if !canon_norm.is_empty() && !prefixes.iter().any(|p| p == &canon_norm) {
                prefixes.push(canon_norm);
            }
        }
        prefixes.sort_by_key(|a| std::cmp::Reverse(a.len()));
        Self {
            root_prefixes: Arc::new(prefixes),
            active: Arc::new(Mutex::new(HashMap::new())),
            cooldowns: Arc::new(Mutex::new(HashMap::new())),
            cooldown,
        }
    }

    pub(crate) fn normalize_key(&self, path: &Path) -> String {
        let norm = lexical_normalize_path(path);
        for prefix in self.root_prefixes.iter() {
            if norm == *prefix {
                return String::new();
            }
            if norm.len() > prefix.len()
                && norm.starts_with(prefix.as_str())
                && norm.as_bytes()[prefix.len()] == b'/'
            {
                return norm[prefix.len() + 1..].to_string();
            }
        }
        norm
    }

    pub fn mark(&self, path: &Path) {
        let key = self.normalize_key(path);
        self.mark_key(&key);
    }

    fn mark_key(&self, key: &str) {
        *self.active.lock().entry(key.to_string()).or_insert(0) += 1;
        if !self.cooldown.is_zero() {
            self.cooldowns.lock().remove(key);
        }
    }

    pub fn unmark(&self, path: &Path) {
        let key = self.normalize_key(path);
        self.unmark_key(&key);
    }

    fn unmark_key(&self, key: &str) {
        let mut active = self.active.lock();
        let became_idle = if let Some(count) = active.get_mut(key) {
            if *count <= 1 {
                active.remove(key);
                true
            } else {
                *count -= 1;
                false
            }
        } else {
            false
        };
        drop(active);

        if became_idle && !self.cooldown.is_zero() {
            self.cooldowns
                .lock()
                .insert(key.to_string(), Instant::now() + self.cooldown);
        }
    }

    pub fn guard(&self, paths: &[&Path]) -> InFlightGuard {
        let keys: Vec<String> = paths.iter().map(|p| self.normalize_key(p)).collect();
        for key in &keys {
            self.mark_key(key);
        }
        InFlightGuard {
            tracker: self.clone(),
            keys,
        }
    }

    pub fn contains(&self, path: &Path) -> bool {
        let key = self.normalize_key(path);
        if self.active.lock().contains_key(&key) {
            return true;
        }
        if !self.cooldown.is_zero() {
            let now = Instant::now();
            let mut cooldowns = self.cooldowns.lock();
            cooldowns.retain(|_, &mut deadline| deadline > now);
            return cooldowns.contains_key(&key);
        }
        false
    }
}

struct TmpFileCleanup<'a> {
    path: &'a Path,
    active: bool,
}

impl Drop for TmpFileCleanup<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_file(self.path);
        }
    }
}

fn lexical_normalize_path(p: &Path) -> String {
    let raw = p.to_string_lossy();
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };

    let unified = stripped.replace('\\', "/");
    let is_unc = unified.starts_with("//");
    let is_abs_slash = !is_unc && unified.starts_with('/');

    let mut stack: Vec<&str> = Vec::new();
    for seg in unified.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(&last) = stack.last() {
                    if last != ".." && !(is_abs_slash && stack.is_empty()) && !last.ends_with(':')
                    {
                        stack.pop();
                    }
                } else if !is_abs_slash && !is_unc {
                    stack.push("..");
                }
            }
            s => stack.push(s),
        }
    }

    let mut out = if is_unc {
        format!("//{}", stack.join("/"))
    } else if is_abs_slash {
        format!("/{}", stack.join("/"))
    } else {
        stack.join("/")
    };

    #[cfg(windows)]
    {
        out.make_ascii_lowercase();
    }
    out
}

#[derive(Debug, Clone, Default)]
pub struct SyncStats {
    pub downloaded_files: usize,
    pub uploaded_files: usize,
    pub deleted_files: usize,
    pub conflicts: usize,
    pub chunks_transferred: usize,
    pub deferred_files: Vec<String>,
}

/// Continuous background folder sync engine (Mode 2) with SQLite index, BLAKE3 delta, and conflict copies.
#[derive(Clone)]
pub struct FolderSyncEngine {
    pub config: SyncFolderConfig,
    pub index: Arc<SyncIndex>,
    pub in_flight: InFlightWrites,
}

impl FolderSyncEngine {
    pub fn new(config: SyncFolderConfig, index: Arc<SyncIndex>) -> Result<Self, SyncError> {
        std::fs::create_dir_all(&config.root_dir)?;
        let in_flight = InFlightWrites::with_root(&config.root_dir);
        Ok(Self {
            config,
            index,
            in_flight,
        })
    }

    pub fn scan_local(&self) -> Result<Vec<FileManifest>, SyncError> {
        let (manifests, _) = self.scan_local_with_skipped()?;
        Ok(manifests)
    }

    /// Scans the local sync folder, isolating per-file lock / torn-read errors into the returned skipped list
    /// instead of aborting the whole folder scan.
    pub fn scan_local_with_skipped(&self) -> Result<(Vec<FileManifest>, Vec<String>), SyncError> {
        let matcher = FolderIgnoreMatcher::load(&self.config.root_dir);
        let mut disk_files: HashMap<String, (PathBuf, u64, i64)> = HashMap::new();
        collect_files_recursive(
            &self.config.root_dir,
            &self.config.root_dir,
            &matcher,
            &mut disk_files,
        )?;

        let existing = self.index.list_files(&self.config.folder_id)?;
        let mut existing_map: HashMap<String, IndexedFile> = existing
            .into_iter()
            .map(|e| (e.manifest.rel_path.clone(), e))
            .collect();

        let mut hash_buf = Vec::new();
        let mut pending_upserts: Vec<(FileManifest, Option<[u8; 32]>)> = Vec::new();
        let mut skipped_locked: Vec<String> = Vec::new();

        // Update created/modified files.
        for (rel_path, (abs_path, size, mtime_ms)) in &disk_files {
            if let Some(prev) = existing_map.get(rel_path)
                && !prev.manifest.deleted
                && prev.manifest.size == *size
                && prev.manifest.mtime_unix_ms == *mtime_ms
            {
                continue;
            }

            let next_rev = existing_map
                .get(rel_path)
                .map_or(1, |p| p.manifest.revision + 1);
            let mut manifest =
                match hash_file_chunks_with_buf(abs_path, rel_path, next_rev, &mut hash_buf) {
                    Ok(m) => m,
                    Err(
                        err @ (SyncError::FileLocked { .. } | SyncError::FileChangedDuringRead(_)),
                    ) => {
                        warn!(path = %rel_path, %err, "skipping locked/changing file during scan");
                        skipped_locked.push(rel_path.clone());
                        continue;
                    }
                    Err(SyncError::Io(err))
                        if err.kind() == std::io::ErrorKind::NotFound
                            || is_sharing_or_lock_io_error(&err) =>
                    {
                        warn!(path = %rel_path, %err, "skipping transient file during scan");
                        skipped_locked.push(rel_path.clone());
                        continue;
                    }
                    Err(err) => return Err(err),
                };
            let prev_base = existing_map.get(rel_path).and_then(|p| p.synced_base_root);
            if let Some(prev) = existing_map.get(rel_path)
                && !prev.manifest.deleted
                && prev.manifest.blake3_root == manifest.blake3_root
            {
                // Content unchanged despite mtime touch: preserve revision.
                manifest.revision = prev.manifest.revision;
            }
            pending_upserts.push((manifest.clone(), prev_base));
            existing_map.insert(
                rel_path.clone(),
                IndexedFile {
                    manifest,
                    synced_base_root: prev_base,
                },
            );
        }

        // Mark vanished files as deleted, guarding against Office save-to-temp+rename transient vanishes.
        #[cfg(windows)]
        let disk_files_lower: HashSet<String> = disk_files.keys().map(|k| k.to_lowercase()).collect();
        let now_ms = current_unix_ms();
        for entry in existing_map.values_mut() {
            if entry.manifest.deleted {
                // Backfill timestamp on legacy tombstones so they age out through retention.
                if entry.manifest.mtime_unix_ms == 0 {
                    entry.manifest.mtime_unix_ms = now_ms;
                    pending_upserts.push((entry.manifest.clone(), entry.synced_base_root));
                }
                continue;
            }
            if !disk_files.contains_key(&entry.manifest.rel_path) {
                #[cfg(windows)]
                let case_only_renamed =
                    disk_files_lower.contains(&entry.manifest.rel_path.to_lowercase());
                #[cfg(not(windows))]
                let case_only_renamed = false;

                let abs_path = self
                    .config
                    .root_dir
                    .join(entry.manifest.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
                if !case_only_renamed
                    && (has_active_editor_lock(&self.config.root_dir, &entry.manifest.rel_path)
                        || abs_path.exists())
                {
                    debug!(
                        path = %entry.manifest.rel_path,
                        "deferring deletion check while editor lock or transient save is active"
                    );
                    skipped_locked.push(entry.manifest.rel_path.clone());
                    continue;
                }
                let tombstone = FileManifest {
                    rel_path: entry.manifest.rel_path.clone(),
                    size: 0,
                    mtime_unix_ms: now_ms,
                    blake3_root: [0u8; 32],
                    chunks: Vec::new(),
                    revision: entry.manifest.revision + 1,
                    deleted: true,
                };
                pending_upserts.push((tombstone.clone(), entry.synced_base_root));
                entry.manifest = tombstone;
            }
        }

        self.index
            .upsert_files_batch(&self.config.folder_id, &pending_upserts)?;
        let prune_cutoff = now_ms.saturating_sub(TOMBSTONE_RETENTION_MS);
        let _ = self
            .index
            .prune_old_tombstones(&self.config.folder_id, prune_cutoff)?;
        existing_map.retain(|_, e| {
            !(e.manifest.deleted
                && e.manifest.mtime_unix_ms > 0
                && e.manifest.mtime_unix_ms < prune_cutoff)
        });

        let mut manifests: Vec<FileManifest> =
            existing_map.into_values().map(|e| e.manifest).collect();
        manifests.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        Ok((manifests, skipped_locked))
    }

    /// Spawns a debounced filesystem watcher suppressing self-writes and ignored files.
    pub fn spawn_watcher<F>(&self, on_change: F) -> Result<RecommendedWatcher, SyncError>
    where
        F: Fn() + Send + Sync + 'static,
    {
        let root = self.config.root_dir.clone();
        let in_flight = self.in_flight.clone();
        let ignore_key = in_flight.normalize_key(&root.join(".zerocastignore"));
        let mut matcher = FolderIgnoreMatcher::load(&root);
        let (tx, rx) = std::sync::mpsc::channel::<()>();

        let mut watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
            if let Ok(ev) = res {
                if ev
                    .paths
                    .iter()
                    .any(|p| in_flight.normalize_key(p) == ignore_key)
                {
                    matcher = FolderIgnoreMatcher::load(&root);
                }
                let relevant = ev
                    .paths
                    .iter()
                    .any(|p| !in_flight.contains(p) && !matcher.is_ignored_path(p));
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
                    // Resettable idle debounce so multi-step Office saves settle before syncing.
                    let max_deadline = Instant::now() + WATCHER_MAX_WAIT;
                    let mut idle_deadline = Instant::now() + WATCHER_IDLE_DEBOUNCE;
                    loop {
                        let target = idle_deadline.min(max_deadline);
                        let now = Instant::now();
                        if now >= target {
                            break;
                        }
                        match rx.recv_timeout(target - now) {
                            Ok(()) => {
                                idle_deadline = Instant::now() + WATCHER_IDLE_DEBOUNCE;
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    }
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
        let eng = self.clone();
        let (local_entries, skipped_locked) =
            tokio::task::spawn_blocking(move || eng.scan_local_with_skipped())
                .await
                .map_err(|e| SyncError::TransferFailed(format!("scan task failed: {e}")))??;

        let (mut send, mut recv) = conn
            .open_bi()
            .await
            .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;
        send.write_all(&[SYNC_STREAM_MAGIC])
            .await
            .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;

        let mut wire_buf = Vec::with_capacity(DEFAULT_CHUNK_SIZE + 256);

        send_sync_frame_with_buf(
            &mut send,
            &SyncMessage::Hello {
                folder_id: self.config.folder_id.clone(),
                peer_name: self.config.peer_name.clone(),
                mode: self.config.mode,
            },
            governor,
            &mut wire_buf,
        )
        .await?;

        let remote_entries = recv_index_snapshot(&mut recv, &mut wire_buf).await?;

        let outgoing_entries: &[FileManifest] = if self.config.mode == SyncMode::ReceiveOnly {
            &[]
        } else {
            &local_entries
        };
        send_index_snapshot(
            &mut send,
            &self.config.folder_id,
            outgoing_entries,
            governor,
            &mut wire_buf,
        )
        .await?;

        let can_receive = self.config.mode != SyncMode::SendOnly;
        let empty_skip = HashMap::new();
        let (mut stats, converged) = self
            .apply_remote_snapshot(
                &mut send,
                &mut recv,
                &remote_entries,
                peer_key,
                can_receive,
                &empty_skip,
                governor,
            )
            .await?;

        send_sync_frame_with_buf(
            &mut send,
            &SyncMessage::ApplyComplete { converged },
            governor,
            &mut wire_buf,
        )
        .await?;
        let (uploaded, peer_converged) =
            self.serve_chunk_requests(&mut send, &mut recv, governor).await?;
        self.apply_peer_converged(peer_key, peer_converged).await;
        stats.uploaded_files = uploaded;
        merge_deferred(&mut stats.deferred_files, skipped_locked);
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
        let eng = self.clone();
        let (local_entries, skipped_locked) =
            tokio::task::spawn_blocking(move || eng.scan_local_with_skipped())
                .await
                .map_err(|e| SyncError::TransferFailed(format!("scan task failed: {e}")))??;

        let mut wire_buf = Vec::with_capacity(DEFAULT_CHUNK_SIZE + 256);

        let outgoing_entries: &[FileManifest] = if self.config.mode == SyncMode::ReceiveOnly {
            &[]
        } else {
            &local_entries
        };
        send_index_snapshot(
            send,
            &self.config.folder_id,
            outgoing_entries,
            governor,
            &mut wire_buf,
        )
        .await?;

        let remote_entries = recv_index_snapshot(recv, &mut wire_buf).await?;

        let (uploaded, peer_converged) = self.serve_chunk_requests(send, recv, governor).await?;

        let responder_can_receive =
            initiator_mode != SyncMode::ReceiveOnly && self.config.mode != SyncMode::SendOnly;
        let peer_converged_skip: HashMap<String, [u8; 32]> =
            peer_converged.iter().cloned().collect();

        let (mut stats, converged) = self
            .apply_remote_snapshot(
                send,
                recv,
                &remote_entries,
                peer_key,
                responder_can_receive,
                &peer_converged_skip,
                governor,
            )
            .await?;
        let _ = remote_peer_name;
        self.apply_peer_converged(peer_key, peer_converged).await;
        stats.uploaded_files = uploaded;
        merge_deferred(&mut stats.deferred_files, skipped_locked);
        send_sync_frame_with_buf(
            send,
            &SyncMessage::ApplyComplete { converged },
            governor,
            &mut wire_buf,
        )
        .await?;
        Ok(stats)
    }

    async fn apply_peer_converged(&self, peer_key: &str, converged: Vec<(String, [u8; 32])>) {
        if converged.is_empty() {
            return;
        }
        let index = self.index.clone();
        let folder_id = self.config.folder_id.clone();
        let peer_key = peer_key.to_string();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = index.apply_peer_converged_batch(&folder_id, &peer_key, &converged);
        })
        .await;
    }

    async fn serve_chunk_requests(
        &self,
        send: &mut quinn::SendStream,
        recv: &mut quinn::RecvStream,
        governor: &Arc<BandwidthGovernor>,
    ) -> Result<(usize, Vec<(String, [u8; 32])>), SyncError> {
        let mut files_served = HashSet::new();
        let mut chunk_buf = Vec::with_capacity(DEFAULT_CHUNK_SIZE);
        let mut wire_buf = Vec::with_capacity(DEFAULT_CHUNK_SIZE + 256);
        let peer_converged = loop {
            match recv_sync_frame_with_buf::<SyncMessage>(recv, &mut wire_buf).await? {
                SyncMessage::RequestChunks {
                    folder_id,
                    rel_path,
                    chunk_indices,
                } => {
                    if self.config.mode == SyncMode::ReceiveOnly {
                        send_sync_frame_with_buf(
                            send,
                            &SyncMessage::ChunkUnavailable {
                                folder_id,
                                rel_path,
                                reason: "folder is in ReceiveOnly mode".to_string(),
                            },
                            governor,
                            &mut wire_buf,
                        )
                        .await?;
                        continue;
                    }

                    // Validate path, ignore rules, and index membership before opening any file on disk.
                    let root_c = self.config.root_dir.clone();
                    let fid_c = self.config.folder_id.clone();
                    let rel_c = rel_path.clone();
                    let idx_c = self.index.clone();
                    let req_count = chunk_indices.len();
                    let prep = tokio::task::spawn_blocking(move || {
                        let abs = validate_and_resolve_rel_path(&root_c, &rel_c)?;
                        let matcher = FolderIgnoreMatcher::load(&root_c);
                        if matcher.is_ignored(&abs, false) {
                            return Ok(Err("requested path is ignored".to_string()));
                        }
                        let indexed = idx_c.get_file(&fid_c, &rel_c)?;
                        let Some(entry) = indexed.filter(|i| !i.manifest.deleted) else {
                            return Ok(Err("requested file is not indexed".to_string()));
                        };
                        let chunks_meta = entry.manifest.chunks;
                        if req_count > chunks_meta.len() {
                            return Ok(Err(format!(
                                "requested chunk count {req_count} exceeds manifest ({})",
                                chunks_meta.len()
                            )));
                        }
                        if req_count == 0 {
                            return Ok::<_, SyncError>(Ok((None, chunks_meta)));
                        }
                        match open_shared_read(&abs) {
                            Ok(f) => Ok(Ok((Some(f), chunks_meta))),
                            Err(err) => Ok(Err(err.to_string())),
                        }
                    })
                    .await
                    .map_err(|e| {
                        SyncError::TransferFailed(format!("serve prep task failed: {e}"))
                    })??;

                    let (file_opt, chunks_meta) = match prep {
                        Ok(pair) => pair,
                        Err(reason) => {
                            warn!(path = %rel_path, %reason, "cannot serve requested chunks; notifying peer");
                            send_sync_frame_with_buf(
                                send,
                                &SyncMessage::ChunkUnavailable {
                                    folder_id,
                                    rel_path,
                                    reason,
                                },
                                governor,
                                &mut wire_buf,
                            )
                            .await?;
                            continue;
                        }
                    };

                    if let Some(mut file) = file_opt {
                        let mut unavailable_reason: Option<String> = None;

                        for idx in chunk_indices {
                            let Some(meta) = chunks_meta.get(idx as usize) else {
                                unavailable_reason =
                                    Some(format!("missing chunk metadata {idx} for {rel_path}"));
                                break;
                            };
                            let offset = meta.offset;
                            let len = meta.len;
                            let expected_hash = meta.blake3_hash;
                            let local_buf = std::mem::take(&mut chunk_buf);
                            let (f, buf, read_err) = tokio::task::spawn_blocking(move || {
                                let mut b = local_buf;
                                let err = match read_chunk_into(&mut file, offset, len, &mut b) {
                                    Ok(()) => {
                                        if *blake3::hash(&b).as_bytes() != expected_hash {
                                            Some("file content changed while serving chunks"
                                                .to_string())
                                        } else {
                                            None
                                        }
                                    }
                                    Err(e) => Some(e.to_string()),
                                };
                                (file, b, err)
                            })
                            .await
                            .map_err(|e| {
                                SyncError::TransferFailed(format!("serve read task failed: {e}"))
                            })?;
                            file = f;
                            chunk_buf = buf;

                            if let Some(reason) = read_err {
                                unavailable_reason = Some(reason);
                                break;
                            }

                            let resp = SyncMessage::ChunkResponse {
                                folder_id: folder_id.clone(),
                                rel_path: rel_path.clone(),
                                chunk_index: idx,
                                data: std::mem::take(&mut chunk_buf),
                            };
                            send_sync_frame_with_buf(send, &resp, governor, &mut wire_buf).await?;
                            if let SyncMessage::ChunkResponse { data, .. } = resp {
                                chunk_buf = data;
                            }
                        }

                        if let Some(reason) = unavailable_reason {
                            warn!(path = %rel_path, %reason, "chunk unavailable while serving; keeping stream alive");
                            send_sync_frame_with_buf(
                                send,
                                &SyncMessage::ChunkUnavailable {
                                    folder_id,
                                    rel_path,
                                    reason,
                                },
                                governor,
                                &mut wire_buf,
                            )
                            .await?;
                            continue;
                        }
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

    #[allow(clippy::too_many_arguments)]
    async fn apply_remote_snapshot(
        &self,
        send: &mut quinn::SendStream,
        recv: &mut quinn::RecvStream,
        remote_entries: &[FileManifest],
        peer_key: &str,
        can_receive: bool,
        peer_converged_skip: &HashMap<String, [u8; 32]>,
        governor: &Arc<BandwidthGovernor>,
    ) -> Result<(SyncStats, Vec<(String, [u8; 32])>), SyncError> {
        let mut stats = SyncStats::default();
        let mut converged = Vec::new();
        if !can_receive {
            return Ok((stats, converged));
        }

        let (local_list, peer_baselines, matcher) = {
            let idx = self.index.clone();
            let fid = self.config.folder_id.clone();
            let pk = peer_key.to_string();
            let root_c = self.config.root_dir.clone();
            tokio::task::spawn_blocking(move || {
                Ok::<_, SyncError>((
                    idx.list_files(&fid)?,
                    idx.list_peer_baselines(&fid, &pk)?,
                    FolderIgnoreMatcher::load(&root_c),
                ))
            })
            .await
            .map_err(|e| SyncError::TransferFailed(format!("index query task failed: {e}")))??
        };
        let local_map: HashMap<String, _> = local_list
            .into_iter()
            .map(|e| (e.manifest.rel_path.clone(), e))
            .collect();

        let mut reuse_buf = Vec::with_capacity(DEFAULT_CHUNK_SIZE);
        let mut wire_buf = Vec::with_capacity(DEFAULT_CHUNK_SIZE + 256);
        let mut pending_ops: Vec<IndexBatchOp> = Vec::new();
        #[cfg(windows)]
        let active_remote_lower: HashMap<String, String> = remote_entries
            .iter()
            .filter(|r| !r.deleted)
            .map(|r| (r.rel_path.to_lowercase(), r.rel_path.clone()))
            .collect();

        let result: Result<(), SyncError> = async {
            for remote in remote_entries {
                validate_rel_path_syntax(&remote.rel_path)?;
                let rel_os = remote.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR);
                if matcher.is_ignored(&self.config.root_dir.join(&rel_os), false) {
                    debug!(path = %remote.rel_path, "ignoring remote entry matching local ignore rules");
                    continue;
                }

                let local_opt = local_map.get(&remote.rel_path);
                if let Some(converged_root) = peer_converged_skip.get(&remote.rel_path)
                    && local_opt.is_some_and(|l| {
                        !l.manifest.deleted && l.manifest.blake3_root == *converged_root
                    })
                {
                    continue;
                }

                let peer_base = peer_baselines.get(&remote.rel_path).copied().or_else(|| {
                    if peer_key == "default" {
                        local_opt.and_then(|l| l.synced_base_root)
                    } else {
                        None
                    }
                });

                if remote.deleted {
                    if let Some(local) = local_opt {
                        if local.manifest.deleted {
                            if peer_base.is_some() {
                                pending_ops.push(IndexBatchOp::ClearPeerBaseline {
                                    peer_key: peer_key.to_string(),
                                    rel_path: remote.rel_path.clone(),
                                });
                            }
                            continue;
                        }
                        let local_dirty = peer_base != Some(local.manifest.blake3_root);
                        if !local_dirty {
                            #[cfg(windows)]
                            let shadowed_by_case_variant = active_remote_lower
                                .get(&remote.rel_path.to_lowercase())
                                .is_some_and(|exact| exact != &remote.rel_path);
                            #[cfg(not(windows))]
                            let shadowed_by_case_variant = false;

                            if !shadowed_by_case_variant {
                                let root_c = self.config.root_dir.clone();
                                let rel_c = remote.rel_path.clone();
                                let expected_abs = root_c.join(&rel_os);
                                let _in_flight_guard =
                                    self.in_flight.guard(&[expected_abs.as_path()]);
                                let locked = tokio::task::spawn_blocking(move || {
                                    let abs = validate_and_resolve_rel_path(&root_c, &rel_c)?;
                                    #[cfg(windows)]
                                    if !exact_filename_exists_on_disk(&root_c, &rel_c) {
                                        return Ok::<_, SyncError>(false);
                                    }
                                    if abs.exists()
                                        && let Err(err) = std::fs::remove_file(&abs)
                                    {
                                        if is_sharing_or_lock_io_error(&err) {
                                            return Ok::<_, SyncError>(true);
                                        }
                                        if err.kind() != std::io::ErrorKind::NotFound {
                                            return Err(SyncError::Io(err));
                                        }
                                    }
                                    Ok(false)
                                })
                                .await
                                .map_err(|e| {
                                    SyncError::TransferFailed(format!("delete task failed: {e}"))
                                })??;
                                if locked {
                                    warn!(path = %remote.rel_path, "cannot delete locked file; deferring");
                                    push_deferred(&mut stats.deferred_files, &remote.rel_path);
                                    continue;
                                }
                            }
                            let mut tombstone = remote.clone();
                            if tombstone.mtime_unix_ms <= 0 {
                                tombstone.mtime_unix_ms = current_unix_ms();
                            }
                            pending_ops.push(IndexBatchOp::UpsertFile {
                                manifest: tombstone,
                                synced_base_root: None,
                            });
                            pending_ops.push(IndexBatchOp::ClearPeerBaseline {
                                peer_key: peer_key.to_string(),
                                rel_path: remote.rel_path.clone(),
                            });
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
                        pending_ops.push(IndexBatchOp::SetPeerBaseline {
                            peer_key: peer_key.to_string(),
                            rel_path: remote.rel_path.clone(),
                            root: remote.blake3_root,
                        });
                    }
                    if local.synced_base_root != Some(remote.blake3_root) {
                        pending_ops.push(IndexBatchOp::UpsertFile {
                            manifest: local.manifest.clone(),
                            synced_base_root: Some(remote.blake3_root),
                        });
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

                if !verify_manifest_chunks_contiguous(remote) {
                    return Err(SyncError::IntegrityMismatch(remote.rel_path.clone()));
                }

                let is_conflict =
                    local_opt.is_some_and(|l| !l.manifest.deleted) && local_dirty && remote_dirty;

                if is_conflict
                    && let Some(local) = local_opt
                    && !remote_wins_conflict(&local.manifest, remote)
                {
                    // Deterministic tie-breaker: local wins, leave local file and baseline untouched
                    // so the peer downloads our version and converges via apply_peer_converged.
                    warn!(path = %remote.rel_path, "sync conflict resolved in favor of local version");
                    stats.conflicts += 1;
                    continue;
                }

                let root_c = self.config.root_dir.clone();
                let rel_c = remote.rel_path.clone();
                let abs_dest = tokio::task::spawn_blocking(move || {
                    validate_and_resolve_rel_path(&root_c, &rel_c)
                })
                .await
                .map_err(|e| SyncError::TransferFailed(format!("resolve path task failed: {e}")))??;

                let tmp_name = format!(
                    "{}.zerocast.tmp",
                    abs_dest
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("file")
                );
                let tmp_path = abs_dest.with_file_name(tmp_name);
                let _in_flight_guard =
                    self.in_flight.guard(&[abs_dest.as_path(), tmp_path.as_path()]);
                let mut tmp_cleanup = TmpFileCleanup {
                    path: &tmp_path,
                    active: true,
                };

                let local_chunks = local_opt
                    .filter(|l| !l.manifest.deleted)
                    .map(|l| l.manifest.chunks.clone())
                    .unwrap_or_default();
                let remote_chunks = remote.chunks.clone();
                let abs_prep = abs_dest.clone();
                let tmp_prep = tmp_path.clone();
                let local_reuse_buf = std::mem::take(&mut reuse_buf);
                let prep_out = tokio::task::spawn_blocking(move || {
                    if is_file_locked_for_replace(&abs_prep) {
                        return Ok::<_, SyncError>(None);
                    }
                    let dest_exists = abs_prep.exists();
                    let initial_chunks = if dest_exists {
                        local_chunks.as_slice()
                    } else {
                        &[]
                    };
                    let mut missing = diff_missing_chunks(initial_chunks, &remote_chunks);
                    let mut missing_set: HashSet<u32> = missing.iter().copied().collect();
                    let mut verified_chunks = vec![false; remote_chunks.len()];

                    let mut tmp_file = open_checked_tmp_file(&tmp_prep)?;

                    let mut rbuf = local_reuse_buf;
                    if dest_exists && missing.len() < remote_chunks.len() {
                        match open_shared_read(&abs_prep) {
                            Ok(mut local_file) => {
                                for chunk in &remote_chunks {
                                    if !missing_set.contains(&chunk.index) {
                                        if read_chunk_into(
                                            &mut local_file,
                                            chunk.offset,
                                            chunk.len,
                                            &mut rbuf,
                                        )
                                        .is_ok()
                                            && *blake3::hash(&rbuf).as_bytes()
                                                == chunk.blake3_hash
                                        {
                                            tmp_file.seek(SeekFrom::Start(chunk.offset))?;
                                            tmp_file.write_all(&rbuf)?;
                                            verified_chunks[chunk.index as usize] = true;
                                        } else {
                                            missing_set.insert(chunk.index);
                                            missing.push(chunk.index);
                                        }
                                    }
                                }
                            }
                            Err(_) => {
                                for chunk in &remote_chunks {
                                    if missing_set.insert(chunk.index) {
                                        missing.push(chunk.index);
                                    }
                                }
                            }
                        }
                    }
                    Ok(Some((tmp_file, missing, verified_chunks, rbuf)))
                })
                .await
                .map_err(|e| SyncError::TransferFailed(format!("prepare apply task failed: {e}")))??;

                let Some((mut tmp_file, missing, mut verified_chunks, rbuf)) = prep_out else {
                    warn!(
                        path = %remote.rel_path,
                        "destination file is locked by another process; deferring update"
                    );
                    push_deferred(&mut stats.deferred_files, &remote.rel_path);
                    continue;
                };
                reuse_buf = rbuf;

                let mut file_deferred = false;
                if !missing.is_empty() {
                    send_sync_frame_with_buf(
                        send,
                        &SyncMessage::RequestChunks {
                            folder_id: self.config.folder_id.clone(),
                            rel_path: remote.rel_path.clone(),
                            chunk_indices: missing.clone(),
                        },
                        governor,
                        &mut wire_buf,
                    )
                    .await?;

                    for _ in 0..missing.len() {
                        match recv_sync_frame_with_buf::<SyncMessage>(recv, &mut wire_buf).await? {
                            SyncMessage::ChunkResponse {
                                chunk_index, data, ..
                            } => {
                                let meta =
                                    remote.chunks.get(chunk_index as usize).ok_or_else(|| {
                                        SyncError::TransferFailed(format!(
                                            "unknown chunk {chunk_index}"
                                        ))
                                    })?;
                                let expected_len = meta.len as usize;
                                let expected_hash = meta.blake3_hash;
                                let expected_offset = meta.offset;
                                let rel_err = remote.rel_path.clone();
                                let tf = tokio::task::spawn_blocking(move || {
                                    if data.len() != expected_len
                                        || *blake3::hash(&data).as_bytes() != expected_hash
                                    {
                                        return Err(SyncError::IntegrityMismatch(rel_err));
                                    }
                                    tmp_file.seek(SeekFrom::Start(expected_offset))?;
                                    tmp_file.write_all(&data)?;
                                    Ok::<_, SyncError>(tmp_file)
                                })
                                .await
                                .map_err(|e| {
                                    SyncError::TransferFailed(format!(
                                        "write apply chunk task failed: {e}"
                                    ))
                                })??;
                                tmp_file = tf;
                                verified_chunks[chunk_index as usize] = true;
                                stats.chunks_transferred += 1;
                            }
                            SyncMessage::ChunkUnavailable {
                                rel_path, reason, ..
                            } => {
                                warn!(path = %rel_path, %reason, "remote reported chunk unavailable; deferring file");
                                file_deferred = true;
                                break;
                            }
                            other => {
                                return Err(SyncError::TransferFailed(format!(
                                    "expected ChunkResponse, got {other:?}"
                                )));
                            }
                        }
                    }
                }

                if file_deferred {
                    push_deferred(&mut stats.deferred_files, &remote.rel_path);
                    continue;
                }

                let tmp_actual_size = tokio::task::spawn_blocking(move || {
                    tmp_file.flush()?;
                    Ok::<_, SyncError>(tmp_file.metadata()?.len())
                })
                .await
                .map_err(|e| SyncError::TransferFailed(format!("flush apply task failed: {e}")))??;

                if tmp_actual_size != remote.size || !verified_chunks.iter().all(|&v| v) {
                    return Err(SyncError::IntegrityMismatch(remote.rel_path.clone()));
                }

                let conflict_path_opt = if is_conflict {
                    Some(unique_conflict_copy_path(&abs_dest, &self.config.peer_name))
                } else {
                    None
                };
                let _conflict_guard = conflict_path_opt
                    .as_deref()
                    .map(|cp| self.in_flight.guard(&[cp]));

                let abs_fin = abs_dest.clone();
                let tmp_fin = tmp_path.clone();
                let conflict_fin = conflict_path_opt.clone();
                let fin_res = tokio::task::spawn_blocking(move || {
                    if let Some(ref cp) = conflict_fin
                        && abs_fin.exists()
                    {
                        let mut src = open_shared_read(&abs_fin)?;
                        let mut dst = OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(cp)?;
                        std::io::copy(&mut src, &mut dst)?;
                    }
                    match atomic_replace_file(&tmp_fin, &abs_fin) {
                        Ok(()) => {
                            let meta = std::fs::metadata(&abs_fin)?;
                            Ok::<_, SyncError>(Ok((meta.len(), metadata_mtime_ms(&meta))))
                        }
                        Err(SyncError::FileLocked { reason, .. }) => {
                            if let Some(ref cp) = conflict_fin {
                                let _ = std::fs::remove_file(cp);
                            }
                            Ok(Err(reason))
                        }
                        Err(SyncError::Io(err)) if is_sharing_or_lock_io_error(&err) => {
                            if let Some(ref cp) = conflict_fin {
                                let _ = std::fs::remove_file(cp);
                            }
                            Ok(Err(err.to_string()))
                        }
                        Err(err) => {
                            if let Some(ref cp) = conflict_fin {
                                let _ = std::fs::remove_file(cp);
                            }
                            Err(err)
                        }
                    }
                })
                .await
                .map_err(|e| SyncError::TransferFailed(format!("finalize task failed: {e}")))??;

                let (final_size, final_mtime_ms) = match fin_res {
                    Ok(pair) => {
                        tmp_cleanup.active = false;
                        pair
                    }
                    Err(reason) => {
                        warn!(path = %remote.rel_path, %reason, "cannot replace locked file; deferring update");
                        push_deferred(&mut stats.deferred_files, &remote.rel_path);
                        continue;
                    }
                };

                let updated = FileManifest {
                    rel_path: remote.rel_path.clone(),
                    size: final_size,
                    mtime_unix_ms: final_mtime_ms,
                    blake3_root: remote.blake3_root,
                    chunks: remote.chunks.clone(),
                    revision: remote.revision,
                    deleted: false,
                };
                pending_ops.push(IndexBatchOp::UpsertFile {
                    manifest: updated,
                    synced_base_root: Some(remote.blake3_root),
                });
                pending_ops.push(IndexBatchOp::SetPeerBaseline {
                    peer_key: peer_key.to_string(),
                    rel_path: remote.rel_path.clone(),
                    root: remote.blake3_root,
                });
                converged.push((remote.rel_path.clone(), remote.blake3_root));
                stats.downloaded_files += 1;
                if let Some(cp) = conflict_path_opt {
                    warn!(path = %remote.rel_path, conflict = %cp.display(), "sync conflict resolved; local version saved as conflict copy");
                    stats.conflicts += 1;
                } else {
                    debug!(path = %remote.rel_path, chunks = missing.len(), "applied remote file delta");
                }
            }
            Ok(())
        }
        .await;

        if !pending_ops.is_empty() {
            let idx = self.index.clone();
            let fid = self.config.folder_id.clone();
            let batch_res =
                tokio::task::spawn_blocking(move || idx.apply_batch(&fid, &pending_ops))
                    .await
                    .map_err(|e| {
                        SyncError::TransferFailed(format!("index batch task failed: {e}"))
                    })?;
            batch_res?;
        }

        result?;

        info!(
            folder = %self.config.folder_id,
            downloaded = stats.downloaded_files,
            deleted = stats.deleted_files,
            conflicts = stats.conflicts,
            chunks = stats.chunks_transferred,
            deferred = stats.deferred_files.len(),
            "folder sync pass applied"
        );
        Ok((stats, converged))
    }
}

fn push_deferred(list: &mut Vec<String>, rel_path: &str) {
    if !list.iter().any(|p| p == rel_path) {
        list.push(rel_path.to_string());
    }
}

fn merge_deferred(dst: &mut Vec<String>, src: Vec<String>) {
    for p in src {
        push_deferred(dst, &p);
    }
}

fn has_active_editor_lock(root: &Path, rel_path: &str) -> bool {
    let abs = root.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
    let Some(parent) = abs.parent() else {
        return false;
    };
    let Some(file_name) = abs.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower_name = file_name.to_ascii_lowercase();
    let lower_ext = abs
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    let libre_lock = format!(".~lock.{lower_name}#");
    let exact_office_lock = format!("~${lower_name}");

    let Ok(entries) = std::fs::read_dir(parent) else {
        return false;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(|s| s.to_ascii_lowercase()) else {
            continue;
        };
        if name == libre_lock || name == exact_office_lock {
            return true;
        }
        if let Some(suffix) = name.strip_prefix("~$")
            && suffix.len() >= 3
            && lower_name.ends_with(suffix)
            && let Some(ext) = &lower_ext
            && name.ends_with(ext)
        {
            return true;
        }
    }
    false
}

fn collect_files_recursive(
    root: &Path,
    dir: &Path,
    matcher: &FolderIgnoreMatcher,
    out: &mut HashMap<String, (PathBuf, u64, i64)>,
) -> Result<(), SyncError> {
    if !dir.exists() {
        return Ok(());
    }
    let read_dir = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for entry in read_dir {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                debug!(dir = %dir.display(), %err, "skipping unreadable directory entry");
                continue;
            }
        };
        let path = entry.path();
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) => {
                debug!(path = %path.display(), %err, "skipping transient entry during symlink_metadata");
                continue;
            }
        };
        if is_symlink_or_reparse(&meta) {
            debug!(path = %path.display(), "skipping symlink or reparse point during scan");
            continue;
        }
        let is_dir = meta.is_dir();

        if matcher.is_ignored(&path, is_dir) {
            continue;
        }
        if is_dir {
            collect_files_recursive(root, &path, matcher, out)?;
        } else if meta.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            let rel_norm = rel.to_string_lossy().replace('\\', "/");
            out.insert(rel_norm, (path, meta.len(), metadata_mtime_ms(&meta)));
        }
    }
    Ok(())
}

fn open_checked_tmp_file(tmp_prep: &Path) -> Result<std::fs::File, SyncError> {
    if let Some(parent) = tmp_prep.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(tmp_prep)
        && is_symlink_or_reparse(&meta)
    {
        return Err(SyncError::InvalidPath(format!(
            "refusing to write through symlink temp file: {}",
            tmp_prep.display()
        )));
    }
    Ok(OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(tmp_prep)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_flight_writes_normalizes_without_canonicalize() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let tracker = InFlightWrites::with_root_and_cooldown(root, Duration::ZERO);

        let non_existent = root.join("sub").join("nested.zerocast.tmp");
        tracker.mark(&non_existent);
        assert!(tracker.contains(&non_existent));

        let dotdot = root.join("sub").join("a").join("..").join("nested.zerocast.tmp");
        assert!(tracker.contains(&dotdot));

        #[cfg(windows)]
        {
            let verbatim = PathBuf::from(format!(r"\\?\{}", non_existent.display()));
            assert!(tracker.contains(&verbatim));
            let upper = PathBuf::from(non_existent.to_string_lossy().to_ascii_uppercase());
            assert!(tracker.contains(&upper));
        }

        tracker.unmark(&dotdot);
        assert!(!tracker.contains(&non_existent));
    }

    #[test]
    fn in_flight_guard_unmarks_on_drop_and_respects_cooldown_ttl() {
        let dir = tempfile::TempDir::new().unwrap();
        let tracker = InFlightWrites::with_root_and_cooldown(dir.path(), Duration::from_millis(80));
        let p = dir.path().join("slides.pptx");

        {
            let _guard = tracker.guard(&[p.as_path()]);
            assert!(tracker.contains(&p));
        }

        // Still suppressed during cooldown TTL after guard drops.
        assert!(tracker.contains(&p));
        std::thread::sleep(Duration::from_millis(120));
        assert!(!tracker.contains(&p));
    }

    #[cfg(windows)]
    #[test]
    fn scan_local_isolates_locked_file_and_guards_office_lock_tombstone() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let idx = Arc::new(SyncIndex::open_in_memory().unwrap());
        let engine = FolderSyncEngine::new(
            SyncFolderConfig {
                folder_id: "lock-scan".into(),
                root_dir: dir.path().to_path_buf(),
                mode: SyncMode::TwoWay,
                peer_name: "local".into(),
            },
            idx,
        )
        .unwrap();

        let locked = dir.path().join("deck.pptx");
        let normal = dir.path().join("notes.txt");
        let vanished = dir.path().join("report.docx");
        std::fs::write(&locked, b"deck-v1").unwrap();
        std::fs::write(&normal, b"notes-v1").unwrap();
        std::fs::write(&vanished, b"report-v1").unwrap();

        let (initial, skipped0) = engine.scan_local_with_skipped().unwrap();
        assert_eq!(initial.len(), 3);
        assert!(skipped0.is_empty());

        // Lock deck.pptx exclusively, modify notes.txt, and simulate Office save-to-temp
        // where report.docx momentarily disappears while ~$report.docx exists.
        std::fs::write(&normal, b"notes-v2").unwrap();
        std::fs::remove_file(&vanished).unwrap();
        std::fs::write(dir.path().join("~$report.docx"), b"lock").unwrap();

        let _lock = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&locked)
            .unwrap();
        engine
            .index
            .upsert_file(
                "lock-scan",
                &FileManifest {
                    rel_path: "deck.pptx".into(),
                    size: 999,
                    mtime_unix_ms: 0,
                    blake3_root: [0u8; 32],
                    chunks: Vec::new(),
                    revision: 1,
                    deleted: false,
                },
                None,
            )
            .unwrap();

        let (after, skipped) = engine.scan_local_with_skipped().unwrap();
        assert!(skipped.iter().any(|p| p == "deck.pptx"));
        assert!(skipped.iter().any(|p| p == "report.docx"));

        let notes_entry = after.iter().find(|m| m.rel_path == "notes.txt").unwrap();
        assert_eq!(notes_entry.revision, 2);
        let report_entry = after.iter().find(|m| m.rel_path == "report.docx").unwrap();
        assert!(
            !report_entry.deleted,
            "Office lock file must prevent false tombstone"
        );
    }

    #[test]
    fn scan_local_tracks_create_skip_touch_modify_and_delete() {
        let dir = tempfile::TempDir::new().unwrap();
        let idx = Arc::new(SyncIndex::open_in_memory().unwrap());
        let engine = FolderSyncEngine::new(
            SyncFolderConfig {
                folder_id: "scan-test".into(),
                root_dir: dir.path().to_path_buf(),
                mode: SyncMode::TwoWay,
                peer_name: "local".into(),
            },
            idx.clone(),
        )
        .unwrap();

        let file_a = dir.path().join("a.txt");
        let file_b = dir.path().join("b.txt");
        std::fs::write(&file_a, b"alpha").unwrap();
        std::fs::write(&file_b, b"bravo").unwrap();

        let m1 = engine.scan_local().unwrap();
        assert_eq!(m1.len(), 2);
        assert_eq!(m1[0].rel_path, "a.txt");
        assert_eq!(m1[0].revision, 1);
        assert_eq!(m1[1].rel_path, "b.txt");
        assert_eq!(m1[1].revision, 1);

        // Second scan with no changes skips hashing and preserves revision.
        let m2 = engine.scan_local().unwrap();
        assert_eq!(m2, m1);

        // Rewrite a.txt with identical bytes after sleeping briefly to advance mtime: revision stays 1.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&file_a, b"alpha").unwrap();
        // Modify b.txt with new content and delete nothing yet.
        std::fs::write(&file_b, b"bravo-v2").unwrap();

        let m3 = engine.scan_local().unwrap();
        assert_eq!(m3[0].rel_path, "a.txt");
        assert_eq!(m3[0].revision, 1);
        assert_eq!(m3[1].rel_path, "b.txt");
        assert_eq!(m3[1].revision, 2);

        // Delete b.txt -> tombstone revision 3.
        std::fs::remove_file(&file_b).unwrap();
        let m4 = engine.scan_local().unwrap();
        assert_eq!(m4.len(), 2);
        assert!(!m4[0].deleted);
        assert!(m4[1].deleted);
        assert_eq!(m4[1].revision, 3);
    }

    #[cfg(windows)]
    #[test]
    fn windows_case_only_rename_emits_tombstone_and_protects_new_case_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let idx = Arc::new(SyncIndex::open_in_memory().unwrap());
        let engine = FolderSyncEngine::new(
            SyncFolderConfig {
                folder_id: "case-test".into(),
                root_dir: dir.path().to_path_buf(),
                mode: SyncMode::TwoWay,
                peer_name: "local".into(),
            },
            idx,
        )
        .unwrap();

        let lower = dir.path().join("notes.txt");
        let upper = dir.path().join("Notes.txt");
        std::fs::write(&lower, b"hello").unwrap();
        let m1 = engine.scan_local().unwrap();
        assert_eq!(m1.len(), 1);
        assert_eq!(m1[0].rel_path, "notes.txt");

        // Two-step rename ensures NTFS updates directory entry casing.
        let tmp = dir.path().join("notes.tmp.txt");
        std::fs::rename(&lower, &tmp).unwrap();
        std::fs::rename(&tmp, &upper).unwrap();

        let (m2, skipped) = engine.scan_local_with_skipped().unwrap();
        assert!(skipped.is_empty(), "case rename must not loop in skipped_locked: {skipped:?}");
        let old = m2.iter().find(|m| m.rel_path == "notes.txt").unwrap();
        let new = m2.iter().find(|m| m.rel_path == "Notes.txt").unwrap();
        assert!(old.deleted);
        assert!(!new.deleted);
        assert!(!exact_filename_exists_on_disk(dir.path(), "notes.txt"));
        assert!(exact_filename_exists_on_disk(dir.path(), "Notes.txt"));
    }

    #[cfg(windows)]
    #[test]
    fn open_checked_tmp_file_rejects_reparse_point_tmp() {
        let dir = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        let tmp_path = dir.path().join("target.txt.zerocast.tmp");
        let status = std::process::Command::new("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                &tmp_path.to_string_lossy(),
                &outside.path().to_string_lossy(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        let res = open_checked_tmp_file(&tmp_path);
        assert!(matches!(res, Err(SyncError::InvalidPath(_))), "got {res:?}");
    }
}

#[cfg(windows)]
fn exact_filename_exists_on_disk(root: &Path, rel_path: &str) -> bool {
    let mut cur = root.to_path_buf();
    for comp in rel_path.split('/') {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            return false;
        };
        let mut matched = false;
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy() == comp {
                cur.push(entry.file_name());
                matched = true;
                break;
            }
        }
        if !matched {
            return false;
        }
    }
    true
}
