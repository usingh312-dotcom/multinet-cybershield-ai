use crate::models::{
    DownloadSegmentRecord, SegmentState, MAX_SEGMENT_SIZE_BYTES, MIN_SEGMENT_SIZE_BYTES,
};
use std::collections::HashSet;

pub const MIN_WORK_STEAL_SPLIT_BYTES: u64 = 1024 * 1024; // 1 MiB minimum tail to steal

/// Clamps caller segment size into architectural `[1 MiB, 16 MiB]` bounds.
pub fn clamp_segment_size(bytes: u64) -> u64 {
    bytes.clamp(MIN_SEGMENT_SIZE_BYTES, MAX_SEGMENT_SIZE_BYTES)
}

#[derive(Debug, Clone)]
pub struct LiveSegment {
    pub segment_index: u32,
    pub start_byte: u64,
    /// Inclusive end byte (`None` only for un-ranged single-connection streams).
    pub end_byte: Option<u64>,
    pub downloaded_bytes: u64,
    pub state: SegmentState,
    pub assigned_adapter: Option<String>,
    pub retry_count: u32,
    pub last_error: Option<String>,
    pub updated_at: String,
    pub leased_by_worker: bool,
}

impl LiveSegment {
    pub fn total_len(&self) -> Option<u64> {
        self.end_byte
            .map(|end| end.saturating_sub(self.start_byte).saturating_add(1))
    }

    pub fn current_offset(&self) -> u64 {
        self.start_byte.saturating_add(self.downloaded_bytes)
    }

    pub fn remaining_bytes(&self) -> Option<u64> {
        let end = self.end_byte?;
        let total = end.saturating_sub(self.start_byte).saturating_add(1);
        Some(total.saturating_sub(self.downloaded_bytes))
    }

    pub fn is_finished(&self) -> bool {
        if self.state == SegmentState::Completed {
            return true;
        }
        matches!(self.remaining_bytes(), Some(0))
    }

    pub fn to_record(&self, download_id: &str) -> DownloadSegmentRecord {
        DownloadSegmentRecord {
            download_id: download_id.to_string(),
            segment_index: self.segment_index,
            start_byte: self.start_byte,
            end_byte: self.end_byte,
            downloaded_bytes: self.downloaded_bytes,
            state: self.state,
            assigned_adapter: self.assigned_adapter.clone(),
            retry_count: self.retry_count,
            last_error: self.last_error.clone(),
            updated_at: self.updated_at.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SegmentLease {
    pub segment_index: u32,
    pub resume_offset: u64,
    pub end_byte: Option<u64>,
    pub stolen_from_index: Option<u32>,
}

/// Coordinates segment creation, work-stealing, exact chunk clamping, and retries
/// for one download job so concurrent workers never write overlapping byte ranges.
#[derive(Debug)]
pub struct SegmentCoordinator {
    pub download_id: String,
    pub range_supported: bool,
    pub total_bytes: Option<u64>,
    pub segments: Vec<LiveSegment>,
    active_workers: HashSet<u32>,
}

impl SegmentCoordinator {
    /// Plans fresh segments cleanly from probe metadata.
    pub fn plan_new(
        download_id: impl Into<String>,
        total_bytes: Option<u64>,
        segment_size_bytes: u64,
        range_supported: bool,
        now_rfc3339: &str,
    ) -> Self {
        let id = download_id.into();
        let seg_size = clamp_segment_size(segment_size_bytes);
        let mut segments = Vec::new();

        if range_supported {
            if let Some(total) = total_bytes.filter(|&t| t > 0) {
                let mut start = 0u64;
                let mut idx = 0u32;
                while start < total {
                    let end = start.saturating_add(seg_size).saturating_sub(1).min(total - 1);
                    segments.push(LiveSegment {
                        segment_index: idx,
                        start_byte: start,
                        end_byte: Some(end),
                        downloaded_bytes: 0,
                        state: SegmentState::Pending,
                        assigned_adapter: None,
                        retry_count: 0,
                        last_error: None,
                        updated_at: now_rfc3339.to_string(),
                        leased_by_worker: false,
                    });
                    start = end.saturating_add(1);
                    idx = idx.saturating_add(1);
                }
                return Self {
                    download_id: id,
                    range_supported: true,
                    total_bytes: Some(total),
                    segments,
                    active_workers: HashSet::new(),
                };
            }
        }

        // Single-connection non-ranged or unknown-size stream fallback.
        segments.push(LiveSegment {
            segment_index: 0,
            start_byte: 0,
            end_byte: total_bytes.filter(|&t| t > 0).map(|t| t - 1),
            downloaded_bytes: 0,
            state: SegmentState::Pending,
            assigned_adapter: None,
            retry_count: 0,
            last_error: None,
            updated_at: now_rfc3339.to_string(),
            leased_by_worker: false,
        });

        Self {
            download_id: id,
            range_supported: false,
            total_bytes,
            segments,
            active_workers: HashSet::new(),
        }
    }

    /// Reconstructs coordinator from persisted SQLite segments during resume or crash recovery.
    /// Any previously `Active` segments reset safely to `Pending` keeping their `downloaded_bytes`.
    pub fn from_persisted(
        download_id: impl Into<String>,
        total_bytes: Option<u64>,
        range_supported: bool,
        mut persisted: Vec<DownloadSegmentRecord>,
        now_rfc3339: &str,
    ) -> Self {
        let id = download_id.into();
        persisted.sort_by_key(|s| s.segment_index);
        let segments: Vec<LiveSegment> = persisted
            .into_iter()
            .map(|r| {
                let mut state = r.state;
                let mut downloaded = r.downloaded_bytes;
                if !range_supported && state != SegmentState::Completed {
                    // Non-range streams must restart from byte 0 if interrupted.
                    downloaded = 0;
                    state = SegmentState::Pending;
                } else if state == SegmentState::Active || state == SegmentState::Failed {
                    state = SegmentState::Pending;
                }
                if let Some(end) = r.end_byte {
                    let cap = end.saturating_sub(r.start_byte).saturating_add(1);
                    if downloaded >= cap {
                        downloaded = cap;
                        state = SegmentState::Completed;
                    }
                }
                LiveSegment {
                    segment_index: r.segment_index,
                    start_byte: r.start_byte,
                    end_byte: r.end_byte,
                    downloaded_bytes: downloaded,
                    state,
                    assigned_adapter: r.assigned_adapter,
                    retry_count: r.retry_count,
                    last_error: r.last_error,
                    updated_at: now_rfc3339.to_string(),
                    leased_by_worker: false,
                }
            })
            .collect();

        if segments.is_empty() {
            return Self::plan_new(id, total_bytes, 4 * 1024 * 1024, range_supported, now_rfc3339);
        }

        Self {
            download_id: id,
            range_supported,
            total_bytes,
            segments,
            active_workers: HashSet::new(),
        }
    }

    /// Leases the next incomplete pending segment, or steals the tail half of the
    /// largest remaining active segment when queue work is exhausted.
    pub fn acquire_next_or_steal(
        &mut self,
        adapter_label: &str,
        now_rfc3339: &str,
    ) -> Option<SegmentLease> {
        // 1. Prefer unleased incomplete Pending segments in index order.
        for seg in &mut self.segments {
            if !seg.leased_by_worker && seg.state != SegmentState::Completed && !seg.is_finished() {
                seg.state = SegmentState::Active;
                seg.leased_by_worker = true;
                seg.assigned_adapter = Some(adapter_label.to_string());
                seg.updated_at = now_rfc3339.to_string();
                self.active_workers.insert(seg.segment_index);
                return Some(SegmentLease {
                    segment_index: seg.segment_index,
                    resume_offset: seg.current_offset(),
                    end_byte: seg.end_byte,
                    stolen_from_index: None,
                });
            }
        }

        // 2. Work-stealing: only valid when Range is supported and an active donor has >= 2 MiB remaining.
        if !self.range_supported {
            return None;
        }

        let donor_pos = self
            .segments
            .iter()
            .enumerate()
            .filter(|(_, s)| s.leased_by_worker && s.state == SegmentState::Active)
            .filter_map(|(pos, s)| {
                let rem = s.remaining_bytes()?;
                if rem >= MIN_WORK_STEAL_SPLIT_BYTES.saturating_mul(2) {
                    Some((pos, rem))
                } else {
                    None
                }
            })
            .max_by_key(|(_, rem)| *rem)
            .map(|(pos, _)| pos)?;

        let new_index = self
            .segments
            .iter()
            .map(|s| s.segment_index)
            .max()
            .unwrap_or(0)
            .saturating_add(1);

        let (donor_idx, stolen_start, stolen_end) = {
            let donor = &mut self.segments[donor_pos];
            let rem = donor.remaining_bytes()?;
            let half = (rem / 2).max(MIN_WORK_STEAL_SPLIT_BYTES);
            let old_end = donor.end_byte?;
            let split_start = donor.current_offset().saturating_add(rem - half);
            if split_start <= donor.current_offset() || split_start > old_end {
                return None;
            }
            donor.end_byte = Some(split_start - 1);
            donor.updated_at = now_rfc3339.to_string();
            (donor.segment_index, split_start, old_end)
        };

        self.segments.push(LiveSegment {
            segment_index: new_index,
            start_byte: stolen_start,
            end_byte: Some(stolen_end),
            downloaded_bytes: 0,
            state: SegmentState::Active,
            assigned_adapter: Some(adapter_label.to_string()),
            retry_count: 0,
            last_error: None,
            updated_at: now_rfc3339.to_string(),
            leased_by_worker: true,
        });
        self.active_workers.insert(new_index);

        Some(SegmentLease {
            segment_index: new_index,
            resume_offset: stolen_start,
            end_byte: Some(stolen_end),
            stolen_from_index: Some(donor_idx),
        })
    }

    /// Reserves the exact non-overlapping byte slice within `[offset..offset+len)`
    /// that belongs to `segment_index` (in case a work-stealer shortened `end_byte`),
    /// returning `(accepted_len, finished_segment)`.
    pub fn claim_write_slice(
        &mut self,
        segment_index: u32,
        expected_offset: u64,
        incoming_len: usize,
        now_rfc3339: &str,
    ) -> (usize, bool) {
        let Some(seg) = self
            .segments
            .iter_mut()
            .find(|s| s.segment_index == segment_index)
        else {
            return (0, true);
        };

        if seg.current_offset() != expected_offset {
            return (0, seg.is_finished());
        }

        let accept = match seg.remaining_bytes() {
            Some(rem) => (incoming_len as u64).min(rem) as usize,
            None => incoming_len,
        };

        seg.downloaded_bytes = seg.downloaded_bytes.saturating_add(accept as u64);
        seg.updated_at = now_rfc3339.to_string();

        let finished = seg.is_finished();
        if finished {
            seg.state = SegmentState::Completed;
            seg.leased_by_worker = false;
            self.active_workers.remove(&segment_index);
        }
        (accept, finished)
    }

    /// Marks an unknown-length (non-ranged) segment finished cleanly when EOF arrives.
    pub fn mark_eof_completed(&mut self, segment_index: u32, now_rfc3339: &str) {
        if let Some(seg) = self
            .segments
            .iter_mut()
            .find(|s| s.segment_index == segment_index)
        {
            if seg.downloaded_bytes > 0 {
                seg.end_byte = Some(seg.start_byte + seg.downloaded_bytes - 1);
            }
            seg.state = SegmentState::Completed;
            seg.leased_by_worker = false;
            seg.updated_at = now_rfc3339.to_string();
        }
        self.active_workers.remove(&segment_index);
    }

    /// Releases an active segment back to `Pending` (for pause/retry/failover),
    /// preserving downloaded progress when `range_supported` or resetting when non-ranged.
    pub fn release_for_retry(
        &mut self,
        segment_index: u32,
        increment_retry: bool,
        err: Option<String>,
        now_rfc3339: &str,
    ) {
        if let Some(seg) = self
            .segments
            .iter_mut()
            .find(|s| s.segment_index == segment_index)
        {
            seg.leased_by_worker = false;
            if seg.is_finished() {
                seg.state = SegmentState::Completed;
            } else {
                if !self.range_supported {
                    seg.downloaded_bytes = 0;
                }
                seg.state = SegmentState::Pending;
                if increment_retry {
                    seg.retry_count = seg.retry_count.saturating_add(1);
                }
                if err.is_some() {
                    seg.last_error = err;
                }
            }
            seg.updated_at = now_rfc3339.to_string();
        }
        self.active_workers.remove(&segment_index);
    }

    pub fn release_as_failed(&mut self, segment_index: u32, err: String, now_rfc3339: &str) {
        if let Some(seg) = self
            .segments
            .iter_mut()
            .find(|s| s.segment_index == segment_index)
        {
            seg.leased_by_worker = false;
            seg.state = SegmentState::Failed;
            seg.last_error = Some(err);
            seg.updated_at = now_rfc3339.to_string();
        }
        self.active_workers.remove(&segment_index);
    }

    pub fn total_downloaded_bytes(&self) -> u64 {
        self.segments.iter().map(|s| s.downloaded_bytes).sum()
    }

    pub fn all_completed(&self) -> bool {
        !self.segments.is_empty() && self.segments.iter().all(|s| s.state == SegmentState::Completed)
    }

    pub fn snapshot_records(&self) -> Vec<DownloadSegmentRecord> {
        self.segments
            .iter()
            .map(|s| s.to_record(&self.download_id))
            .collect()
    }

    pub fn counts(&self) -> (usize, usize) {
        let total = self.segments.len();
        let completed = self
            .segments
            .iter()
            .filter(|s| s.state == SegmentState::Completed)
            .count();
        (total, completed)
    }
}
