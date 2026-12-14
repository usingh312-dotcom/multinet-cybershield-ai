-- NM-08.X1: Intelligent Multi-Link Download Manager persistence schema (SQLite)
-- Additive migration; existing tables remain unchanged.

CREATE TABLE IF NOT EXISTS downloads (
    id TEXT PRIMARY KEY NOT NULL,
    url_redacted TEXT NOT NULL,
    final_url_redacted TEXT,
    file_name TEXT NOT NULL,
    file_ext TEXT,
    dest_dir TEXT NOT NULL,
    dest_path TEXT NOT NULL,
    part_path TEXT NOT NULL,
    expected_sha256 TEXT,
    verified_sha256 TEXT,
    total_bytes INTEGER,
    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
    wifi_bytes INTEGER NOT NULL DEFAULT 0,
    phone_bytes INTEGER NOT NULL DEFAULT 0,
    range_supported INTEGER NOT NULL DEFAULT 0,
    etag TEXT,
    last_modified TEXT,
    content_type TEXT,
    status TEXT NOT NULL,
    link_policy TEXT NOT NULL DEFAULT 'balanced',
    segment_size_bytes INTEGER NOT NULL DEFAULT 4194304,
    max_connections_per_link INTEGER NOT NULL DEFAULT 4,
    speed_limit_bps INTEGER NOT NULL DEFAULT 0,
    allow_phone_over_1gb INTEGER NOT NULL DEFAULT 0,
    error_code TEXT,
    error_message TEXT,
    speed_bps REAL NOT NULL DEFAULT 0,
    eta_seconds REAL,
    created_at TEXT NOT NULL,
    started_at TEXT,
    completed_at TEXT,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_downloads_status ON downloads(status);
CREATE INDEX IF NOT EXISTS idx_downloads_created_at ON downloads(created_at DESC);

CREATE TABLE IF NOT EXISTS download_segments (
    download_id TEXT NOT NULL,
    segment_index INTEGER NOT NULL,
    start_byte INTEGER NOT NULL,
    end_byte INTEGER NOT NULL,
    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL DEFAULT 'pending',
    assigned_adapter TEXT,
    retry_count INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (download_id, segment_index),
    FOREIGN KEY (download_id) REFERENCES downloads(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_download_segments_state
    ON download_segments(download_id, state);

CREATE TABLE IF NOT EXISTS download_settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    default_dir TEXT NOT NULL,
    default_connections_per_link INTEGER NOT NULL DEFAULT 4,
    global_max_concurrent_connections INTEGER NOT NULL DEFAULT 16,
    max_concurrent_downloads INTEGER NOT NULL DEFAULT 2,
    segment_size_bytes INTEGER NOT NULL DEFAULT 4194304,
    default_link_policy TEXT NOT NULL DEFAULT 'balanced',
    speed_limit_bps INTEGER NOT NULL DEFAULT 0,
    phone_over_1gb_confirm INTEGER NOT NULL DEFAULT 1,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS download_speed_samples (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    download_id TEXT NOT NULL,
    sampled_at TEXT NOT NULL,
    total_bps REAL NOT NULL,
    wifi_bps REAL NOT NULL DEFAULT 0,
    phone_bps REAL NOT NULL DEFAULT 0,
    FOREIGN KEY (download_id) REFERENCES downloads(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_download_speed_samples_dl_time
    ON download_speed_samples(download_id, sampled_at DESC);

CREATE TABLE IF NOT EXISTS download_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    download_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    message TEXT NOT NULL,
    metadata_json TEXT,
    created_at TEXT NOT NULL,
    FOREIGN KEY (download_id) REFERENCES downloads(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_download_events_dl_time
    ON download_events(download_id, created_at DESC);
