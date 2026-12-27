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
//! (`has_soft`, including cards `07`, `0a`, and `09` under both `Stock` and `StageOne`), or to
//! the floor rung (`gp100_app_clock::floor_rung`, the highest rung at or below 797 MHz:
//! 784.5 MHz on card 0a, 759 MHz on card 09, 0 on sparse cards `01`/`02`/`03`) only when
//! `!has_soft` (the idle drop to rung 0 still goes); it is released once every reading for
//! `RELEASE_MS` was at least `RELEASE_BELOW_C` under the threshold. A reading that is not a
//! temperature engages the ceiling at the same hard floor (rung 0 when `has_soft`, else
//! `floor_rung`; fail-closed) and holds it until valid readings return at least
//! `RELEASE_BELOW_C` under the threshold for `RELEASE_MS`. The move itself is the limit moves'
//! own checked move (`Rtos::follow_limit`), at the next hold tick that gets the node lock.
//!
//! When a clock plan climbs above `soft_start`, a non-emergency adaptive second tier
//! (`SoftCeiling`, stock divergence SD-94) sits `SOFT_BELOW_C` below the hard threshold:
//! `TRIP_READINGS` readings in a row at or above `threshold_c - SOFT_BELOW_C` engage at
//! `soft_start` (from `soft_bounds`, up to `SOFT_START_MAX_KHZ`, `974.5 MHz` doubled on the
//! flat `Vmin` floor) and then adapt by `SOFT_STEP_RUNGS` between `soft_start` and `soft_min`
//! (power-cap floor) while settled: `SOFT_STEP_DOWN_S` consecutive readings at or above
//! `threshold_c - SOFT_STEP_BELOW_C` or `TRIP_READINGS` consecutive readings at or above
//! `threshold_c - SOFT_FAST_STEP_BELOW_C` step down; `RELEASE_MS` at or below
//! `threshold_c - SOFT_STEP_UP_BELOW_C` steps up toward `soft_start`; `RELEASE_MS` at or below
//! `threshold_c - SOFT_BELOW_C - SOFT_RELEASE_BELOW_C` releases fully. Sensor loss is handled
//! by `Ceiling`; while the hard ceiling is engaged, `SoftCeiling` stays armed silently
//! (preserving any lower already-walked soft rung) so release steps from the hard emergency
//! floor (rung 0 when `has_soft`) into the active soft rung until its own cooldown completes.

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

/// Returns `(soft_start, soft_min)` for the adaptive soft thermal tier (stock divergence SD-94).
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

/// The non-emergency adaptive soft thermal ceiling of one GPU (stock divergence SD-94).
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
    /// Active ceiling rung (`NONE` when disengaged).
    ceiling: u16,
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
            ceiling: NONE,
            engaged_ms: NEVER,
            cool_ms: NEVER,
            step_up_ms: NEVER,
        }
    }

    pub const fn threshold(&self) -> u32 {
        (self.hard_threshold as u32).saturating_sub(SOFT_BELOW_C)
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

    /// One reading at `now_ms` (None: not a temperature), evaluated after the hard `Ceiling`
    /// so `hard_engaged` reflects the current tick. `settled` must be true only once the GPU has
    /// arrived at or below the active soft ceiling with no move in flight.
    pub fn reading(
        &mut self,
        celsius: Option<u32>,
        hard_engaged: bool,
        settled: bool,
        soft_start: usize,
        soft_min: usize,
        now_ms: u64,
    ) -> SoftDecision {
        let soft_min = soft_min.min(soft_start);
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
            self.hot = 0;
            self.step_hot = 0;
            self.fast_hot = 0;
            self.cool_ms = NEVER;
            self.step_up_ms = NEVER;
            return SoftDecision::None;
        }
        let Some(celsius) = celsius else {
            self.hot = 0;
            self.step_hot = 0;
            self.fast_hot = 0;
            self.cool_ms = NEVER;
            self.step_up_ms = NEVER;
            return SoftDecision::None;
        };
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
            self.ceiling = compact(soft_start);
            self.hot = 0;
            self.step_hot = 0;
            self.fast_hot = 0;
            self.engaged_ms = now_ms;
            self.cool_ms = NEVER;
            self.step_up_ms = NEVER;
            self.peak = celsius.min(255) as u8;
            return SoftDecision::Engaged {
                celsius,
                rung: soft_start,
            };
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
                return decision;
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
                    self.ceiling = compact(next);
                    self.step_hot = 0;
                    self.fast_hot = 0;
                    self.step_up_ms = NEVER;
                    return SoftDecision::Stepped {
                        celsius,
                        from: cur,
                        to: next,
                    };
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
}

/// Computes `(lowered, safety_ceiling)` for `Rtos::follow_limit` (stock divergence SD-94).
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
