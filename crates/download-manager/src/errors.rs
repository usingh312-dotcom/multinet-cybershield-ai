use thiserror::Error;

/// Structured errors returned by the Multi-Link Download Manager.
#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),

    #[error("blocked URL ({code}): {message}", code = "blocked_url")]
    BlockedUrl { message: String },

    #[error("too many redirects ({0})")]
    TooManyRedirects(usize),

    #[error("server returned HTML instead of downloadable content ({0})")]
    UnexpectedHtmlResponse(String),

    #[error("HTTP {status} from server: {message}")]
    UpstreamHttp { status: u16, message: String },

    #[error("server does not support byte ranges properly: {0}")]
    UnsupportedRange(String),

    #[error("remote file changed while resuming (ETag or Last-Modified mismatch)")]
    ServerFileModified,

    #[error("network error: {0}")]
    Network(String),

    #[error("phone data budget exhausted: {0}")]
    BudgetExhausted(String),

    #[error("confirmation required for >1 GiB download over phone link: {0}")]
    ConfirmationRequired(String),

    #[error("invalid destination path: {0}")]
    DestinationInvalid(String),

    #[error("insufficient disk space: need {needed_bytes} bytes, only {available_bytes} bytes available")]
    DiskSpaceInsufficient {
        needed_bytes: u64,
        available_bytes: u64,
    },

    #[error("checksum verification failed: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },

    #[error("download not found: {0}")]
    NotFound(String),

    #[error("invalid state transition: {0}")]
    InvalidState(String),

    #[error("database error: {0}")]
    Database(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl DownloadError {
    /// Machine-readable error code persisted in SQLite and surfaced to IPC.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidUrl(_) => "invalid_url",
            Self::BlockedUrl { .. } => "blocked_url",
            Self::TooManyRedirects(_) => "too_many_redirects",
            Self::UnexpectedHtmlResponse(_) => "unexpected_html",
            Self::UpstreamHttp { status, .. } => match *status {
                401 => "http_401",
                403 => "http_403",
                404 => "http_404",
                416 => "http_416",
                429 => "http_429",
                503 => "http_503",
                _ => "http_error",
            },
            Self::UnsupportedRange(_) => "unsupported_range",
            Self::ServerFileModified => "server_file_modified",
            Self::Network(_) => "network_error",
            Self::BudgetExhausted(_) => "budget_exhausted",
            Self::ConfirmationRequired(_) => "confirmation_required",
            Self::DestinationInvalid(_) => "destination_invalid",
            Self::DiskSpaceInsufficient { .. } => "disk_space_insufficient",
            Self::ChecksumMismatch { .. } => "checksum_mismatch",
            Self::NotFound(_) => "not_found",
            Self::InvalidState(_) => "invalid_state",
            Self::Database(_) => "database_error",
            Self::Io(_) => "io_error",
        }
    }

    /// Returns `true` when retrying the same segment cannot succeed without user intervention.
    pub fn is_permanent(&self) -> bool {
        match self {
            Self::InvalidUrl(_)
            | Self::BlockedUrl { .. }
            | Self::TooManyRedirects(_)
            | Self::UnexpectedHtmlResponse(_)
            | Self::ServerFileModified
            | Self::ConfirmationRequired(_)
            | Self::DestinationInvalid(_)
            | Self::DiskSpaceInsufficient { .. }
            | Self::ChecksumMismatch { .. }
            | Self::NotFound(_)
            | Self::InvalidState(_) => true,
            Self::UpstreamHttp { status, .. } => matches!(*status, 400 | 401 | 403 | 404 | 410 | 416),
            _ => false,
        }
    }

    /// Returns `true` when transient backoff/failover retry is appropriate.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Network(_) => true,
            Self::UpstreamHttp { status, .. } => *status == 429 || *status >= 500,
            Self::Io(_) => true,
            _ => false,
        }
    }
}

pub type DownloadResult<T> = Result<T, DownloadError>;
