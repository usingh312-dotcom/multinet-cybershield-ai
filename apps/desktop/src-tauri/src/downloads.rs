//! NM-08.X1: Tauri IPC commands, throttled event bridge, and live Bonding Engine
//! integration for the Intelligent Multi-Link Download Manager.

use crate::db::DatabaseState;
use crate::diagnostics::{self, DiagnosticsState, PersistedPhoneUsage};
use crate::IpcError;
use download_manager::{
    link_info_from_wan_path, AddDownloadRequest, DownloadDetail, DownloadError,
    DownloadListFilter, DownloadManager, DownloadRecord, DownloadRuntimeConfig,
    DownloadSettingsDto, DownloadStatus, DownloadSummary, IntegrityVerificationResult, LinkInfo,
    LinkPolicy, LinkProvider, ManagerEvent, PhoneBudgetBridge, PhoneBudgetState, ProbeResult,
    UpdateDownloadSettingsRequest,
};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Runtime};
use tokio::sync::OnceCell;
use tokio::time::Instant;

const PROGRESS_EMIT_MIN_INTERVAL_MS: u128 = 250; // <= 4 Hz throttle

/// Default download directory for desktop users (`%USERPROFILE%\Downloads`, fallback to app data).
pub fn resolve_default_download_dir(data_dir: &Path) -> PathBuf {
    if let Some(profile) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        let candidate = PathBuf::from(profile).join("Downloads");
        if std::fs::create_dir_all(&candidate).is_ok() {
            return candidate;
        }
    }
    let fallback = data_dir.join("Downloads");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

/// Bridges `DiagnosticsState` (`LocalProxyServer` + `WanPathRegistry`) into `download-manager`
/// so download segments balance across real healthy WAN links via existing `IP_UNICAST_IF` pinning.
pub struct DiagnosticsLinkProvider {
    diag: Arc<DiagnosticsState>,
}

impl DiagnosticsLinkProvider {
    pub fn new(diag: Arc<DiagnosticsState>) -> Self {
        Self { diag }
    }
}

#[async_trait::async_trait]
impl LinkProvider for DiagnosticsLinkProvider {
    async fn available_links(&self) -> Vec<LinkInfo> {
        let maybe_proxy = {
            let guard = self
                .diag
                .local_proxy
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.as_ref().cloned()
        };

        if let Some(proxy) = maybe_proxy {
            let paths = proxy.list_paths().await;
            let rates = proxy.measured_path_throughputs_bps().await;
            let overrides = self.diag.cached_metered_overrides();
            let selected = self.diag.cached_selected_links();
            let filtered_paths: Vec<bonding_engine::WanPathRecord> =
                match (&selected.primary_interface_id, &selected.secondary_interface_id) {
                    (Some(a), Some(b)) if a != b => {
                        let matched: Vec<_> = paths
                            .iter()
                            .filter(|p| &p.interface_id == a || &p.interface_id == b)
                            .cloned()
                            .collect();
                        if matched.is_empty() {
                            paths
                        } else {
                            matched
                        }
                    }
                    _ => paths,
                };
            let mapped: Vec<LinkInfo> = filtered_paths
                .iter()
                .map(|p| {
                    let mut p_eff = p.clone();
                    if let Some(&ov) = overrides.get(&p.interface_id) {
                        p_eff.is_metered = ov;
                    }
                    let mut info = link_info_from_wan_path(&p_eff, rates.get(&p.path_id).copied());
                    if let Some(&ov) = overrides.get(&p.interface_id) {
                        info.is_phone = ov;
                    }
                    info
                })
                .collect();
            if !mapped.is_empty() {
                return mapped;
            }
        }

        let bonding_paths = {
            let mgr = self.diag.bonding.lock().unwrap_or_else(|p| p.into_inner());
            mgr.registry().list_paths()
        };
        if !bonding_paths.is_empty() {
            return bonding_paths
                .iter()
                .map(|p| link_info_from_wan_path(p, None))
                .collect();
        }

        download_manager::DefaultSingleLinkProvider
            .available_links()
            .await
    }
}

/// Lazy-initialized Tauri managed state for the Download Manager.
/// Supporting lazy initialization ensures `tauri::test` integration tests work
/// identically to full desktop startup without duplicating setup logic.
pub struct DownloadState {
    data_dir: PathBuf,
    manager: OnceCell<DownloadManager>,
    last_reset_gen: std::sync::atomic::AtomicU64,
}

impl DownloadState {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            manager: OnceCell::new(),
            last_reset_gen: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub async fn get_or_init<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        db: &DatabaseState,
        diag: &Arc<DiagnosticsState>,
    ) -> Result<&DownloadManager, IpcError> {
        let mgr_ref = self
            .manager
            .get_or_try_init(|| async {
                let default_dir = resolve_default_download_dir(&self.data_dir);
                let mut runtime_cfg = DownloadRuntimeConfig::new(default_dir);

                let maybe_proxy = {
                    let guard = diag.local_proxy.lock().unwrap_or_else(|p| p.into_inner());
                    guard.as_ref().cloned()
                };
                if let Some(ref proxy) = maybe_proxy {
                    if proxy.is_running() {
                        runtime_cfg.proxy_addr = Some(proxy.bound_addr().await);
                    }
                }

                let rel = diag.cached_reliability_settings();
                let usage = diag.cached_phone_usage();

                let diag_for_hook = Arc::clone(diag);
                let pool_for_hook = db.pool.clone();
                let db_file_for_hook = db.db_file.clone();
                let bridge = PhoneBudgetBridge::from_reliability(
                    &rel,
                    usage.daily_bytes,
                    usage.monthly_bytes,
                )
                .with_sync_hook(Arc::new(move |delta_bytes, after_state| {
                    let mut cur = diag_for_hook.cached_phone_usage();
                    cur.daily_bytes = cur.daily_bytes.max(after_state.daily_used_bytes);
                    cur.monthly_bytes = cur.monthly_bytes.max(after_state.monthly_used_bytes);
                    diag_for_hook.set_cached_phone_usage(cur.clone());

                    let diag_inner = Arc::clone(&diag_for_hook);
                    let pool_inner = pool_for_hook.clone();
                    let db_file_inner = db_file_for_hook.clone();
                    tokio::spawn(async move {
                        let maybe_proxy = {
                            let guard = diag_inner
                                .local_proxy
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            guard.as_ref().cloned()
                        };
                        if let Some(proxy) = maybe_proxy {
                            let snap = proxy.snapshot_telemetry().await;
                            proxy
                                .seed_phone_data_usage(
                                    snap.phone_daily_used_bytes.max(cur.daily_bytes),
                                    snap.phone_monthly_used_bytes.max(cur.monthly_bytes),
                                )
                                .await;
                        }
                        if delta_bytes > 0 {
                            if let Ok(json) = serde_json::to_string(&cur) {
                                let now = diagnostics::now_rfc3339_pub();
                                let db_tmp = DatabaseState {
                                    pool: pool_inner,
                                    db_file: db_file_inner,
                                };
                                let _ = crate::db::set_app_setting(
                                    &db_tmp,
                                    "mode_a_phone_usage",
                                    &json,
                                    &now,
                                )
                                .await;
                            }
                        }
                    });
                }));

                let link_provider = Arc::new(DiagnosticsLinkProvider::new(Arc::clone(diag)));
                let mgr = DownloadManager::initialize(
                    db.pool.clone(),
                    runtime_cfg,
                    bridge,
                    Some(link_provider),
                )
                .await
                .map_err(map_dl_err)?;

                spawn_event_bridge(app.clone(), mgr.clone());
                Ok(mgr)
            })
            .await?;

        // Keep proxy address, reliability limits, and external phone usage synced cleanly.
        let maybe_proxy = {
            let guard = diag.local_proxy.lock().unwrap_or_else(|p| p.into_inner());
            guard.as_ref().cloned()
        };
        if let Some(proxy) = maybe_proxy {
            if proxy.is_running() {
                mgr_ref.set_proxy_addr(Some(proxy.bound_addr().await)).await;
            } else {
                mgr_ref.set_proxy_addr(None).await;
            }
        } else {
            mgr_ref.set_proxy_addr(None).await;
        }

        let cur_gen = diag.phone_usage_reset_generation();
        let prev_gen = self
            .last_reset_gen
            .swap(cur_gen, std::sync::atomic::Ordering::AcqRel);
        if cur_gen != prev_gen {
            mgr_ref.budget_bridge().reset_usage(true, true).await;
        }
        let rel = diag.cached_reliability_settings();
        mgr_ref
            .budget_bridge()
            .update_limits(rel.phone_daily_limit_mib, rel.phone_monthly_limit_mib)
            .await;
        let usage = diag.cached_phone_usage();
        mgr_ref
            .budget_bridge()
            .sync_external_usage(usage.daily_bytes, usage.monthly_bytes)
            .await;

        Ok(mgr_ref)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusEventPayload {
    download_id: String,
    status: DownloadStatus,
    error_code: Option<String>,
    error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct BudgetEventPayload {
    download_id: Option<String>,
    budget: PhoneBudgetState,
    blocked: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AdapterEventPayload {
    download_id: String,
    adapter: String,
    active_links: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RecoveredEventPayload {
    recovered_ids: Vec<String>,
}

fn spawn_event_bridge<R: Runtime>(app: AppHandle<R>, mgr: DownloadManager) {
    let mut rx = mgr.subscribe_events();
    tokio::spawn(async move {
        let mut last_progress: HashMap<String, Instant> = HashMap::new();
        while let Ok(ev) = rx.recv().await {
            match ev {
                ManagerEvent::Added { download } => {
                    let _ = app.emit("download:added", download);
                }
                ManagerEvent::Progress { download } => {
                    let now = Instant::now();
                    let emit = match last_progress.get(&download.id) {
                        Some(prev) => {
                            now.duration_since(*prev).as_millis() >= PROGRESS_EMIT_MIN_INTERVAL_MS
                        }
                        None => true,
                    };
                    if emit {
                        last_progress.insert(download.id.clone(), now);
                        let _ = app.emit("download:progress", download);
                    }
                }
                ManagerEvent::Status {
                    download_id,
                    status,
                    error_code,
                    error_message,
                } => {
                    let _ = app.emit(
                        "download:status",
                        StatusEventPayload {
                            download_id,
                            status,
                            error_code,
                            error_message,
                        },
                    );
                }
                ManagerEvent::Completed { download } => {
                    last_progress.remove(&download.id);
                    let _ = app.emit("download:completed", download);
                }
                ManagerEvent::Failed { download } => {
                    last_progress.remove(&download.id);
                    let _ = app.emit("download:failed", download);
                }
                ManagerEvent::BudgetWarning {
                    download_id,
                    budget,
                    blocked,
                } => {
                    let _ = app.emit(
                        "download:budget-warning",
                        BudgetEventPayload {
                            download_id,
                            budget,
                            blocked,
                        },
                    );
                }
                ManagerEvent::AdapterChanged {
                    download_id,
                    adapter,
                    active_links,
                } => {
                    let _ = app.emit(
                        "download:adapter-changed",
                        AdapterEventPayload {
                            download_id,
                            adapter,
                            active_links,
                        },
                    );
                }
                ManagerEvent::Recovered { recovered_ids } => {
                    let _ = app.emit(
                        "download:recovered",
                        RecoveredEventPayload { recovered_ids },
                    );
                }
            }
        }
    });
}

fn map_dl_err(err: DownloadError) -> IpcError {
    IpcError {
        code: err.code().to_string(),
        message: err.to_string(),
        retryable: err.is_retryable(),
    }
}

async fn sync_reset_from_diag_if_needed(
    _diag: &DiagnosticsState,
    _usage: &PersistedPhoneUsage,
    _dl_state: &DownloadState,
) {
}

#[tauri::command]
pub async fn probe_download_url<R: Runtime>(
    url: String,
    allow_html: Option<bool>,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<ProbeResult, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.probe_url_with_options(&url, allow_html.unwrap_or(false))
        .await
        .map_err(map_dl_err)
}

#[tauri::command]
pub async fn add_download<R: Runtime>(
    request: AddDownloadRequest,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<DownloadRecord, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.add_download(request).await.map_err(map_dl_err)
}

#[tauri::command]
pub async fn list_downloads<R: Runtime>(
    filter: Option<DownloadListFilter>,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<Vec<DownloadRecord>, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.list_downloads(filter.as_ref()).await.map_err(map_dl_err)
}

#[tauri::command]
pub async fn get_download_detail<R: Runtime>(
    download_id: String,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<DownloadDetail, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.get_download_detail(&download_id).await.map_err(map_dl_err)
}

#[tauri::command]
pub async fn get_download_summary<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<DownloadSummary, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.get_summary().await.map_err(map_dl_err)
}

#[tauri::command]
pub async fn pause_download<R: Runtime>(
    download_id: String,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<DownloadRecord, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.pause_download(&download_id).await.map_err(map_dl_err)
}

#[tauri::command]
pub async fn resume_download<R: Runtime>(
    download_id: String,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<DownloadRecord, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.resume_download(&download_id).await.map_err(map_dl_err)
}

#[tauri::command]
pub async fn cancel_download<R: Runtime>(
    download_id: String,
    delete_partial: Option<bool>,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<DownloadRecord, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.cancel_download(&download_id, delete_partial.unwrap_or(false))
        .await
        .map_err(map_dl_err)
}

#[tauri::command]
pub async fn retry_download<R: Runtime>(
    download_id: String,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<DownloadRecord, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.retry_download(&download_id).await.map_err(map_dl_err)
}

#[tauri::command]
pub async fn remove_download_record<R: Runtime>(
    download_id: String,
    delete_files: Option<bool>,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<bool, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.remove_download_record(&download_id, delete_files.unwrap_or(false))
        .await
        .map_err(map_dl_err)
}

#[tauri::command]
pub async fn pause_all_downloads<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<Vec<DownloadRecord>, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.pause_all().await.map_err(map_dl_err)
}

#[tauri::command]
pub async fn resume_all_downloads<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<Vec<DownloadRecord>, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.resume_all().await.map_err(map_dl_err)
}

#[tauri::command]
pub async fn clear_completed_downloads<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<u64, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.clear_completed().await.map_err(map_dl_err)
}

#[tauri::command]
pub async fn set_download_speed_limit<R: Runtime>(
    download_id: String,
    bytes_per_sec: u64,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<DownloadRecord, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.set_download_speed_limit(&download_id, bytes_per_sec)
        .await
        .map_err(map_dl_err)
}

#[tauri::command]
pub async fn set_download_link_policy<R: Runtime>(
    download_id: String,
    policy: LinkPolicy,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<DownloadRecord, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.set_download_link_policy(&download_id, policy)
        .await
        .map_err(map_dl_err)
}

#[tauri::command]
pub async fn get_download_settings<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<DownloadSettingsDto, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    Ok(mgr.get_settings().await)
}

#[tauri::command]
pub async fn update_download_settings<R: Runtime>(
    settings: UpdateDownloadSettingsRequest,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<DownloadSettingsDto, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.update_settings(settings).await.map_err(map_dl_err)
}

#[tauri::command]
pub async fn verify_download_checksum<R: Runtime>(
    download_id: String,
    expected_sha256: Option<String>,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<IntegrityVerificationResult, IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    mgr.verify_checksum(&download_id, expected_sha256.as_deref())
        .await
        .map_err(map_dl_err)
}

/// Highlights the downloaded (or `.part`) file in File Explorer without executing it.
#[tauri::command]
pub async fn open_download_folder<R: Runtime>(
    download_id: String,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<(), IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    let rec = mgr
        .get_download_record(&download_id)
        .await
        .map_err(map_dl_err)?
        .ok_or_else(|| IpcError::not_found(format!("download `{download_id}` not found")))?;

    let target = if Path::new(&rec.dest_path).exists() {
        PathBuf::from(&rec.dest_path)
    } else if Path::new(&rec.part_path).exists() {
        PathBuf::from(&rec.part_path)
    } else {
        PathBuf::from(&rec.dest_dir)
    };

    let canonical = std::fs::canonicalize(&target)
        .map_err(|e| IpcError::not_found(format!("path no longer exists on disk: {e}")))?;

    #[cfg(windows)]
    {
        if canonical.is_file() {
            std::process::Command::new("explorer.exe")
                .arg(format!("/select,{}", canonical.display()))
                .spawn()
                .map_err(|e| IpcError::internal(format!("failed to open File Explorer: {e}")))?;
        } else {
            std::process::Command::new("explorer.exe")
                .arg(&canonical)
                .spawn()
                .map_err(|e| IpcError::internal(format!("failed to open folder: {e}")))?;
        }
    }
    let _ = app;
    let _ = sync_reset_from_diag_if_needed;
    Ok(())
}

/// Opens a completed non-executable file safely. Refuses executable/script extensions
/// directly (`explorer.exe /select` must be used instead) to prevent accidental execution.
#[tauri::command]
pub async fn open_download_file<R: Runtime>(
    download_id: String,
    app: AppHandle<R>,
    state: tauri::State<'_, DownloadState>,
    db: tauri::State<'_, DatabaseState>,
    diag: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<(), IpcError> {
    let mgr = state.get_or_init(&app, &db, &diag).await?;
    let rec = mgr
        .get_download_record(&download_id)
        .await
        .map_err(map_dl_err)?
        .ok_or_else(|| IpcError::not_found(format!("download `{download_id}` not found")))?;

    if rec.status != DownloadStatus::Completed {
        return Err(IpcError::invalid_input(
            "Only completed downloads can be opened.",
        ));
    }

    let ext = rec
        .file_ext
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        ext.as_str(),
        "exe" | "msi" | "bat" | "cmd" | "ps1" | "vbs" | "vbe" | "js" | "jse" | "scr" | "com" | "hta" | "lnk" | "pif"
    ) {
        return Err(IpcError::invalid_input(
            "Executable/script files are never launched automatically; use Open Folder to inspect and verify first.",
        ));
    }

    let canonical = std::fs::canonicalize(&rec.dest_path)
        .map_err(|e| IpcError::not_found(format!("downloaded file missing: {e}")))?;

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &canonical.to_string_lossy()])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| IpcError::internal(format!("failed to open file: {e}")))?;
    }
    let _ = app;
    Ok(())
}
