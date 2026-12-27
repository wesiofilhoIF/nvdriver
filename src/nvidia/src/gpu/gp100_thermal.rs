//! GP100 (Tesla P100): the GPU temperature as the host reads it, NVIDIA's thresholds for these
//! cards, and the host's thermal ceiling over the clock plan.
//!
//! The sensor is the one nvidia-smi's "GPU Current Temp" and hwmon show under this driver
//! (`rmapi_node::update_live_telemetry`, `publish_temperature_only`): BAR0 `0x20400`, decoded
//! by `hwmon_telemetry::sensor_celsius` (integer °C in bits 8:0, 1 to 125 C, PRI error words
//! and all-ones refused). NVIDIA's own driver reads the TSENSE word `0x20460` instead
//! (recorded host reads); both are read only.
//!
//! Thresholds: NVIDIA's 580 driver answers `nvidia-smi -q` on both P100s with GPU Shutdown
//! Temp 85 C and GPU Slowdown Temp 82 C (`SHUTDOWN_C`, `SLOWDOWN_C`; 0x20808546 answers the
//! same, `nvml_ctrl::thermal_event_temp_gp100`). Our cold start writes no thermal threshold
//! or enable, and whether the chip's own slowdown and shutdown are armed after it is not known
//! (report 54), so the host keeps a ceiling of its own.
//!
//! The ceiling (`Ceiling::reading`, once a second from the park loop, read only and without
//! the node lock, which a busy ioctl stream can hold for many seconds): `TRIP_READINGS`
//! readings in a row at or above the threshold (`threshold_c`: `SLOWDOWN_C`, or a lower test
//! value) lower the limit moves' ceiling to rung 0 (`405 MHz`) when the plan has a soft tier
//! (`has_soft`, including cards `07`, `0a`, and `09` under both `Stock` and `StageOne`, and
//! sparse cards `01`/`02`/`03` only under `Stock` where `plan_rung = 2 > soft_start = 1`), or to
//! the floor rung (`gp100_app_clock::floor_rung`, the highest rung at or below 797 MHz:
//! 784.5 MHz on card 0a, 759 MHz on card 09, 0 on sparse cards `01`/`02`/`03`) only when
//! `!has_soft` (including sparse cards `01`/`02`/`03` under `StageOne`; the idle drop to rung 0
//! still goes); it is released once every reading for
//! `RELEASE_MS` was at least `RELEASE_BELOW_C` under the threshold. A reading that is not a
//! temperature engages the ceiling at the same hard floor (rung 0 when `has_soft`, else
//! `floor_rung`; fail-closed) and holds it until valid readings return at least
//! `RELEASE_BELOW_C` under the threshold for `RELEASE_MS`. The move itself is the limit moves'
//! own checked move (`Rtos::follow_limit`), at the next hold tick that gets the node lock.
//!
//! When a clock plan climbs above `soft_start`, a non-emergency adaptive second tier
//! (`SoftCeiling`, stock divergence SD-2277c) sits below the hard threshold:
//! - Standard profile (`passive = false`: cards `0a`, `09`, and sparse `01`/`02`/`03` under
//!   `Stock`): `TRIP_READINGS` readings in a row at or above `threshold_c - SOFT_BELOW_C` engage
//!   at `soft_start` (from `soft_bounds`, up to `SOFT_START_MAX_KHZ`, `974.5 MHz` doubled on the
//!   flat `Vmin` floor) and then adapt by `SOFT_STEP_RUNGS` between `soft_start` and `soft_min`
//!   (power-cap floor) while settled: `SOFT_STEP_DOWN_S` consecutive readings at or above
//!   `threshold_c - SOFT_STEP_BELOW_C` or `TRIP_READINGS` consecutive readings at or above
//!   `threshold_c - SOFT_FAST_STEP_BELOW_C` step down; `RELEASE_MS` at or below
//!   `threshold_c - SOFT_STEP_UP_BELOW_C` steps up toward `soft_start`; `RELEASE_MS` at or below
//!   `threshold_c - SOFT_BELOW_C - SOFT_RELEASE_BELOW_C` releases fully.
//! - Passive power-aware profile (`passive = true`, `passive_soft_card`: `0000:07:00.0` via
//!   `soft_config` and `reading_with`, fed by `RecentPower` / `PowerState`): reaches down to rung
//!   1 (`544.0 MHz`, keeping rung 0 strictly for hard emergency / idle) through `mid_rung`
//!   (`696.0 MHz`, rung 5 on `LADDER_07`), engages on 2 readings at
//!   `threshold - PASSIVE_ENGAGE_BELOW_C` or immediately on 1 reading when a fast-path rule
//!   matches, clamps targets to `power_floor` while `current_rung > soft_start` (two-hop voltage
//!   safety guard, also enforced at move-command time by `clamp_passive_move`, so sub-`797 MHz`
//!   moves always run from the flat `700/706.25 mV` plateau), waits for post-move power during
//!   `PowerState::Pending` (`POST_MOVE_GRACE_MS`) without firing the missing-power `76 C` drop,
//!   steps up every `PASSIVE_STEP_UP_MS` (4 s) when settled, not rising, and within the power
//!   thresholds, and releases after `RELEASE_MS` at or below `threshold - PASSIVE_RELEASE_BELOW_C`.
//!
//! Sensor loss is handled by `Ceiling`; while the hard ceiling is engaged, `SoftCeiling` stays
//! armed silently (preserving any lower already-walked soft rung) so release steps from the hard
//! emergency floor (rung 0 when `has_soft`) into the active soft rung until its own cooldown
//! completes.

use super::gp100_ladder::Rung;

/// The thermal sensor word (BAR0).
pub const SENSOR: u32 = 0x0002_0400;
/// NVIDIA's GPU Slowdown Temp and GPU Shutdown Temp on these cards (°C).
pub const SLOWDOWN_C: u32 = 82;
pub const SHUTDOWN_C: u32 = 85;
/// The lowest threshold a test may set (`threshold_c`).
pub const THRESHOLD_MIN_C: u32 = 50;
/// Readings (about 1 s apart) in a row at or above the threshold before the ceiling engages:
/// one stray reading does not move the card, and 3 s is short next to how fast a P100 heats.
pub const TRIP_READINGS: u8 = 3;
/// The release: every reading this far under the threshold (°C) for `RELEASE_MS`.
pub const RELEASE_BELOW_C: u32 = 5;
pub const RELEASE_MS: u64 = 30_000;
/// Soft thermal tier: sits this far under the hard threshold (`threshold_c(parameter)`), e.g.
/// 75 °C at `gp100_thermal_c=80`, 77 °C at default 82 °C, 45 °C at `THRESHOLD_MIN_C=50`.
pub const SOFT_BELOW_C: u32 = 5;
/// Soft thermal release: every reading this far under the soft threshold (°C) for `RELEASE_MS`,
/// e.g. 70 °C at `gp100_thermal_c=80`, 72 °C at default 82 °C, 40 °C at `THRESHOLD_MIN_C=50`.
pub const SOFT_RELEASE_BELOW_C: u32 = 5;
/// Adaptive soft step-down threshold: `hard_threshold - 3 C` (77 °C at 80 °C, 79 °C at 82 °C).
pub const SOFT_STEP_BELOW_C: u32 = 3;
/// Consecutive settled readings at or above the step-down threshold before stepping down.
pub const SOFT_STEP_DOWN_S: u8 = 10;
/// Fast adaptive soft step-down threshold: `hard_threshold - 2 C` (78 °C at 80 °C, 80 °C at
/// 82 °C); `TRIP_READINGS` consecutive settled readings step down immediately.
pub const SOFT_FAST_STEP_BELOW_C: u32 = 2;
/// Adaptive soft step-up threshold: `hard_threshold - 7 C` (73 °C at 80 °C, 75 °C at 82 °C);
/// `RELEASE_MS` settled at or below this temperature steps up toward `soft_start`.
pub const SOFT_STEP_UP_BELOW_C: u32 = 7;
/// Rungs moved per adaptive soft thermal step.
pub const SOFT_STEP_RUNGS: usize = 2;
/// Highest doubled GPC clock `soft_bounds` chooses as `soft_start` (`974.5 MHz`, efficiency knee
/// on the flat `Vmin` floor).
pub const SOFT_START_MAX_KHZ: u32 = 1_949_000;
/// Maximum age (ms) for a power reading in `RecentPower` to be treated as fresh.
pub const POWER_FRESH_MS: u64 = 3_000;
/// Post-move grace period (ms) during which `RecentPower::sample` returns `PowerState::Pending`
/// after a clock move finishes (covers the arrival tick where `hold.thermal()` runs before
/// `hold.power()`, plus 1 tick margin).
pub const POST_MOVE_GRACE_MS: u64 = 2_000;
/// Highest doubled GPC clock `soft_config` selects as `mid_rung` for passive cards
/// (`696.0 MHz`, rung 5 on `LADDER_07`).
pub const PASSIVE_MID_MAX_KHZ: u32 = 1_392_000;
/// Passive soft engage threshold offset below `hard_threshold` (`72 °C` at `80 °C`).
pub const PASSIVE_ENGAGE_BELOW_C: u32 = 8;
/// Consecutive readings at or above the passive engage threshold to engage at `soft_start`.
pub const PASSIVE_ENGAGE_READINGS: u8 = 2;
/// Passive soft full-release offset below `hard_threshold` (`70 °C` at `80 °C`), independent of
/// `PASSIVE_ENGAGE_BELOW_C`; requires `RELEASE_MS`.
pub const PASSIVE_RELEASE_BELOW_C: u32 = 10;
/// Passive normal step-down threshold offset below `hard_threshold` (`75 °C` at `80 °C`).
pub const PASSIVE_STEP_DOWN_BELOW_C: u32 = 5;
/// Consecutive settled readings meeting the passive normal step-down rule before stepping down.
pub const PASSIVE_STEP_DOWN_READINGS: u8 = 2;
/// Power threshold (mW) for the passive normal step-down rule.
pub const PASSIVE_STEP_DOWN_MW: u32 = 95_000;
/// Passive fast-path jump to `power_floor`: `hard - 6 C` (`74 °C`) and `>= 150 W`.
pub const PASSIVE_FAST_BOOST_BELOW_C: u32 = 6;
pub const PASSIVE_FAST_BOOST_MW: u32 = 150_000;
/// Passive fast-path jump to `soft_min`: `hard - 4 C` (`76 °C`) and `>= 100 W` (or
/// `PowerState::Unavailable`).
pub const PASSIVE_FAST_MIN_BELOW_C: u32 = 4;
pub const PASSIVE_FAST_MIN_MW: u32 = 100_000;
/// Passive fast-path backstop to `mid_rung`: `hard - 2 C` (`78 °C`).
pub const PASSIVE_FAST_MID_BELOW_C: u32 = 2;
/// Passive fast-path backstop to `soft_min`: `hard - 1 C` (`79 °C`), regardless of power.
pub const PASSIVE_FAST_FLOOR_BELOW_C: u32 = 1;
/// Passive power-aware step-up interval (ms) and minimum sample count.
pub const PASSIVE_STEP_UP_MS: u64 = 4_000;
pub const PASSIVE_STEP_UP_SAMPLES: u8 = 4;
/// Passive warm step-up (`+SOFT_STEP_RUNGS`): `<= hard - 4 C` (`76 °C`) and mean `<= 80 W`.
pub const PASSIVE_STEP_UP_WARM_BELOW_C: u32 = 4;
pub const PASSIVE_STEP_UP_WARM_MW: u32 = 80_000;
/// Passive cool step-up (`+PASSIVE_STEP_UP_FAST_RUNGS`): `<= hard - 6 C` (`74 °C`) and mean `<= 95 W`.
pub const PASSIVE_STEP_UP_COOL_BELOW_C: u32 = 6;
pub const PASSIVE_STEP_UP_COOL_MW: u32 = 95_000;
pub const PASSIVE_STEP_UP_FAST_RUNGS: usize = 4;

/// Cards configured for the power-aware passive `SoftCeiling` profile (stock divergence SD-2277c).
pub const fn passive_soft_card(domain: u16, bus: u8, device: u8, function: u8) -> bool {
    matches!((domain, bus, device, function), (0, 0x07, 0, 0))
}

/// Power-reading state extracted from `RecentPower` (stock divergence SD-2277c).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerState {
    /// Fresh hardware power readings from the current rung.
    Fresh { latest_mw: u32, max2_mw: u32 },
    /// A clock move is in flight or just finished; waiting (within post-move grace) for
    /// the first post-move hardware reading. Power-gated rules wait; temperature-only
    /// rules (72 C engage, 78 C -> mid_rung, 79 C -> soft_min, 75 C rising, hard 80 C)
    /// stay active.
    Pending,
    /// No valid hardware power reading for longer than `POWER_FRESH_MS` (past any
    /// post-move grace): fail-safe applies at `>= hard - 4 C`.
    Unavailable,
}

/// Two most recent valid board power readings (mW) with monotonic millisecond timestamps,
/// cleared across clock moves with a short post-move grace window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecentPower {
    mw: [u32; 2],
    ms: [u64; 2],
    grace_until_ms: u64,
}

impl RecentPower {
    pub const NEW: Self = Self {
        mw: [0; 2],
        ms: [NEVER; 2],
        grace_until_ms: 0,
    };

    /// Clears pre-move readings when a clock move enters flight so stale power never leaks onto
    /// the next rung.
    pub fn begin_move(&mut self) {
        self.mw = [0; 2];
        self.ms = [NEVER; 2];
        self.grace_until_ms = 0;
    }

    /// Clears pre-move readings when a clock move finishes and starts the post-move grace window.
    pub fn end_move(&mut self, now_ms: u64) {
        self.mw = [0; 2];
        self.ms = [NEVER; 2];
        self.grace_until_ms = now_ms.saturating_add(POST_MOVE_GRACE_MS);
    }

    /// Shifts in a valid positive reading and ends any post-move grace; `None` and `0` are
    /// ignored without refreshing timestamps.
    pub fn record(&mut self, mw: Option<u32>, now_ms: u64) {
        let Some(v) = mw.filter(|&v| v > 0) else {
            return;
        };
        self.mw[1] = self.mw[0];
        self.ms[1] = self.ms[0];
        self.mw[0] = v;
        self.ms[0] = now_ms;
        self.grace_until_ms = 0;
    }

    /// Returns the power-reading state at `now_ms`. While `watching` is true, always returns
    /// `PowerState::Pending` so in-flight moves never trigger false missing-power drops.
    pub fn sample(&self, now_ms: u64, watching: bool) -> PowerState {
        if watching {
            return PowerState::Pending;
        }
        let is_fresh = |i: usize| {
            self.mw[i] > 0
                && self.ms[i] != NEVER
                && now_ms.saturating_sub(self.ms[i]) <= POWER_FRESH_MS
        };
        if is_fresh(0) {
            let latest_mw = self.mw[0];
            let max2_mw = if is_fresh(1) {
                latest_mw.max(self.mw[1])
            } else {
                latest_mw
            };
            PowerState::Fresh { latest_mw, max2_mw }
        } else if self.grace_until_ms != 0 && now_ms <= self.grace_until_ms {
            PowerState::Pending
        } else {
            PowerState::Unavailable
        }
    }
}

/// Rung bounds and profile selector for `SoftCeiling::reading_with` (stock divergence SD-2277c).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SoftConfig {
    pub soft_start: usize,
    pub power_floor: usize,
    pub mid_rung: usize,
    pub soft_min: usize,
    pub passive: bool,
}

impl SoftConfig {
    pub const fn standard(soft_start: usize, soft_min: usize) -> Self {
        Self {
            soft_start,
            power_floor: soft_min,
            mid_rung: soft_min,
            soft_min,
            passive: false,
        }
    }
}

/// Returns `(soft_start, soft_min)` for the adaptive soft thermal tier (stock divergence SD-2277c).
///
/// On sparse ladders where `floor == 0` (no rung between 405 MHz and 797 MHz), returns
/// `(plan_top, plan_top)` so the soft tier never drops to 405 MHz.
pub fn soft_bounds(rungs: &[Rung], plan_top: usize, floor: usize) -> (usize, usize) {
    if floor == 0 {
        return (plan_top, plan_top);
    }
    let cap = plan_top.max(floor);
    let start = super::gp100_app_clock::limit_rung(rungs, cap, Some(SOFT_START_MAX_KHZ)).max(floor);
    (start, floor)
}

/// Builds the `SoftConfig` for a card's ladder (stock divergence SD-2277c).
///
/// Non-passive cards and ladders with `soft_start <= 1` keep the standard S8 configuration.
/// Passive cards extend `soft_min` down to rung `1` (reserving rung `0` strictly for hard
/// emergency / idle) and choose `mid_rung` as the highest rung in `soft_min..=power_floor`
/// at or below `PASSIVE_MID_MAX_KHZ` (`696.0 MHz`, rung `5` on `LADDER_07`).
pub fn soft_config(
    rungs: &[Rung],
    plan_top: usize,
    power_floor: usize,
    passive: bool,
) -> SoftConfig {
    let (soft_start, std_min) = soft_bounds(rungs, plan_top, power_floor);
    if !passive || power_floor == 0 || soft_start <= 1 {
        return SoftConfig {
            soft_start,
            power_floor,
            mid_rung: std_min,
            soft_min: std_min,
            passive: false,
        };
    }
    let soft_min = 1.min(soft_start);
    let hi = power_floor.min(soft_start);
    let mid_rung = (soft_min..=hi)
        .rev()
        .find(|&idx| {
            rungs
                .get(idx)
                .is_some_and(|r| r.clocks[0] <= PASSIVE_MID_MAX_KHZ)
        })
        .unwrap_or(soft_min);
    SoftConfig {
        soft_start,
        power_floor,
        mid_rung,
        soft_min,
        passive: true,
    }
}

/// The threshold in force from the module parameter (`gp100_thermal_c`): a value from
/// `THRESHOLD_MIN_C` to `SLOWDOWN_C` lowers it (for a test), anything else (0 included) is
/// `SLOWDOWN_C`. It can never be raised.
pub const fn threshold_c(parameter: u32) -> u32 {
    if parameter >= THRESHOLD_MIN_C && parameter <= SLOWDOWN_C {
        parameter
    } else {
        SLOWDOWN_C
    }
}

/// What one reading changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    None,
    /// The ceiling engaged at this temperature (°C).
    Engaged {
        celsius: u32,
    },
    /// The ceiling was released at this temperature, after `ms` engaged with a peak of
    /// `peak` °C.
    Released {
        celsius: u32,
        peak: u32,
        ms: u64,
    },
    /// A reading that is not a temperature (the first of a run of them): engages the ceiling at
    /// rung 0 (`405 MHz`) when the plan has a soft tier (`has_soft`, including `07`, `0a`, and
    /// `09` under both `Stock` and `StageOne`), or at `floor_rung` only when `!has_soft`
    /// (fail-closed), until valid cool readings return for `RELEASE_MS`.
    Lost,
}

/// The thermal ceiling of one GPU. Small, so the kernel writes it in one piece.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ceiling {
    threshold: u8,
    hot: u8,
    engaged: bool,
    lost: bool,
    peak: u8,
    /// When it engaged, and since when every reading was cool enough (`NEVER`: not).
    engaged_ms: u64,
    cool_ms: u64,
}

const NEVER: u64 = u64::MAX;

impl Ceiling {
    /// A ceiling with the threshold `threshold_c(parameter)`.
    pub const fn new(parameter: u32) -> Self {
        Self {
            threshold: threshold_c(parameter) as u8,
            hot: 0,
            engaged: false,
            lost: false,
            peak: 0,
            engaged_ms: NEVER,
            cool_ms: NEVER,
        }
    }

    pub const fn threshold(&self) -> u32 {
        self.threshold as u32
    }

    pub const fn engaged(&self) -> bool {
        self.engaged
    }

    /// The ceiling the limit moves use: `ceiling` (already lowered by the other rules), at
    /// most `floor` while engaged.
    pub fn apply(&self, ceiling: usize, floor: usize) -> usize {
        if self.engaged {
            ceiling.min(floor)
        } else {
            ceiling
        }
    }

    /// One reading at `now_ms` (None: not a temperature).
    pub fn reading(&mut self, celsius: Option<u32>, now_ms: u64) -> Decision {
        let Some(celsius) = celsius else {
            self.hot = 0;
            if !self.engaged {
                self.engaged = true;
                self.engaged_ms = now_ms;
                self.peak = 0;
            }
            self.cool_ms = NEVER;
            if self.lost {
                return Decision::None;
            }
            self.lost = true;
            return Decision::Lost;
        };
        self.lost = false;
        let threshold = self.threshold();
        if !self.engaged {
            if celsius < threshold {
                self.hot = 0;
                return Decision::None;
            }
            self.hot = self.hot.saturating_add(1);
            if self.hot < TRIP_READINGS {
                return Decision::None;
            }
            self.engaged = true;
            self.engaged_ms = now_ms;
            self.cool_ms = NEVER;
            self.peak = celsius.min(255) as u8;
            return Decision::Engaged { celsius };
        }
        self.peak = self.peak.max(celsius.min(255) as u8);
        if celsius.saturating_add(RELEASE_BELOW_C) > threshold {
            self.cool_ms = NEVER;
            return Decision::None;
        }
        if self.cool_ms == NEVER {
            self.cool_ms = now_ms;
        }
        if now_ms.saturating_sub(self.cool_ms) < RELEASE_MS {
            return Decision::None;
        }
        let decision = Decision::Released {
            celsius,
            peak: u32::from(self.peak),
            ms: now_ms.saturating_sub(self.engaged_ms),
        };
        self.engaged = false;
        self.hot = 0;
        self.cool_ms = NEVER;
        self.engaged_ms = NEVER;
        decision
    }
}

/// What one reading changed on the non-emergency soft thermal ceiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoftDecision {
    None,
    /// The soft ceiling engaged at this temperature (°C) and rung.
    Engaged {
        celsius: u32,
        rung: usize,
    },
    /// The soft ceiling stepped adaptively from `from` to `to` at this temperature (°C).
    Stepped {
        celsius: u32,
        from: usize,
        to: usize,
    },
    /// The soft ceiling was released at this temperature, after `ms` engaged with a peak of
    /// `peak` °C.
    Released {
        celsius: u32,
        peak: u32,
        ms: u64,
    },
}

const NONE: u16 = u16::MAX;

#[inline]
fn compact(rung: usize) -> u16 {
    rung.min(usize::from(NONE - 1)) as u16
}

/// The non-emergency adaptive soft thermal ceiling of one GPU (stock divergence SD-2277c).
/// Intentionally kept as a separate compact state machine from `Ceiling` so `Ceiling`'s hard
/// emergency and fail-closed sensor-loss contract stays untouched and strictly isolated from
/// the non-emergency soft tier. Small, so the kernel writes it in one piece.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SoftCeiling {
    hard_threshold: u8,
    hot: u8,
    step_hot: u8,
    fast_hot: u8,
    peak: u8,
    /// Previous valid temperature reading (`0` = none) for passive rising detection.
    prev_c: u8,
    /// Sample count in the active passive step-up power window.
    step_up_pwr_count: u8,
    /// Active ceiling rung (`NONE` when disengaged).
    ceiling: u16,
    /// Sum of power readings (mW) in the active passive step-up window.
    step_up_pwr_sum_mw: u32,
    /// When it engaged, since when every reading allowed full release, and since when every
    /// settled reading allowed stepping up (`NEVER`: not).
    engaged_ms: u64,
    cool_ms: u64,
    step_up_ms: u64,
}

impl SoftCeiling {
    /// A soft ceiling derived from `threshold_c(parameter)`.
    pub const fn new(parameter: u32) -> Self {
        Self {
            hard_threshold: threshold_c(parameter) as u8,
            hot: 0,
            step_hot: 0,
            fast_hot: 0,
            peak: 0,
            prev_c: 0,
            step_up_pwr_count: 0,
            ceiling: NONE,
            step_up_pwr_sum_mw: 0,
            engaged_ms: NEVER,
            cool_ms: NEVER,
            step_up_ms: NEVER,
        }
    }

    pub const fn threshold(&self) -> u32 {
        self.threshold_for(false)
    }

    pub const fn threshold_for(&self, passive: bool) -> u32 {
        let below = if passive {
            PASSIVE_ENGAGE_BELOW_C
        } else {
            SOFT_BELOW_C
        };
        (self.hard_threshold as u32).saturating_sub(below)
    }

    pub const fn engaged(&self) -> bool {
        self.ceiling != NONE
    }

    pub fn ceiling(&self) -> Option<usize> {
        (self.ceiling != NONE).then_some(usize::from(self.ceiling))
    }

    /// The ceiling the limit moves use: `ceiling`, at most the active soft rung while engaged.
    pub fn apply(&self, ceiling: usize) -> usize {
        self.ceiling().map_or(ceiling, |own| ceiling.min(own))
    }

    #[inline]
    fn reset_step_up_power(&mut self) {
        self.step_up_pwr_sum_mw = 0;
        self.step_up_pwr_count = 0;
    }

    #[inline]
    fn reset_counters(&mut self) {
        self.hot = 0;
        self.step_hot = 0;
        self.fast_hot = 0;
        self.prev_c = 0;
        self.cool_ms = NEVER;
        self.step_up_ms = NEVER;
        self.reset_step_up_power();
    }

    fn engage(&mut self, celsius: u32, rung: usize, now_ms: u64) -> SoftDecision {
        self.ceiling = compact(rung);
        self.hot = 0;
        self.step_hot = 0;
        self.fast_hot = 0;
        self.engaged_ms = now_ms;
        self.cool_ms = NEVER;
        self.step_up_ms = NEVER;
        self.reset_step_up_power();
        self.peak = celsius.min(255) as u8;
        SoftDecision::Engaged { celsius, rung }
    }

    fn step_to(&mut self, celsius: u32, from: usize, to: usize) -> SoftDecision {
        self.ceiling = compact(to);
        self.step_hot = 0;
        self.fast_hot = 0;
        self.step_up_ms = NEVER;
        self.reset_step_up_power();
        SoftDecision::Stepped { celsius, from, to }
    }

    fn release(&mut self, celsius: u32, now_ms: u64) -> SoftDecision {
        let decision = SoftDecision::Released {
            celsius,
            peak: u32::from(self.peak),
            ms: now_ms.saturating_sub(self.engaged_ms),
        };
        self.ceiling = NONE;
        self.hot = 0;
        self.step_hot = 0;
        self.fast_hot = 0;
        self.cool_ms = NEVER;
        self.engaged_ms = NEVER;
        self.step_up_ms = NEVER;
        self.reset_step_up_power();
        decision
    }

    /// One standard-profile reading at `now_ms` (None: not a temperature), evaluated after the
    /// hard `Ceiling` so `hard_engaged` reflects the current tick. `settled` must be true only
    /// once the GPU has arrived at or below the active soft ceiling with no move in flight.
    pub fn reading(
        &mut self,
        celsius: Option<u32>,
        hard_engaged: bool,
        settled: bool,
        soft_start: usize,
        soft_min: usize,
        now_ms: u64,
    ) -> SoftDecision {
        self.reading_with(
            celsius,
            hard_engaged,
            settled,
            0,
            PowerState::Unavailable,
            SoftConfig::standard(soft_start, soft_min),
            now_ms,
        )
    }

    /// One reading at `now_ms` using either the standard (`!config.passive`) or power-aware
    /// passive (`config.passive`) soft thermal profile (stock divergence SD-2277c).
    #[allow(clippy::too_many_arguments)]
    pub fn reading_with(
        &mut self,
        celsius: Option<u32>,
        hard_engaged: bool,
        settled: bool,
        current_rung: usize,
        power: PowerState,
        config: SoftConfig,
        now_ms: u64,
    ) -> SoftDecision {
        let soft_start = config.soft_start;
        if hard_engaged {
            if !self.engaged() {
                self.ceiling = compact(soft_start);
                self.engaged_ms = now_ms;
                self.peak = celsius.map_or(0, |c| c.min(255) as u8);
            } else {
                self.ceiling = self.ceiling.min(compact(soft_start));
                if let Some(c) = celsius {
                    self.peak = self.peak.max(c.min(255) as u8);
                }
            }
            self.reset_counters();
            return SoftDecision::None;
        }
        let Some(celsius) = celsius else {
            self.reset_counters();
            return SoftDecision::None;
        };
        if config.passive {
            return self.reading_passive(celsius, settled, current_rung, power, config, now_ms);
        }
        self.reading_standard(
            celsius,
            settled,
            soft_start,
            config.soft_min.min(soft_start),
            now_ms,
        )
    }

    fn reading_standard(
        &mut self,
        celsius: u32,
        settled: bool,
        soft_start: usize,
        soft_min: usize,
        now_ms: u64,
    ) -> SoftDecision {
        let soft_thresh = self.threshold();
        if !self.engaged() {
            if celsius < soft_thresh {
                self.hot = 0;
                return SoftDecision::None;
            }
            self.hot = self.hot.saturating_add(1);
            if self.hot < TRIP_READINGS {
                return SoftDecision::None;
            }
            return self.engage(celsius, soft_start, now_ms);
        }
        let cur = usize::from(self.ceiling);
        self.peak = self.peak.max(celsius.min(255) as u8);
        if celsius.saturating_add(SOFT_RELEASE_BELOW_C) <= soft_thresh {
            self.step_hot = 0;
            self.fast_hot = 0;
            if self.cool_ms == NEVER {
                self.cool_ms = now_ms;
            }
            if now_ms.saturating_sub(self.cool_ms) >= RELEASE_MS {
                return self.release(celsius, now_ms);
            }
        } else {
            self.cool_ms = NEVER;
        }
        if cur > soft_min {
            let step_down_c = u32::from(self.hard_threshold).saturating_sub(SOFT_STEP_BELOW_C);
            let fast_step_c = u32::from(self.hard_threshold).saturating_sub(SOFT_FAST_STEP_BELOW_C);
            if !settled {
                self.step_hot = 0;
                self.fast_hot = 0;
            } else {
                if celsius >= step_down_c {
                    self.step_hot = self.step_hot.saturating_add(1);
                } else {
                    self.step_hot = 0;
                }
                if celsius >= fast_step_c {
                    self.fast_hot = self.fast_hot.saturating_add(1);
                } else {
                    self.fast_hot = 0;
                }
                if self.step_hot >= SOFT_STEP_DOWN_S || self.fast_hot >= TRIP_READINGS {
                    let next = cur.saturating_sub(SOFT_STEP_RUNGS).max(soft_min);
                    return self.step_to(celsius, cur, next);
                }
            }
        } else {
            self.step_hot = 0;
            self.fast_hot = 0;
        }
        if cur < soft_start {
            let step_up_c = u32::from(self.hard_threshold).saturating_sub(SOFT_STEP_UP_BELOW_C);
            if !settled || celsius > step_up_c {
                self.step_up_ms = NEVER;
            } else {
                if self.step_up_ms == NEVER {
                    self.step_up_ms = now_ms;
                }
                if now_ms.saturating_sub(self.step_up_ms) >= RELEASE_MS {
                    let next = cur.saturating_add(SOFT_STEP_RUNGS).min(soft_start);
                    self.ceiling = compact(next);
                    self.step_up_ms = NEVER;
                    return SoftDecision::Stepped {
                        celsius,
                        from: cur,
                        to: next,
                    };
                }
            }
        } else {
            self.step_up_ms = NEVER;
        }
        SoftDecision::None
    }

    fn reading_passive(
        &mut self,
        celsius: u32,
        settled: bool,
        current_rung: usize,
        power: PowerState,
        config: SoftConfig,
        now_ms: u64,
    ) -> SoftDecision {
        let rising = self.prev_c != 0 && celsius > u32::from(self.prev_c);
        self.prev_c = celsius.min(255) as u8;
        let hard = u32::from(self.hard_threshold);
        let soft_start = config.soft_start;
        let soft_min = config.soft_min.min(soft_start);
        let power_floor = config.power_floor.min(soft_start);
        let mid_rung = config.mid_rung.max(soft_min).min(soft_start);
        // Two-hop voltage safety guard: never ask for a rung below `power_floor` while still
        // above `soft_start`, so ClockFirst drops first land on the flat 700/706.25 mV plateau.
        let safe_floor = if current_rung > soft_start {
            power_floor
        } else {
            soft_min
        };
        let (latest_mw, max2_mw) = match power {
            PowerState::Fresh { latest_mw, max2_mw } => (Some(latest_mw), Some(max2_mw)),
            PowerState::Pending | PowerState::Unavailable => (None, None),
        };
        let mut fast_target: Option<usize> = None;
        let mut consider = |rung: usize| {
            let clamped = rung.max(safe_floor).min(soft_start);
            fast_target = Some(fast_target.map_or(clamped, |cur| cur.min(clamped)));
        };
        if celsius >= hard.saturating_sub(PASSIVE_FAST_FLOOR_BELOW_C) {
            consider(soft_min);
        }
        if celsius >= hard.saturating_sub(PASSIVE_FAST_MIN_BELOW_C)
            && (matches!(power, PowerState::Unavailable)
                || matches!(power, PowerState::Fresh { max2_mw, .. } if max2_mw >= PASSIVE_FAST_MIN_MW))
        {
            consider(soft_min);
        }
        if celsius >= hard.saturating_sub(PASSIVE_FAST_MID_BELOW_C) {
            consider(mid_rung);
        }
        if celsius >= hard.saturating_sub(PASSIVE_FAST_BOOST_BELOW_C)
            && matches!(power, PowerState::Fresh { max2_mw, .. } if max2_mw >= PASSIVE_FAST_BOOST_MW)
        {
            consider(power_floor);
        }
        if !self.engaged() {
            if let Some(target) = fast_target {
                return self.engage(celsius, target, now_ms);
            }
            if celsius < hard.saturating_sub(PASSIVE_ENGAGE_BELOW_C) {
                self.hot = 0;
                return SoftDecision::None;
            }
            self.hot = self.hot.saturating_add(1);
            if self.hot < PASSIVE_ENGAGE_READINGS {
                return SoftDecision::None;
            }
            return self.engage(celsius, soft_start, now_ms);
        }
        let cur = usize::from(self.ceiling);
        self.peak = self.peak.max(celsius.min(255) as u8);
        if celsius.saturating_add(PASSIVE_RELEASE_BELOW_C) <= hard {
            if self.cool_ms == NEVER {
                self.cool_ms = now_ms;
            }
            if now_ms.saturating_sub(self.cool_ms) >= RELEASE_MS {
                return self.release(celsius, now_ms);
            }
        } else {
            self.cool_ms = NEVER;
        }
        // Fast step-down runs even while `!settled` so hot decode->prefill spikes jump straight
        // to the safe floor instead of waiting for an in-flight move to finish.
        if let Some(target) = fast_target {
            if target < cur {
                return self.step_to(celsius, cur, target);
            }
        }
        if cur > safe_floor && settled {
            let step_down_c = hard.saturating_sub(PASSIVE_STEP_DOWN_BELOW_C);
            let hot_or_heavy = rising
                || latest_mw.is_some_and(|mw| mw >= PASSIVE_STEP_DOWN_MW)
                || max2_mw.is_some_and(|mw| mw >= PASSIVE_STEP_DOWN_MW);
            if celsius >= step_down_c && hot_or_heavy {
                self.step_hot = self.step_hot.saturating_add(1);
                if self.step_hot >= PASSIVE_STEP_DOWN_READINGS {
                    let next = cur.saturating_sub(SOFT_STEP_RUNGS).max(safe_floor);
                    return self.step_to(celsius, cur, next);
                }
            } else {
                self.step_hot = 0;
            }
        } else {
            self.step_hot = 0;
        }
        if cur < soft_start {
            let warm_up_c = hard.saturating_sub(PASSIVE_STEP_UP_WARM_BELOW_C);
            let step_up_mw = match power {
                PowerState::Fresh { latest_mw: mw, .. }
                    if settled
                        && !rising
                        && self.step_hot == 0
                        && fast_target.is_none()
                        && celsius <= warm_up_c
                        && mw < PASSIVE_STEP_DOWN_MW =>
                {
                    Some(mw)
                }
                _ => None,
            };
            if let Some(mw) = step_up_mw {
                if self.step_up_ms == NEVER {
                    self.step_up_ms = now_ms;
                }
                self.step_up_pwr_sum_mw = self.step_up_pwr_sum_mw.saturating_add(mw);
                self.step_up_pwr_count = self.step_up_pwr_count.saturating_add(1);
                if now_ms.saturating_sub(self.step_up_ms) >= PASSIVE_STEP_UP_MS
                    && self.step_up_pwr_count >= PASSIVE_STEP_UP_SAMPLES
                {
                    let mean_mw = self.step_up_pwr_sum_mw / u32::from(self.step_up_pwr_count);
                    let next = if celsius <= hard.saturating_sub(PASSIVE_STEP_UP_COOL_BELOW_C)
                        && mean_mw <= PASSIVE_STEP_UP_COOL_MW
                    {
                        cur.saturating_add(PASSIVE_STEP_UP_FAST_RUNGS)
                            .min(soft_start)
                    } else if mean_mw <= PASSIVE_STEP_UP_WARM_MW {
                        cur.saturating_add(SOFT_STEP_RUNGS).min(soft_start)
                    } else {
                        // Drop stale high-watt prefill samples so decode recovery restarts cleanly.
                        self.step_up_ms = now_ms;
                        self.step_up_pwr_sum_mw = mw;
                        self.step_up_pwr_count = 1;
                        return SoftDecision::None;
                    };
                    self.step_up_ms = NEVER;
                    self.reset_step_up_power();
                    if next > cur {
                        self.ceiling = compact(next);
                        self.step_hot = 0;
                        return SoftDecision::Stepped {
                            celsius,
                            from: cur,
                            to: next,
                        };
                    }
                }
            } else {
                self.step_up_ms = NEVER;
                self.reset_step_up_power();
            }
        } else {
            self.step_up_ms = NEVER;
            self.reset_step_up_power();
        }
        SoftDecision::None
    }
}

/// Two-hop voltage safety guard at move-command time (stock divergence SD-2277c): when a
/// non-idle, non-emergency move on a passive card starts above `soft_start`, clamp targets below
/// `power_floor` to `power_floor` so high-voltage drops first land on the flat 700/706.25 mV
/// plateau before moving below 797 MHz.
pub const fn clamp_passive_move(
    from: usize,
    to: usize,
    idle: bool,
    emergency: bool,
    config: SoftConfig,
) -> usize {
    if !idle && !emergency && config.passive && from > config.soft_start && to < config.power_floor
    {
        config.power_floor
    } else {
        to
    }
}

/// Computes `(lowered, safety_ceiling)` for `Rtos::follow_limit` (stock divergence SD-2277c).
///
/// `gov_plan` and `gov_up` are the plan ceiling and `UpFailures` ceiling already passed through
/// `gp100_power_cap::Governor::apply` by the caller. The soft thermal tier is applied only once
/// `from <= safety_ceiling`, so a power-cap governor reduction runs strictly before soft thermal
/// and soft thermal can never pull an `emergency = true` move lower under the emergency flag.
pub fn effective_ceilings(
    gov_plan: usize,
    gov_up: usize,
    from: usize,
    hard_floor: usize,
    soft: &SoftCeiling,
    hard: &Ceiling,
) -> (usize, usize) {
    let safety_ceiling = hard.apply(gov_plan, hard_floor);
    let lowered = if from <= safety_ceiling {
        soft.apply(gov_up)
    } else {
        gov_up
    };
    let lowered = hard.apply(lowered, hard_floor);
    (lowered, safety_ceiling)
}

#[cfg(test)]
#[path = "gp100_thermal_tests.rs"]
mod tests;
