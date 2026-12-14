// cpu/mod.rs
// Userspace CPU frequency governor.
//
// The original uperf uses a per-cluster energy model to choose a
// frequency ceiling that bounds power draw to the configured limit
// while leaving headroom (margin) for burst loads.
//
// Model (from the original README):
//   power ≈ k × freq²  (simplified quadratic)
// The actual model is a piecewise linear fit anchored at typical_power @
// typical_freq, with different slopes for the efficiency / sweet-spot /
// linear / turbo regions.
//
// Here we implement:
//   1. ClusterGovernor: samples top-app cgroup utilisation (cgroup v1
//      cpuacct per-cpu, cgroup v2 cpu.stat aggregate, global /proc/stat
//      fallback), computes the target frequency from the piecewise energy
//      model, writes scaling_max_freq.
//   2. PowerModel: the per-cluster energy model arithmetic.
//
// Budget model: slowLimitPower / fastLimitPower are TOTAL CPU watts (summed
// over all clusters) and are shared out by demand — see PowerModel::plan.
// The fast limit is paid for from an energy bucket (fastLimitCapacity, J);
// when it runs dry the governor falls back to the slow limit until it has
// refilled. See `Governor` for the full parameter table.
//
// Optimizations vs the first rewrite:
//   • Utilisation is sampled from the foreground app's cgroup instead of
//     the global /proc/stat, so background load no longer skews decisions.
//   • Write hysteresis: raise immediately, lower only past a 5% drop,
//     and never write the same cluster twice within 100 ms — avoids
//     frequency fighting with the in-kernel governor (schedutil/WALT).
//   • The piecewise model now uses the free/sweet/plain fields from the
//     config (they were dead fields in the first rewrite).

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::collections::HashMap;
use crate::config::{CpuModule, ClusterPowerModel, CpuInitials};
use crate::sysfs::SysfsWriter;

// ── Power model ───────────────────────────────────────────────────────────────

pub struct PowerModel {
    clusters: Vec<ClusterModel>,
}

struct ClusterModel {
    cfg:           ClusterPowerModel,
    /// cpu ids that belong to this cluster
    cpus:          Vec<u32>,
    /// frequencies available on this cluster (kHz), sorted ascending
    available_khz: Vec<u64>,
}

/// Result of one budget-allocation pass.
pub struct Plan {
    /// Per cluster: (cpu ids, frequency ceiling in kHz).
    pub limits: Vec<(Vec<u32>, u64)>,
    /// Estimated CPU power (W) if every cluster ran at its ceiling with the
    /// measured utilisation. Feeds the fast-limit energy bucket.
    pub est_power_w: f64,
}

impl PowerModel {
    pub fn new(module: &CpuModule, cpumask: &HashMap<String, Vec<u32>>) -> Self {
        // Match clusters by index (c0, c1, c2 …)
        let cluster_keys = {
            let mut keys: Vec<String> = cpumask.keys()
                .filter(|k| k.starts_with('c') && k[1..].parse::<u32>().is_ok())
                .cloned()
                .collect();
            keys.sort_by_key(|k| k[1..].parse::<u32>().unwrap_or(99));
            keys
        };

        let clusters = module.power_model.iter().enumerate().map(|(i, cfg)| {
            let cpus = cluster_keys.get(i)
                .and_then(|k| cpumask.get(k))
                .cloned()
                .unwrap_or_default();
            let available_khz = cpus.first()
                .map(|&cpu| read_available_freqs(cpu))
                .unwrap_or_default();
            ClusterModel { cfg: cfg.clone(), cpus, available_khz }
        }).collect();

        Self { clusters }
    }

    /// Allocate a *total* CPU power budget (W) across the clusters and turn
    /// each cluster's share into a frequency ceiling.
    ///
    /// `headroom` (margin + burst) is added to the measured utilisation to
    /// get the duty cycle each cluster is expected to run at. A cluster's
    /// demand is the power it would draw at that duty with its ceiling at
    /// the top frequency. If the summed demand fits in the budget nothing
    /// is throttled; otherwise every cluster is scaled by the same fraction
    /// of its own full-tilt power, so a busy cluster takes a share of the
    /// budget proportional to its demand and an idle one costs nothing.
    pub fn plan(&self, budget_w: f64, headroom: f64, utilisation: &[f64]) -> Plan {
        let duty: Vec<f64> = self.clusters.iter().enumerate()
            .map(|(i, _)| {
                (utilisation.get(i).copied().unwrap_or(1.0) + headroom).clamp(0.05, 1.0)
            })
            .collect();

        let demand: f64 = self.clusters.iter().zip(&duty)
            .map(|(c, d)| c.nr() * c.core_power_at(c.max_ghz()) * d)
            .sum();
        let budget = budget_w.max(0.0);
        let scale = if demand > budget && demand > 0.0 { budget / demand } else { 1.0 };

        let mut est = 0.0;
        let limits = self.clusters.iter().enumerate().map(|(i, c)| {
            let khz = c.freq_for_core_power(c.core_power_at(c.max_ghz()) * scale);
            let util = utilisation.get(i).copied().unwrap_or(1.0).clamp(0.0, 1.0);
            est += c.nr() * c.core_power_at(khz as f64 / 1_000_000.0) * util;
            (c.cpus.clone(), khz)
        }).collect();

        Plan { limits, est_power_w: est }
    }

    pub fn cluster_cpus(&self) -> Vec<Vec<u32>> {
        self.clusters.iter().map(|c| c.cpus.clone()).collect()
    }

    /// (lowest, highest) available frequency of cluster `i`, kHz.
    fn range_khz(&self, i: usize) -> Option<(u64, u64)> {
        let c = self.clusters.get(i)?;
        Some((*c.available_khz.first()?, *c.available_khz.last()?))
    }

    /// Highest available frequency of cluster `i` that is ≤ `khz`.
    fn snap_khz(&self, i: usize, khz: u64) -> u64 {
        self.clusters.get(i).map(|c| c.snap_freq(khz)).unwrap_or(khz)
    }
}

impl ClusterModel {
    /// Cores in the cluster (falls back to the config when the mask is empty).
    fn nr(&self) -> f64 {
        if self.cpus.is_empty() { self.cfg.nr as f64 } else { self.cpus.len() as f64 }
    }

    fn max_ghz(&self) -> f64 {
        match self.available_khz.last() {
            Some(&k) => k as f64 / 1_000_000.0,
            None => (self.cfg.plain_freq * 1.3).max(1.0),
        }
    }

    /// Modelled power (W) of ONE fully-busy core at `f_ghz`.
    ///
    /// Piecewise model: base quadratic P ∝ f² anchored at
    /// (typical_freq, typical_power), scaled by a region factor that
    /// reflects the efficiency / sweet-spot / linear / turbo regions
    /// declared in the config (free_freq / sweet_freq / plain_freq).
    /// Returns 0 when the config has no usable anchor.
    fn core_power_at(&self, f_ghz: f64) -> f64 {
        let cfg = &self.cfg;
        if cfg.typical_power <= 0.0 || cfg.typical_freq <= 0.0 {
            return 0.0;
        }
        let region_factor = if f_ghz < cfg.free_freq       { 0.65 }
                            else if f_ghz < cfg.sweet_freq { 0.80 }
                            else if f_ghz < cfg.plain_freq { 1.00 }
                            else                           { 1.30 };
        let r = f_ghz / cfg.typical_freq;
        cfg.typical_power * r * r * region_factor
    }

    /// Highest available frequency (kHz) whose single-core power fits in
    /// `target_core_w`.
    fn freq_for_core_power(&self, target_core_w: f64) -> u64 {
        let max_ghz = self.max_ghz();
        let max_khz = (max_ghz * 1_000_000.0).round() as u64;

        // No usable model, or the top frequency already fits: use the top.
        // (Checked explicitly — the bisection below can only approach the
        // upper bound from below, and truncating that to kHz would land one
        // step under the maximum.)
        if self.core_power_at(max_ghz) <= target_core_w * (1.0 + 1e-9) {
            return self.snap_freq(max_khz);
        }

        let lo = (self.cfg.free_freq * 0.5).max(0.05);
        if self.core_power_at(lo) > target_core_w {
            // Even the lowest frequency exceeds the budget
            return self.snap_freq((lo * 1_000_000.0) as u64);
        }
        // Binary search: highest f with power ≤ target
        let (mut lo, mut hi) = (lo, max_ghz);
        for _ in 0..48 {
            let mid = (lo + hi) / 2.0;
            if self.core_power_at(mid) <= target_core_w { lo = mid; } else { hi = mid; }
        }
        self.snap_freq((lo * 1_000_000.0) as u64)
    }

    fn snap_freq(&self, target_khz: u64) -> u64 {
        if self.available_khz.is_empty() {
            return target_khz;
        }
        // highest available freq ≤ target
        match self.available_khz.partition_point(|&f| f <= target_khz) {
            0 => *self.available_khz.first().unwrap(),
            n => self.available_khz[n - 1],
        }
    }
}

/// Read /sys/.../scaling_available_frequencies for a given cpu.
fn read_available_freqs(cpu: u32) -> Vec<u64> {
    let path = format!(
        "/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_available_frequencies"
    );
    let raw = match fs::read_to_string(&path) {
        Ok(s)  => s,
        Err(_) => return vec![],
    };
    let mut freqs: Vec<u64> = raw.split_whitespace()
        .filter_map(|s| s.parse().ok())
        .collect();
    freqs.sort_unstable();
    freqs
}

// ── CPU utilisation sampler ───────────────────────────────────────────────────

#[derive(Default, Clone)]
struct CpuStat {
    idle:  u64,
    total: u64,
}

/// Utilisation source preference:
///   1. cgroup v1 cpuacct of top-app (per-cpu usage, foreground only)
///      — probed at both the unified and the classic Android mount
///   2. cgroup v2 top-app `cpu.stat` usage_usec (aggregate, foreground only)
///   3. global /proc/stat (last resort; forced to zero when screen off)
enum UtilSource {
    /// per-cpu cumulative ns (v1 cpuacct.usage_percpu)
    V1Percpu(PathBuf),
    /// aggregate cumulative µs (v2 cpu.stat usage_usec)
    V2Aggregate(PathBuf),
    ProcStat,
}

pub struct UtilSampler {
    source:    UtilSource,
    prev_cg:   Vec<u64>,        // v1 per-cpu cumulative ns
    prev_v2:   Option<u64>,     // v2 aggregate cumulative µs
    prev_proc: Vec<CpuStat>,    // global fallback
    last_t:    Instant,
    inited:    bool,
}

impl UtilSampler {
    pub fn new() -> Self {
        let source = Self::probe_source();
        Self {
            source,
            prev_cg: Vec::new(),
            prev_v2: None,
            prev_proc: Vec::new(),
            last_t: Instant::now(),
            inited: false,
        }
    }

    /// Locate top-app CPU accounting. Probe order:
    ///   1. well-known v1 layouts (`/sys/fs/cgroup/cpuacct`, `/dev/cpuctl`)
    ///   2. well-known v2 layouts (`/sys/fs/cgroup`, `/sys/fs/cgroup/unified`)
    ///   3. generic scan of every cgroup v1/v2 mount in /proc/mounts — OEM
    ///      kernels routinely remount the hierarchies at non-standard paths
    ///      (MediaTek and several ColorOS/OriginOS builds do), and the
    ///      hardcoded lists above miss all of them.
    ///   4. global /proc/stat (foreground load mixed with background)
    fn probe_source() -> UtilSource {
        for p in [
            "/sys/fs/cgroup/cpuacct/top-app/cpuacct.usage_percpu",
            "/dev/cpuctl/top-app/cpuacct.usage_percpu",
        ] {
            let p = PathBuf::from(p);
            if p.exists() {
                log::info!("util: sampling top-app cgroup v1 per-cpu ({})", p.display());
                return UtilSource::V1Percpu(p);
            }
        }
        for p in [
            "/sys/fs/cgroup/top-app/cpu.stat",
            "/sys/fs/cgroup/unified/top-app/cpu.stat",
        ] {
            let p = PathBuf::from(p);
            if p.exists() {
                log::info!("util: sampling top-app cgroup v2 aggregate ({})", p.display());
                return UtilSource::V2Aggregate(p);
            }
        }

        let (v1_mounts, v2_mounts) = cgroup_mounts();
        for mp in &v1_mounts {
            let p = mp.join("top-app").join("cpuacct.usage_percpu");
            if p.exists() {
                log::info!("util: sampling top-app cgroup v1 per-cpu ({})", p.display());
                return UtilSource::V1Percpu(p);
            }
        }
        for mp in &v2_mounts {
            let p = mp.join("top-app").join("cpu.stat");
            if p.exists() {
                log::info!("util: sampling top-app cgroup v2 aggregate ({})", p.display());
                return UtilSource::V2Aggregate(p);
            }
        }

        log::info!(
            "util: no top-app cgroup cpu accounting ({} v1 + {} v2 mounts scanned), falling back to /proc/stat",
            v1_mounts.len(),
            v2_mounts.len()
        );
        UtilSource::ProcStat
    }

    /// Shortest useful sampling period (s) for the chosen source.
    pub fn min_interval_s(&self) -> f64 {
        match self.source {
            UtilSource::ProcStat => PROC_STAT_MIN_S,
            _ => SAMPLE_MIN_S,
        }
    }

    /// Per-cluster average utilisation [0,1].
    /// `front_empty` = no foreground app (screen off) → all zero.
    pub fn sample(&mut self, clusters: &[Vec<u32>], front_empty: bool) -> Vec<f64> {
        let n = clusters.len();
        let now = Instant::now();
        let dt_ns = now.saturating_duration_since(self.last_t).as_nanos() as f64;
        self.last_t = now;

        if front_empty {
            // Reset baseline so the next sample after screen-on is clean
            self.inited = false;
            self.prev_v2 = None;
            return vec![0.0; n];
        }

        // ── cgroup v1: foreground per-cpu usage ──
        if let UtilSource::V1Percpu(path) = &self.source {
            if let Ok(raw) = fs::read_to_string(path) {
                let usage: Vec<u64> = raw
                    .split_whitespace()
                    .filter_map(|s| s.parse().ok())
                    .collect();
                if usage.len() > 1 {
                    if !self.inited || usage.len() != self.prev_cg.len() {
                        self.prev_cg = usage;
                        self.inited = true;
                        return vec![0.5; n];
                    }
                    let delta: Vec<u64> = usage
                        .iter()
                        .zip(self.prev_cg.iter())
                        .map(|(a, b)| a.saturating_sub(*b))
                        .collect();
                    self.prev_cg = usage;
                    if dt_ns <= 0.0 {
                        return vec![0.5; n];
                    }
                    return clusters
                        .iter()
                        .map(|cpus| {
                            let sum: f64 = cpus
                                .iter()
                                .filter_map(|&c| delta.get(c as usize))
                                .map(|&u| u as f64 / dt_ns)
                                .sum();
                            (sum / cpus.len() as f64).clamp(0.0, 1.0)
                        })
                        .collect();
                }
            }
        }

        // ── cgroup v2: foreground aggregate usage, broadcast to all clusters ──
        if let UtilSource::V2Aggregate(path) = &self.source {
            if let Ok(raw) = fs::read_to_string(path) {
                let usage: Option<u64> = raw
                    .lines()
                    .find_map(|l| l.strip_prefix("usage_usec ").and_then(|v| v.trim().parse().ok()));
                if let Some(usage) = usage {
                    let prev = self.prev_v2.replace(usage);
                    let Some(prev) = prev else {
                        self.inited = true;
                        return vec![0.5; n];
                    };
                    if !self.inited || dt_ns <= 0.0 {
                        return vec![0.5; n];
                    }
                    let delta_ns = usage.saturating_sub(prev) as f64 * 1000.0;
                    let total_cpus: usize = clusters.iter().map(|c| c.len()).sum();
                    let util = if total_cpus == 0 {
                        0.0
                    } else {
                        (delta_ns / (dt_ns * total_cpus as f64)).clamp(0.0, 1.0)
                    };
                    return vec![util; n];
                }
            }
        }

        // ── fallback: global /proc/stat ──
        let stats = read_proc_stat();
        if self.prev_proc.is_empty() || stats.len() != self.prev_proc.len() {
            self.prev_proc = stats;
            return vec![0.5; n];
        }
        let utils = clusters
            .iter()
            .map(|cpus| {
                let sum: f64 = cpus
                    .iter()
                    .map(|&cpu| {
                        let i = cpu as usize;
                        if i >= stats.len() { return 0.5; }
                        let d_total = stats[i].total.saturating_sub(self.prev_proc[i].total);
                        let d_idle  = stats[i].idle.saturating_sub(self.prev_proc[i].idle);
                        if d_total == 0 { 0.0 }
                        else { 1.0 - d_idle as f64 / d_total as f64 }
                    })
                    .sum::<f64>();
                (sum / cpus.len() as f64).clamp(0.0, 1.0)
            })
            .collect();
        self.prev_proc = stats;
        utils
    }
}

// ── Governor ──────────────────────────────────────────────────────────────────

/// Minimum interval between two writes to the same cluster (ms).
const MIN_WRITE_INTERVAL_MS: u64 = 100;
/// Lower the limit only past this relative drop (denominator, 20 → 5 %).
const DOWN_HYSTERESIS: u64 = 20;
/// After the fast-limit bucket runs dry it must refill to this fraction of
/// its capacity (and at least `REARM_MIN_J`) before bursting is allowed
/// again, otherwise the budget would flap between fast and slow every tick.
const REARM_FRACTION: f64 = 0.05;
const REARM_MIN_J: f64 = 0.5;
/// Sample period bounds (s). 10 ms is the shortest the config uses.
const SAMPLE_MIN_S: f64 = 0.01;
const SAMPLE_MAX_S: f64 = 0.2;
/// Reading global /proc/stat walks every CPU's counters in the kernel, so
/// when that is the only util source it is not sampled faster than this.
const PROC_STAT_MIN_S: f64 = 0.04;
/// A device that has been idle for this many consecutive samples is polled
/// no faster than `QUIET_INTERVAL_S` until load (or a hint) shows up again.
/// Several presets ask for 10 ms sampling even in the idle hint; a wakeup
/// 100×/s with nothing to decide costs more than any ceiling it could move.
const QUIET_TICKS: u32 = 10;
const QUIET_UTIL: f64 = 0.03;
const QUIET_INTERVAL_S: f64 = 0.1;

/// A util rise of more than `thd` within one sample is assumed to continue
/// for one more sample; anything smaller (or any fall) is taken as measured.
fn predict_util(now: f64, prev: f64, thd: f64) -> f64 {
    let d = now - prev;
    if d > thd { (now + d).min(1.0) } else { now }
}

/// Userspace CPU frequency-ceiling governor.
///
/// Config parameters and how they are used (all in the `cpu.*` namespace;
/// the meaning of the less obvious ones is reconstructed from the shipped
/// configs, not from the original uperf source):
///
/// | parameter               | meaning here                                              |
/// |-------------------------|-----------------------------------------------------------|
/// | `slowLimitPower`  (W)   | sustained *total* CPU power budget                        |
/// | `fastLimitPower`  (W)   | short-term total budget, usable while the bucket has J    |
/// | `fastLimitCapacity` (J) | size of the energy bucket that pays for the fast limit    |
/// | `fastLimitRecoverScale` | refill speed: fraction of the unused slow budget returned |
/// | `margin`                | util headroom added when sizing the ceiling               |
/// | `burst`                 | extra headroom on top of `margin` (junk/switch hints)     |
/// | `predictThd`            | util rise per sample above which the rise is extrapolated |
/// | `latencyTime` (s)       | time the ceiling needs to ramp from lowest to highest OPP |
/// | `baseSampleTime` (s)    | sampling period of this governor                          |
/// | `baseSlackTime` (s)     | how long a lower target must persist before lowering      |
/// | `limitEfficiency`       | shave 15 % off the ceiling                                |
///
/// `guideCap` is accepted but not implemented (it needs writes to
/// `scaling_min_freq`, which this daemon deliberately never touches).
pub struct Governor {
    model:       PowerModel,
    sampler:     UtilSampler,
    /// cpu ids per cluster, cached from the model
    clusters:    Vec<Vec<u32>>,

    // tunables (reset to the config initials, then overridden per mode/hint)
    slow_power:    f64,
    fast_power:    f64,
    capacity:      f64,
    recover_scale: f64,
    margin:        f64,
    burst:         f64,
    predict_thd:   f64,
    latency:       f64,
    base_sample:   f64,
    base_slack:    f64,
    limit_eff:     bool,

    // fast-limit energy bucket
    bucket:         f64,
    bursting:       bool,
    last_est_power: f64,
    last_apply:     Option<Instant>,

    // utilisation seen on the previous tick (for rise prediction)
    prev_util:   Vec<f64>,
    /// consecutive samples with (almost) no load; see QUIET_TICKS
    quiet_ticks: u32,

    // write state (per cluster)
    cur_limits:  Vec<u64>,
    last_write:  Vec<Option<Instant>>,
    down_since:  Vec<Option<Instant>>,
}

impl Governor {
    pub fn new(model: PowerModel, init: &CpuInitials) -> Self {
        let clusters = model.cluster_cpus();
        let n = clusters.len();
        let mut g = Self {
            model,
            sampler: UtilSampler::new(),
            clusters,
            slow_power:    0.0,
            fast_power:    0.0,
            capacity:      0.0,
            recover_scale: 0.0,
            margin:        0.0,
            burst:         0.0,
            predict_thd:   1.0,
            latency:       0.0,
            base_sample:   0.04,
            base_slack:    0.0,
            limit_eff:     false,
            bucket:        0.0,
            bursting:      true,
            last_est_power: 0.0,
            last_apply:    None,
            prev_util:     Vec::new(),
            quiet_ticks:   0,
            cur_limits:    vec![0; n],
            last_write:    vec![None; n],
            down_since:    vec![None; n],
        };
        g.reset_params(init);
        g.bucket = g.capacity;
        g
    }

    /// Restore every tunable to the config `initials`. Called before a
    /// preset is overlaid so that a value set by one hint (say `burst` for
    /// `junk`) does not leak into the next hint that does not mention it.
    /// The energy bucket keeps its charge.
    pub fn reset_params(&mut self, init: &CpuInitials) {
        self.slow_power    = init.slow_limit_power.max(0.0);
        self.fast_power    = init.fast_limit_power.max(0.0);
        self.set_capacity(init.fast_limit_capacity);
        self.recover_scale = init.fast_limit_recover_scale.max(0.0);
        self.margin        = init.margin.max(0.0);
        self.burst         = init.burst.max(0.0);
        self.predict_thd   = init.predict_thd.max(0.0);
        self.latency       = init.latency_time.max(0.0);
        self.base_sample   = init.base_sample_time.clamp(SAMPLE_MIN_S, SAMPLE_MAX_S);
        self.base_slack    = init.base_slack_time.max(0.0);
        self.limit_eff     = init.limit_efficiency;
        // A new mode / hint: sample at the configured rate again right away.
        self.quiet_ticks   = 0;
    }

    /// Set one `cpu.*` preset parameter by its config key. Returns false for
    /// keys that are unknown, unparsable or deliberately unsupported.
    pub fn set_param(&mut self, key: &str, value: &str) -> bool {
        let num = value.parse::<f64>().ok().filter(|v| v.is_finite());
        match (key, num) {
            ("slowLimitPower", Some(v))   => self.slow_power = v.max(0.0),
            ("fastLimitPower" | "fast_limit_power", Some(v))
                                          => self.fast_power = v.max(0.0),
            ("fastLimitCapacity", Some(v)) => self.set_capacity(v),
            ("fastLimitRecoverScale", Some(v)) => self.recover_scale = v.max(0.0),
            ("margin", Some(v))           => self.margin = v.max(0.0),
            ("burst", Some(v))            => self.burst = v.max(0.0),
            ("predictThd", Some(v))       => self.predict_thd = v.max(0.0),
            ("latencyTime", Some(v))      => self.latency = v.max(0.0),
            ("baseSampleTime", Some(v))   => self.base_sample = v.clamp(SAMPLE_MIN_S, SAMPLE_MAX_S),
            ("baseSlackTime", Some(v))    => self.base_slack = v.max(0.0),
            ("limitEfficiency" | "limit_efficiency", _) => {
                self.limit_eff = matches!(value, "true" | "1");
            }
            _ => return false,
        }
        true
    }

    /// Change the bucket size, keeping its fill level (as a fraction).
    fn set_capacity(&mut self, cap: f64) {
        let cap = cap.max(0.0);
        self.bucket = if self.capacity > 0.0 {
            (self.bucket / self.capacity * cap).clamp(0.0, cap)
        } else {
            cap
        };
        self.capacity = cap;
    }

    /// How often `apply` wants to be called: the configured period, but no
    /// faster than the util source can usefully be read, and relaxed while
    /// the device has been idle for a while.
    pub fn sample_interval(&self) -> Duration {
        let mut s = self.base_sample.max(self.sampler.min_interval_s());
        if self.quiet_ticks >= QUIET_TICKS {
            s = s.max(QUIET_INTERVAL_S);
        }
        Duration::from_secs_f64(s)
    }

    /// Sample CPU util and write frequency limits.
    pub fn apply(&mut self, writer: &mut SysfsWriter, front_empty: bool) {
        let now = Instant::now();
        let dt = self.last_apply
            .map(|t| now.saturating_duration_since(t).as_secs_f64())
            .unwrap_or(0.0)
            .min(1.0);
        self.last_apply = Some(now);

        let utils = self.sampler.sample(&self.clusters, front_empty);
        for (i, khz) in self.decide(now, dt, &utils) {
            for cpu in &self.clusters[i] {
                writer.write_freq_limit(*cpu, khz);
            }
        }
    }

    /// Pure decision step (no I/O): returns the (cluster, kHz) writes to
    /// perform now and updates all internal state as if they were done.
    fn decide(&mut self, now: Instant, dt: f64, raw_utils: &[f64]) -> Vec<(usize, u64)> {
        let n = self.clusters.len();

        if raw_utils.iter().all(|&u| u < QUIET_UTIL) {
            self.quiet_ticks = self.quiet_ticks.saturating_add(1);
        } else {
            self.quiet_ticks = 0;
        }

        // 1. Rise prediction: a util jump bigger than predictThd within one
        //    sample is assumed to keep going for one more sample.
        if self.prev_util.len() != raw_utils.len() {
            self.prev_util = raw_utils.to_vec();
        }
        let utils: Vec<f64> = raw_utils.iter().zip(&self.prev_util)
            .map(|(&u, &p)| predict_util(u, p, self.predict_thd))
            .collect();
        self.prev_util = raw_utils.to_vec();

        // 2. Energy bucket: spend while above the slow limit, refill
        //    (scaled) while below it.
        self.update_bucket(dt);

        // 3. Budget → per-cluster ceilings.
        let budget = self.current_budget();
        let plan = self.model.plan(budget, self.margin + self.burst, &utils);
        self.last_est_power = plan.est_power_w;
        let mut limits = plan.limits;
        if self.limit_eff {
            // Efficiency limiting: shave 15% off the ceiling
            for (_, khz) in limits.iter_mut() {
                *khz = *khz - *khz * 15 / 100;
            }
        }

        // 4. Ramp / slack / hysteresis / write-rate control.
        let mut writes = Vec::new();
        for (i, (_, target)) in limits.iter().enumerate().take(n) {
            let target = *target;
            let cur = self.cur_limits[i];
            let since_write = self.last_write[i].map(|t| now.saturating_duration_since(t));
            let interval_ok = since_write
                .map(|d| d >= Duration::from_millis(MIN_WRITE_INTERVAL_MS))
                .unwrap_or(true);

            let mut new: Option<u64> = None;
            if target > cur {
                self.down_since[i] = None;
                let allowed = self.ramp_up(i, cur, target, since_write);
                if allowed > cur { new = Some(allowed); }
            } else if cur > 0 && target < cur - cur / DOWN_HYSTERESIS {
                // Lower only once the lower target has persisted for the
                // slack time (the slack clock runs even while rate-limited).
                let since = *self.down_since[i].get_or_insert(now);
                if now.saturating_duration_since(since).as_secs_f64() >= self.base_slack {
                    new = Some(target);
                }
            } else {
                self.down_since[i] = None;
            }

            if let Some(khz) = new.filter(|_| interval_ok) {
                self.cur_limits[i] = khz;
                self.last_write[i] = Some(now);
                self.down_since[i] = None;
                writes.push((i, khz));
            }
        }
        writes
    }

    fn update_bucket(&mut self, dt: f64) {
        if self.capacity <= 0.0 {
            self.bucket = 0.0;
            self.bursting = false;
            return;
        }
        let surplus = self.slow_power - self.last_est_power;
        if surplus < 0.0 {
            self.bucket += surplus * dt;                         // spend
        } else {
            self.bucket += surplus * dt * self.recover_scale;    // refill
        }
        self.bucket = self.bucket.clamp(0.0, self.capacity);

        if self.bucket <= 0.0 {
            self.bursting = false;
        } else if !self.bursting
            && self.bucket >= (self.capacity * REARM_FRACTION).max(REARM_MIN_J).min(self.capacity)
        {
            self.bursting = true;
        }
    }

    /// Total power budget (W) for this tick.
    fn current_budget(&self) -> f64 {
        if self.fast_power > self.slow_power && self.capacity > 0.0 && self.bursting {
            self.fast_power
        } else {
            self.slow_power
        }
    }

    /// Limit an upward move by `latencyTime`: the ceiling may climb the
    /// whole OPP range in that time, measured from the last write.
    fn ramp_up(&self, i: usize, cur: u64, target: u64, since_write: Option<Duration>) -> u64 {
        if cur == 0 || self.latency <= 0.0 {
            return target;
        }
        let (Some((lo, hi)), Some(since)) = (self.model.range_khz(i), since_write) else {
            return target;
        };
        let step = (hi.saturating_sub(lo)) as f64 * since.as_secs_f64() / self.latency;
        let reach = cur.saturating_add(step as u64);
        if reach >= target {
            target
        } else {
            self.model.snap_khz(i, reach)
        }
    }

    /// Force the next apply() to write every cluster (used after mode switch).
    pub fn force_write_next(&mut self) {
        for v in self.cur_limits.iter_mut() { *v = 0; }
        for t in self.last_write.iter_mut()  { *t = None; }
        for t in self.down_since.iter_mut()  { *t = None; }
    }
}

/// All cgroup v1 and v2 mount points from /proc/mounts.
/// Returns (v1 mounts, v2 mounts). v1 mounts include the per-controller
/// ones (e.g. `/sys/fs/cgroup/cpuacct`) and combined Android mounts
/// (e.g. `/dev/cpuctl` carrying cpu+cpuacct together).
fn cgroup_mounts() -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut v1 = Vec::new();
    let mut v2 = Vec::new();
    if let Ok(raw) = fs::read_to_string("/proc/mounts") {
        for line in raw.lines() {
            let mut f = line.split_whitespace();
            let (_, mp, fstype) = match (f.next(), f.next(), f.next()) {
                (Some(d), Some(m), Some(t)) => (d, m, t),
                _ => continue,
            };
            match fstype {
                "cgroup" => v1.push(PathBuf::from(unescape_mount(mp))),
                "cgroup2" => v2.push(PathBuf::from(unescape_mount(mp))),
                _ => {}
            }
        }
    }
    (v1, v2)
}

/// /proc/mounts octal-escapes space (\040), tab, newline and backslash.
/// Cgroup paths virtually never contain them, but decode anyway so the
/// join below can't be silently poisoned by an escape sequence.
fn unescape_mount(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut oct = String::new();
        for _ in 0..3 {
            match it.next() {
                Some(d) if d.is_ascii_digit() => oct.push(d),
                other => {
                    out.push('\\');
                    out.push_str(&oct);
                    if let Some(d) = other {
                        out.push(d);
                    }
                    break;
                }
            }
        }
        if oct.len() == 3 {
            if let Ok(n) = u8::from_str_radix(&oct, 8) {
                out.push(n as char);
            } else {
                out.push('\\');
                out.push_str(&oct);
            }
        }
    }
    out
}

/// Read /proc/stat and return per-cpu (idle, total) pairs.
fn read_proc_stat() -> Vec<CpuStat> {
    let raw = match fs::read_to_string("/proc/stat") {
        Ok(s)  => s,
        Err(_) => return vec![],
    };
    let mut stats = Vec::new();
    for line in raw.lines() {
        if !line.starts_with("cpu") { continue; }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 5 { continue; }
        // "cpu0 user nice system idle iowait irq softirq …"
        if parts[0] == "cpu" { continue; } // aggregate line
        let nums: Vec<u64> = parts[1..].iter()
            .filter_map(|s| s.parse().ok())
            .collect();
        if nums.len() < 4 { continue; }
        let total: u64 = nums.iter().sum();
        let idle = nums[3]; // idle + iowait
        let iowait = nums.get(4).copied().unwrap_or(0);
        stats.push(CpuStat { idle: idle + iowait, total });
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    fn little() -> ClusterModel {
        ClusterModel {
            cfg: ClusterPowerModel {
                efficiency: 100, nr: 4, typical_power: 0.2, typical_freq: 1.0,
                sweet_freq: 1.2, plain_freq: 1.6, free_freq: 0.6,
            },
            cpus: vec![0, 1, 2, 3],
            available_khz: vec![600_000, 800_000, 1_000_000, 1_200_000, 1_600_000, 2_000_000],
        }
    }

    fn big() -> ClusterModel {
        ClusterModel {
            cfg: ClusterPowerModel {
                efficiency: 500, nr: 1, typical_power: 1.5, typical_freq: 2.0,
                sweet_freq: 2.4, plain_freq: 2.8, free_freq: 1.0,
            },
            cpus: vec![4],
            available_khz: vec![1_000_000, 1_500_000, 2_000_000, 2_400_000, 2_800_000, 3_200_000],
        }
    }

    fn model() -> PowerModel {
        PowerModel { clusters: vec![little(), big()] }
    }

    fn init() -> CpuInitials {
        CpuInitials {
            base_sample_time: 0.01, base_slack_time: 0.0, latency_time: 0.0,
            slow_limit_power: 3.0, fast_limit_power: 6.0,
            fast_limit_capacity: 10.0, fast_limit_recover_scale: 0.5,
            predict_thd: 1.0, margin: 0.2, burst: 0.0,
            guide_cap: true, limit_efficiency: false,
        }
    }

    /// The util source is probed from the real filesystem; pin it so the
    /// tests do not depend on the machine they run on.
    fn pin_source(g: &mut Governor) {
        g.sampler.source = UtilSource::V1Percpu(PathBuf::from("/nonexistent"));
    }

    fn governor() -> Governor {
        let mut g = Governor::new(model(), &init());
        pin_source(&mut g);
        g
    }

    fn ms(base: Instant, n: u64) -> Instant { base + Duration::from_millis(n) }

    fn limits_of(p: &Plan) -> Vec<u64> { p.limits.iter().map(|(_, k)| *k).collect() }

    #[test]
    fn plan_uses_top_frequency_when_budget_is_ample() {
        // Regression: the bisection used to land one OPP below the maximum
        // even when the budget never constrained the cluster.
        let p = model().plan(100.0, 0.2, &[0.5, 0.5]);
        assert_eq!(limits_of(&p), vec![2_000_000, 3_200_000]);
    }

    #[test]
    fn plan_throttles_to_total_budget() {
        let m = model();
        let busy = [1.0, 1.0];
        let full = m.plan(100.0, 0.0, &busy);
        let tight = m.plan(1.0, 0.0, &busy);
        for (a, b) in limits_of(&full).iter().zip(limits_of(&tight)) {
            assert!(b < *a, "ceiling {b} should be below {a}");
        }
        // The estimate (every core fully busy at its ceiling) must honour
        // the budget up to the OPP granularity.
        assert!(tight.est_power_w <= 1.0 + 0.25, "est {}", tight.est_power_w);
        // A tighter budget never gives a higher ceiling.
        let tighter = m.plan(0.5, 0.0, &busy);
        for (a, b) in limits_of(&tight).iter().zip(limits_of(&tighter)) {
            assert!(b <= *a);
        }
    }

    #[test]
    fn idle_cluster_does_not_eat_the_budget() {
        let m = model();
        // Only the big core is busy: it should get (nearly) the whole 2 W.
        let one_busy = m.plan(2.0, 0.0, &[0.0, 1.0]);
        // Both busy: the same 2 W is shared, so the big core gets less.
        let both_busy = m.plan(2.0, 0.0, &[1.0, 1.0]);
        assert!(limits_of(&one_busy)[1] > limits_of(&both_busy)[1]);
    }

    #[test]
    fn headroom_raises_demand_and_therefore_throttling() {
        let m = model();
        let lean = m.plan(1.5, 0.0, &[0.3, 0.3]);
        let padded = m.plan(1.5, 0.6, &[0.3, 0.3]);
        assert!(limits_of(&padded)[1] <= limits_of(&lean)[1]);
    }

    #[test]
    fn bucket_spends_in_burst_then_falls_back_to_slow_limit() {
        let mut g = governor();
        let t0 = Instant::now();
        assert_eq!(g.current_budget(), 6.0);

        // Pretend the CPU keeps drawing 5 W against a 3 W slow limit:
        // 2 W/s drains the 10 J bucket in 5 s.
        g.last_est_power = 5.0;
        for _ in 0..40 { g.update_bucket(0.1); }
        assert!(g.bucket > 0.0 && g.current_budget() == 6.0, "still bursting at 4 s");
        for _ in 0..20 { g.update_bucket(0.1); }
        assert_eq!(g.bucket, 0.0);
        assert_eq!(g.current_budget(), 3.0, "bucket empty → slow limit");
        let _ = t0;

        // Light load refills it: surplus 3 W × recover 0.5 = 1.5 J/s.
        g.last_est_power = 0.0;
        for _ in 0..10 { g.update_bucket(0.1); }
        assert!(g.bucket > 0.0);
        assert_eq!(g.current_budget(), 6.0, "re-armed after refilling");
    }

    #[test]
    fn zero_capacity_means_slow_limit_only() {
        let mut i = init();
        i.fast_limit_capacity = 0.0;
        let mut g = Governor::new(model(), &i);
        pin_source(&mut g);
        assert_eq!(g.current_budget(), 3.0);
    }

    #[test]
    fn slack_time_delays_lowering_and_hysteresis_ignores_small_drops() {
        let mut i = init();
        i.base_slack_time = 0.3;
        let mut g = Governor::new(model(), &i);
        pin_source(&mut g);
        let t0 = Instant::now();

        // Heavy load → ceiling goes to the top.
        let w = g.decide(t0, 0.0, &[1.0, 1.0]);
        assert!(!w.is_empty());
        let before = g.cur_limits.clone();

        // Load disappears and a huge budget no longer matters: the
        // ceiling wants to drop, but only after the slack time.
        g.slow_power = 0.3; g.fast_power = 0.3;
        assert!(g.decide(ms(t0, 150), 0.15, &[0.0, 0.0]).is_empty(), "inside slack");
        assert_eq!(g.cur_limits, before);
        let w = g.decide(ms(t0, 500), 0.35, &[0.0, 0.0]);
        assert!(!w.is_empty(), "slack elapsed → lower");
        assert!(g.cur_limits.iter().zip(&before).all(|(a, b)| a < b));
    }

    #[test]
    fn latency_time_limits_the_climb_rate() {
        let mut i = init();
        i.latency_time = 1.0;
        let mut g = Governor::new(model(), &i);
        pin_source(&mut g);
        let t0 = Instant::now();

        // Start low (first write is immediate), then demand the top.
        g.slow_power = 0.3; g.fast_power = 0.3;
        g.decide(t0, 0.0, &[0.0, 0.0]);
        let low = g.cur_limits.clone();
        g.slow_power = 100.0; g.fast_power = 100.0;
        let w = g.decide(ms(t0, 200), 0.2, &[1.0, 1.0]);
        assert!(!w.is_empty());
        // 200 ms of a 1 s ramp allows 20 % of the OPP range: the little
        // cluster moves up, and nothing overshoots or sits at the top yet.
        // (The big cluster's next OPP is 500 MHz away, more than the
        // 440 MHz allowed so far, so it waits for the next sample.)
        assert!(g.cur_limits[0] > low[0]);
        assert!(g.cur_limits[1] >= low[1] && g.cur_limits[1] < 3_200_000);
        assert!(g.cur_limits[0] < 2_000_000);
        // 500 ms in, the big cluster has earned its next step too.
        g.decide(ms(t0, 500), 0.3, &[1.0, 1.0]);
        assert!(g.cur_limits[1] > low[1] && g.cur_limits[1] < 3_200_000);
        // After a full second it has reached the top.
        g.decide(ms(t0, 1300), 1.0, &[1.0, 1.0]);
        assert_eq!(g.cur_limits, vec![2_000_000, 3_200_000]);
    }

    #[test]
    fn zero_latency_jumps_straight_to_target() {
        let mut g = governor();
        let t0 = Instant::now();
        g.slow_power = 0.3; g.fast_power = 0.3;
        g.decide(t0, 0.0, &[0.0, 0.0]);
        g.slow_power = 100.0; g.fast_power = 100.0;
        g.decide(ms(t0, 120), 0.12, &[1.0, 1.0]);
        assert_eq!(g.cur_limits, vec![2_000_000, 3_200_000]);
    }

    #[test]
    fn writes_are_rate_limited_per_cluster() {
        let mut g = governor();
        let t0 = Instant::now();
        g.slow_power = 0.3; g.fast_power = 0.3;
        assert!(!g.decide(t0, 0.0, &[0.0, 0.0]).is_empty());
        g.slow_power = 100.0; g.fast_power = 100.0;
        assert!(g.decide(ms(t0, 30), 0.03, &[1.0, 1.0]).is_empty(), "< 100 ms since last write");
        assert!(!g.decide(ms(t0, 130), 0.1, &[1.0, 1.0]).is_empty());
    }

    #[test]
    fn rise_prediction_extrapolates_only_above_threshold() {
        assert_eq!(predict_util(0.3, 0.1, 0.3), 0.3, "+0.2 is under the threshold");
        assert!((predict_util(0.6, 0.2, 0.3) - 1.0).abs() < 1e-9, "+0.4 → 0.6+0.4, capped");
        assert!((predict_util(0.5, 0.3, 0.1) - 0.7).abs() < 1e-9);
        assert_eq!(predict_util(0.2, 0.9, 0.3), 0.2, "falls are never extrapolated");
        assert_eq!(predict_util(1.0, 0.0, 1.0), 1.0, "thd 1.0 disables prediction");
    }

    #[test]
    fn set_param_covers_the_documented_keys_and_reset_restores_initials() {
        let mut g = governor();
        for (k, v) in [
            ("slowLimitPower", "1.5"), ("fastLimitPower", "2.5"),
            ("fastLimitCapacity", "4"), ("fastLimitRecoverScale", "0.1"),
            ("margin", "0.6"), ("burst", "0.3"), ("predictThd", "0.5"),
            ("latencyTime", "0.4"), ("baseSampleTime", "0.04"),
            ("baseSlackTime", "0.08"), ("limitEfficiency", "true"),
        ] {
            assert!(g.set_param(k, v), "{k}");
        }
        assert_eq!(g.slow_power, 1.5);
        assert_eq!(g.sample_interval(), Duration::from_millis(40));
        assert!(g.limit_eff);
        assert!(!g.set_param("guideCap", "true"));
        assert!(!g.set_param("margin", "not-a-number"));
        assert!(!g.set_param("noSuchKnob", "1"));

        g.reset_params(&init());
        assert_eq!(g.slow_power, 3.0);
        assert_eq!(g.burst, 0.0);
        assert_eq!(g.sample_interval(), Duration::from_millis(10));
        assert!(!g.limit_eff);
    }

    #[test]
    fn capacity_change_keeps_the_fill_fraction() {
        let mut g = governor();
        g.bucket = 5.0; // 50 % of 10 J
        g.set_capacity(100.0);
        assert!((g.bucket - 50.0).abs() < 1e-9);
    }

    #[test]
    fn idle_device_backs_off_and_load_or_a_hint_restores_the_rate() {
        let mut g = governor();
        g.sampler.source = UtilSource::V2Aggregate(PathBuf::from("/nonexistent"));
        let t0 = Instant::now();
        assert_eq!(g.sample_interval(), Duration::from_millis(10));

        for k in 0..QUIET_TICKS as u64 {
            g.decide(ms(t0, k * 10), 0.01, &[0.0, 0.01]);
        }
        assert_eq!(g.sample_interval(), Duration::from_millis(100), "idle → relaxed");

        // One busy sample is enough to go back to the configured rate…
        g.decide(ms(t0, 2000), 0.01, &[0.4, 0.0]);
        assert_eq!(g.sample_interval(), Duration::from_millis(10));

        // …and so is a new hint/mode (reset_params), without waiting for load.
        for k in 0..QUIET_TICKS as u64 {
            g.decide(ms(t0, 3000 + k * 10), 0.01, &[0.0, 0.0]);
        }
        assert_eq!(g.sample_interval(), Duration::from_millis(100));
        g.reset_params(&init());
        assert_eq!(g.sample_interval(), Duration::from_millis(10));
    }

    #[test]
    fn proc_stat_fallback_is_not_sampled_faster_than_40ms() {
        let mut g = governor();
        g.sampler.source = UtilSource::ProcStat;
        assert_eq!(g.sample_interval(), Duration::from_millis(40));
        g.sampler.source = UtilSource::V1Percpu(PathBuf::from("/nonexistent"));
        assert_eq!(g.sample_interval(), Duration::from_millis(10));
    }

    #[test]
    fn sample_interval_is_clamped() {
        let mut g = governor();
        g.set_param("baseSampleTime", "0.0001");
        assert_eq!(g.sample_interval(), Duration::from_millis(10));
        g.set_param("baseSampleTime", "5");
        assert_eq!(g.sample_interval(), Duration::from_millis(200));
    }
}
