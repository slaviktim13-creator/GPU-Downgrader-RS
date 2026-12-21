//! Thread-safe virtual VRAM accounting, hard budget enforcement (`E_OUTOFMEMORY`),
//! and segmented-memory bus throttling (GTX 970 3.5 + 0.5 GB layout).

use std::collections::HashMap;
use std::hint::spin_loop;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{self, GpuProfile};
use crate::logger;

pub const MIB: u64 = 1024 * 1024;
pub const E_OUTOFMEMORY_CODE: i32 = 0x8007_000E_u32 as i32;

/// Cap a single slow-segment or bus-throttle micro-pause so one huge allocation
/// produces a clear frame hitch without triggering a driver TDR or loading deadlock.
const MAX_SLOW_STALL_NS: u64 = 50_000_000; // 50 ms
/// Threshold above which `bus_throttle_factor` emulates narrower memory bus transfers.
const BUS_THROTTLE_MIN_BYTES: u64 = 4 * MIB;
/// Extra contention pause per MiB already resident past the fast segment boundary.
const OVERFLOW_DEPTH_NS_PER_MIB: f64 = 2_000.0; // 2 us / MiB
/// Threshold below which pure spin-waiting is preferred over OS `thread::sleep`.
const SLEEP_THRESHOLD_NS: u64 = 2_000_000; // 2 ms
/// Margin reserved for spin-finishing after `thread::sleep`.
const SLEEP_SPIN_MARGIN_NS: u64 = 1_000_000; // 1 ms

#[cfg(windows)]
pub type VramHr = windows::core::HRESULT;
#[cfg(not(windows))]
pub type VramHr = i32;

#[cfg(windows)]
#[inline]
pub fn e_out_of_memory() -> VramHr {
    windows::core::HRESULT(E_OUTOFMEMORY_CODE)
}

#[cfg(not(windows))]
#[inline]
pub fn e_out_of_memory() -> VramHr {
    E_OUTOFMEMORY_CODE
}

/// Active VRAM accounting and throttling policy derived from `GpuProfile`.
#[derive(Debug, Clone, PartialEq)]
pub struct VramPolicy {
    pub profile_id: String,
    /// Usable local budget reported via `IDXGIAdapter3::QueryVideoMemoryInfo::Budget`.
    /// For GTX 970 this is 3584 MiB (fast 224-bit pool).
    pub reported_budget_bytes: u64,
    /// Hard allocation ceiling before returning `E_OUTOFMEMORY`.
    /// Equals `reported_budget_bytes` on uniform GPUs, or `dedicated_video_memory_bytes()`
    /// (fast + slow = 4096 MiB) on segmented GPUs like `gtx970_35_05` (`gtx970_4gb`).
    pub hard_limit_bytes: u64,
    /// Boundary above which allocations enter the slow tail segment.
    pub fast_threshold_bytes: u64,
    /// Size of the slow tail segment (`0` on non-segmented GPUs).
    pub slow_segment_bytes: u64,
    /// Primary bus bandwidth in decimal GB/s (e.g. 196.0 for GTX 970).
    pub fast_bandwidth_gbps: f64,
    /// Slow tail bus bandwidth in decimal GB/s (e.g. 28.0 for GTX 970).
    pub slow_bandwidth_gbps: f64,
    /// Slowdown multiplier applied to large allocations (> 4 MiB) to emulate
    /// narrower memory buses (e.g. 1.4x for GTX 960, 2.5x for GT 1030).
    pub bus_throttle_factor: f64,
    /// When `false`, allocations are still tracked for telemetry without OOM or stalls.
    pub enforce: bool,
    /// When `true`, large transfers (> 4 MiB) apply `bus_throttle_factor` delays
    /// even when hard VRAM budget enforcement is toggled separately.
    pub emulate_bus_throttle: bool,
}

impl VramPolicy {
    pub fn from_profile(profile: &GpuProfile, enforce: bool) -> Self {
        let reported_budget_bytes = profile.budget_video_memory_bytes();
        let slow_segment_bytes = profile.slow_segment_bytes();

        if slow_segment_bytes > 0 {
            let hard_limit_bytes = profile.dedicated_video_memory_bytes();
            let fast_threshold_bytes = profile.fast_segment_bytes().min(hard_limit_bytes);
            Self {
                profile_id: profile.id.clone(),
                reported_budget_bytes,
                hard_limit_bytes,
                fast_threshold_bytes,
                slow_segment_bytes,
                fast_bandwidth_gbps: profile.memory_bandwidth_gbps,
                slow_bandwidth_gbps: profile.slow_segment_bandwidth_gbps,
                bus_throttle_factor: profile.bus_throttle_factor,
                enforce,
                emulate_bus_throttle: enforce && profile.bus_throttle_factor > 1.0,
            }
        } else {
            Self {
                profile_id: profile.id.clone(),
                reported_budget_bytes,
                hard_limit_bytes: reported_budget_bytes,
                fast_threshold_bytes: reported_budget_bytes,
                slow_segment_bytes: 0,
                fast_bandwidth_gbps: profile.memory_bandwidth_gbps,
                slow_bandwidth_gbps: 0.0,
                bus_throttle_factor: profile.bus_throttle_factor,
                enforce,
                emulate_bus_throttle: enforce && profile.bus_throttle_factor > 1.0,
            }
        }
    }

    pub fn has_slow_segment(&self) -> bool {
        self.slow_segment_bytes > 0
            && self.fast_bandwidth_gbps > self.slow_bandwidth_gbps
            && self.slow_bandwidth_gbps > 0.0
    }

    /// Computes the micro-pause (in nanoseconds) simulating the bandwidth drop
    /// (e.g. 196 GB/s -> 28 GB/s, ~30.6 ns/KiB = ~32.1 us/MiB) once allocations
    /// cross `fast_threshold_bytes` (3584 MiB on GTX 970).
    pub fn compute_slow_segment_delay_ns(&self, alloc_bytes: u64, new_total_bytes: u64) -> u64 {
        if !self.enforce || !self.has_slow_segment() || new_total_bytes <= self.fast_threshold_bytes
        {
            return 0;
        }

        let overflow_bytes = new_total_bytes - self.fast_threshold_bytes;
        let slow_bytes_in_alloc = alloc_bytes.min(overflow_bytes);

        // Decimal GB/s -> seconds per byte difference between slow and fast bus.
        let sec_per_byte_delta =
            (1.0 / (self.slow_bandwidth_gbps * 1e9)) - (1.0 / (self.fast_bandwidth_gbps * 1e9));
        let transfer_penalty_ns = (slow_bytes_in_alloc as f64) * sec_per_byte_delta * 1e9;

        // Modest depth-based contention penalty per MiB beyond the 3.5 GiB boundary.
        let overflow_mib = (overflow_bytes as f64) / (MIB as f64);
        let depth_penalty_ns = overflow_mib * OVERFLOW_DEPTH_NS_PER_MIB;

        let total_ns = (transfer_penalty_ns + depth_penalty_ns).ceil() as u64;
        total_ns.min(MAX_SLOW_STALL_NS)
    }

    /// Computes the streaming micro-delay (in nanoseconds) for large resources
    /// (`alloc_bytes > 4 MiB`) when `bus_throttle_factor > 1.0`.
    pub fn compute_bus_throttle_delay_ns(&self, alloc_bytes: u64) -> u64 {
        if !self.emulate_bus_throttle
            || self.bus_throttle_factor <= 1.0
            || alloc_bytes <= BUS_THROTTLE_MIN_BYTES
            || self.fast_bandwidth_gbps <= 0.0
        {
            return 0;
        }
        let baseline_ns = (alloc_bytes as f64) / self.fast_bandwidth_gbps;
        let extra_ns = (baseline_ns * (self.bus_throttle_factor - 1.0)).ceil() as u64;
        extra_ns.min(MAX_SLOW_STALL_NS)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VramSnapshot {
    pub current_allocated_bytes: u64,
    pub peak_allocated_bytes: u64,
    pub oom_rejections: u64,
    pub slow_segment_entries: u64,
    pub slow_segment_alloc_bytes: u64,
    pub slow_segment_delay_ns: u64,
    pub bus_throttle_delay_ns: u64,
    pub active_resource_count: usize,
    pub reported_budget_bytes: u64,
    pub hard_limit_bytes: u64,
    pub fast_threshold_bytes: u64,
    pub in_slow_segment: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocationOutcome {
    pub bytes: u64,
    pub new_total_bytes: u64,
    pub overflow_bytes: u64,
    pub entered_slow_segment: bool,
    pub in_slow_segment: bool,
    pub slow_delay_ns: u64,
    pub bus_delay_ns: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseOutcome {
    pub freed_bytes: u64,
    pub new_total_bytes: u64,
    pub exited_slow_segment: bool,
}

struct TrackerTables {
    allocations: HashMap<usize, u64>,
    pending: HashMap<u64, u64>,
}

pub struct VramTracker {
    current_allocated_bytes: AtomicU64,
    peak_allocated_bytes: AtomicU64,
    oom_rejections: AtomicU64,
    slow_segment_entries: AtomicU64,
    slow_segment_alloc_bytes: AtomicU64,
    slow_segment_delay_ns: AtomicU64,
    bus_throttle_delay_ns: AtomicU64,
    active_resource_count: AtomicUsize,
    in_slow_segment: AtomicBool,
    next_reservation_id: AtomicU64,
    tables: Mutex<TrackerTables>,
}

impl Default for VramTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl VramTracker {
    pub fn new() -> Self {
        Self {
            current_allocated_bytes: AtomicU64::new(0),
            peak_allocated_bytes: AtomicU64::new(0),
            oom_rejections: AtomicU64::new(0),
            slow_segment_entries: AtomicU64::new(0),
            slow_segment_alloc_bytes: AtomicU64::new(0),
            slow_segment_delay_ns: AtomicU64::new(0),
            bus_throttle_delay_ns: AtomicU64::new(0),
            active_resource_count: AtomicUsize::new(0),
            in_slow_segment: AtomicBool::new(false),
            next_reservation_id: AtomicU64::new(1),
            tables: Mutex::new(TrackerTables {
                allocations: HashMap::new(),
                pending: HashMap::new(),
            }),
        }
    }

    pub fn current_allocated_bytes(&self) -> u64 {
        self.current_allocated_bytes.load(Ordering::Acquire)
    }

    pub fn peak_allocated_bytes(&self) -> u64 {
        self.peak_allocated_bytes.load(Ordering::Acquire)
    }

    pub fn oom_rejections(&self) -> u64 {
        self.oom_rejections.load(Ordering::Acquire)
    }

    pub fn slow_segment_entries(&self) -> u64 {
        self.slow_segment_entries.load(Ordering::Acquire)
    }

    pub fn slow_segment_alloc_bytes(&self) -> u64 {
        self.slow_segment_alloc_bytes.load(Ordering::Acquire)
    }

    pub fn slow_segment_delay_ns(&self) -> u64 {
        self.slow_segment_delay_ns.load(Ordering::Acquire)
    }

    pub fn bus_throttle_delay_ns(&self) -> u64 {
        self.bus_throttle_delay_ns.load(Ordering::Acquire)
    }

    pub fn in_slow_segment(&self) -> bool {
        self.in_slow_segment.load(Ordering::Acquire)
    }

    /// Lock-free snapshot safe to invoke from `DLL_PROCESS_DETACH`.
    pub fn snapshot(&self, policy: &VramPolicy) -> VramSnapshot {
        VramSnapshot {
            current_allocated_bytes: self.current_allocated_bytes(),
            peak_allocated_bytes: self.peak_allocated_bytes(),
            oom_rejections: self.oom_rejections(),
            slow_segment_entries: self.slow_segment_entries(),
            slow_segment_alloc_bytes: self.slow_segment_alloc_bytes(),
            slow_segment_delay_ns: self.slow_segment_delay_ns(),
            bus_throttle_delay_ns: self.bus_throttle_delay_ns(),
            active_resource_count: self.active_resource_count.load(Ordering::Acquire),
            reported_budget_bytes: policy.reported_budget_bytes,
            hard_limit_bytes: policy.hard_limit_bytes,
            fast_threshold_bytes: policy.fast_threshold_bytes,
            in_slow_segment: self.in_slow_segment(),
        }
    }

    fn update_peak(&self, total: u64) {
        self.peak_allocated_bytes.fetch_max(total, Ordering::AcqRel);
    }

    fn evaluate_slow_segment(&self, alloc_bytes: u64, new_total: u64, policy: &VramPolicy) -> (bool, bool, u64, u64) {
        if !policy.enforce || !policy.has_slow_segment() || new_total <= policy.fast_threshold_bytes {
            return (false, false, 0, 0);
        }
        let overflow_bytes = new_total - policy.fast_threshold_bytes;
        let was_in_slow = self.in_slow_segment.swap(true, Ordering::AcqRel);
        let entered = !was_in_slow;
        if entered {
            self.slow_segment_entries.fetch_add(1, Ordering::Relaxed);
        }
        let delay_ns = policy.compute_slow_segment_delay_ns(alloc_bytes, new_total);
        let slow_bytes_in_alloc = alloc_bytes.min(overflow_bytes);
        self.slow_segment_alloc_bytes
            .fetch_add(slow_bytes_in_alloc, Ordering::Relaxed);
        self.slow_segment_delay_ns
            .fetch_add(delay_ns, Ordering::Relaxed);
        (entered, true, overflow_bytes, delay_ns)
    }

    fn maybe_exit_slow_segment(&self, new_total: u64, policy: &VramPolicy) -> bool {
        if policy.has_slow_segment() && new_total <= policy.fast_threshold_bytes {
            return self.in_slow_segment.swap(false, Ordering::AcqRel);
        }
        false
    }

    /// Direct single-step allocation accounting keyed by `ptr`.
    /// If `ptr` is already present, only the delta against its previous size is applied.
    pub fn try_allocate_with_policy(
        &self,
        ptr: usize,
        bytes: u64,
        policy: &VramPolicy,
    ) -> Result<AllocationOutcome, i32> {
        let outcome = {
            let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
            let current = self.current_allocated_bytes.load(Ordering::Acquire);
            let existing = tables.allocations.get(&ptr).copied().unwrap_or(0);
            let base = current.saturating_sub(existing);
            let new_total = base.checked_add(bytes).unwrap_or(u64::MAX);

            if policy.enforce && new_total > policy.hard_limit_bytes {
                self.oom_rejections.fetch_add(1, Ordering::Relaxed);
                return Err(E_OUTOFMEMORY_CODE);
            }

            tables.allocations.insert(ptr, bytes);
            self.active_resource_count
                .store(tables.allocations.len(), Ordering::Release);
            self.current_allocated_bytes.store(new_total, Ordering::Release);
            self.update_peak(new_total);

            let (entered, in_slow, overflow_bytes, slow_delay_ns) =
                self.evaluate_slow_segment(bytes, new_total, policy);
            if !in_slow {
                let _ = self.maybe_exit_slow_segment(new_total, policy);
            }
            let bus_delay_ns = policy.compute_bus_throttle_delay_ns(bytes);
            if bus_delay_ns > 0 {
                self.bus_throttle_delay_ns
                    .fetch_add(bus_delay_ns, Ordering::Relaxed);
            }

            AllocationOutcome {
                bytes,
                new_total_bytes: new_total,
                overflow_bytes,
                entered_slow_segment: entered,
                in_slow_segment: in_slow,
                slow_delay_ns,
                bus_delay_ns,
            }
        };
        Ok(outcome)
    }

    /// Phase 1 of two-phase allocation tracking for `CreateCommittedResource*` / `CreateHeap*`:
    /// atomically reserves `bytes` before the driver call executes so concurrent threads
    /// cannot overshoot `hard_limit_bytes`.
    pub fn reserve_with_policy(
        &self,
        bytes: u64,
        policy: &VramPolicy,
    ) -> Result<(u64, AllocationOutcome), i32> {
        let res_id = self.next_reservation_id.fetch_add(1, Ordering::Relaxed);
        let outcome = {
            let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
            let current = self.current_allocated_bytes.load(Ordering::Acquire);
            let new_total = current.checked_add(bytes).unwrap_or(u64::MAX);

            if policy.enforce && new_total > policy.hard_limit_bytes {
                self.oom_rejections.fetch_add(1, Ordering::Relaxed);
                return Err(E_OUTOFMEMORY_CODE);
            }

            tables.pending.insert(res_id, bytes);
            self.current_allocated_bytes.store(new_total, Ordering::Release);
            self.update_peak(new_total);

            let (entered, in_slow, overflow_bytes, slow_delay_ns) =
                self.evaluate_slow_segment(bytes, new_total, policy);
            let bus_delay_ns = policy.compute_bus_throttle_delay_ns(bytes);
            if bus_delay_ns > 0 {
                self.bus_throttle_delay_ns
                    .fetch_add(bus_delay_ns, Ordering::Relaxed);
            }

            AllocationOutcome {
                bytes,
                new_total_bytes: new_total,
                overflow_bytes,
                entered_slow_segment: entered,
                in_slow_segment: in_slow,
                slow_delay_ns,
                bus_delay_ns,
            }
        };
        Ok((res_id, outcome))
    }

    /// Phase 2a: binds a pending reservation to the unique lifetime key of the created object.
    pub fn commit_reservation(&self, reservation_id: u64, key: usize, policy: &VramPolicy) -> bool {
        let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        let Some(bytes) = tables.pending.remove(&reservation_id) else {
            return false;
        };
        if let Some(prev) = tables.allocations.insert(key, bytes) {
            let cur = self.current_allocated_bytes.load(Ordering::Acquire);
            let adjusted = cur.saturating_sub(prev);
            self.current_allocated_bytes.store(adjusted, Ordering::Release);
            let _ = self.maybe_exit_slow_segment(adjusted, policy);
        }
        self.active_resource_count
            .store(tables.allocations.len(), Ordering::Release);
        true
    }

    /// Phase 2b: rolls back a pending reservation when the underlying driver call fails.
    pub fn cancel_reservation(&self, reservation_id: u64, policy: &VramPolicy) -> Option<ReleaseOutcome> {
        let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        let freed_bytes = tables.pending.remove(&reservation_id)?;
        let cur = self.current_allocated_bytes.load(Ordering::Acquire);
        let new_total = cur.saturating_sub(freed_bytes);
        self.current_allocated_bytes.store(new_total, Ordering::Release);
        let exited = self.maybe_exit_slow_segment(new_total, policy);
        Some(ReleaseOutcome {
            freed_bytes,
            new_total_bytes: new_total,
            exited_slow_segment: exited,
        })
    }

    /// Releases tracked bytes previously associated with `key` upon object destruction.
    pub fn release_with_policy(&self, key: usize, policy: &VramPolicy) -> Option<ReleaseOutcome> {
        let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        let freed_bytes = tables.allocations.remove(&key)?;
        self.active_resource_count
            .store(tables.allocations.len(), Ordering::Release);
        let cur = self.current_allocated_bytes.load(Ordering::Acquire);
        let new_total = cur.saturating_sub(freed_bytes);
        self.current_allocated_bytes.store(new_total, Ordering::Release);
        let exited = self.maybe_exit_slow_segment(new_total, policy);
        Some(ReleaseOutcome {
            freed_bytes,
            new_total_bytes: new_total,
            exited_slow_segment: exited,
        })
    }
}

/// Applies the simulated GTX 970 slow-segment delay outside any tracker lock.
fn apply_slow_segment_delay(delay_ns: u64) {
    if delay_ns == 0 {
        return;
    }
    let start = Instant::now();
    let target = Duration::from_nanos(delay_ns);
    if delay_ns >= SLEEP_THRESHOLD_NS {
        thread::sleep(Duration::from_nanos(delay_ns - SLEEP_SPIN_MARGIN_NS));
    }
    while start.elapsed() < target {
        spin_loop();
    }
}

fn active_policy() -> VramPolicy {
    let cfg = config::get();
    let mut pol = VramPolicy::from_profile(
        &cfg.profile,
        cfg.emulation.enabled && cfg.emulation.enforce_vram_budget,
    );
    pol.emulate_bus_throttle =
        cfg.emulation.enabled && cfg.profile.bus_throttle_factor > 1.0;
    pol
}

static GLOBAL_TRACKER: OnceLock<VramTracker> = OnceLock::new();
static GLOBAL_POLICY: OnceLock<VramPolicy> = OnceLock::new();
static LOGGED_BUS_THROTTLE: AtomicBool = AtomicBool::new(false);

fn tracker() -> &'static VramTracker {
    GLOBAL_TRACKER.get_or_init(VramTracker::new)
}

fn policy() -> &'static VramPolicy {
    GLOBAL_POLICY.get_or_init(active_policy)
}

fn log_oom(bytes: u64, pol: &VramPolicy) {
    let cur = tracker().current_allocated_bytes();
    let peak = tracker().peak_allocated_bytes();
    let count = tracker().oom_rejections();
    logger::warn(&format!(
        "VRAM OOM rejected (profile=`{}`): requested={} MiB ({} bytes), current={} MiB, peak={} MiB, hard_limit={} MiB, oom_rejections={} -> returning E_OUTOFMEMORY (0x8007000E)",
        pol.profile_id,
        bytes / MIB,
        bytes,
        cur / MIB,
        peak / MIB,
        pol.hard_limit_bytes / MIB,
        count,
    ));
}

fn handle_slow_segment_outcome(outcome: &AllocationOutcome, pol: &VramPolicy) {
    if outcome.in_slow_segment {
        if outcome.entered_slow_segment {
            logger::warn(&format!(
                "Slow VRAM segment entered (profile=`{}`): usage={} MiB exceeds fast zone {} MiB (overflow={:.2} MiB, bus throttled {:.0} -> {:.0} GB/s, stall={:.2} ms)",
                pol.profile_id,
                outcome.new_total_bytes / MIB,
                pol.fast_threshold_bytes / MIB,
                outcome.overflow_bytes as f64 / MIB as f64,
                pol.fast_bandwidth_gbps,
                pol.slow_bandwidth_gbps,
                outcome.slow_delay_ns as f64 / 1_000_000.0,
            ));
        } else {
            logger::debug(&format!(
                "Slow VRAM segment allocation: +{} KiB, total={} MiB, overflow={:.2} MiB, stall={:.3} ms",
                outcome.bytes / 1024,
                outcome.new_total_bytes / MIB,
                outcome.overflow_bytes as f64 / MIB as f64,
                outcome.slow_delay_ns as f64 / 1_000_000.0,
            ));
        }
    }

    if outcome.bus_delay_ns > 0 {
        if !LOGGED_BUS_THROTTLE.swap(true, Ordering::Relaxed) {
            logger::info(&format!(
                "Memory bus throttling active (profile=`{}`): factor={:.2}x on resources > {} MiB (nominal={:.1} GB/s, example +{} MiB -> {:.3} ms delay)",
                pol.profile_id,
                pol.bus_throttle_factor,
                BUS_THROTTLE_MIN_BYTES / MIB,
                pol.fast_bandwidth_gbps,
                outcome.bytes / MIB,
                outcome.bus_delay_ns as f64 / 1_000_000.0,
            ));
        } else {
            logger::debug(&format!(
                "Bus throttle: +{} MiB transfer delayed by {:.3} ms (factor={:.2}x)",
                outcome.bytes / MIB,
                outcome.bus_delay_ns as f64 / 1_000_000.0,
                pol.bus_throttle_factor,
            ));
        }
    }

    let total_delay_ns = outcome
        .slow_delay_ns
        .saturating_add(outcome.bus_delay_ns)
        .min(MAX_SLOW_STALL_NS);
    apply_slow_segment_delay(total_delay_ns);
}

fn log_release(key: usize, rel: &ReleaseOutcome, pol: &VramPolicy) {
    if rel.exited_slow_segment {
        logger::info(&format!(
            "Slow VRAM segment exited (profile=`{}`): freed={} KiB, usage={} MiB (back within fast {} MiB zone)",
            pol.profile_id,
            rel.freed_bytes / 1024,
            rel.new_total_bytes / MIB,
            pol.fast_threshold_bytes / MIB,
        ));
    } else {
        logger::debug(&format!(
            "VRAM released (key=0x{key:X}): freed={} KiB, current={} MiB",
            rel.freed_bytes / 1024,
            rel.new_total_bytes / MIB,
        ));
    }
}

/// RAII reservation token for two-phase D3D12 resource/heap creation.
/// Automatically rolls back reserved bytes on `Drop` if neither `commit` nor `cancel` runs.
pub struct VramReservation {
    id: u64,
    bytes: u64,
    active: bool,
}

impl VramReservation {
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn commit(mut self, key: usize) {
        self.active = false;
        let _ = tracker().commit_reservation(self.id, key, policy());
    }

    pub fn cancel(mut self) {
        self.active = false;
        let pol = policy();
        if let Some(rel) = tracker().cancel_reservation(self.id, pol) {
            log_release(0, &rel, pol);
        }
    }
}

impl Drop for VramReservation {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            let pol = policy();
            if let Some(rel) = tracker().cancel_reservation(self.id, pol) {
                log_release(0, &rel, pol);
            }
        }
    }
}

pub fn current_allocated_bytes() -> u64 {
    tracker().current_allocated_bytes()
}

pub fn peak_allocated_bytes() -> u64 {
    tracker().peak_allocated_bytes()
}

pub fn oom_rejections() -> u64 {
    tracker().oom_rejections()
}

pub fn reported_budget_bytes() -> u64 {
    policy().reported_budget_bytes
}

pub fn hard_limit_bytes() -> u64 {
    policy().hard_limit_bytes
}

pub fn snapshot() -> VramSnapshot {
    tracker().snapshot(policy())
}

/// Lock-free, non-initializing snapshot for `DLL_PROCESS_DETACH`.
pub fn peek_shutdown_snapshot() -> Option<VramSnapshot> {
    let t = GLOBAL_TRACKER.get()?;
    let pol = GLOBAL_POLICY.get()?;
    Some(t.snapshot(pol))
}

pub fn try_allocate(ptr: usize, bytes: u64) -> Result<(), VramHr> {
    let pol = policy();
    match tracker().try_allocate_with_policy(ptr, bytes, pol) {
        Ok(outcome) => {
            handle_slow_segment_outcome(&outcome, pol);
            Ok(())
        }
        Err(_) => {
            log_oom(bytes, pol);
            Err(e_out_of_memory())
        }
    }
}

pub fn reserve(bytes: u64) -> Result<VramReservation, VramHr> {
    let pol = policy();
    match tracker().reserve_with_policy(bytes, pol) {
        Ok((id, outcome)) => {
            handle_slow_segment_outcome(&outcome, pol);
            Ok(VramReservation {
                id,
                bytes,
                active: true,
            })
        }
        Err(_) => {
            log_oom(bytes, pol);
            Err(e_out_of_memory())
        }
    }
}

pub fn release_resource(ptr: usize) -> Option<u64> {
    let pol = policy();
    let rel = tracker().release_with_policy(ptr, pol)?;
    log_release(ptr, &rel, pol);
    Some(rel.freed_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn gtx960_policy() -> VramPolicy {
        let p = GpuProfile::from_preset("gtx960_4gb").unwrap();
        VramPolicy::from_profile(&p, true)
    }

    fn gtx970_policy() -> VramPolicy {
        let p = GpuProfile::from_preset("gtx970_4gb").unwrap();
        VramPolicy::from_profile(&p, true)
    }

    #[test]
    fn tracks_allocations_peak_and_release() {
        let pol = gtx960_policy();
        let t = VramTracker::new();

        let o1 = t.try_allocate_with_policy(0x1000, 1024 * MIB, &pol).unwrap();
        assert_eq!(o1.new_total_bytes, 1024 * MIB);
        assert!(!o1.in_slow_segment);

        let o2 = t.try_allocate_with_policy(0x2000, 512 * MIB, &pol).unwrap();
        assert_eq!(o2.new_total_bytes, 1536 * MIB);
        assert_eq!(t.peak_allocated_bytes(), 1536 * MIB);

        let rel = t.release_with_policy(0x1000, &pol).unwrap();
        assert_eq!(rel.freed_bytes, 1024 * MIB);
        assert_eq!(t.current_allocated_bytes(), 512 * MIB);
        assert_eq!(t.peak_allocated_bytes(), 1536 * MIB);
        assert!(t.release_with_policy(0x1000, &pol).is_none());
    }

    #[test]
    fn rejects_over_budget_with_e_outofmemory_without_corrupting_state() {
        let pol = gtx960_policy();
        let t = VramTracker::new();
        assert_eq!(pol.hard_limit_bytes, 3840 * MIB);

        t.try_allocate_with_policy(1, 3800 * MIB, &pol).unwrap();
        let err = t.try_allocate_with_policy(2, 64 * MIB, &pol).unwrap_err();
        assert_eq!(err, E_OUTOFMEMORY_CODE);
        assert_eq!(t.oom_rejections(), 1);
        assert_eq!(t.current_allocated_bytes(), 3800 * MIB);
        assert_eq!(t.peak_allocated_bytes(), 3800 * MIB);
        assert_eq!(t.snapshot(&pol).active_resource_count, 1);
    }

    #[test]
    fn gtx970_segmented_pool_throttles_above_3584_mib_and_ooms_above_4096_mib() {
        let pol = gtx970_policy();
        assert_eq!(pol.profile_id, "gtx970_35_05");
        assert_eq!(pol.reported_budget_bytes, 3584 * MIB);
        assert_eq!(pol.fast_threshold_bytes, 3584 * MIB);
        assert_eq!(pol.hard_limit_bytes, 4096 * MIB);
        assert!(pol.has_slow_segment());

        let t = VramTracker::new();
        let o1 = t.try_allocate_with_policy(1, 3584 * MIB, &pol).unwrap();
        assert!(!o1.in_slow_segment);
        assert_eq!(o1.slow_delay_ns, 0);

        // Enter the slow 512 MiB tail with a 128 MiB allocation.
        let o2 = t.try_allocate_with_policy(2, 128 * MIB, &pol).unwrap();
        assert!(o2.entered_slow_segment);
        assert!(o2.in_slow_segment);
        assert_eq!(o2.overflow_bytes, 128 * MIB);
        assert!(o2.slow_delay_ns > 3_500_000, "expected >3.5 ms delay, got {} ns", o2.slow_delay_ns);
        assert_eq!(t.slow_segment_entries(), 1);

        // Second allocation inside slow tail must NOT re-trigger `entered_slow_segment`.
        let o3 = t.try_allocate_with_policy(3, 128 * MIB, &pol).unwrap();
        assert!(!o3.entered_slow_segment);
        assert!(o3.in_slow_segment);
        assert_eq!(o3.overflow_bytes, 256 * MIB);
        assert!(o3.slow_delay_ns > o2.slow_delay_ns);
        assert_eq!(t.slow_segment_alloc_bytes(), 256 * MIB);
        assert_eq!(t.slow_segment_delay_ns(), o2.slow_delay_ns + o3.slow_delay_ns);

        // Exceeding 4096 MiB total must still fail with E_OUTOFMEMORY.
        assert_eq!(
            t.try_allocate_with_policy(4, 257 * MIB, &pol).unwrap_err(),
            E_OUTOFMEMORY_CODE
        );

        // Releasing both slow-zone allocations returns cleanly to fast pool.
        assert!(!t.release_with_policy(3, &pol).unwrap().exited_slow_segment);
        assert!(t.release_with_policy(2, &pol).unwrap().exited_slow_segment);
        assert!(!t.in_slow_segment());
    }

    #[test]
    fn two_phase_reserve_commit_and_cancel_preserve_exact_bytes() {
        let pol = gtx960_policy();
        let t = VramTracker::new();

        let (id1, _) = t.reserve_with_policy(100 * MIB, &pol).unwrap();
        assert_eq!(t.current_allocated_bytes(), 100 * MIB);
        assert!(t.commit_reservation(id1, 0xAA, &pol));
        assert_eq!(t.snapshot(&pol).active_resource_count, 1);

        let (id2, _) = t.reserve_with_policy(200 * MIB, &pol).unwrap();
        assert_eq!(t.current_allocated_bytes(), 300 * MIB);
        let cancelled = t.cancel_reservation(id2, &pol).unwrap();
        assert_eq!(cancelled.freed_bytes, 200 * MIB);
        assert_eq!(t.current_allocated_bytes(), 100 * MIB);
        assert_eq!(t.snapshot(&pol).active_resource_count, 1);
    }

    #[test]
    fn replacing_existing_ptr_applies_only_delta() {
        let pol = gtx960_policy();
        let t = VramTracker::new();

        t.try_allocate_with_policy(0x55, 500 * MIB, &pol).unwrap();
        t.try_allocate_with_policy(0x55, 700 * MIB, &pol).unwrap();
        assert_eq!(t.current_allocated_bytes(), 700 * MIB);
        assert_eq!(t.snapshot(&pol).active_resource_count, 1);

        t.try_allocate_with_policy(0x55, 200 * MIB, &pol).unwrap();
        assert_eq!(t.current_allocated_bytes(), 200 * MIB);
    }

    #[test]
    fn concurrent_allocations_never_exceed_hard_limit() {
        let pol = Arc::new(gtx960_policy());
        let t = Arc::new(VramTracker::new());
        let mut handles = Vec::new();
        for tid in 0..8usize {
            let pol_c = Arc::clone(&pol);
            let t_c = Arc::clone(&t);
            handles.push(thread::spawn(move || {
                let mut ok = 0u64;
                for i in 0..200usize {
                    let key = tid * 10_000 + i + 1;
                    if t_c.try_allocate_with_policy(key, 64 * MIB, &pol_c).is_ok() {
                        ok += 1;
                    }
                }
                ok
            }));
        }
        let total_ok: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(total_ok, 3840 / 64);
        assert_eq!(t.current_allocated_bytes(), 3840 * MIB);
        assert_eq!(t.oom_rejections(), 8 * 200 - total_ok);
    }

    #[test]
    fn bus_throttle_factor_applies_only_above_4_mib_and_scales_with_bandwidth() {
        let gtx960 = gtx960_policy();
        assert!((gtx960.bus_throttle_factor - 1.4).abs() < f64::EPSILON);
        assert_eq!(gtx960.compute_bus_throttle_delay_ns(4 * MIB), 0);
        let d960 = gtx960.compute_bus_throttle_delay_ns(64 * MIB);
        assert!(d960 > 200_000 && d960 < 500_000, "unexpected GTX 960 64 MiB delay: {d960} ns");

        let gt1030 = VramPolicy::from_profile(&GpuProfile::from_preset("gt1030_2gb").unwrap(), true);
        assert!((gt1030.bus_throttle_factor - 2.5).abs() < f64::EPSILON);
        let d1030 = gt1030.compute_bus_throttle_delay_ns(64 * MIB);
        assert!(d1030 > d960 * 5, "GT 1030 (48 GB/s, 2.5x) should throttle much harder than GTX 960: {d1030} vs {d960}");
        assert!(d1030 <= MAX_SLOW_STALL_NS);

        let gtx970 = gtx970_policy();
        assert_eq!(gtx970.compute_bus_throttle_delay_ns(128 * MIB), 0);

        let disabled = VramPolicy::from_profile(&GpuProfile::from_preset("gt1030_2gb").unwrap(), false);
        assert_eq!(disabled.compute_bus_throttle_delay_ns(128 * MIB), 0);
    }

    #[test]
    fn bus_throttle_delay_is_capped_for_huge_allocations() {
        let gt1030 = VramPolicy::from_profile(&GpuProfile::from_preset("gt1030_2gb").unwrap(), true);
        assert_eq!(gt1030.compute_bus_throttle_delay_ns(4096 * MIB), MAX_SLOW_STALL_NS);
    }
}
