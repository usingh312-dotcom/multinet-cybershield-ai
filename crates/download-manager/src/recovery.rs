use crate::errors::DownloadResult;
use crate::models::{DownloadStatus, SegmentState};
use crate::repository::{now_rfc3339, DownloadRepository};
use std::path::Path;

/// Recovers interrupted downloads persisted before an unclean exit.
/// - Resets stale `active` segments back to `pending` preserving `downloaded_bytes`.
/// - Verifies `.part` exists; if missing when progress was > 0, resets offsets to 0 cleanly.
/// - Moves interrupted `downloading`/`probing`/`verifying` jobs into `paused` (safe resume),
///   keeping `queued` jobs ready for automatic queue dispatch.
pub async fn recover_interrupted_downloads(repo: &DownloadRepository) -> DownloadResult<Vec<String>> {
    let all = repo.list_downloads(None).await?;
    let mut recovered_ids = Vec::new();
    let now = now_rfc3339();

    for mut dl in all {
        if !matches!(
            dl.status,
            DownloadStatus::Probing
                | DownloadStatus::Downloading
                | DownloadStatus::Verifying
                | DownloadStatus::Queued
        ) {
            continue;
        }

        let mut segs = repo.list_segments(&dl.id).await?;
        let part_exists = Path::new(&dl.part_path).exists();
        let mut reset_offsets = false;

        if !part_exists && dl.downloaded_bytes > 0 {
            reset_offsets = true;
            dl.downloaded_bytes = 0;
            dl.wifi_bytes = 0;
            dl.phone_bytes = 0;
        } else if part_exists {
            if let Ok(meta) = tokio::fs::metadata(&dl.part_path).await {
                if let Some(total) = dl.total_bytes {
                    if meta.len() == 0 && total > 0 && dl.downloaded_bytes > 0 {
                        reset_offsets = true;
                        dl.downloaded_bytes = 0;
                    }
                }
            }
        }

        for seg in &mut segs {
            if reset_offsets || (!dl.range_supported && seg.state != SegmentState::Completed) {
                seg.downloaded_bytes = 0;
                seg.state = SegmentState::Pending;
                seg.updated_at = now.clone();
            } else if seg.state == SegmentState::Active {
                seg.state = SegmentState::Pending;
                seg.updated_at = now.clone();
            }
        }

        let recomputed_downloaded: u64 = segs.iter().map(|s| s.downloaded_bytes).sum();
        dl.downloaded_bytes = recomputed_downloaded;
        dl.speed_bps = 0.0;
        dl.eta_seconds = None;
        dl.updated_at = now.clone();

        if dl.status != DownloadStatus::Queued {
            dl.status = DownloadStatus::Paused;
            dl.error_code = None;
            dl.error_message = Some("Recovered interrupted transfer cleanly; click Resume to continue.".into());
        }

        repo.update_download_progress_and_segments(&dl, &segs).await?;
        let _ = repo
            .append_event(
                &dl.id,
                "recovered",
                "Recovered download state on startup without corrupting .part storage",
                None,
            )
            .await;
        recovered_ids.push(dl.id.clone());
    }

    Ok(recovered_ids)
}
