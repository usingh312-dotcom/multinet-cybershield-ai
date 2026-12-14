use crate::models::PhoneBudgetState;
use bonding_engine::ReliabilitySettings;
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Debug, Clone)]
pub struct BudgetReservation {
    pub bytes: u64,
    pub is_phone: bool,
}

#[derive(Debug, Clone)]
pub enum BudgetDecision {
    Allowed(BudgetReservation),
    Exhausted(PhoneBudgetState),
}

#[derive(Debug)]
struct InnerBudget {
    daily_used_bytes: u64,
    monthly_used_bytes: u64,
    reserved_bytes: u64,
    daily_limit_mib: u64,
    monthly_limit_mib: u64,
}

impl InnerBudget {
    fn snapshot(&self) -> PhoneBudgetState {
        let daily_limit_bytes = if self.daily_limit_mib > 0 {
            Some(self.daily_limit_mib.saturating_mul(1_048_576))
        } else {
            None
        };
        let monthly_limit_bytes = if self.monthly_limit_mib > 0 {
            Some(self.monthly_limit_mib.saturating_mul(1_048_576))
        } else {
            None
        };

        let mut max_pct = 0.0_f64;
        let mut remaining: Option<u64> = None;

        if let Some(limit) = daily_limit_bytes {
            let eff = self.daily_used_bytes.saturating_add(self.reserved_bytes);
            max_pct = max_pct.max((self.daily_used_bytes as f64 / limit as f64) * 100.0);
            let rem = limit.saturating_sub(eff);
            remaining = Some(remaining.map_or(rem, |r| r.min(rem)));
        }
        if let Some(limit) = monthly_limit_bytes {
            let eff = self.monthly_used_bytes.saturating_add(self.reserved_bytes);
            max_pct = max_pct.max((self.monthly_used_bytes as f64 / limit as f64) * 100.0);
            let rem = limit.saturating_sub(eff);
            remaining = Some(remaining.map_or(rem, |r| r.min(rem)));
        }

        let hard_blocked = match (daily_limit_bytes, monthly_limit_bytes) {
            (Some(dl), _) if self.daily_used_bytes >= dl => true,
            (_, Some(ml)) if self.monthly_used_bytes >= ml => true,
            _ => max_pct >= 100.0,
        };

        PhoneBudgetState {
            daily_used_bytes: self.daily_used_bytes,
            monthly_used_bytes: self.monthly_used_bytes,
            reserved_bytes: self.reserved_bytes,
            daily_limit_mib: self.daily_limit_mib,
            monthly_limit_mib: self.monthly_limit_mib,
            usage_pct: max_pct,
            warn_80: max_pct >= 80.0,
            blocked_100: hard_blocked,
            remaining_bytes: remaining,
        }
    }
}

/// Optional callback invoked when committed phone bytes change so the Tauri
/// diagnostics / proxy layer stays in sync with Download Manager usage.
pub type BudgetSyncHook = Arc<dyn Fn(u64, PhoneBudgetState) + Send + Sync>;

/// Thread-safe coordinator enforcing atomic reservations and hard 100% caps across
/// all concurrent Download Manager workers sharing a tethered phone connection.
#[derive(Clone)]
pub struct PhoneBudgetBridge {
    inner: Arc<Mutex<InnerBudget>>,
    sync_hook: Option<BudgetSyncHook>,
}

impl std::fmt::Debug for PhoneBudgetBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhoneBudgetBridge").finish()
    }
}

impl PhoneBudgetBridge {
    pub fn new(
        daily_used_bytes: u64,
        monthly_used_bytes: u64,
        daily_limit_mib: u64,
        monthly_limit_mib: u64,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(InnerBudget {
                daily_used_bytes,
                monthly_used_bytes,
                reserved_bytes: 0,
                daily_limit_mib,
                monthly_limit_mib,
            })),
            sync_hook: None,
        }
    }

    pub fn with_sync_hook(mut self, hook: BudgetSyncHook) -> Self {
        self.sync_hook = Some(hook);
        self
    }

    pub fn from_reliability(
        settings: &ReliabilitySettings,
        daily_used_bytes: u64,
        monthly_used_bytes: u64,
    ) -> Self {
        Self::new(
            daily_used_bytes,
            monthly_used_bytes,
            settings.phone_daily_limit_mib,
            settings.phone_monthly_limit_mib,
        )
    }

    pub async fn update_limits(&self, daily_limit_mib: u64, monthly_limit_mib: u64) {
        let mut inner = self.inner.lock().await;
        inner.daily_limit_mib = daily_limit_mib;
        inner.monthly_limit_mib = monthly_limit_mib;
    }

    pub async fn sync_external_usage(&self, daily_used_bytes: u64, monthly_used_bytes: u64) {
        let mut inner = self.inner.lock().await;
        inner.daily_used_bytes = inner.daily_used_bytes.max(daily_used_bytes);
        inner.monthly_used_bytes = inner.monthly_used_bytes.max(monthly_used_bytes);
    }

    pub async fn reset_usage(&self, reset_daily: bool, reset_monthly: bool) {
        let mut inner = self.inner.lock().await;
        if reset_daily {
            inner.daily_used_bytes = 0;
        }
        if reset_monthly {
            inner.monthly_used_bytes = 0;
        }
    }

    pub async fn snapshot(&self) -> PhoneBudgetState {
        self.inner.lock().await.snapshot()
    }

    /// Atomically reserves up to `requested_bytes` if the path uses mobile data.
    /// When the remaining budget is smaller than `requested_bytes`, grants the
    /// exact remaining allowance (`>= 1`) or returns `Exhausted`.
    pub async fn try_reserve(&self, is_phone: bool, requested_bytes: u64) -> BudgetDecision {
        if !is_phone {
            return BudgetDecision::Allowed(BudgetReservation {
                bytes: requested_bytes,
                is_phone: false,
            });
        }
        let mut inner = self.inner.lock().await;
        let snap = inner.snapshot();
        if snap.blocked_100 {
            return BudgetDecision::Exhausted(snap);
        }
        if let Some(remaining) = snap.remaining_bytes {
            if remaining == 0 {
                return BudgetDecision::Exhausted(snap);
            }
            let granted = requested_bytes.min(remaining);
            inner.reserved_bytes = inner.reserved_bytes.saturating_add(granted);
            BudgetDecision::Allowed(BudgetReservation {
                bytes: granted,
                is_phone: true,
            })
        } else {
            inner.reserved_bytes = inner.reserved_bytes.saturating_add(requested_bytes);
            BudgetDecision::Allowed(BudgetReservation {
                bytes: requested_bytes,
                is_phone: true,
            })
        }
    }

    /// Commits `actual_bytes` consumed under a previous reservation and releases
    /// any unused remainder atomically. Returns `(state, warn_80_crossed, blocked_100_crossed)`.
    pub async fn commit_actual(
        &self,
        reservation: BudgetReservation,
        actual_bytes: u64,
    ) -> (PhoneBudgetState, bool, bool) {
        if !reservation.is_phone {
            return (self.snapshot().await, false, false);
        }

        let (before, after) = {
            let mut inner = self.inner.lock().await;
            let before = inner.snapshot();
            inner.reserved_bytes = inner.reserved_bytes.saturating_sub(reservation.bytes);
            inner.daily_used_bytes = inner.daily_used_bytes.saturating_add(actual_bytes);
            inner.monthly_used_bytes = inner.monthly_used_bytes.saturating_add(actual_bytes);
            let after = inner.snapshot();
            (before, after)
        };

        if actual_bytes > 0 {
            if let Some(ref hook) = self.sync_hook {
                hook(actual_bytes, after.clone());
            }
        }

        let warn_crossed = !before.warn_80 && after.warn_80;
        let blocked_crossed = !before.blocked_100 && after.blocked_100;
        (after, warn_crossed, blocked_crossed)
    }

    /// Releases a reservation when no bytes were transferred (e.g. connection failure/cancel).
    pub async fn release(&self, reservation: BudgetReservation) {
        if !reservation.is_phone || reservation.bytes == 0 {
            return;
        }
        let mut inner = self.inner.lock().await;
        inner.reserved_bytes = inner.reserved_bytes.saturating_sub(reservation.bytes);
    }
}
