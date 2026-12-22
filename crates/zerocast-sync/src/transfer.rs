use std::{
    fs::{File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use zerocast_net::BandwidthGovernor;
use tracing::{debug, info};

use crate::{
    DEFAULT_CHUNK_SIZE, RemoteDropTarget, SyncError, TRANSFER_STREAM_MAGIC, TransferMessage,
    atomic_replace_file,
    chunker::{
        is_symlink_or_reparse, read_chunk_into, validate_path_component,
        verify_manifest_chunks_contiguous,
    },
    hash_file_chunks,
    wire::{recv_sync_frame_with_buf, send_sync_frame_with_buf},
};

#[derive(Debug, Clone)]
pub struct TransferProgress {
    pub transfer_id: String,
    pub file_name: String,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub chunks_sent: usize,
    pub total_chunks: usize,
}

/// Sends a file over a dedicated QUIC bi-stream with chunk-level resume and QoS pacing.
pub async fn send_file_resumable<F>(
    conn: &quinn::Connection,
    file_path: &Path,
    transfer_id: &str,
    governor: &Arc<BandwidthGovernor>,
    on_progress: F,
) -> Result<TransferProgress, SyncError>
where
    F: FnMut(&TransferProgress),
{
    send_file_resumable_at(conn, file_path, transfer_id, None, governor, on_progress).await
}

/// Sends a file over a dedicated QUIC bi-stream, optionally attaching remote drop coordinates.
pub async fn send_file_resumable_at<F>(
    conn: &quinn::Connection,
    file_path: &Path,
    transfer_id: &str,
    drop_target: Option<RemoteDropTarget>,
    governor: &Arc<BandwidthGovernor>,
    mut on_progress: F,
) -> Result<TransferProgress, SyncError>
where
    F: FnMut(&TransferProgress),
{
    let file_name = file_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| SyncError::TransferFailed("invalid file name".into()))?
        .to_string();

    let hash_path = file_path.to_path_buf();
    let hash_name = file_name.clone();
    let manifest = tokio::task::spawn_blocking(move || {
        if hash_path.is_dir() {
            return Err(SyncError::TransferFailed(
                "Không hỗ trợ kéo thả thư mục, hãy chọn tệp.".into(),
            ));
        }
        hash_file_chunks(&hash_path, &hash_name, 1)
    })
    .await
    .map_err(|e| SyncError::TransferFailed(format!("hash task failed: {e}")))??;
    let total_chunks = manifest.chunks.len();
    let total_bytes = manifest.size;

    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;

    send.write_all(&[TRANSFER_STREAM_MAGIC])
        .await
        .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;

    let mut wire_buf = Vec::with_capacity(DEFAULT_CHUNK_SIZE + 256);

    let offer_msg = match drop_target {
        Some(drop_target) => TransferMessage::OfferAtDrop {
            transfer_id: transfer_id.to_string(),
            file_name: file_name.clone(),
            manifest: manifest.clone(),
            drop_target,
        },
        None => TransferMessage::Offer {
            transfer_id: transfer_id.to_string(),
            file_name: file_name.clone(),
            manifest: manifest.clone(),
        },
    };
    send_sync_frame_with_buf(&mut send, &offer_msg, governor, &mut wire_buf).await?;

    let missing_indices = match recv_sync_frame_with_buf::<TransferMessage>(&mut recv, &mut wire_buf).await? {
        TransferMessage::ResumePlan {
            missing_chunk_indices,
            ..
        } => missing_chunk_indices,
        TransferMessage::Error { reason, .. } => return Err(SyncError::TransferFailed(reason)),
        other => {
            return Err(SyncError::TransferFailed(format!(
                "expected ResumePlan, got {other:?}"
            )));
        }
    };

    let mut transferred_bytes = total_bytes;
    for &idx in &missing_indices {
        if let Some(c) = manifest.chunks.get(idx as usize) {
            transferred_bytes = transferred_bytes.saturating_sub(c.len as u64);
        }
    }

    let mut chunks_sent = 0usize;
    let mut progress = TransferProgress {
        transfer_id: transfer_id.to_string(),
        file_name: file_name.clone(),
        transferred_bytes,
        total_bytes,
        chunks_sent,
        total_chunks,
    };
    on_progress(&progress);

    if !missing_indices.is_empty() {
        if missing_indices.len() > manifest.chunks.len()
            || missing_indices
                .iter()
                .any(|&idx| (idx as usize) >= manifest.chunks.len())
        {
            return Err(SyncError::TransferFailed(
                "invalid chunk index list in ResumePlan".into(),
            ));
        }
        let open_path = file_path.to_path_buf();
        let mut file = tokio::task::spawn_blocking(move || File::open(&open_path))
            .await
            .map_err(|e| SyncError::TransferFailed(format!("open task failed: {e}")))??;
        let mut data_buf = Vec::with_capacity(DEFAULT_CHUNK_SIZE);

        for idx in missing_indices {
            let chunk = manifest
                .chunks
                .get(idx as usize)
                .ok_or_else(|| SyncError::TransferFailed(format!("bad chunk index {idx}")))?;
            let offset = chunk.offset;
            let chunk_len = chunk.len;
            let (f, buf) = tokio::task::spawn_blocking(move || {
                let res = read_chunk_into(&mut file, offset, chunk_len, &mut data_buf);
                res.map(|()| (file, data_buf))
            })
            .await
            .map_err(|e| SyncError::TransferFailed(format!("read chunk task failed: {e}")))??;
            file = f;
            data_buf = buf;
            let len = data_buf.len() as u64;

            let chunk_msg = TransferMessage::ChunkData {
                transfer_id: transfer_id.to_string(),
                chunk_index: idx,
                data: data_buf,
            };
            send_sync_frame_with_buf(&mut send, &chunk_msg, governor, &mut wire_buf).await?;
            data_buf = match chunk_msg {
                TransferMessage::ChunkData { data, .. } => data,
                _ => unreachable!(),
            };

            chunks_sent += 1;
            progress.transferred_bytes += len;
            progress.chunks_sent = chunks_sent;
            on_progress(&progress);
        }
    }

    match recv_sync_frame_with_buf::<TransferMessage>(&mut recv, &mut wire_buf).await? {
        TransferMessage::Complete { verified: true, .. } => {
            let _ = send.finish();
            info!(%file_name, chunks_sent, total_chunks, "resumable transfer completed");
            Ok(progress)
        }
        TransferMessage::Complete {
            verified: false, ..
        } => Err(SyncError::IntegrityMismatch(file_name)),
        TransferMessage::Error { reason, .. } => Err(SyncError::TransferFailed(reason)),
        other => Err(SyncError::TransferFailed(format!(
            "expected Complete, got {other:?}"
        ))),
    }
}

/// Receives a resumable file offer, skips already-verified chunks in `.part`, verifies BLAKE3, and swaps atomically.
pub async fn receive_file_resumable(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    dest_dir: &Path,
    governor: &Arc<BandwidthGovernor>,
) -> Result<(PathBuf, usize), SyncError> {
    receive_file_resumable_with_progress(send, recv, dest_dir, governor, |_| {}).await
}

/// Receives a resumable file offer while reporting live [`TransferProgress`] updates.
pub async fn receive_file_resumable_with_progress<F>(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    dest_dir: &Path,
    governor: &Arc<BandwidthGovernor>,
    on_progress: F,
) -> Result<(PathBuf, usize), SyncError>
where
    F: FnMut(&TransferProgress),
{
    let fixed_dir = dest_dir.to_path_buf();
    receive_file_resumable_with_resolver(send, recv, move |_| Ok(fixed_dir), governor, on_progress)
        .await
}

/// Receives a resumable file offer and resolves the destination folder from optional drop coordinates.
pub async fn receive_file_resumable_with_resolver<R, F>(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    resolve_dest_dir: R,
    governor: &Arc<BandwidthGovernor>,
    mut on_progress: F,
) -> Result<(PathBuf, usize), SyncError>
where
    R: FnOnce(Option<RemoteDropTarget>) -> Result<PathBuf, String>,
    F: FnMut(&TransferProgress),
{
    let mut wire_buf = Vec::with_capacity(DEFAULT_CHUNK_SIZE + 256);
    let (transfer_id, file_name, manifest, drop_target) =
        match recv_sync_frame_with_buf::<TransferMessage>(recv, &mut wire_buf).await? {
            TransferMessage::Offer {
                transfer_id,
                file_name,
                manifest,
            } => (transfer_id, file_name, manifest, None),
            TransferMessage::OfferAtDrop {
                transfer_id,
                file_name,
                manifest,
                drop_target,
            } => (transfer_id, file_name, manifest, Some(drop_target)),
            other => {
                return Err(SyncError::TransferFailed(format!(
                    "expected Offer, got {other:?}"
                )));
            }
        };

    let dest_dir = match resolve_dest_dir(drop_target) {
        Ok(dir) => dir,
        Err(reason) => {
            let _ = send_sync_frame_with_buf(
                send,
                &TransferMessage::Error {
                    transfer_id,
                    reason: reason.clone(),
                },
                governor,
                &mut wire_buf,
            )
            .await;
            let _ = send.finish();
            return Err(SyncError::TransferFailed(reason));
        }
    };
    let safe_name = Path::new(&file_name)
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| SyncError::InvalidPath(file_name.clone()))?
        .to_string();
    if !validate_path_component(&safe_name) {
        let _ = send_sync_frame_with_buf(
            send,
            &TransferMessage::Error {
                transfer_id,
                reason: format!("invalid file name {safe_name}"),
            },
            governor,
            &mut wire_buf,
        )
        .await;
        return Err(SyncError::InvalidPath(safe_name));
    }

    if !verify_manifest_chunks_contiguous(&manifest) {
        let _ = send_sync_frame_with_buf(
            send,
            &TransferMessage::Error {
                transfer_id,
                reason: format!("invalid manifest chunk layout for {safe_name}"),
            },
            governor,
            &mut wire_buf,
        )
        .await;
        return Err(SyncError::IntegrityMismatch(safe_name));
    }

    let final_path = dest_dir.join(&safe_name);
    let part_path = dest_dir.join(format!("{safe_name}.zerocast.part"));

    // Prepare directory, verify non-symlink targets, and inspect existing `.part` off the Tokio worker.
    let prep_dest_dir = dest_dir.clone();
    let prep_final = final_path.clone();
    let prep_part = part_path.clone();
    let prep_safe_name = safe_name.clone();
    let prep_manifest = manifest.clone();
    let (mut verified_chunks, missing, mut part_file) = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&prep_dest_dir)?;
        for check_path in [&prep_final, &prep_part] {
            match std::fs::symlink_metadata(check_path) {
                Ok(meta) if is_symlink_or_reparse(&meta) => {
                    return Err(SyncError::InvalidPath(prep_safe_name));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(SyncError::Io(e)),
            }
        }

        let mut verified_chunks = vec![false; prep_manifest.chunks.len()];
        let mut missing = Vec::new();
        if prep_part.exists() {
            let mut pf = OpenOptions::new().read(true).open(&prep_part)?;
            let part_len = pf.metadata()?.len();
            let mut chunk_buf = Vec::with_capacity(DEFAULT_CHUNK_SIZE);
            for chunk in &prep_manifest.chunks {
                let end = chunk.offset.saturating_add(chunk.len as u64);
                if part_len >= end
                    && read_chunk_into(&mut pf, chunk.offset, chunk.len, &mut chunk_buf).is_ok()
                    && *blake3::hash(&chunk_buf).as_bytes() == chunk.blake3_hash
                {
                    verified_chunks[chunk.index as usize] = true;
                    continue;
                }
                missing.push(chunk.index);
            }
        } else {
            missing = prep_manifest.chunks.iter().map(|c| c.index).collect();
        }

        let part_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&prep_part)?;
        if part_file.metadata()?.len() > prep_manifest.size {
            part_file.set_len(prep_manifest.size)?;
        }
        Ok::<_, SyncError>((verified_chunks, missing, part_file))
    })
    .await
    .map_err(|e| SyncError::TransferFailed(format!("prepare task failed: {e}")))??;

    let missing_count = missing.len();
    let mut transferred_bytes = manifest.size;
    for &idx in &missing {
        if let Some(c) = manifest.chunks.get(idx as usize) {
            transferred_bytes = transferred_bytes.saturating_sub(c.len as u64);
        }
    }
    let mut progress = TransferProgress {
        transfer_id: transfer_id.clone(),
        file_name: safe_name.clone(),
        transferred_bytes,
        total_bytes: manifest.size,
        chunks_sent: 0,
        total_chunks: manifest.chunks.len(),
    };
    on_progress(&progress);

    debug!(%safe_name, missing_count, total = manifest.chunks.len(), "sending ResumePlan");

    send_sync_frame_with_buf(
        send,
        &TransferMessage::ResumePlan {
            transfer_id: transfer_id.clone(),
            missing_chunk_indices: missing.clone(),
        },
        governor,
        &mut wire_buf,
    )
    .await?;

    for _ in 0..missing_count {
        match recv_sync_frame_with_buf::<TransferMessage>(recv, &mut wire_buf).await? {
            TransferMessage::ChunkData {
                chunk_index, data, ..
            } => {
                let expected = manifest.chunks.get(chunk_index as usize).ok_or_else(|| {
                    SyncError::TransferFailed(format!("unknown chunk {chunk_index}"))
                })?;
                let expected_len = expected.len as usize;
                let expected_hash = expected.blake3_hash;
                let expected_offset = expected.offset;
                let safe_name_c = safe_name.clone();
                let (pf, written_len) = tokio::task::spawn_blocking(move || {
                    if data.len() != expected_len
                        || *blake3::hash(&data).as_bytes() != expected_hash
                    {
                        return Err(SyncError::IntegrityMismatch(format!(
                            "{safe_name_c} chunk {chunk_index}"
                        )));
                    }
                    part_file.seek(SeekFrom::Start(expected_offset))?;
                    part_file.write_all(&data)?;
                    Ok::<_, SyncError>((part_file, data.len() as u64))
                })
                .await
                .map_err(|e| SyncError::TransferFailed(format!("write chunk task failed: {e}")))??;
                part_file = pf;
                verified_chunks[chunk_index as usize] = true;
                progress.chunks_sent += 1;
                progress.transferred_bytes += written_len;
                on_progress(&progress);
            }
            TransferMessage::Error { reason, .. } => {
                return Err(SyncError::TransferFailed(reason));
            }
            other => {
                return Err(SyncError::TransferFailed(format!(
                    "expected ChunkData, got {other:?}"
                )));
            }
        }
    }

    let actual_size = tokio::task::spawn_blocking(move || {
        part_file.flush()?;
        Ok::<_, SyncError>(part_file.metadata()?.len())
    })
    .await
    .map_err(|e| SyncError::TransferFailed(format!("flush task failed: {e}")))??;

    if actual_size != manifest.size || !verified_chunks.iter().all(|&v| v) {
        let _ = send_sync_frame_with_buf(
            send,
            &TransferMessage::Complete {
                transfer_id,
                verified: false,
            },
            governor,
            &mut wire_buf,
        )
        .await;
        return Err(SyncError::IntegrityMismatch(safe_name));
    }

    let replace_part = part_path.clone();
    let replace_final = final_path.clone();
    tokio::task::spawn_blocking(move || atomic_replace_file(&replace_part, &replace_final))
        .await
        .map_err(|e| SyncError::TransferFailed(format!("replace task failed: {e}")))??;
    send_sync_frame_with_buf(
        send,
        &TransferMessage::Complete {
            transfer_id,
            verified: true,
        },
        governor,
        &mut wire_buf,
    )
    .await?;

    Ok((final_path, missing_count))
}
