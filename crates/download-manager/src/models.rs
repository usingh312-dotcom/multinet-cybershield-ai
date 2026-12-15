use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const DEFAULT_SEGMENT_SIZE_BYTES: u64 = 4 * 1024 * 1024;
pub const MIN_SEGMENT_SIZE_BYTES: u64 = 1024 * 1024;
pub const MAX_SEGMENT_SIZE_BYTES: u64 = 16 * 1024 * 1024;
pub const DEFAULT_CONNECTIONS_PER_LINK: usize = 4;
pub const MAX_CONNECTIONS_PER_LINK: usize = 8;
pub const DEFAULT_GLOBAL_MAX_CONCURRENT_CONNECTIONS: usize = 16;
pub const DEFAULT_MAX_CONCURRENT_DOWNLOADS: usize = 2;
pub const MAX_CONCURRENT_DOWNLOADS_CAP: usize = 5;
pub const ONE_GIB_BYTES: u64 = 1024 * 1024 * 1024;
pub const MAX_PROBE_REDIRECTS: usize = 10;

/// Persistent lifecycle states of a download job.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    Probing,
    Queued,
    Downloading,
    Paused,
    WaitingForNetwork,
    WaitingForBudget,
    Verifying,
    Completed,
    Failed,
    Cancelled,
}

impl DownloadStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Probing => "probing",
            Self::Queued => "queued",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::WaitingForNetwork => "waiting_for_network",
            Self::WaitingForBudget => "waiting_for_budget",
            Self::Verifying => "verifying",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "probing" => Self::Probing,
            "queued" => Self::Queued,
            "downloading" => Self::Downloading,
            "paused" => Self::Paused,
            "waiting_for_network" => Self::WaitingForNetwork,
            "waiting_for_budget" => Self::WaitingForBudget,
            "verifying" => Self::Verifying,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Failed,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub fn is_active_or_waiting(self) -> bool {
        matches!(
            self,
            Self::Probing
                | Self::Queued
                | Self::Downloading
                | Self::WaitingForNetwork
                | Self::WaitingForBudget
                | Self::Verifying
        )
    }
}

/// Persistent segment transfer states.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SegmentState {
    Pending,
    Active,
    Completed,
    Failed,
}

impl SegmentState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "pending" => Self::Pending,
            "active" => Self::Active,
            "completed" => Self::Completed,
            _ => Self::Failed,
        }
    }
}

/// Multi-link dispatch policy for a download job.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum LinkPolicy {
    #[default]
    Balanced,
    MaxSpeed,
    SavePhoneData,
}

impl LinkPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::MaxSpeed => "max_speed",
            Self::SavePhoneData => "save_phone_data",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "max_speed" => Self::MaxSpeed,
            "save_phone_data" => Self::SavePhoneData,
            _ => Self::Balanced,
        }
    }
}

/// Adapter class used for per-link accounting and scheduling.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AdapterKind {
    Wifi,
    Phone,
    Ethernet,
    Unknown,
}

impl AdapterKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wifi => "wifi",
            Self::Phone => "phone",
            Self::Ethernet => "ethernet",
            Self::Unknown => "unknown",
        }
    }
}

/// Snapshot of a physical WAN link available to the download engine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LinkInfo {
    pub id: String,
    pub name: String,
    pub if_index: u32,
    pub kind: AdapterKind,
    pub is_phone: bool,
    pub is_up: bool,
    pub estimated_bps: Option<f64>,
}

/// Metadata extracted during URL probing before starting a download.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    pub url_redacted: String,
    pub final_url_redacted: String,
    #[serde(skip)]
    pub raw_original_url: String,
    #[serde(skip)]
    pub raw_final_url: String,
    pub file_name: String,
    pub file_ext: Option<String>,
    pub content_length: Option<u64>,
    pub range_supported: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    pub estimated_segments: usize,
    pub requires_over_1gb_confirm: bool,
}

/// Persistent segment row mirrored to UI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadSegmentRecord {
    pub download_id: String,
    pub segment_index: u32,
    pub start_byte: u64,
    /// Inclusive end byte, or `None` for single-connection unknown-length streams.
    pub end_byte: Option<u64>,
    pub downloaded_bytes: u64,
    pub state: SegmentState,
    pub assigned_adapter: Option<String>,
    pub retry_count: u32,
    pub last_error: Option<String>,
    pub updated_at: String,
}

/// Complete download record returned by IPC commands and list queries.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadRecord {
    pub id: String,
    pub url_redacted: String,
    pub final_url_redacted: Option<String>,
    pub file_name: String,
    pub file_ext: Option<String>,
    pub dest_dir: String,
    pub dest_path: String,
    pub part_path: String,
    pub expected_sha256: Option<String>,
    pub verified_sha256: Option<String>,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub wifi_bytes: u64,
    pub phone_bytes: u64,
    pub wifi_bps: f64,
    pub phone_bps: f64,
    pub active_wifi_connections: usize,
    pub active_phone_connections: usize,
    pub range_supported: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    pub status: DownloadStatus,
    pub link_policy: LinkPolicy,
    pub segment_size_bytes: u64,
    pub max_connections_per_link: usize,
    pub speed_limit_bps: u64,
    pub allow_phone_over_1gb: bool,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub speed_bps: f64,
    pub eta_seconds: Option<f64>,
    pub progress_pct: f64,
    pub segments_total: usize,
    pub segments_completed: usize,
    pub created_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub updated_at: String,
}

/// Detailed view with segments and recent speed/event history.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadDetail {
    pub download: DownloadRecord,
    pub segments: Vec<DownloadSegmentRecord>,
    pub recent_samples: Vec<DownloadSpeedSampleDto>,
    pub recent_events: Vec<DownloadEventLogDto>,
}

/// Compact summary for Home card and navigation badge.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadSummary {
    pub active_count: usize,
    pub queued_count: usize,
    pub paused_count: usize,
    pub completed_count: usize,
    pub failed_count: usize,
    pub total_speed_bps: f64,
    pub wifi_speed_bps: f64,
    pub phone_speed_bps: f64,
    pub primary_active_file: Option<String>,
    pub primary_active_progress_pct: Option<f64>,
    pub phone_budget: PhoneBudgetState,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadSpeedSampleDto {
    pub sampled_at: String,
    pub total_bps: f64,
    pub wifi_bps: f64,
    pub phone_bps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadEventLogDto {
    pub event_type: String,
    pub message: String,
    pub metadata_json: Option<String>,
    pub created_at: String,
}

/// Persisted global Download Manager configuration (`download_settings` table).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadSettingsDto {
    pub default_dir: String,
    pub default_connections_per_link: usize,
    pub global_max_concurrent_connections: usize,
    pub max_concurrent_downloads: usize,
    pub segment_size_bytes: u64,
    pub default_link_policy: LinkPolicy,
    pub speed_limit_bps: u64,
    pub phone_over_1gb_confirm: bool,
    pub updated_at: String,
}

impl DownloadSettingsDto {
    pub fn default_with_dir(default_dir: impl Into<String>) -> Self {
        Self {
            default_dir: default_dir.into(),
            default_connections_per_link: DEFAULT_CONNECTIONS_PER_LINK,
            global_max_concurrent_connections: DEFAULT_GLOBAL_MAX_CONCURRENT_CONNECTIONS,
            max_concurrent_downloads: DEFAULT_MAX_CONCURRENT_DOWNLOADS,
            segment_size_bytes: DEFAULT_SEGMENT_SIZE_BYTES,
            default_link_policy: LinkPolicy::Balanced,
            speed_limit_bps: 0,
            phone_over_1gb_confirm: true,
            updated_at: String::new(),
        }
    }

    /// Clamps configurable values into safe architectural bounds.
    pub fn clamped(mut self) -> Self {
        self.default_connections_per_link = self
            .default_connections_per_link
            .clamp(1, MAX_CONNECTIONS_PER_LINK);
        self.global_max_concurrent_connections = self
            .global_max_concurrent_connections
            .clamp(1, MAX_CONNECTIONS_PER_LINK * 4);
        self.max_concurrent_downloads = self
            .max_concurrent_downloads
            .clamp(1, MAX_CONCURRENT_DOWNLOADS_CAP);
        self.segment_size_bytes = self
            .segment_size_bytes
            .clamp(MIN_SEGMENT_SIZE_BYTES, MAX_SEGMENT_SIZE_BYTES);
        self
    }
}

/// Partial update payload for settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDownloadSettingsRequest {
    pub default_dir: Option<String>,
    pub default_connections_per_link: Option<usize>,
    pub global_max_concurrent_connections: Option<usize>,
    pub max_concurrent_downloads: Option<usize>,
    pub segment_size_bytes: Option<u64>,
    pub default_link_policy: Option<LinkPolicy>,
    pub speed_limit_bps: Option<u64>,
    pub phone_over_1gb_confirm: Option<bool>,
}

/// Request payload when adding a new download job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AddDownloadRequest {
    pub url: String,
    pub dest_dir: Option<String>,
    pub file_name: Option<String>,
    pub expected_sha256: Option<String>,
    pub link_policy: Option<LinkPolicy>,
    pub connections_per_link: Option<usize>,
    pub segment_size_bytes: Option<u64>,
    pub speed_limit_bps: Option<u64>,
    pub allow_phone_over_1gb: Option<bool>,
    #[serde(default)]
    pub allow_html: Option<bool>,
    pub start_immediately: Option<bool>,
}

/// Real-time mobile data budget status shared across Bonding Engine & Download Manager.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PhoneBudgetState {
    pub daily_used_bytes: u64,
    pub monthly_used_bytes: u64,
    pub reserved_bytes: u64,
    pub daily_limit_mib: u64,
    pub monthly_limit_mib: u64,
    pub usage_pct: f64,
    pub warn_80: bool,
    pub blocked_100: bool,
    pub remaining_bytes: Option<u64>,
}

/// Events emitted by the manager and forwarded (throttled) over Tauri IPC.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ManagerEvent {
    Added {
        download: DownloadRecord,
    },
    Progress {
        download: DownloadRecord,
    },
    Status {
        download_id: String,
        status: DownloadStatus,
        error_code: Option<String>,
        error_message: Option<String>,
    },
    Completed {
        download: DownloadRecord,
    },
    Failed {
        download: DownloadRecord,
    },
    BudgetWarning {
        download_id: Option<String>,
        budget: PhoneBudgetState,
        blocked: bool,
    },
    AdapterChanged {
        download_id: String,
        adapter: String,
        active_links: usize,
    },
    Recovered {
        recovered_ids: Vec<String>,
    },
}

/// Validation result for user-provided SHA-256 checksum input.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IntegrityVerificationResult {
    pub download_id: String,
    pub computed_sha256: String,
    pub expected_sha256: Option<String>,
    pub matched: Option<bool>,
}

/// Optional filter when listing downloads from persistence/memory.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadListFilter {
    pub status: Option<String>,
    pub search: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DownloadRuntimeConfig {
    pub proxy_addr: Option<std::net::SocketAddr>,
    pub allow_private_hosts_for_tests: bool,
    pub default_download_dir: PathBuf,
    pub approved_roots: Option<Vec<PathBuf>>,
    pub max_retries_per_segment: u32,
}

impl DownloadRuntimeConfig {
    pub fn new(default_download_dir: PathBuf) -> Self {
        Self {
            proxy_addr: None,
            allow_private_hosts_for_tests: false,
            default_download_dir,
            approved_roots: None,
            max_retries_per_segment: 5,
        }
    }
}
