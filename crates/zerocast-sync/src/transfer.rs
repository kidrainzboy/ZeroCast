use std::{
    fs::OpenOptions,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use zerocast_net::BandwidthGovernor;
use tracing::{debug, info};

use crate::{
    SyncError, TRANSFER_STREAM_MAGIC, TransferMessage, atomic_replace_file,
    chunker::read_chunk_slice,
    hash_file_chunks,
    wire::{recv_sync_frame, send_sync_frame},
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

    let manifest = hash_file_chunks(file_path, &file_name, 1)?;
    let total_chunks = manifest.chunks.len();
    let total_bytes = manifest.size;

    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;

    send.write_all(&[TRANSFER_STREAM_MAGIC])
        .await
        .map_err(|e| zerocast_net::NetError::QuicTransport(e.to_string()))?;

    send_sync_frame(
        &mut send,
        &TransferMessage::Offer {
            transfer_id: transfer_id.to_string(),
            file_name: file_name.clone(),
            manifest: manifest.clone(),
        },
        governor,
    )
    .await?;

    let missing_indices = match recv_sync_frame::<TransferMessage>(&mut recv).await? {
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

    for idx in missing_indices {
        let chunk = manifest
            .chunks
            .get(idx as usize)
            .ok_or_else(|| SyncError::TransferFailed(format!("bad chunk index {idx}")))?;
        let data = read_chunk_slice(file_path, chunk.offset, chunk.len)?;
        let len = data.len() as u64;

        send_sync_frame(
            &mut send,
            &TransferMessage::ChunkData {
                transfer_id: transfer_id.to_string(),
                chunk_index: idx,
                data,
            },
            governor,
        )
        .await?;

        chunks_sent += 1;
        progress.transferred_bytes += len;
        progress.chunks_sent = chunks_sent;
        on_progress(&progress);
    }

    match recv_sync_frame::<TransferMessage>(&mut recv).await? {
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
    mut on_progress: F,
) -> Result<(PathBuf, usize), SyncError>
where
    F: FnMut(&TransferProgress),
{
    std::fs::create_dir_all(dest_dir)?;

    let (transfer_id, file_name, manifest) = match recv_sync_frame::<TransferMessage>(recv).await? {
        TransferMessage::Offer {
            transfer_id,
            file_name,
            manifest,
        } => (transfer_id, file_name, manifest),
        other => {
            return Err(SyncError::TransferFailed(format!(
                "expected Offer, got {other:?}"
            )));
        }
    };

    let safe_name = Path::new(&file_name)
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| SyncError::InvalidPath(file_name.clone()))?
        .to_string();

    let final_path = dest_dir.join(&safe_name);
    let part_path = dest_dir.join(format!("{safe_name}.zerocast.part"));

    // Inspect any existing .part file to skip already-valid chunks on resume.
    let mut missing = Vec::new();
    if part_path.exists() {
        let mut part_file = OpenOptions::new().read(true).open(&part_path)?;
        let part_len = part_file.metadata()?.len();
        for chunk in &manifest.chunks {
            let end = chunk.offset + chunk.len as u64;
            if part_len >= end {
                let mut buf = vec![0u8; chunk.len as usize];
                part_file.seek(SeekFrom::Start(chunk.offset))?;
                if part_file.read_exact(&mut buf).is_ok()
                    && *blake3::hash(&buf).as_bytes() == chunk.blake3_hash
                {
                    continue;
                }
            }
            missing.push(chunk.index);
        }
    } else {
        missing = manifest.chunks.iter().map(|c| c.index).collect();
    }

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

    send_sync_frame(
        send,
        &TransferMessage::ResumePlan {
            transfer_id: transfer_id.clone(),
            missing_chunk_indices: missing.clone(),
        },
        governor,
    )
    .await?;

    {
        let mut part_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&part_path)?;
        part_file.set_len(manifest.size)?;

        for _ in 0..missing_count {
            match recv_sync_frame::<TransferMessage>(recv).await? {
                TransferMessage::ChunkData {
                    chunk_index, data, ..
                } => {
                    let expected = manifest.chunks.get(chunk_index as usize).ok_or_else(|| {
                        SyncError::TransferFailed(format!("unknown chunk {chunk_index}"))
                    })?;
                    if data.len() != expected.len as usize
                        || *blake3::hash(&data).as_bytes() != expected.blake3_hash
                    {
                        return Err(SyncError::IntegrityMismatch(format!(
                            "{safe_name} chunk {chunk_index}"
                        )));
                    }
                    part_file.seek(SeekFrom::Start(expected.offset))?;
                    part_file.write_all(&data)?;
                    progress.chunks_sent += 1;
                    progress.transferred_bytes += data.len() as u64;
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
        part_file.flush()?;
    }

    let verified_manifest = hash_file_chunks(&part_path, &safe_name, manifest.revision)?;
    if verified_manifest.blake3_root != manifest.blake3_root {
        let _ = send_sync_frame(
            send,
            &TransferMessage::Complete {
                transfer_id,
                verified: false,
            },
            governor,
        )
        .await;
        return Err(SyncError::IntegrityMismatch(safe_name));
    }

    atomic_replace_file(&part_path, &final_path)?;
    send_sync_frame(
        send,
        &TransferMessage::Complete {
            transfer_id,
            verified: true,
        },
        governor,
    )
    .await?;

    Ok((final_path, missing_count))
}
