use crate::models::{AdapterKind, LinkInfo, LinkPolicy};
use bonding_engine::{is_phone_tethered_path, WanPathRecord};
use network_core::InterfaceKind;
use std::collections::HashMap;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub enum LinkSelection {
    Selected(LinkInfo),
    BudgetBlockedPhoneOnly,
    SavePhoneDataBlocked,
    NoHealthyLinks,
}

/// Converts a Bonding Engine `WanPathRecord` into a Download Manager `LinkInfo`.
pub fn link_info_from_wan_path(path: &WanPathRecord, estimated_bps: Option<f64>) -> LinkInfo {
    let is_phone = is_phone_tethered_path(path);
    let kind = if is_phone {
        AdapterKind::Phone
    } else {
        match path.kind {
            InterfaceKind::Wifi => AdapterKind::Wifi,
            InterfaceKind::Ethernet => AdapterKind::Ethernet,
            _ => AdapterKind::Unknown,
        }
    };

    LinkInfo {
        id: path.path_id.clone(),
        name: path.interface_name.clone(),
        if_index: path.interface_index,
        kind,
        is_phone,
        is_up: path.available && path.state.usable(),
        estimated_bps,
    }
}

/// Selects the optimal link for the next segment worker while respecting policies,
/// per-link concurrency caps, transient failure cooldowns, and mobile data caps.
#[derive(Debug, Default)]
pub struct LinkSelector {
    cooldowns: HashMap<String, Instant>,
    active_workers: HashMap<String, usize>,
    dispatch_cursor: usize,
}

impl LinkSelector {
    pub fn mark_failure(&mut self, link_id: &str, cooldown: Duration) {
        self.cooldowns
            .insert(link_id.to_string(), Instant::now() + cooldown);
    }

    pub fn clear_failure(&mut self, link_id: &str) {
        self.cooldowns.remove(link_id);
    }

    pub fn worker_started(&mut self, link_id: &str) {
        *self.active_workers.entry(link_id.to_string()).or_insert(0) += 1;
    }

    pub fn worker_finished(&mut self, link_id: &str) {
        if let Some(count) = self.active_workers.get_mut(link_id) {
            *count = count.saturating_sub(1);
        }
    }

    pub fn active_on_link(&self, link_id: &str) -> usize {
        self.active_workers.get(link_id).copied().unwrap_or(0)
    }

    /// Selects a link respecting `policy`, `phone_blocked_100`, and `max_per_link`.
    /// Also supports an unpinned "proxy default" fallback when `links` is empty in
    /// direct/unit-test environments.
    pub fn select_next(
        &mut self,
        links: &[LinkInfo],
        policy: LinkPolicy,
        phone_blocked_100: bool,
        max_per_link: usize,
    ) -> LinkSelection {
        let now = Instant::now();
        self.cooldowns.retain(|_, until| *until > now);

        let up_links: Vec<&LinkInfo> = links
            .iter()
            .filter(|l| l.is_up && !self.cooldowns.contains_key(&l.id))
            .collect();

        if up_links.is_empty() {
            return LinkSelection::NoHealthyLinks;
        }

        // Apply SavePhoneData filter before concurrency checks.
        let policy_filtered: Vec<&LinkInfo> = match policy {
            LinkPolicy::SavePhoneData => {
                let non_phone: Vec<&LinkInfo> =
                    up_links.iter().copied().filter(|l| !l.is_phone).collect();
                if non_phone.is_empty() {
                    return LinkSelection::SavePhoneDataBlocked;
                }
                non_phone
            }
            LinkPolicy::Balanced | LinkPolicy::MaxSpeed => {
                if phone_blocked_100 {
                    let non_phone: Vec<&LinkInfo> =
                        up_links.iter().copied().filter(|l| !l.is_phone).collect();
                    if non_phone.is_empty() {
                        return LinkSelection::BudgetBlockedPhoneOnly;
                    }
                    non_phone
                } else {
                    up_links
                }
            }
        };

        // Prefer links strictly below their `max_per_link` active worker quota.
        let with_capacity: Vec<&LinkInfo> = policy_filtered
            .iter()
            .copied()
            .filter(|l| self.active_on_link(&l.id) < max_per_link.max(1))
            .collect();

        let candidates = if with_capacity.is_empty() {
            policy_filtered
        } else {
            with_capacity
        };

        if candidates.len() == 1 {
            return LinkSelection::Selected(candidates[0].clone());
        }

        let chosen = match policy {
            LinkPolicy::Balanced | LinkPolicy::SavePhoneData => {
                // Least active workers first, rotating tie-breaker so all links fill up evenly.
                let start = self.dispatch_cursor % candidates.len();
                self.dispatch_cursor = self.dispatch_cursor.wrapping_add(1);
                let mut best = candidates[start];
                let mut best_load = self.active_on_link(&best.id);
                for offset in 1..candidates.len() {
                    let cand = candidates[(start + offset) % candidates.len()];
                    let load = self.active_on_link(&cand.id);
                    if load < best_load {
                        best = cand;
                        best_load = load;
                    }
                }
                best
            }
            LinkPolicy::MaxSpeed => {
                // Ensure every idle healthy link (`active == 0`) starts at least one flow
                // before stacking extra flows onto faster links.
                let start = self.dispatch_cursor % candidates.len();
                self.dispatch_cursor = self.dispatch_cursor.wrapping_add(1);
                let mut best = candidates[start];
                let mut best_score = max_speed_score(best, self.active_on_link(&best.id));
                for offset in 1..candidates.len() {
                    let cand = candidates[(start + offset) % candidates.len()];
                    let sc = max_speed_score(cand, self.active_on_link(&cand.id));
                    if sc > best_score {
                        best = cand;
                        best_score = sc;
                    }
                }
                best
            }
        };

        LinkSelection::Selected(chosen.clone())
    }
}

fn max_speed_score(link: &LinkInfo, active: usize) -> f64 {
    let bw = link.estimated_bps.unwrap_or(20_000_000.0).max(1_000_000.0);
    if active == 0 {
        1_000_000_000_000.0 + bw
    } else {
        bw / (active as f64 + 1.0)
    }
}
