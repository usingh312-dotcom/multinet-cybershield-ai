use crate::budget_bridge::PhoneBudgetBridge;
use crate::errors::{DownloadError, DownloadResult};
use crate::filename::{
    extract_extension, redact_url_for_log, resolve_unique_destination,
    sanitize_filename, validate_destination_dir,
};
use crate::integrity::{compute_file_sha256, normalize_sha256};
use crate::link_selector::LinkSelector;
use crate::models::{
    AddDownloadRequest, DownloadDetail, DownloadListFilter, DownloadRecord,
    DownloadRuntimeConfig, DownloadSettingsDto, DownloadStatus, DownloadSummary,
    IntegrityVerificationResult, LinkPolicy, ManagerEvent, ProbeResult,
    UpdateDownloadSettingsRequest, DEFAULT_SEGMENT_SIZE_BYTES, MAX_CONNECTIONS_PER_LINK,
    ONE_GIB_BYTES,
};
use crate::probe::{probe_download_url, ProbeOptions};
use crate::rate_limiter::SharedTokenBucket;
use crate::recovery::recover_interrupted_downloads;
use crate::repository::{now_rfc3339, DownloadRepository};
use crate::segment_planner::{clamp_segment_size, SegmentCoordinator};
use crate::storage::remove_part_if_exists;
use crate::worker_pool::{
    run_download_job, DefaultSingleLinkProvider, JobExecutionContext, LinkProvider, StopSignal,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, watch, Mutex, Semaphore};
use uuid::Uuid;

struct ActiveJobEntry {
    stop_tx: watch::Sender<StopSignal>,
    record: Arc<Mutex<DownloadRecord>>,
    job_limiter: SharedTokenBucket,
}

struct ManagerInner {
    repo: DownloadRepository,
    runtime_cfg: Mutex<DownloadRuntimeConfig>,
    settings: Mutex<DownloadSettingsDto>,
    active_jobs: Mutex<HashMap<String, ActiveJobEntry>>,
    runtime_urls: Mutex<HashMap<String, String>>,
    global_limiter: SharedTokenBucket,
    global_conn_sem: Mutex<Arc<Semaphore>>,
    budget_bridge: PhoneBudgetBridge,
    link_provider: Arc<dyn LinkProvider>,
    broadcast_tx: broadcast::Sender<ManagerEvent>,
    job_event_tx: mpsc::UnboundedSender<ManagerEvent>,
    queue_wake_tx: mpsc::UnboundedSender<()>,
    recovered_ids: Mutex<Vec<String>>,
}

/// Asynchronous multi-link segmented download orchestrator backed by SQLite,
/// Mode A HTTP CONNECT socket pinning (`LocalProxyServer`), R1 phone data budget
/// reservations, and crash-safe `.part` storage.
#[derive(Clone)]
pub struct DownloadManager {
    inner: Arc<ManagerInner>,
}

impl DownloadManager {
    pub async fn initialize(
        pool: sqlx::SqlitePool,
        runtime_cfg: DownloadRuntimeConfig,
        budget_bridge: PhoneBudgetBridge,
        link_provider: Option<Arc<dyn LinkProvider>>,
    ) -> DownloadResult<Self> {
        let repo = DownloadRepository::new(pool);
        let default_dir_str = runtime_cfg.default_download_dir.to_string_lossy().into_owned();
        let settings = repo.get_or_init_settings(&default_dir_str).await?;
        let recovered = recover_interrupted_downloads(&repo).await?;

        let (broadcast_tx, _) = broadcast::channel(512);
        let (job_event_tx, mut job_event_rx) = mpsc::unbounded_channel();
        let (queue_wake_tx, mut queue_wake_rx) = mpsc::unbounded_channel();

        let global_limiter = SharedTokenBucket::new(settings.speed_limit_bps);
        let global_conn_sem = Arc::new(Semaphore::new(
            settings.global_max_concurrent_connections.max(1),
        ));

        let inner = Arc::new(ManagerInner {
            repo,
            runtime_cfg: Mutex::new(runtime_cfg),
            settings: Mutex::new(settings),
            active_jobs: Mutex::new(HashMap::new()),
            runtime_urls: Mutex::new(HashMap::new()),
            global_limiter,
            global_conn_sem: Mutex::new(global_conn_sem),
            budget_bridge,
            link_provider: link_provider.unwrap_or_else(|| Arc::new(DefaultSingleLinkProvider)),
            broadcast_tx: broadcast_tx.clone(),
            job_event_tx,
            queue_wake_tx,
            recovered_ids: Mutex::new(recovered.clone()),
        });

        let mgr_for_queue = Self { inner: Arc::clone(&inner) };
        tokio::spawn(async move {
            while queue_wake_rx.recv().await.is_some() {
                let _ = mgr_for_queue.dispatch_next_queued().await;
            }
        });

        // Forward worker events onto broadcast channel cleanly.
        let inner_weak = Arc::downgrade(&inner);
        tokio::spawn(async move {
            while let Some(ev) = job_event_rx.recv().await {
                let _ = broadcast_tx.send(ev);
                // Drain weakly; queue wakeup is driven explicitly at job completion too.
                let _ = inner_weak.upgrade();
            }
        });

        let mgr = Self { inner };
        if !recovered.is_empty() {
            let _ = mgr.inner.broadcast_tx.send(ManagerEvent::Recovered {
                recovered_ids: recovered,
            });
        }
        // Start any queued jobs that survived shutdown.
        let _ = mgr.dispatch_next_queued().await;
        Ok(mgr)
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<ManagerEvent> {
        self.inner.broadcast_tx.subscribe()
    }

    pub fn budget_bridge(&self) -> &PhoneBudgetBridge {
        &self.inner.budget_bridge
    }

    pub async fn set_proxy_addr(&self, addr: Option<std::net::SocketAddr>) {
        self.inner.runtime_cfg.lock().await.proxy_addr = addr;
    }

    pub async fn recovered_on_startup(&self) -> Vec<String> {
        self.inner.recovered_ids.lock().await.clone()
    }

    pub async fn get_settings(&self) -> DownloadSettingsDto {
        self.inner.settings.lock().await.clone()
    }

    pub async fn update_settings(
        &self,
        patch: UpdateDownloadSettingsRequest,
    ) -> DownloadResult<DownloadSettingsDto> {
        let cfg = self.inner.runtime_cfg.lock().await.clone();
        let mut cur = self.inner.settings.lock().await.clone();

        if let Some(dir) = patch.default_dir {
            let valid = validate_destination_dir(Path::new(&dir), cfg.approved_roots.as_deref())?;
            cur.default_dir = valid.to_string_lossy().into_owned();
        }
        if let Some(v) = patch.default_connections_per_link {
            cur.default_connections_per_link = v;
        }
        if let Some(v) = patch.global_max_concurrent_connections {
            cur.global_max_concurrent_connections = v;
        }
        if let Some(v) = patch.max_concurrent_downloads {
            cur.max_concurrent_downloads = v;
        }
        if let Some(v) = patch.segment_size_bytes {
            cur.segment_size_bytes = clamp_segment_size(v);
        }
        if let Some(v) = patch.default_link_policy {
            cur.default_link_policy = v;
        }
        if let Some(v) = patch.speed_limit_bps {
            cur.speed_limit_bps = v;
        }
        if let Some(v) = patch.phone_over_1gb_confirm {
            cur.phone_over_1gb_confirm = v;
        }

        cur = cur.clamped();
        cur.updated_at = now_rfc3339();
        self.inner.repo.save_settings(&cur).await?;
        self.inner.global_limiter.set_rate_bps(cur.speed_limit_bps).await;
        {
            let mut s = self.inner.settings.lock().await;
            *s = cur.clone();
        }
        let _ = self.dispatch_next_queued().await;
        Ok(cur)
    }

    pub async fn probe_url(&self, raw_url: &str) -> DownloadResult<ProbeResult> {
        self.probe_url_with_options(raw_url, false).await
    }

    pub async fn probe_url_with_options(
        &self,
        raw_url: &str,
        allow_html_response: bool,
    ) -> DownloadResult<ProbeResult> {
        let cfg = self.inner.runtime_cfg.lock().await.clone();
        let opts = ProbeOptions {
            allow_private_hosts_for_tests: cfg.allow_private_hosts_for_tests,
            allow_html_response,
            proxy_addr: cfg.proxy_addr,
            ..Default::default()
        };
        probe_download_url(raw_url, &opts).await
    }

    pub async fn add_download(&self, req: AddDownloadRequest) -> DownloadResult<DownloadRecord> {
        let cfg = self.inner.runtime_cfg.lock().await.clone();
        let settings = self.inner.settings.lock().await.clone();

        let expected_sha256 = match req.expected_sha256.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(hex) => Some(normalize_sha256(hex)?),
            None => None,
        };

        let dest_dir_raw = req
            .dest_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&settings.default_dir);
        let dest_dir = validate_destination_dir(Path::new(dest_dir_raw), cfg.approved_roots.as_deref())?;

        let probe = self
            .probe_url_with_options(&req.url, req.allow_html.unwrap_or(false))
            .await?;

        let link_policy = req.link_policy.unwrap_or(settings.default_link_policy);
        let allow_phone_over_1gb = req.allow_phone_over_1gb.unwrap_or(false);

        // Enforce >1 GiB mobile data confirmation rule unless SavePhoneData or no phone links.
        if settings.phone_over_1gb_confirm
            && !allow_phone_over_1gb
            && link_policy != LinkPolicy::SavePhoneData
            && probe
                .content_length
                .map(|len| len >= ONE_GIB_BYTES)
                .unwrap_or(false)
        {
            let links = self.inner.link_provider.available_links().await;
            if links.iter().any(|l| l.is_up && l.is_phone) {
                return Err(DownloadError::ConfirmationRequired(
                    "File is 1 GiB or larger and a phone link is connected; confirm explicit consent to use mobile data or choose Save Phone Data.".into(),
                ));
            }
        }

        let desired_name = req
            .file_name
            .as_deref()
            .map(|n| sanitize_filename(n, probe.file_ext.as_deref()))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| sanitize_filename(&probe.file_name, probe.file_ext.as_deref()));

        let (dest_path, part_path, final_file_name) =
            resolve_unique_destination(&dest_dir, &desired_name);
        let file_ext = extract_extension(&final_file_name);

        let segment_size_bytes = clamp_segment_size(
            req.segment_size_bytes
                .unwrap_or(settings.segment_size_bytes.max(DEFAULT_SEGMENT_SIZE_BYTES.min(settings.segment_size_bytes))),
        );
        let max_conns_per_link = req
            .connections_per_link
            .unwrap_or(settings.default_connections_per_link)
            .clamp(1, MAX_CONNECTIONS_PER_LINK);
        let speed_limit_bps = req.speed_limit_bps.unwrap_or(0);
        let start_immediately = req.start_immediately.unwrap_or(true);

        let id = Uuid::new_v4().to_string();
        let now = now_rfc3339();
        let coord = SegmentCoordinator::plan_new(
            &id,
            probe.content_length,
            segment_size_bytes,
            probe.range_supported,
            &now,
        );
        let segs = coord.snapshot_records();

        let rec = DownloadRecord {
            id: id.clone(),
            url_redacted: probe.url_redacted.clone(),
            final_url_redacted: Some(probe.final_url_redacted.clone()),
            file_name: final_file_name,
            file_ext,
            dest_dir: dest_dir.to_string_lossy().into_owned(),
            dest_path: dest_path.to_string_lossy().into_owned(),
            part_path: part_path.to_string_lossy().into_owned(),
            expected_sha256,
            verified_sha256: None,
            total_bytes: probe.content_length,
            downloaded_bytes: 0,
            wifi_bytes: 0,
            phone_bytes: 0,
            wifi_bps: 0.0,
            phone_bps: 0.0,
            active_wifi_connections: 0,
            active_phone_connections: 0,
            range_supported: probe.range_supported,
            etag: probe.etag,
            last_modified: probe.last_modified,
            content_type: probe.content_type,
            status: if start_immediately {
                DownloadStatus::Queued
            } else {
                DownloadStatus::Paused
            },
            link_policy,
            segment_size_bytes,
            max_connections_per_link: max_conns_per_link,
            speed_limit_bps,
            allow_phone_over_1gb,
            error_code: None,
            error_message: None,
            speed_bps: 0.0,
            eta_seconds: None,
            progress_pct: 0.0,
            segments_total: segs.len(),
            segments_completed: 0,
            created_at: now.clone(),
            started_at: None,
            completed_at: None,
            updated_at: now,
        };

        self.inner.repo.insert_download(&rec, &segs).await?;
        let _ = self
            .inner
            .repo
            .append_event(
                &id,
                "added",
                &format!("Added {}", redact_url_for_log(&probe.raw_final_url)),
                None,
            )
            .await;

        {
            self.inner
                .runtime_urls
                .lock()
                .await
                .insert(id.clone(), probe.raw_final_url);
        }

        let _ = self.inner.broadcast_tx.send(ManagerEvent::Added {
            download: rec.clone(),
        });

        if start_immediately {
            self.dispatch_next_queued().await?;
        }

        self.get_download_record(&id)
            .await?
            .ok_or(DownloadError::NotFound(id))
    }

    pub async fn pause_download(&self, id: &str) -> DownloadResult<DownloadRecord> {
        if let Some(entry) = self.inner.active_jobs.lock().await.get(id) {
            let _ = entry.stop_tx.send(StopSignal::Pause);
        }

        // Wait for running task to checkpoint and leave `active_jobs`.
        for _ in 0..240 {
            if !self.inner.active_jobs.lock().await.contains_key(id) {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(25)).await;
        }

        let Some(mut rec) = self.inner.repo.get_download(id).await? else {
            return Err(DownloadError::NotFound(id.into()));
        };
        if matches!(
            rec.status,
            DownloadStatus::Queued
                | DownloadStatus::Probing
                | DownloadStatus::WaitingForNetwork
                | DownloadStatus::WaitingForBudget
        ) {
            rec.status = DownloadStatus::Paused;
            rec.speed_bps = 0.0;
            rec.eta_seconds = None;
            rec.updated_at = now_rfc3339();
            let segs = self.inner.repo.list_segments(id).await?;
            self.inner
                .repo
                .update_download_progress_and_segments(&rec, &segs)
                .await?;
            let _ = self.inner.broadcast_tx.send(ManagerEvent::Status {
                download_id: id.into(),
                status: DownloadStatus::Paused,
                error_code: None,
                error_message: None,
            });
        }
        Ok(rec)
    }

    pub async fn resume_download(&self, id: &str) -> DownloadResult<DownloadRecord> {
        let Some(mut rec) = self.inner.repo.get_download(id).await? else {
            return Err(DownloadError::NotFound(id.into()));
        };
        if rec.status == DownloadStatus::Completed {
            return Err(DownloadError::InvalidState(
                "download has already completed".into(),
            ));
        }

        rec.status = DownloadStatus::Queued;
        rec.error_code = None;
        rec.error_message = None;
        rec.updated_at = now_rfc3339();
        let segs = self.inner.repo.list_segments(id).await?;
        self.inner
            .repo
            .update_download_progress_and_segments(&rec, &segs)
            .await?;

        self.dispatch_next_queued().await?;
        self.get_download_record(id)
            .await?
            .ok_or_else(|| DownloadError::NotFound(id.into()))
    }

    pub async fn cancel_download(
        &self,
        id: &str,
        delete_partial: bool,
    ) -> DownloadResult<DownloadRecord> {
        if let Some(entry) = self.inner.active_jobs.lock().await.get(id) {
            let _ = entry.stop_tx.send(StopSignal::Cancel);
        }

        for _ in 0..240 {
            if !self.inner.active_jobs.lock().await.contains_key(id) {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(25)).await;
        }

        let Some(mut rec) = self.inner.repo.get_download(id).await? else {
            return Err(DownloadError::NotFound(id.into()));
        };

        if delete_partial && rec.status != DownloadStatus::Completed {
            remove_part_if_exists(Path::new(&rec.part_path)).await?;
        }

        if rec.status != DownloadStatus::Completed {
            rec.status = DownloadStatus::Cancelled;
            rec.speed_bps = 0.0;
            rec.wifi_bps = 0.0;
            rec.phone_bps = 0.0;
            rec.eta_seconds = None;
            rec.updated_at = now_rfc3339();
            let segs = self.inner.repo.list_segments(id).await?;
            self.inner
                .repo
                .update_download_progress_and_segments(&rec, &segs)
                .await?;
            let _ = self.inner.broadcast_tx.send(ManagerEvent::Status {
                download_id: id.into(),
                status: DownloadStatus::Cancelled,
                error_code: None,
                error_message: None,
            });
        }

        let _ = self.dispatch_next_queued().await;
        Ok(rec)
    }

    pub async fn retry_download(&self, id: &str) -> DownloadResult<DownloadRecord> {
        let Some(mut rec) = self.inner.repo.get_download(id).await? else {
            return Err(DownloadError::NotFound(id.into()));
        };
        if rec.status == DownloadStatus::Downloading || rec.status == DownloadStatus::Verifying {
            return Ok(rec);
        }
        let mut segs = self.inner.repo.list_segments(id).await?;
        let now = now_rfc3339();
        for s in &mut segs {
            if s.state == crate::models::SegmentState::Failed
                || s.state == crate::models::SegmentState::Active
            {
                s.state = crate::models::SegmentState::Pending;
                s.retry_count = 0;
                s.last_error = None;
                s.updated_at = now.clone();
            }
        }
        rec.status = DownloadStatus::Queued;
        rec.error_code = None;
        rec.error_message = None;
        rec.updated_at = now;
        self.inner
            .repo
            .update_download_progress_and_segments(&rec, &segs)
            .await?;

        self.dispatch_next_queued().await?;
        self.get_download_record(id)
            .await?
            .ok_or_else(|| DownloadError::NotFound(id.into()))
    }

    pub async fn remove_download_record(
        &self,
        id: &str,
        delete_files: bool,
    ) -> DownloadResult<bool> {
        let _ = self.cancel_download(id, true).await;
        let existing = self.inner.repo.get_download(id).await?;
        if let Some(rec) = existing {
            if delete_files {
                let _ = remove_part_if_exists(Path::new(&rec.part_path)).await;
                if Path::new(&rec.dest_path).exists() {
                    let _ = tokio::fs::remove_file(&rec.dest_path).await;
                }
            }
            return self.inner.repo.delete_download(id).await;
        }
        Ok(false)
    }

    pub async fn pause_all(&self) -> DownloadResult<Vec<DownloadRecord>> {
        let active_ids: Vec<String> = self
            .list_downloads(None)
            .await?
            .into_iter()
            .filter(|d| d.status.is_active_or_waiting())
            .map(|d| d.id)
            .collect();
        let mut updated = Vec::with_capacity(active_ids.len());
        for id in active_ids {
            if let Ok(r) = self.pause_download(&id).await {
                updated.push(r);
            }
        }
        Ok(updated)
    }

    pub async fn resume_all(&self) -> DownloadResult<Vec<DownloadRecord>> {
        let paused_ids: Vec<String> = self
            .list_downloads(None)
            .await?
            .into_iter()
            .filter(|d| {
                matches!(
                    d.status,
                    DownloadStatus::Paused
                        | DownloadStatus::WaitingForNetwork
                        | DownloadStatus::WaitingForBudget
                )
            })
            .map(|d| d.id)
            .collect();
        let mut updated = Vec::with_capacity(paused_ids.len());
        for id in paused_ids {
            if let Ok(r) = self.resume_download(&id).await {
                updated.push(r);
            }
        }
        Ok(updated)
    }

    pub async fn clear_completed(&self) -> DownloadResult<u64> {
        self.inner.repo.clear_completed().await
    }

    pub async fn set_download_speed_limit(
        &self,
        id: &str,
        bytes_per_sec: u64,
    ) -> DownloadResult<DownloadRecord> {
        if let Some(entry) = self.inner.active_jobs.lock().await.get(id) {
            entry.job_limiter.set_rate_bps(bytes_per_sec).await;
            let mut r = entry.record.lock().await;
            r.speed_limit_bps = bytes_per_sec;
            r.updated_at = now_rfc3339();
        }
        let Some(mut rec) = self.inner.repo.get_download(id).await? else {
            return Err(DownloadError::NotFound(id.into()));
        };
        rec.speed_limit_bps = bytes_per_sec;
        rec.updated_at = now_rfc3339();
        let segs = self.inner.repo.list_segments(id).await?;
        self.inner
            .repo
            .update_download_progress_and_segments(&rec, &segs)
            .await?;
        self.get_download_record(id)
            .await?
            .ok_or_else(|| DownloadError::NotFound(id.into()))
    }

    pub async fn set_download_link_policy(
        &self,
        id: &str,
        policy: LinkPolicy,
    ) -> DownloadResult<DownloadRecord> {
        if let Some(entry) = self.inner.active_jobs.lock().await.get(id) {
            let mut r = entry.record.lock().await;
            r.link_policy = policy;
            r.updated_at = now_rfc3339();
        }
        let Some(mut rec) = self.inner.repo.get_download(id).await? else {
            return Err(DownloadError::NotFound(id.into()));
        };
        rec.link_policy = policy;
        rec.updated_at = now_rfc3339();
        let segs = self.inner.repo.list_segments(id).await?;
        self.inner
            .repo
            .update_download_progress_and_segments(&rec, &segs)
            .await?;
        self.get_download_record(id)
            .await?
            .ok_or_else(|| DownloadError::NotFound(id.into()))
    }

    pub async fn verify_checksum(
        &self,
        id: &str,
        expected_sha256: Option<&str>,
    ) -> DownloadResult<IntegrityVerificationResult> {
        let Some(mut rec) = self.inner.repo.get_download(id).await? else {
            return Err(DownloadError::NotFound(id.into()));
        };
        let target_path = if rec.status == DownloadStatus::Completed && Path::new(&rec.dest_path).exists() {
            PathBuf::from(&rec.dest_path)
        } else if Path::new(&rec.part_path).exists() {
            PathBuf::from(&rec.part_path)
        } else {
            return Err(DownloadError::NotFound(format!(
                "file for download `{id}` not found on disk"
            )));
        };

        let normalized_expected = match expected_sha256.or(rec.expected_sha256.as_deref()) {
            Some(s) if !s.trim().is_empty() => Some(normalize_sha256(s)?),
            _ => None,
        };

        let computed = compute_file_sha256(&target_path).await?;
        let matched = normalized_expected
            .as_deref()
            .map(|exp| exp == computed.as_str());

        rec.verified_sha256 = Some(computed.clone());
        if let Some(ref exp) = normalized_expected {
            rec.expected_sha256 = Some(exp.clone());
        }
        rec.updated_at = now_rfc3339();
        let segs = self.inner.repo.list_segments(id).await?;
        self.inner
            .repo
            .update_download_progress_and_segments(&rec, &segs)
            .await?;

        Ok(IntegrityVerificationResult {
            download_id: id.into(),
            computed_sha256: computed,
            expected_sha256: normalized_expected,
            matched,
        })
    }

    pub async fn get_download_record(&self, id: &str) -> DownloadResult<Option<DownloadRecord>> {
        if let Some(entry) = self.inner.active_jobs.lock().await.get(id) {
            return Ok(Some(entry.record.lock().await.clone()));
        }
        self.inner.repo.get_download(id).await
    }

    pub async fn list_downloads(
        &self,
        filter: Option<&DownloadListFilter>,
    ) -> DownloadResult<Vec<DownloadRecord>> {
        let mut records = self.inner.repo.list_downloads(filter).await?;
        let active_snapshots: HashMap<String, DownloadRecord> = {
            let guard = self.inner.active_jobs.lock().await;
            let mut map = HashMap::new();
            for (k, v) in guard.iter() {
                map.insert(k.clone(), v.record.lock().await.clone());
            }
            map
        };
        for r in &mut records {
            if let Some(live) = active_snapshots.get(&r.id) {
                *r = live.clone();
            }
        }
        Ok(records)
    }

    pub async fn get_download_detail(&self, id: &str) -> DownloadResult<DownloadDetail> {
        let Some(download) = self.get_download_record(id).await? else {
            return Err(DownloadError::NotFound(id.into()));
        };
        let segments = self.inner.repo.list_segments(id).await?;
        let recent_samples = self.inner.repo.list_recent_samples(id, 60).await?;
        let recent_events = self.inner.repo.list_recent_events(id, 30).await?;
        Ok(DownloadDetail {
            download,
            segments,
            recent_samples,
            recent_events,
        })
    }

    pub async fn get_summary(&self) -> DownloadResult<DownloadSummary> {
        let all = self.list_downloads(None).await?;
        let mut active_count = 0usize;
        let mut queued_count = 0usize;
        let mut paused_count = 0usize;
        let mut completed_count = 0usize;
        let mut failed_count = 0usize;
        let mut total_speed_bps = 0.0_f64;
        let mut wifi_speed_bps = 0.0_f64;
        let mut phone_speed_bps = 0.0_f64;
        let mut primary_active_file: Option<String> = None;
        let mut primary_active_progress_pct: Option<f64> = None;

        for dl in &all {
            match dl.status {
                DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Verifying => {
                    active_count += 1;
                    total_speed_bps += dl.speed_bps;
                    wifi_speed_bps += dl.wifi_bps;
                    phone_speed_bps += dl.phone_bps;
                    if primary_active_file.is_none() {
                        primary_active_file = Some(dl.file_name.clone());
                        primary_active_progress_pct = Some(dl.progress_pct);
                    }
                }
                DownloadStatus::Queued => queued_count += 1,
                DownloadStatus::Paused
                | DownloadStatus::WaitingForNetwork
                | DownloadStatus::WaitingForBudget => paused_count += 1,
                DownloadStatus::Completed => completed_count += 1,
                DownloadStatus::Failed | DownloadStatus::Cancelled => failed_count += 1,
            }
        }

        let phone_budget = self.inner.budget_bridge.snapshot().await;
        Ok(DownloadSummary {
            active_count,
            queued_count,
            paused_count,
            completed_count,
            failed_count,
            total_speed_bps,
            wifi_speed_bps,
            phone_speed_bps,
            primary_active_file,
            primary_active_progress_pct,
            phone_budget,
        })
    }

    /// Dispatches queued jobs FIFO up to `settings.max_concurrent_downloads`.
    pub async fn dispatch_next_queued(&self) -> DownloadResult<()> {
        let max_concurrent = self.inner.settings.lock().await.max_concurrent_downloads;
        let current_active = self.inner.active_jobs.lock().await.len();
        if current_active >= max_concurrent {
            return Ok(());
        }

        let all = self.inner.repo.list_downloads(None).await?;
        let mut queued: Vec<DownloadRecord> = all
            .into_iter()
            .filter(|d| d.status == DownloadStatus::Queued)
            .collect();
        // Oldest queued first (FIFO)
        queued.sort_by(|a, b| a.created_at.cmp(&b.created_at));

        let slots = max_concurrent.saturating_sub(current_active);
        for rec in queued.into_iter().take(slots) {
            if self.inner.active_jobs.lock().await.contains_key(&rec.id) {
                continue;
            }
            self.spawn_job(rec).await?;
        }
        Ok(())
    }

    async fn spawn_job(&self, rec: DownloadRecord) -> DownloadResult<()> {
        let id = rec.id.clone();
        let segs = self.inner.repo.list_segments(&id).await?;
        let now = now_rfc3339();
        let coord = SegmentCoordinator::from_persisted(
            &id,
            rec.total_bytes,
            rec.range_supported,
            segs,
            &now,
        );
        let raw_final_url = {
            let urls = self.inner.runtime_urls.lock().await;
            urls.get(&id)
                .cloned()
                .or_else(|| rec.final_url_redacted.clone())
                .unwrap_or_else(|| rec.url_redacted.clone())
        };

        let (stop_tx, stop_rx) = watch::channel(StopSignal::Run);
        let job_limiter = SharedTokenBucket::new(rec.speed_limit_bps);
        let rec_arc = Arc::new(Mutex::new(rec.clone()));
        let runtime_cfg = self.inner.runtime_cfg.lock().await.clone();
        let global_conn_sem = self.inner.global_conn_sem.lock().await.clone();

        let wifi_accum = Arc::new(AtomicU64::new(rec.wifi_bytes));
        let phone_accum = Arc::new(AtomicU64::new(rec.phone_bytes));

        {
            let mut guard = self.inner.active_jobs.lock().await;
            guard.insert(
                id.clone(),
                ActiveJobEntry {
                    stop_tx,
                    record: Arc::clone(&rec_arc),
                    job_limiter: job_limiter.clone(),
                },
            );
        }

        let ctx = Arc::new(JobExecutionContext {
            record: rec_arc,
            final_url: raw_final_url,
            coordinator: Arc::new(Mutex::new(coord)),
            link_selector: Arc::new(Mutex::new(LinkSelector::default())),
            link_provider: Arc::clone(&self.inner.link_provider),
            budget_bridge: self.inner.budget_bridge.clone(),
            global_limiter: self.inner.global_limiter.clone(),
            job_limiter,
            global_conn_sem,
            repo: self.inner.repo.clone(),
            runtime_cfg,
            stop_rx,
            event_tx: self.inner.job_event_tx.clone(),
            active_wifi_conns: Arc::new(AtomicUsize::new(0)),
            active_phone_conns: Arc::new(AtomicUsize::new(0)),
            wifi_bytes_accum: wifi_accum,
            phone_bytes_accum: phone_accum,
            live_wifi_bps: Arc::new(AtomicU64::new(0)),
            live_phone_bps: Arc::new(AtomicU64::new(0)),
        });

        let wake_tx = self.inner.queue_wake_tx.clone();
        let jobs_map = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let _final_status = run_download_job(ctx).await;
            jobs_map.active_jobs.lock().await.remove(&id);
            let _ = wake_tx.send(());
        });

        Ok(())
    }
}
