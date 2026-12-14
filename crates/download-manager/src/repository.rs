use crate::errors::{DownloadError, DownloadResult};
use crate::models::{
    DownloadEventLogDto, DownloadListFilter, DownloadRecord, DownloadSegmentRecord,
    DownloadSettingsDto, DownloadSpeedSampleDto, DownloadStatus, LinkPolicy, SegmentState,
};
use sqlx::{Row, SqlitePool};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

pub fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

#[derive(Clone, Debug)]
pub struct DownloadRepository {
    pool: SqlitePool,
}

impl DownloadRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn get_or_init_settings(
        &self,
        default_dir: &str,
    ) -> DownloadResult<DownloadSettingsDto> {
        let row = sqlx::query(
            r#"
            SELECT default_dir, default_connections_per_link, global_max_concurrent_connections,
                   max_concurrent_downloads, segment_size_bytes, default_link_policy,
                   speed_limit_bps, phone_over_1gb_confirm, updated_at
            FROM download_settings WHERE id = 1
            "#,
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DownloadError::Database(e.to_string()))?;

        if let Some(r) = row {
            return Ok(DownloadSettingsDto {
                default_dir: r.try_get("default_dir").unwrap_or_else(|_| default_dir.into()),
                default_connections_per_link: r
                    .try_get::<i64, _>("default_connections_per_link")
                    .unwrap_or(4)
                    .max(1) as usize,
                global_max_concurrent_connections: r
                    .try_get::<i64, _>("global_max_concurrent_connections")
                    .unwrap_or(16)
                    .max(1) as usize,
                max_concurrent_downloads: r
                    .try_get::<i64, _>("max_concurrent_downloads")
                    .unwrap_or(2)
                    .max(1) as usize,
                segment_size_bytes: r
                    .try_get::<i64, _>("segment_size_bytes")
                    .unwrap_or(4 * 1024 * 1024)
                    .max(1024 * 1024) as u64,
                default_link_policy: LinkPolicy::from_db(
                    &r.try_get::<String, _>("default_link_policy")
                        .unwrap_or_else(|_| "balanced".into()),
                ),
                speed_limit_bps: r
                    .try_get::<i64, _>("speed_limit_bps")
                    .unwrap_or(0)
                    .max(0) as u64,
                phone_over_1gb_confirm: r
                    .try_get::<i64, _>("phone_over_1gb_confirm")
                    .unwrap_or(1)
                    != 0,
                updated_at: r.try_get("updated_at").unwrap_or_default(),
            }
            .clamped());
        }

        let mut settings = DownloadSettingsDto::default_with_dir(default_dir).clamped();
        settings.updated_at = now_rfc3339();
        self.save_settings(&settings).await?;
        Ok(settings)
    }

    pub async fn save_settings(&self, settings: &DownloadSettingsDto) -> DownloadResult<()> {
        let clamped = settings.clone().clamped();
        sqlx::query(
            r#"
            INSERT INTO download_settings (
                id, default_dir, default_connections_per_link, global_max_concurrent_connections,
                max_concurrent_downloads, segment_size_bytes, default_link_policy,
                speed_limit_bps, phone_over_1gb_confirm, updated_at
            ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(id) DO UPDATE SET
                default_dir = excluded.default_dir,
                default_connections_per_link = excluded.default_connections_per_link,
                global_max_concurrent_connections = excluded.global_max_concurrent_connections,
                max_concurrent_downloads = excluded.max_concurrent_downloads,
                segment_size_bytes = excluded.segment_size_bytes,
                default_link_policy = excluded.default_link_policy,
                speed_limit_bps = excluded.speed_limit_bps,
                phone_over_1gb_confirm = excluded.phone_over_1gb_confirm,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(&clamped.default_dir)
        .bind(clamped.default_connections_per_link as i64)
        .bind(clamped.global_max_concurrent_connections as i64)
        .bind(clamped.max_concurrent_downloads as i64)
        .bind(clamped.segment_size_bytes as i64)
        .bind(clamped.default_link_policy.as_str())
        .bind(clamped.speed_limit_bps as i64)
        .bind(if clamped.phone_over_1gb_confirm { 1_i64 } else { 0_i64 })
        .bind(&clamped.updated_at)
        .execute(&self.pool)
        .await
        .map_err(|e| DownloadError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn insert_download(
        &self,
        rec: &DownloadRecord,
        segments: &[DownloadSegmentRecord],
    ) -> DownloadResult<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DownloadError::Database(e.to_string()))?;

        sqlx::query(
            r#"
            INSERT INTO downloads (
                id, url_redacted, final_url_redacted, file_name, file_ext,
                dest_dir, dest_path, part_path, expected_sha256, verified_sha256,
                total_bytes, downloaded_bytes, wifi_bytes, phone_bytes,
                range_supported, etag, last_modified, content_type,
                status, link_policy, segment_size_bytes, max_connections_per_link,
                speed_limit_bps, allow_phone_over_1gb, error_code, error_message,
                speed_bps, eta_seconds, created_at, started_at, completed_at, updated_at
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10,
                ?11, ?12, ?13, ?14,
                ?15, ?16, ?17, ?18,
                ?19, ?20, ?21, ?22,
                ?23, ?24, ?25, ?26,
                ?27, ?28, ?29, ?30, ?31, ?32
            )
            "#,
        )
        .bind(&rec.id)
        .bind(&rec.url_redacted)
        .bind(&rec.final_url_redacted)
        .bind(&rec.file_name)
        .bind(&rec.file_ext)
        .bind(&rec.dest_dir)
        .bind(&rec.dest_path)
        .bind(&rec.part_path)
        .bind(&rec.expected_sha256)
        .bind(&rec.verified_sha256)
        .bind(rec.total_bytes.map(|v| v as i64))
        .bind(rec.downloaded_bytes as i64)
        .bind(rec.wifi_bytes as i64)
        .bind(rec.phone_bytes as i64)
        .bind(if rec.range_supported { 1_i64 } else { 0_i64 })
        .bind(&rec.etag)
        .bind(&rec.last_modified)
        .bind(&rec.content_type)
        .bind(rec.status.as_str())
        .bind(rec.link_policy.as_str())
        .bind(rec.segment_size_bytes as i64)
        .bind(rec.max_connections_per_link as i64)
        .bind(rec.speed_limit_bps as i64)
        .bind(if rec.allow_phone_over_1gb { 1_i64 } else { 0_i64 })
        .bind(&rec.error_code)
        .bind(&rec.error_message)
        .bind(rec.speed_bps)
        .bind(rec.eta_seconds)
        .bind(&rec.created_at)
        .bind(&rec.started_at)
        .bind(&rec.completed_at)
        .bind(&rec.updated_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| DownloadError::Database(e.to_string()))?;

        for seg in segments {
            upsert_segment_in_tx(&mut tx, seg).await?;
        }

        tx.commit()
            .await
            .map_err(|e| DownloadError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn update_download_progress_and_segments(
        &self,
        rec: &DownloadRecord,
        segments: &[DownloadSegmentRecord],
    ) -> DownloadResult<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DownloadError::Database(e.to_string()))?;

        sqlx::query(
            r#"
            UPDATE downloads SET
                final_url_redacted = ?2,
                dest_path = ?3,
                part_path = ?4,
                expected_sha256 = ?5,
                verified_sha256 = ?6,
                total_bytes = ?7,
                downloaded_bytes = ?8,
                wifi_bytes = ?9,
                phone_bytes = ?10,
                range_supported = ?11,
                etag = ?12,
                last_modified = ?13,
                status = ?14,
                link_policy = ?15,
                speed_limit_bps = ?16,
                allow_phone_over_1gb = ?17,
                error_code = ?18,
                error_message = ?19,
                speed_bps = ?20,
                eta_seconds = ?21,
                started_at = ?22,
                completed_at = ?23,
                updated_at = ?24
            WHERE id = ?1
            "#,
        )
        .bind(&rec.id)
        .bind(&rec.final_url_redacted)
        .bind(&rec.dest_path)
        .bind(&rec.part_path)
        .bind(&rec.expected_sha256)
        .bind(&rec.verified_sha256)
        .bind(rec.total_bytes.map(|v| v as i64))
        .bind(rec.downloaded_bytes as i64)
        .bind(rec.wifi_bytes as i64)
        .bind(rec.phone_bytes as i64)
        .bind(if rec.range_supported { 1_i64 } else { 0_i64 })
        .bind(&rec.etag)
        .bind(&rec.last_modified)
        .bind(rec.status.as_str())
        .bind(rec.link_policy.as_str())
        .bind(rec.speed_limit_bps as i64)
        .bind(if rec.allow_phone_over_1gb { 1_i64 } else { 0_i64 })
        .bind(&rec.error_code)
        .bind(&rec.error_message)
        .bind(rec.speed_bps)
        .bind(rec.eta_seconds)
        .bind(&rec.started_at)
        .bind(&rec.completed_at)
        .bind(&rec.updated_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| DownloadError::Database(e.to_string()))?;

        for seg in segments {
            upsert_segment_in_tx(&mut tx, seg).await?;
        }

        tx.commit()
            .await
            .map_err(|e| DownloadError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn get_download(&self, id: &str) -> DownloadResult<Option<DownloadRecord>> {
        let row = sqlx::query("SELECT * FROM downloads WHERE id = ?1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| DownloadError::Database(e.to_string()))?;
        let Some(r) = row else {
            return Ok(None);
        };
        let mut rec = row_to_download_record(&r)?;
        let segs = self.list_segments(id).await?;
        rec.segments_total = segs.len();
        rec.segments_completed = segs
            .iter()
            .filter(|s| s.state == SegmentState::Completed)
            .count();
        Ok(Some(rec))
    }

    pub async fn list_downloads(
        &self,
        filter: Option<&DownloadListFilter>,
    ) -> DownloadResult<Vec<DownloadRecord>> {
        let rows = sqlx::query("SELECT * FROM downloads ORDER BY created_at DESC")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| DownloadError::Database(e.to_string()))?;

        let mut list = Vec::with_capacity(rows.len());
        for r in rows {
            let mut rec = row_to_download_record(&r)?;
            if let Some(f) = filter {
                if let Some(ref st) = f.status {
                    if !st.is_empty() && st != "all" {
                        if st == "active" {
                            if !rec.status.is_active_or_waiting() {
                                continue;
                            }
                        } else if rec.status.as_str() != st {
                            continue;
                        }
                    }
                }
                if let Some(ref q) = f.search {
                    let ql = q.trim().to_ascii_lowercase();
                    if !ql.is_empty()
                        && !rec.file_name.to_ascii_lowercase().contains(&ql)
                        && !rec.url_redacted.to_ascii_lowercase().contains(&ql)
                    {
                        continue;
                    }
                }
            }
            let segs = self.list_segments(&rec.id).await?;
            rec.segments_total = segs.len();
            rec.segments_completed = segs
                .iter()
                .filter(|s| s.state == SegmentState::Completed)
                .count();
            list.push(rec);
        }
        Ok(list)
    }

    pub async fn list_segments(&self, download_id: &str) -> DownloadResult<Vec<DownloadSegmentRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM download_segments WHERE download_id = ?1 ORDER BY segment_index ASC",
        )
        .bind(download_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DownloadError::Database(e.to_string()))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let end_raw: i64 = r.try_get("end_byte").unwrap_or(-1);
            out.push(DownloadSegmentRecord {
                download_id: r.try_get("download_id").unwrap_or_default(),
                segment_index: r.try_get::<i64, _>("segment_index").unwrap_or(0) as u32,
                start_byte: r.try_get::<i64, _>("start_byte").unwrap_or(0).max(0) as u64,
                end_byte: if end_raw < 0 { None } else { Some(end_raw as u64) },
                downloaded_bytes: r.try_get::<i64, _>("downloaded_bytes").unwrap_or(0).max(0) as u64,
                state: SegmentState::from_db(
                    &r.try_get::<String, _>("state")
                        .unwrap_or_else(|_| "pending".into()),
                ),
                assigned_adapter: r.try_get("assigned_adapter").ok(),
                retry_count: r.try_get::<i64, _>("retry_count").unwrap_or(0).max(0) as u32,
                last_error: r.try_get("last_error").ok(),
                updated_at: r.try_get("updated_at").unwrap_or_default(),
            });
        }
        Ok(out)
    }

    pub async fn delete_download(&self, id: &str) -> DownloadResult<bool> {
        let res = sqlx::query("DELETE FROM downloads WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| DownloadError::Database(e.to_string()))?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn clear_completed(&self) -> DownloadResult<u64> {
        let res = sqlx::query(
            "DELETE FROM downloads WHERE status IN ('completed', 'cancelled', 'failed')",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| DownloadError::Database(e.to_string()))?;
        Ok(res.rows_affected())
    }

    pub async fn record_speed_sample(
        &self,
        download_id: &str,
        total_bps: f64,
        wifi_bps: f64,
        phone_bps: f64,
    ) -> DownloadResult<()> {
        sqlx::query(
            r#"
            INSERT INTO download_speed_samples (download_id, sampled_at, total_bps, wifi_bps, phone_bps)
            VALUES (?1, ?2, ?3, ?4, ?5)
            "#,
        )
        .bind(download_id)
        .bind(now_rfc3339())
        .bind(total_bps)
        .bind(wifi_bps)
        .bind(phone_bps)
        .execute(&self.pool)
        .await
        .map_err(|e| DownloadError::Database(e.to_string()))?;

        // Retain at most 180 recent samples per download.
        let _ = sqlx::query(
            r#"
            DELETE FROM download_speed_samples
            WHERE download_id = ?1 AND id NOT IN (
                SELECT id FROM download_speed_samples WHERE download_id = ?1 ORDER BY id DESC LIMIT 180
            )
            "#,
        )
        .bind(download_id)
        .execute(&self.pool)
        .await;
        Ok(())
    }

    pub async fn list_recent_samples(
        &self,
        download_id: &str,
        limit: i64,
    ) -> DownloadResult<Vec<DownloadSpeedSampleDto>> {
        let rows = sqlx::query(
            "SELECT sampled_at, total_bps, wifi_bps, phone_bps FROM download_speed_samples WHERE download_id = ?1 ORDER BY id DESC LIMIT ?2",
        )
        .bind(download_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DownloadError::Database(e.to_string()))?;

        let mut list: Vec<DownloadSpeedSampleDto> = rows
            .into_iter()
            .map(|r| DownloadSpeedSampleDto {
                sampled_at: r.try_get("sampled_at").unwrap_or_default(),
                total_bps: r.try_get("total_bps").unwrap_or(0.0),
                wifi_bps: r.try_get("wifi_bps").unwrap_or(0.0),
                phone_bps: r.try_get("phone_bps").unwrap_or(0.0),
            })
            .collect();
        list.reverse();
        Ok(list)
    }

    pub async fn append_event(
        &self,
        download_id: &str,
        event_type: &str,
        message: &str,
        metadata_json: Option<&str>,
    ) -> DownloadResult<()> {
        sqlx::query(
            r#"
            INSERT INTO download_events (download_id, event_type, message, metadata_json, created_at)
            VALUES (?1, ?2, ?3, ?4, ?5)
            "#,
        )
        .bind(download_id)
        .bind(event_type)
        .bind(message)
        .bind(metadata_json)
        .bind(now_rfc3339())
        .execute(&self.pool)
        .await
        .map_err(|e| DownloadError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn list_recent_events(
        &self,
        download_id: &str,
        limit: i64,
    ) -> DownloadResult<Vec<DownloadEventLogDto>> {
        let rows = sqlx::query(
            "SELECT event_type, message, metadata_json, created_at FROM download_events WHERE download_id = ?1 ORDER BY id DESC LIMIT ?2",
        )
        .bind(download_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DownloadError::Database(e.to_string()))?;

        Ok(rows
            .into_iter()
            .map(|r| DownloadEventLogDto {
                event_type: r.try_get("event_type").unwrap_or_default(),
                message: r.try_get("message").unwrap_or_default(),
                metadata_json: r.try_get("metadata_json").ok(),
                created_at: r.try_get("created_at").unwrap_or_default(),
            })
            .collect())
    }
}

async fn upsert_segment_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    seg: &DownloadSegmentRecord,
) -> DownloadResult<()> {
    let end_i64 = seg.end_byte.map(|v| v as i64).unwrap_or(-1);
    sqlx::query(
        r#"
        INSERT INTO download_segments (
            download_id, segment_index, start_byte, end_byte,
            downloaded_bytes, state, assigned_adapter, retry_count, last_error, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
        ON CONFLICT(download_id, segment_index) DO UPDATE SET
            end_byte = excluded.end_byte,
            downloaded_bytes = excluded.downloaded_bytes,
            state = excluded.state,
            assigned_adapter = excluded.assigned_adapter,
            retry_count = excluded.retry_count,
            last_error = excluded.last_error,
            updated_at = excluded.updated_at
        "#,
    )
    .bind(&seg.download_id)
    .bind(seg.segment_index as i64)
    .bind(seg.start_byte as i64)
    .bind(end_i64)
    .bind(seg.downloaded_bytes as i64)
    .bind(seg.state.as_str())
    .bind(&seg.assigned_adapter)
    .bind(seg.retry_count as i64)
    .bind(&seg.last_error)
    .bind(&seg.updated_at)
    .execute(&mut **tx)
    .await
    .map_err(|e| DownloadError::Database(e.to_string()))?;
    Ok(())
}

fn row_to_download_record(r: &sqlx::sqlite::SqliteRow) -> DownloadResult<DownloadRecord> {
    let total_bytes: Option<i64> = r.try_get("total_bytes").ok().flatten();
    let total_u64 = total_bytes.map(|v| v.max(0) as u64);
    let downloaded_u64 = r.try_get::<i64, _>("downloaded_bytes").unwrap_or(0).max(0) as u64;
    let progress_pct = match total_u64 {
        Some(t) if t > 0 => ((downloaded_u64 as f64 / t as f64) * 100.0).clamp(0.0, 100.0),
        _ => 0.0,
    };

    Ok(DownloadRecord {
        id: r.try_get("id").unwrap_or_default(),
        url_redacted: r.try_get("url_redacted").unwrap_or_default(),
        final_url_redacted: r.try_get("final_url_redacted").ok().flatten(),
        file_name: r.try_get("file_name").unwrap_or_default(),
        file_ext: r.try_get("file_ext").ok().flatten(),
        dest_dir: r.try_get("dest_dir").unwrap_or_default(),
        dest_path: r.try_get("dest_path").unwrap_or_default(),
        part_path: r.try_get("part_path").unwrap_or_default(),
        expected_sha256: r.try_get("expected_sha256").ok().flatten(),
        verified_sha256: r.try_get("verified_sha256").ok().flatten(),
        total_bytes: total_u64,
        downloaded_bytes: downloaded_u64,
        wifi_bytes: r.try_get::<i64, _>("wifi_bytes").unwrap_or(0).max(0) as u64,
        phone_bytes: r.try_get::<i64, _>("phone_bytes").unwrap_or(0).max(0) as u64,
        wifi_bps: 0.0,
        phone_bps: 0.0,
        active_wifi_connections: 0,
        active_phone_connections: 0,
        range_supported: r.try_get::<i64, _>("range_supported").unwrap_or(0) != 0,
        etag: r.try_get("etag").ok().flatten(),
        last_modified: r.try_get("last_modified").ok().flatten(),
        content_type: r.try_get("content_type").ok().flatten(),
        status: DownloadStatus::from_db(
            &r.try_get::<String, _>("status")
                .unwrap_or_else(|_| "failed".into()),
        ),
        link_policy: LinkPolicy::from_db(
            &r.try_get::<String, _>("link_policy")
                .unwrap_or_else(|_| "balanced".into()),
        ),
        segment_size_bytes: r
            .try_get::<i64, _>("segment_size_bytes")
            .unwrap_or(4 * 1024 * 1024)
            .max(1024 * 1024) as u64,
        max_connections_per_link: r
            .try_get::<i64, _>("max_connections_per_link")
            .unwrap_or(4)
            .max(1) as usize,
        speed_limit_bps: r.try_get::<i64, _>("speed_limit_bps").unwrap_or(0).max(0) as u64,
        allow_phone_over_1gb: r.try_get::<i64, _>("allow_phone_over_1gb").unwrap_or(0) != 0,
        error_code: r.try_get("error_code").ok().flatten(),
        error_message: r.try_get("error_message").ok().flatten(),
        speed_bps: r.try_get("speed_bps").unwrap_or(0.0),
        eta_seconds: r.try_get("eta_seconds").ok().flatten(),
        progress_pct,
        segments_total: 0,
        segments_completed: 0,
        created_at: r.try_get("created_at").unwrap_or_default(),
        started_at: r.try_get("started_at").ok().flatten(),
        completed_at: r.try_get("completed_at").ok().flatten(),
        updated_at: r.try_get("updated_at").unwrap_or_default(),
    })
}
