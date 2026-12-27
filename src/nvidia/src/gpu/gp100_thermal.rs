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
//! value) lower the limit moves' ceiling to the floor rung (`gp100_app_clock::floor_rung`,
//! the highest rung at or below 797 MHz: 784 MHz on card 0a, 759 MHz on card 09; the idle
//! drop to rung 0 still goes); it is released once every reading for `RELEASE_MS` was at
//! least `RELEASE_BELOW_C` under the threshold. A reading that is not a temperature engages
//! the ceiling at the floor rung (fail-closed) and holds it until valid readings return at least
//! `RELEASE_BELOW_C` under the threshold for `RELEASE_MS`. The move itself is the limit moves'
//! own checked move (`Rtos::follow_limit`), at the next hold tick that gets the node lock.
//!
//! When a clock plan climbs above `plan.top`, a non-emergency second tier (`SoftCeiling`,
//! stock divergence SD-94) sits `SOFT_BELOW_C` below the hard threshold: `TRIP_READINGS`
//! readings in a row at or above `threshold_c - SOFT_BELOW_C` lower the ceiling to
//! `plan.top.max(floor)` until every reading stays at least `SOFT_RELEASE_BELOW_C` below the
//! soft threshold for at least `RELEASE_MS`. Sensor loss is handled by `Ceiling`; while the
//! hard ceiling is engaged, `SoftCeiling` stays armed silently so release steps
//! `floor -> plan.top` and holds `plan.top` for at least 30 s after a hard release before
//! returning higher.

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
    /// the floor rung (fail-closed) until valid cool readings return for `RELEASE_MS`.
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
    /// The soft ceiling engaged at this temperature (°C).
    Engaged {
        celsius: u32,
    },
    /// The soft ceiling was released at this temperature, after `ms` engaged with a peak of
    /// `peak` °C.
    Released {
        celsius: u32,
        peak: u32,
        ms: u64,
    },
}

/// The non-emergency soft thermal ceiling of one GPU (`plan.top` tier, stock divergence SD-94).
/// Intentionally kept as a separate compact state machine from `Ceiling` so `Ceiling`'s hard
/// emergency and fail-closed sensor-loss contract stays untouched and strictly isolated from
/// the non-emergency soft tier. Small, so the kernel writes it in one piece.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SoftCeiling {
    threshold: u8,
    hot: u8,
    engaged: bool,
    peak: u8,
    /// When it engaged, and since when every reading was cool enough (`NEVER`: not).
    engaged_ms: u64,
    cool_ms: u64,
}

impl SoftCeiling {
    /// A soft ceiling `SOFT_BELOW_C` below `threshold_c(parameter)`.
    pub const fn new(parameter: u32) -> Self {
        Self {
            threshold: threshold_c(parameter).saturating_sub(SOFT_BELOW_C) as u8,
            hot: 0,
            engaged: false,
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

    /// The ceiling the limit moves use: `ceiling`, at most `soft_rung` while engaged.
    pub fn apply(&self, ceiling: usize, soft_rung: usize) -> usize {
        if self.engaged {
            ceiling.min(soft_rung)
        } else {
            ceiling
        }
    }

    /// One reading at `now_ms` (None: not a temperature), evaluated after the hard `Ceiling`
    /// so `hard_engaged` reflects the current tick.
    pub fn reading(
        &mut self,
        celsius: Option<u32>,
        hard_engaged: bool,
        now_ms: u64,
    ) -> SoftDecision {
        if hard_engaged {
            if !self.engaged {
                self.engaged = true;
                self.engaged_ms = now_ms;
                self.peak = celsius.map_or(0, |c| c.min(255) as u8);
            } else if let Some(c) = celsius {
                self.peak = self.peak.max(c.min(255) as u8);
            }
            self.hot = 0;
            self.cool_ms = NEVER;
            return SoftDecision::None;
        }
        let Some(celsius) = celsius else {
            self.hot = 0;
            self.cool_ms = NEVER;
            return SoftDecision::None;
        };
        let threshold = self.threshold();
        if !self.engaged {
            if celsius < threshold {
                self.hot = 0;
                return SoftDecision::None;
            }
            self.hot = self.hot.saturating_add(1);
            if self.hot < TRIP_READINGS {
                return SoftDecision::None;
            }
            self.engaged = true;
            self.engaged_ms = now_ms;
            self.cool_ms = NEVER;
            self.peak = celsius.min(255) as u8;
            return SoftDecision::Engaged { celsius };
        }
        self.peak = self.peak.max(celsius.min(255) as u8);
        if celsius.saturating_add(SOFT_RELEASE_BELOW_C) > threshold {
            self.cool_ms = NEVER;
            return SoftDecision::None;
        }
        if self.cool_ms == NEVER {
            self.cool_ms = now_ms;
        }
        if now_ms.saturating_sub(self.cool_ms) < RELEASE_MS {
            return SoftDecision::None;
        }
        let decision = SoftDecision::Released {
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
    floor: usize,
    soft_rung: usize,
    soft: &SoftCeiling,
    hard: &Ceiling,
) -> (usize, usize) {
    let safety_ceiling = hard.apply(gov_plan, floor);
    let lowered = if from <= safety_ceiling {
        soft.apply(gov_up, soft_rung)
    } else {
        gov_up
    };
    let lowered = hard.apply(lowered, floor);
    (lowered, safety_ceiling)
}

#[cfg(test)]
#[path = "gp100_thermal_tests.rs"]
mod tests;
