pub mod budget_bridge;
pub mod errors;
pub mod filename;
pub mod integrity;
pub mod link_selector;
pub mod manager;
pub mod models;
pub mod probe;
pub mod rate_limiter;
pub mod recovery;
pub mod repository;
pub mod segment_planner;
pub mod storage;
pub mod transfer;
pub mod worker_pool;

pub use budget_bridge::{BudgetDecision, BudgetReservation, BudgetSyncHook, PhoneBudgetBridge};
pub use errors::{DownloadError, DownloadResult};
pub use filename::{
    derive_filename, extract_extension, extract_filename_from_content_disposition,
    redact_url_for_log, redact_url_for_storage, resolve_unique_destination, sanitize_filename,
    validate_destination_dir,
};
pub use integrity::{compute_file_sha256, normalize_sha256, verify_file_sha256};
pub use link_selector::{link_info_from_wan_path, LinkSelection, LinkSelector};
pub use manager::DownloadManager;
pub use models::{
    AdapterKind, AddDownloadRequest, DownloadDetail, DownloadEventLogDto, DownloadListFilter,
    DownloadRecord, DownloadRuntimeConfig, DownloadSegmentRecord, DownloadSettingsDto,
    DownloadSpeedSampleDto, DownloadStatus, DownloadSummary, IntegrityVerificationResult,
    LinkInfo, LinkPolicy, ManagerEvent, PhoneBudgetState, ProbeResult, SegmentState,
    UpdateDownloadSettingsRequest, DEFAULT_CONNECTIONS_PER_LINK,
    DEFAULT_GLOBAL_MAX_CONCURRENT_CONNECTIONS, DEFAULT_MAX_CONCURRENT_DOWNLOADS,
    DEFAULT_SEGMENT_SIZE_BYTES, MAX_CONCURRENT_DOWNLOADS_CAP, MAX_CONNECTIONS_PER_LINK,
    MAX_PROBE_REDIRECTS, MAX_SEGMENT_SIZE_BYTES, MIN_SEGMENT_SIZE_BYTES, ONE_GIB_BYTES,
};
pub use probe::{is_disallowed_ip, parse_content_range_header, probe_download_url, validate_download_url, ProbeOptions};
pub use rate_limiter::SharedTokenBucket;
pub use recovery::recover_interrupted_downloads;
pub use repository::DownloadRepository;
pub use segment_planner::{clamp_segment_size, LiveSegment, SegmentCoordinator, SegmentLease};
pub use worker_pool::{DefaultSingleLinkProvider, LinkProvider, StopSignal};
