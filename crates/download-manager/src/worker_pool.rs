use crate::budget_bridge::{BudgetDecision, PhoneBudgetBridge};
use crate::errors::DownloadError;
use crate::integrity::{compute_file_sha256, verify_file_sha256};
use crate::link_selector::{LinkSelection, LinkSelector};
use crate::models::{
    AdapterKind, DownloadRecord, DownloadRuntimeConfig, DownloadStatus, LinkInfo, ManagerEvent,
    PhoneBudgetState,
};
use crate::rate_limiter::SharedTokenBucket;
use crate::repository::{now_rfc3339, DownloadRepository};
use crate::segment_planner::SegmentCoordinator;
use crate::storage::{finalize_part_file, open_part_writer, prepare_part_file, write_part_at};
use crate::transfer::{open_segment_stream, SegmentTransferRequest};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, watch, Mutex, Notify, Semaphore};
use tokio::time::{Duration, Instant};

const BUDGET_SLICE_BYTES: u64 = 512 * 1024;
const PROGRESS_TICK_MS: u64 = 250;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopSignal {
    Run,
    Pause,
    Cancel,
}

/// Supplies live WAN links for scheduling (`WanPathRegistry` in desktop, or mock links in tests).
#[async_trait::async_trait]
pub trait LinkProvider: Send + Sync {
    async fn available_links(&self) -> Vec<LinkInfo>;
}

/// Default direct single-route provider when no multi-WAN registry is attached.
#[derive(Debug, Default)]
pub struct DefaultSingleLinkProvider;

#[async_trait::async_trait]
impl LinkProvider for DefaultSingleLinkProvider {
    async fn available_links(&self) -> Vec<LinkInfo> {
        vec![LinkInfo {
            id: "default-direct".to_string(),
            name: "Default Network".to_string(),
            if_index: 0,
            kind: AdapterKind::Wifi,
            is_phone: false,
            is_up: true,
            estimated_bps: None,
        }]
    }
}

pub struct JobExecutionContext {
    pub record: Arc<Mutex<DownloadRecord>>,
    pub final_url: String,
    pub coordinator: Arc<Mutex<SegmentCoordinator>>,
    pub link_selector: Arc<Mutex<LinkSelector>>,
    pub link_provider: Arc<dyn LinkProvider>,
    pub budget_bridge: PhoneBudgetBridge,
    pub global_limiter: SharedTokenBucket,
    pub job_limiter: SharedTokenBucket,
    pub global_conn_sem: Arc<Semaphore>,
    pub repo: DownloadRepository,
    pub runtime_cfg: DownloadRuntimeConfig,
    pub stop_rx: watch::Receiver<StopSignal>,
    pub event_tx: mpsc::UnboundedSender<ManagerEvent>,
    pub active_wifi_conns: Arc<AtomicUsize>,
    pub active_phone_conns: Arc<AtomicUsize>,
    pub wifi_bytes_accum: Arc<AtomicU64>,
    pub phone_bytes_accum: Arc<AtomicU64>,
    pub live_wifi_bps: Arc<AtomicU64>,
    pub live_phone_bps: Arc<AtomicU64>,
}

type TerminalOverride = (DownloadStatus, Option<String>, Option<String>);

struct SharedFatalState {
    fatal: Mutex<Option<DownloadError>>,
    terminal_override: Mutex<Option<TerminalOverride>>,
    work_notify: Notify,
}

impl SharedFatalState {
    fn new() -> Self {
        Self {
            fatal: Mutex::new(None),
            terminal_override: Mutex::new(None),
            work_notify: Notify::new(),
        }
    }
}

/// Executes a download job concurrently across multiple links with work-stealing,
/// exponential backoff retries, failover, atomic phone budget protection, and SHA-256 verification.
pub async fn run_download_job(ctx: Arc<JobExecutionContext>) -> DownloadStatus {
    let initial = { ctx.record.lock().await.clone() };
    let part_path = PathBuf::from(&initial.part_path);
    let dest_path = PathBuf::from(&initial.dest_path);

    if let Err(e) = prepare_part_file(&part_path, initial.total_bytes).await {
        return fail_job(&ctx, e).await;
    }

    let links_now = ctx.link_provider.available_links().await;
    let link_count = links_now.iter().filter(|l| l.is_up).count().max(1);
    let max_workers = if initial.range_supported {
        let desired = link_count.saturating_mul(initial.max_connections_per_link.max(1));
        desired.min(ctx.global_conn_sem.available_permits().max(desired).min(16))
    } else {
        1
    };

    {
        let mut r = ctx.record.lock().await;
        r.status = DownloadStatus::Downloading;
        if r.started_at.is_none() {
            r.started_at = Some(now_rfc3339());
        }
        r.error_code = None;
        r.error_message = None;
        r.updated_at = now_rfc3339();
        let segs = ctx.coordinator.lock().await.snapshot_records();
        let _ = ctx.repo.update_download_progress_and_segments(&r, &segs).await;
        let _ = ctx.event_tx.send(ManagerEvent::Status {
            download_id: r.id.clone(),
            status: DownloadStatus::Downloading,
            error_code: None,
            error_message: None,
        });
    }

    let shared = Arc::new(SharedFatalState::new());
    let (worker_done_tx, worker_done_rx) = watch::channel(false);

    // Spawn periodic sampler / progress reporter (4 Hz live updates, 1 Hz SQLite speed sample).
    let monitor_ctx = Arc::clone(&ctx);
    let monitor_done = worker_done_rx.clone();
    let monitor_handle = tokio::spawn(async move {
        monitor_progress_loop(monitor_ctx, monitor_done).await;
    });

    let mut handles = Vec::with_capacity(max_workers);
    for worker_idx in 0..max_workers {
        let w_ctx = Arc::clone(&ctx);
        let w_shared = Arc::clone(&shared);
        let w_part = part_path.clone();
        handles.push(tokio::spawn(async move {
            worker_loop(worker_idx, w_ctx, w_shared, w_part).await;
        }));
    }

    for h in handles {
        let _ = h.await;
    }
    let _ = worker_done_tx.send(true);
    let _ = monitor_handle.await;

    // Inspect stop signal or fatal outcome cleanly.
    let signal = *ctx.stop_rx.borrow();
    if signal == StopSignal::Pause {
        return settle_non_terminal(&ctx, DownloadStatus::Paused, None, None).await;
    }
    if signal == StopSignal::Cancel {
        return settle_non_terminal(&ctx, DownloadStatus::Cancelled, None, None).await;
    }

    if let Some((st, code, msg)) = shared.terminal_override.lock().await.take() {
        return settle_non_terminal(&ctx, st, code, msg).await;
    }

    if let Some(err) = shared.fatal.lock().await.take() {
        return fail_job(&ctx, err).await;
    }

    let all_done = ctx.coordinator.lock().await.all_completed();
    if !all_done {
        return fail_job(
            &ctx,
            DownloadError::Network("transfer ended before all segments completed".into()),
        )
        .await;
    }

    // Verification & atomic finalization before marking completed.
    {
        let mut r = ctx.record.lock().await;
        r.status = DownloadStatus::Verifying;
        r.speed_bps = 0.0;
        r.wifi_bps = 0.0;
        r.phone_bps = 0.0;
        r.active_wifi_connections = 0;
        r.active_phone_connections = 0;
        r.updated_at = now_rfc3339();
        let _ = ctx.event_tx.send(ManagerEvent::Status {
            download_id: r.id.clone(),
            status: DownloadStatus::Verifying,
            error_code: None,
            error_message: None,
        });
    }

    let expected_sha = { ctx.record.lock().await.expected_sha256.clone() };
    let actual_sha = if let Some(ref expected) = expected_sha {
        match verify_file_sha256(&part_path, expected).await {
            Ok(hex) => hex,
            Err(e) => return fail_job(&ctx, e).await,
        }
    } else {
        match compute_file_sha256(&part_path).await {
            Ok(hex) => hex,
            Err(e) => return fail_job(&ctx, e).await,
        }
    };

    let expected_total = { ctx.record.lock().await.total_bytes };
    if let Err(e) = finalize_part_file(&part_path, &dest_path, expected_total).await {
        return fail_job(&ctx, e).await;
    }

    let mut r = ctx.record.lock().await;
    let total_downloaded = ctx.coordinator.lock().await.total_downloaded_bytes();
    r.downloaded_bytes = total_downloaded;
    if r.total_bytes.is_none() {
        r.total_bytes = Some(total_downloaded);
    }
    r.wifi_bytes = ctx.wifi_bytes_accum.load(Ordering::Acquire);
    r.phone_bytes = ctx.phone_bytes_accum.load(Ordering::Acquire);
    r.verified_sha256 = Some(actual_sha);
    r.status = DownloadStatus::Completed;
    r.speed_bps = 0.0;
    r.wifi_bps = 0.0;
    r.phone_bps = 0.0;
    r.eta_seconds = Some(0.0);
    r.progress_pct = 100.0;
    let (seg_total, seg_comp) = ctx.coordinator.lock().await.counts();
    r.segments_total = seg_total;
    r.segments_completed = seg_comp;
    let now = now_rfc3339();
    r.completed_at = Some(now.clone());
    r.updated_at = now;

    let segs = ctx.coordinator.lock().await.snapshot_records();
    let _ = ctx.repo.update_download_progress_and_segments(&r, &segs).await;
    let _ = ctx
        .repo
        .append_event(
            &r.id,
            "completed",
            "Download completed and verified successfully",
            None,
        )
        .await;
    let _ = ctx.event_tx.send(ManagerEvent::Completed {
        download: r.clone(),
    });
    DownloadStatus::Completed
}

async fn worker_loop(
    _worker_idx: usize,
    ctx: Arc<JobExecutionContext>,
    shared: Arc<SharedFatalState>,
    part_path: PathBuf,
) {
    let mut stop_rx = ctx.stop_rx.clone();
    let mut file_opt: Option<tokio::fs::File> = None;
    let mut waiting_adapter_warned = false;

    loop {
        if *stop_rx.borrow() != StopSignal::Run || shared.fatal.lock().await.is_some() {
            break;
        }
        if shared.terminal_override.lock().await.is_some() {
            break;
        }

        // Check completion quickly before acquiring a link.
        if ctx.coordinator.lock().await.all_completed() {
            break;
        }

        let (policy, max_per_link, expected_etag, expected_lm, range_supported, dl_id) = {
            let r = ctx.record.lock().await;
            (
                r.link_policy,
                r.max_connections_per_link,
                r.etag.clone(),
                r.last_modified.clone(),
                r.range_supported,
                r.id.clone(),
            )
        };

        let links = ctx.link_provider.available_links().await;
        let budget_snap = ctx.budget_bridge.snapshot().await;
        let selection = {
            let mut sel = ctx.link_selector.lock().await;
            sel.select_next(&links, policy, budget_snap.blocked_100, max_per_link)
        };

        let link = match selection {
            LinkSelection::Selected(l) => {
                if waiting_adapter_warned {
                    waiting_adapter_warned = false;
                    set_status_live(&ctx, DownloadStatus::Downloading, None, None).await;
                    let _ = ctx.event_tx.send(ManagerEvent::AdapterChanged {
                        download_id: dl_id.clone(),
                        adapter: l.name.clone(),
                        active_links: links.iter().filter(|x| x.is_up).count(),
                    });
                }
                l
            }
            LinkSelection::BudgetBlockedPhoneOnly => {
                *shared.terminal_override.lock().await = Some((
                    DownloadStatus::WaitingForBudget,
                    Some("budget_exhausted".into()),
                    Some("Phone data limit reached (100%); paused to protect your mobile allowance.".into()),
                ));
                let _ = ctx.event_tx.send(ManagerEvent::BudgetWarning {
                    download_id: Some(dl_id),
                    budget: budget_snap,
                    blocked: true,
                });
                shared.work_notify.notify_waiters();
                break;
            }
            LinkSelection::SavePhoneDataBlocked => {
                *shared.terminal_override.lock().await = Some((
                    DownloadStatus::WaitingForNetwork,
                    Some("save_phone_data_blocked".into()),
                    Some("Save Phone Data mode paused transfer because no Wi-Fi/Ethernet link is online.".into()),
                ));
                shared.work_notify.notify_waiters();
                break;
            }
            LinkSelection::NoHealthyLinks => {
                if !waiting_adapter_warned {
                    waiting_adapter_warned = true;
                    set_status_live(
                        &ctx,
                        DownloadStatus::WaitingForNetwork,
                        Some("waiting_for_network".into()),
                        Some("Waiting for an online network connection...".into()),
                    )
                    .await;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
                    _ = stop_rx.changed() => continue,
                }
            }
        };

        // Acquire next segment or steal work from a slower active worker.
        let lease = {
            let now = now_rfc3339();
            ctx.coordinator
                .lock()
                .await
                .acquire_next_or_steal(&link.id, &now)
        };

        let Some(lease) = lease else {
            if ctx.coordinator.lock().await.all_completed() {
                break;
            }
            tokio::select! {
                _ = shared.work_notify.notified() => continue,
                _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
                _ = stop_rx.changed() => continue,
            }
        };

        // Acquire bounded global connection semaphore.
        let permit = tokio::select! {
            p = ctx.global_conn_sem.clone().acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => break,
            },
            _ = stop_rx.changed() => {
                ctx.coordinator.lock().await.release_for_retry(lease.segment_index, false, None, &now_rfc3339());
                shared.work_notify.notify_waiters();
                break;
            }
        };

        // Track active workers per link & adapter class.
        {
            ctx.link_selector.lock().await.worker_started(&link.id);
        }
        if link.is_phone {
            ctx.active_phone_conns.fetch_add(1, Ordering::AcqRel);
        } else {
            ctx.active_wifi_conns.fetch_add(1, Ordering::AcqRel);
        }

        if file_opt.is_none() {
            match open_part_writer(&part_path).await {
                Ok(f) => file_opt = Some(f),
                Err(e) => {
                    release_worker_counts(&ctx, &link);
                    drop(permit);
                    *shared.fatal.lock().await = Some(e);
                    shared.work_notify.notify_waiters();
                    break;
                }
            }
        }
        let file = file_opt.as_mut().expect("opened above");

        let seg_outcome = execute_segment_lease(
            &ctx,
            &shared,
            &link,
            &lease,
            range_supported,
            expected_etag.clone(),
            expected_lm.clone(),
            file,
            &mut stop_rx,
        )
        .await;

        release_worker_counts(&ctx, &link);
        drop(permit);

        match seg_outcome {
            LeaseOutcome::Completed => {
                shared.work_notify.notify_waiters();
            }
            LeaseOutcome::PausedOrCancelled => {
                ctx.coordinator.lock().await.release_for_retry(
                    lease.segment_index,
                    false,
                    None,
                    &now_rfc3339(),
                );
                shared.work_notify.notify_waiters();
                break;
            }
            LeaseOutcome::BudgetExhausted(b_state) => {
                ctx.coordinator.lock().await.release_for_retry(
                    lease.segment_index,
                    false,
                    Some("Phone data budget reached".into()),
                    &now_rfc3339(),
                );
                let _ = ctx.event_tx.send(ManagerEvent::BudgetWarning {
                    download_id: Some(dl_id.clone()),
                    budget: b_state.clone(),
                    blocked: true,
                });
                shared.work_notify.notify_waiters();
                if b_state.blocked_100 {
                    // Check if any non-phone link exists; if none, stop cleanly with WaitingForBudget.
                    let cur_links = ctx.link_provider.available_links().await;
                    if !cur_links.iter().any(|l| l.is_up && !l.is_phone) {
                        *shared.terminal_override.lock().await = Some((
                            DownloadStatus::WaitingForBudget,
                            Some("budget_exhausted".into()),
                            Some("Phone data limit reached (100%); paused to protect your mobile allowance.".into()),
                        ));
                        break;
                    }
                } else {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
            LeaseOutcome::RetryableError { err, retry_after } => {
                let err_msg = err.to_string();
                let mut coord = ctx.coordinator.lock().await;
                let retries_now = coord
                    .segments
                    .iter()
                    .find(|s| s.segment_index == lease.segment_index)
                    .map(|s| s.retry_count)
                    .unwrap_or(0);
                if retries_now >= ctx.runtime_cfg.max_retries_per_segment {
                    coord.release_as_failed(lease.segment_index, err_msg.clone(), &now_rfc3339());
                    drop(coord);
                    *shared.fatal.lock().await = Some(err);
                    shared.work_notify.notify_waiters();
                    break;
                }
                coord.release_for_retry(
                    lease.segment_index,
                    true,
                    Some(err_msg),
                    &now_rfc3339(),
                );
                drop(coord);
                ctx.link_selector
                    .lock()
                    .await
                    .mark_failure(&link.id, Duration::from_secs(2));
                shared.work_notify.notify_waiters();

                let delay = retry_after.unwrap_or_else(|| {
                    let base_ms = 250u64.saturating_mul(1u64 << retries_now.min(5));
                    Duration::from_millis(base_ms.min(8_000))
                });
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = stop_rx.changed() => break,
                }
            }
            LeaseOutcome::PermanentError(err) => {
                ctx.coordinator.lock().await.release_as_failed(
                    lease.segment_index,
                    err.to_string(),
                    &now_rfc3339(),
                );
                *shared.fatal.lock().await = Some(err);
                shared.work_notify.notify_waiters();
                break;
            }
        }
    }
}

enum LeaseOutcome {
    Completed,
    PausedOrCancelled,
    BudgetExhausted(PhoneBudgetState),
    RetryableError {
        err: DownloadError,
        retry_after: Option<Duration>,
    },
    PermanentError(DownloadError),
}

#[allow(clippy::too_many_arguments)]
async fn execute_segment_lease(
    ctx: &Arc<JobExecutionContext>,
    shared: &Arc<SharedFatalState>,
    link: &LinkInfo,
    lease: &crate::segment_planner::SegmentLease,
    range_supported: bool,
    expected_etag: Option<String>,
    expected_last_modified: Option<String>,
    file: &mut tokio::fs::File,
    stop_rx: &mut watch::Receiver<StopSignal>,
) -> LeaseOutcome {
    let seg_len_hint = lease
        .end_byte
        .map(|e| e.saturating_sub(lease.resume_offset).saturating_add(1))
        .unwrap_or(4 * 1024 * 1024);

    let req = SegmentTransferRequest {
        url: ctx.final_url.clone(),
        resume_offset: lease.resume_offset,
        end_byte: lease.end_byte,
        range_supported,
        expected_etag,
        expected_last_modified,
        workload_hint_bytes: seg_len_hint,
        interface_index: if link.if_index > 0 {
            Some(link.if_index)
        } else {
            None
        },
        proxy_addr: ctx.runtime_cfg.proxy_addr,
        connect_timeout: Duration::from_secs(10),
        stall_timeout: Duration::from_secs(20),
    };

    let (_hdrs, mut stream, retry_after) = tokio::select! {
        res = open_segment_stream(&req) => match res {
            Ok(ok) => ok,
            Err(e) => {
                if e.is_permanent() {
                    return LeaseOutcome::PermanentError(e);
                }
                return LeaseOutcome::RetryableError {
                    err: e,
                    retry_after: None,
                };
            }
        },
        _ = stop_rx.changed() => {
            return LeaseOutcome::PausedOrCancelled;
        }
    };

    let mut offset = lease.resume_offset;
    let mut current_res: Option<crate::budget_bridge::BudgetReservation> = None;
    let mut res_remaining: u64 = 0;

    loop {
        if *stop_rx.borrow() != StopSignal::Run || shared.fatal.lock().await.is_some() {
            if let Some(res) = current_res.take() {
                ctx.budget_bridge.release(res).await;
            }
            return LeaseOutcome::PausedOrCancelled;
        }

        // Reserve an initial mobile budget slice before reading next chunk if none active.
        if link.is_phone && res_remaining == 0 {
            if let Some(prev) = current_res.take() {
                ctx.budget_bridge.release(prev).await;
            }
            match ctx
                .budget_bridge
                .try_reserve(true, BUDGET_SLICE_BYTES)
                .await
            {
                BudgetDecision::Allowed(res) => {
                    res_remaining = res.bytes;
                    current_res = Some(res);
                }
                BudgetDecision::Exhausted(b_state) => {
                    return LeaseOutcome::BudgetExhausted(b_state);
                }
            }
        }

        let chunk_res = tokio::select! {
            c = stream.next_chunk(Duration::from_secs(20)) => c,
            _ = stop_rx.changed() => {
                if let Some(res) = current_res.take() {
                    ctx.budget_bridge.release(res).await;
                }
                return LeaseOutcome::PausedOrCancelled;
            }
        };

        match chunk_res {
            Ok(None) => {
                if let Some(res) = current_res.take() {
                    ctx.budget_bridge.release(res).await;
                }
                let now = now_rfc3339();
                let mut coord = ctx.coordinator.lock().await;
                if !range_supported && lease.end_byte.is_none() {
                    coord.mark_eof_completed(lease.segment_index, &now);
                    return LeaseOutcome::Completed;
                }
                let done = coord
                    .segments
                    .iter()
                    .find(|s| s.segment_index == lease.segment_index)
                    .map(|s| s.is_finished())
                    .unwrap_or(false);
                if done {
                    return LeaseOutcome::Completed;
                }
                return LeaseOutcome::RetryableError {
                    err: DownloadError::Network("upstream closed connection before segment end".into()),
                    retry_after,
                };
            }
            Ok(Some(chunk)) => {
                if chunk.is_empty() {
                    continue;
                }
                // Apply shared rate limits before writing, aborting immediately on Pause/Cancel.
                tokio::select! {
                    _ = async {
                        ctx.global_limiter.acquire(chunk.len()).await;
                        ctx.job_limiter.acquire(chunk.len()).await;
                    } => {}
                    _ = stop_rx.changed() => {
                        if let Some(res) = current_res.take() {
                            ctx.budget_bridge.release(res).await;
                        }
                        return LeaseOutcome::PausedOrCancelled;
                    }
                }

                // Drain every byte of `chunk` sequentially without dropping un-reserved tails.
                let mut chunk_pos = 0usize;
                while chunk_pos < chunk.len() {
                    if *stop_rx.borrow() != StopSignal::Run || shared.fatal.lock().await.is_some() {
                        if let Some(res) = current_res.take() {
                            ctx.budget_bridge.release(res).await;
                        }
                        return LeaseOutcome::PausedOrCancelled;
                    }

                    if link.is_phone && res_remaining == 0 {
                        if let Some(prev) = current_res.take() {
                            ctx.budget_bridge.release(prev).await;
                        }
                        match ctx
                            .budget_bridge
                            .try_reserve(true, BUDGET_SLICE_BYTES)
                            .await
                        {
                            BudgetDecision::Allowed(res) => {
                                res_remaining = res.bytes;
                                current_res = Some(res);
                            }
                            BudgetDecision::Exhausted(b_state) => {
                                return LeaseOutcome::BudgetExhausted(b_state);
                            }
                        }
                    }

                    let unread = chunk.len() - chunk_pos;
                    let step_req = if link.is_phone {
                        (unread as u64).min(res_remaining) as usize
                    } else {
                        unread
                    };

                    let now = now_rfc3339();
                    let (accepted, seg_done) = ctx.coordinator.lock().await.claim_write_slice(
                        lease.segment_index,
                        offset,
                        step_req,
                        &now,
                    );

                    if accepted > 0 {
                        if let Err(e) = write_part_at(
                            file,
                            offset,
                            &chunk[chunk_pos..chunk_pos + accepted],
                        )
                        .await
                        {
                            if let Some(res) = current_res.take() {
                                ctx.budget_bridge.release(res).await;
                            }
                            return LeaseOutcome::PermanentError(e);
                        }
                        offset = offset.saturating_add(accepted as u64);
                        chunk_pos += accepted;

                        if link.is_phone {
                            ctx.phone_bytes_accum
                                .fetch_add(accepted as u64, Ordering::AcqRel);
                            if let Some(res) = current_res.take() {
                                let used_slice = accepted as u64;
                                let consumed_res = crate::budget_bridge::BudgetReservation {
                                    bytes: res.bytes.min(used_slice),
                                    is_phone: true,
                                };
                                let leftover = res.bytes.saturating_sub(used_slice);
                                let (b_state, warn_crossed, blocked_crossed) =
                                    ctx.budget_bridge.commit_actual(consumed_res, used_slice).await;
                                if leftover > 0 && !blocked_crossed {
                                    current_res = Some(crate::budget_bridge::BudgetReservation {
                                        bytes: leftover,
                                        is_phone: true,
                                    });
                                    res_remaining = leftover;
                                } else {
                                    res_remaining = 0;
                                }
                                if warn_crossed || blocked_crossed {
                                    let dl_id = { ctx.record.lock().await.id.clone() };
                                    let _ = ctx.event_tx.send(ManagerEvent::BudgetWarning {
                                        download_id: Some(dl_id),
                                        budget: b_state,
                                        blocked: blocked_crossed,
                                    });
                                }
                            }
                        } else {
                            ctx.wifi_bytes_accum
                                .fetch_add(accepted as u64, Ordering::AcqRel);
                        }
                    }

                    if seg_done {
                        if let Some(res) = current_res.take() {
                            ctx.budget_bridge.release(res).await;
                        }
                        return LeaseOutcome::Completed;
                    }

                    if accepted == 0 {
                        // Work-stealing or boundary mismatch truncated our lease cleanly.
                        if let Some(res) = current_res.take() {
                            ctx.budget_bridge.release(res).await;
                        }
                        return LeaseOutcome::Completed;
                    }
                }
            }
            Err(e) => {
                if let Some(res) = current_res.take() {
                    ctx.budget_bridge.release(res).await;
                }
                if e.is_permanent() {
                    return LeaseOutcome::PermanentError(e);
                }
                return LeaseOutcome::RetryableError {
                    err: e,
                    retry_after,
                };
            }
        }
    }
}

fn release_worker_counts(ctx: &Arc<JobExecutionContext>, link: &LinkInfo) {
    if link.is_phone {
        ctx.active_phone_conns.fetch_sub(1, Ordering::AcqRel);
    } else {
        ctx.active_wifi_conns.fetch_sub(1, Ordering::AcqRel);
    }
    let ctx_sel = Arc::clone(&ctx.link_selector);
    let id = link.id.clone();
    tokio::spawn(async move {
        ctx_sel.lock().await.worker_finished(&id);
    });
}

async fn monitor_progress_loop(
    ctx: Arc<JobExecutionContext>,
    mut done_rx: watch::Receiver<bool>,
) {
    let mut prev_wifi = ctx.wifi_bytes_accum.load(Ordering::Acquire);
    let mut prev_phone = ctx.phone_bytes_accum.load(Ordering::Acquire);
    let mut last_tick = Instant::now();
    let mut sample_tick_count: u64 = 0;

    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(PROGRESS_TICK_MS)) => {}
            _ = done_rx.changed() => {
                if *done_rx.borrow() {
                    break;
                }
            }
        }

        let now = Instant::now();
        let dt = now.saturating_duration_since(last_tick).as_secs_f64().max(0.05);
        last_tick = now;

        let cur_wifi = ctx.wifi_bytes_accum.load(Ordering::Acquire);
        let cur_phone = ctx.phone_bytes_accum.load(Ordering::Acquire);
        let dw = cur_wifi.saturating_sub(prev_wifi);
        let dp = cur_phone.saturating_sub(prev_phone);
        prev_wifi = cur_wifi;
        prev_phone = cur_phone;

        let inst_wifi_bps = ((dw as f64) * 8.0) / dt;
        let inst_phone_bps = ((dp as f64) * 8.0) / dt;
        ctx.live_wifi_bps.store(inst_wifi_bps as u64, Ordering::Release);
        ctx.live_phone_bps.store(inst_phone_bps as u64, Ordering::Release);

        let (total_downloaded, segs_snap, seg_total, seg_comp) = {
            let coord = ctx.coordinator.lock().await;
            let dl = coord.total_downloaded_bytes();
            let (st, sc) = coord.counts();
            (dl, coord.snapshot_records(), st, sc)
        };

        let mut rec = ctx.record.lock().await;
        // Exponential smoothing for responsive, jitter-free UI readouts.
        let inst_total = inst_wifi_bps + inst_phone_bps;
        rec.speed_bps = if rec.speed_bps <= 1.0 {
            inst_total
        } else {
            rec.speed_bps * 0.55 + inst_total * 0.45
        };
        rec.wifi_bps = if rec.wifi_bps <= 1.0 {
            inst_wifi_bps
        } else {
            rec.wifi_bps * 0.55 + inst_wifi_bps * 0.45
        };
        rec.phone_bps = if rec.phone_bps <= 1.0 {
            inst_phone_bps
        } else {
            rec.phone_bps * 0.55 + inst_phone_bps * 0.45
        };
        rec.downloaded_bytes = total_downloaded;
        rec.wifi_bytes = cur_wifi;
        rec.phone_bytes = cur_phone;
        rec.active_wifi_connections = ctx.active_wifi_conns.load(Ordering::Acquire);
        rec.active_phone_connections = ctx.active_phone_conns.load(Ordering::Acquire);
        rec.segments_total = seg_total;
        rec.segments_completed = seg_comp;
        rec.progress_pct = match rec.total_bytes {
            Some(t) if t > 0 => ((total_downloaded as f64 / t as f64) * 100.0).clamp(0.0, 100.0),
            _ => 0.0,
        };
        rec.eta_seconds = match rec.total_bytes {
            Some(t) if t > total_downloaded && rec.speed_bps > 1.0 => {
                Some(((t - total_downloaded) as f64 * 8.0) / rec.speed_bps)
            }
            _ => None,
        };
        rec.updated_at = now_rfc3339();

        let _ = ctx.event_tx.send(ManagerEvent::Progress {
            download: rec.clone(),
        });

        sample_tick_count += 1;
        if sample_tick_count.is_multiple_of(4) {
            let _ = ctx.repo.update_download_progress_and_segments(&rec, &segs_snap).await;
            let _ = ctx
                .repo
                .record_speed_sample(&rec.id, rec.speed_bps, rec.wifi_bps, rec.phone_bps)
                .await;
        }
    }
}

async fn set_status_live(
    ctx: &Arc<JobExecutionContext>,
    status: DownloadStatus,
    code: Option<String>,
    msg: Option<String>,
) {
    let mut rec = ctx.record.lock().await;
    rec.status = status;
    rec.error_code = code.clone();
    rec.error_message = msg.clone();
    rec.updated_at = now_rfc3339();
    let _ = ctx.event_tx.send(ManagerEvent::Status {
        download_id: rec.id.clone(),
        status,
        error_code: code,
        error_message: msg,
    });
}

async fn settle_non_terminal(
    ctx: &Arc<JobExecutionContext>,
    status: DownloadStatus,
    code: Option<String>,
    msg: Option<String>,
) -> DownloadStatus {
    let total_downloaded = ctx.coordinator.lock().await.total_downloaded_bytes();
    let segs = ctx.coordinator.lock().await.snapshot_records();
    let mut rec = ctx.record.lock().await;
    rec.status = status;
    rec.downloaded_bytes = total_downloaded;
    rec.wifi_bytes = ctx.wifi_bytes_accum.load(Ordering::Acquire);
    rec.phone_bytes = ctx.phone_bytes_accum.load(Ordering::Acquire);
    rec.speed_bps = 0.0;
    rec.wifi_bps = 0.0;
    rec.phone_bps = 0.0;
    rec.active_wifi_connections = 0;
    rec.active_phone_connections = 0;
    rec.eta_seconds = None;
    rec.error_code = code.clone();
    rec.error_message = msg.clone();
    rec.updated_at = now_rfc3339();
    let (st, sc) = ctx.coordinator.lock().await.counts();
    rec.segments_total = st;
    rec.segments_completed = sc;
    let _ = ctx.repo.update_download_progress_and_segments(&rec, &segs).await;
    let _ = ctx.event_tx.send(ManagerEvent::Status {
        download_id: rec.id.clone(),
        status,
        error_code: code,
        error_message: msg,
    });
    status
}

async fn fail_job(ctx: &Arc<JobExecutionContext>, err: DownloadError) -> DownloadStatus {
    let total_downloaded = ctx.coordinator.lock().await.total_downloaded_bytes();
    let segs = ctx.coordinator.lock().await.snapshot_records();
    let mut rec = ctx.record.lock().await;
    rec.status = DownloadStatus::Failed;
    rec.downloaded_bytes = total_downloaded;
    rec.wifi_bytes = ctx.wifi_bytes_accum.load(Ordering::Acquire);
    rec.phone_bytes = ctx.phone_bytes_accum.load(Ordering::Acquire);
    rec.speed_bps = 0.0;
    rec.wifi_bps = 0.0;
    rec.phone_bps = 0.0;
    rec.active_wifi_connections = 0;
    rec.active_phone_connections = 0;
    rec.eta_seconds = None;
    rec.error_code = Some(err.code().to_string());
    rec.error_message = Some(err.to_string());
    rec.updated_at = now_rfc3339();
    let (st, sc) = ctx.coordinator.lock().await.counts();
    rec.segments_total = st;
    rec.segments_completed = sc;
    let _ = ctx.repo.update_download_progress_and_segments(&rec, &segs).await;
    let _ = ctx
        .repo
        .append_event(&rec.id, "failed", &err.to_string(), None)
        .await;
    let _ = ctx.event_tx.send(ManagerEvent::Failed {
        download: rec.clone(),
    });
    DownloadStatus::Failed
}
