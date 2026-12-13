-- NM-08.W2: Persist application settings (Mode A usage profile) and record
-- the usage profile used for each speed test run.

CREATE TABLE IF NOT EXISTS app_settings (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

ALTER TABLE speed_test_results
    ADD COLUMN usage_profile TEXT NOT NULL DEFAULT 'download';
