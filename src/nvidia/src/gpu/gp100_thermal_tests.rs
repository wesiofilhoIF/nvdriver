extern crate std;

use super::*;
use std::vec::Vec;

/// Readings one second apart from `start`, returning the decisions that were not `None`
/// with the second they came at.
fn run(ceiling: &mut Ceiling, start: u64, readings: &[Option<u32>]) -> Vec<(u64, Decision)> {
    readings
        .iter()
        .enumerate()
        .map(|(index, &reading)| {
            let now = start + 1000 * index as u64;
            (now, ceiling.reading(reading, now))
        })
        .filter(|(_, decision)| *decision != Decision::None)
        .collect()
}

#[test]
fn the_threshold_can_only_be_lowered() {
    assert_eq!(threshold_c(0), 82);
    assert_eq!(threshold_c(49), 82);
    assert_eq!(threshold_c(50), 50);
    assert_eq!(threshold_c(60), 60);
    assert_eq!(threshold_c(82), 82);
    assert_eq!(threshold_c(83), 82);
    assert_eq!(threshold_c(100), 82);
    assert_eq!(threshold_c(u32::MAX), 82);
    assert_eq!(Ceiling::new(0).threshold(), SLOWDOWN_C);
    assert_eq!((SLOWDOWN_C, SHUTDOWN_C), (82, 85));
}

#[test]
fn three_readings_in_a_row_engage_and_hold_the_floor() {
    let mut ceiling = Ceiling::new(0);
    // 76 C (today's hottest under our driver) never trips; two at 82 then one below do not.
    let mut readings = std::vec![Some(76); 10];
    readings.extend([Some(82), Some(83), Some(81), Some(82), Some(82)]);
    assert!(run(&mut ceiling, 0, &readings).is_empty());
    assert!(!ceiling.engaged());
    assert_eq!(ceiling.apply(49, 20), 49);
    // The third in a row engages.
    assert_eq!(
        ceiling.reading(Some(82), 20_000),
        Decision::Engaged { celsius: 82 }
    );
    assert!(ceiling.engaged());
    assert_eq!(ceiling.apply(49, 20), 20);
    // Never raises a ceiling already below the floor (the idle drop's rung 0 stays).
    assert_eq!(ceiling.apply(5, 20), 5);
}

#[test]
fn the_release_needs_30_s_five_degrees_under() {
    let mut ceiling = Ceiling::new(0);
    run(&mut ceiling, 0, &[Some(84); 3]);
    assert!(ceiling.engaged());
    // 78 C is not 5 under 82: held.
    let held = run(&mut ceiling, 3000, &[Some(78); 60]);
    assert!(held.is_empty());
    // 77 C for 30 s: released at the 31st reading (30 s after the first).
    let mut cool = std::vec![Some(77); 30];
    // One warmer reading starts the 30 s again.
    cool.push(Some(79));
    cool.extend(std::vec![Some(77); 31]);
    let decisions = run(&mut ceiling, 100_000, &cool);
    assert_eq!(
        decisions,
        [(
            100_000 + 61_000,
            Decision::Released {
                celsius: 77,
                peak: 84,
                ms: 161_000 - 2_000
            }
        )]
    );
    assert!(!ceiling.engaged());
}

#[test]
fn a_lost_reading_engages_the_floor_and_never_releases() {
    let mut ceiling = Ceiling::new(60);
    assert_eq!(ceiling.threshold(), 60);
    let decisions = run(
        &mut ceiling,
        0,
        &[Some(61), Some(62), None, None, Some(62), Some(63)],
    );
    assert_eq!(decisions, [(2_000, Decision::Lost)]);
    assert!(ceiling.engaged());
    assert_eq!(ceiling.apply(49, 20), 20);
    // Hot readings keep it engaged without a second Engaged decision.
    assert_eq!(ceiling.reading(Some(60), 6_000), Decision::None);
    assert!(ceiling.engaged());
    // No readings for a minute keeps it engaged and emits Lost once; valid cool readings
    // release it after RELEASE_MS.
    let mut readings = std::vec![None; 60];
    readings.extend(std::vec![Some(54); 31]);
    let decisions = run(&mut ceiling, 7_000, &readings);
    assert_eq!(decisions.len(), 2);
    assert_eq!(decisions[0], (7_000, Decision::Lost));
    assert!(matches!(
        decisions[1].1,
        Decision::Released { celsius: 54, .. }
    ));
    assert!(!ceiling.engaged());
    assert_eq!(ceiling.apply(49, 20), 49);
}

#[test]
fn lost_reading_alone_engages_floor_and_cool_readings_release() {
    let mut ceiling = Ceiling::new(0);
    assert_eq!(ceiling.reading(None, 1_000), Decision::Lost);
    assert!(ceiling.engaged());
    assert_eq!(ceiling.apply(49, 20), 20);
    assert_eq!(ceiling.reading(None, 2_000), Decision::None);
    assert!(ceiling.engaged());
    // Valid cool readings (5 C below 82 C) release after RELEASE_MS.
    let cool = std::vec![Some(77); 31];
    let decisions = run(&mut ceiling, 3_000, &cool);
    assert_eq!(
        decisions,
        [(
            33_000,
            Decision::Released {
                celsius: 77,
                peak: 77,
                ms: 32_000,
            }
        )]
    );
    assert!(!ceiling.engaged());
    assert_eq!(ceiling.apply(49, 20), 49);
}

#[test]
fn extreme_celsius_u32_max_while_engaged_does_not_release_or_panic() {
    let mut ceiling = Ceiling::new(0);
    run(&mut ceiling, 0, &[Some(82); 3]);
    assert!(ceiling.engaged());
    // Build 29 s of cool-down first; u32::MAX must reset it and never release or panic.
    assert!(run(&mut ceiling, 3_000, &[Some(77); 30]).is_empty());
    assert!(run(&mut ceiling, 33_000, &[Some(u32::MAX); 35]).is_empty());
    assert!(ceiling.engaged());
    // A full RELEASE_MS of valid cool readings is now required again.
    assert!(run(&mut ceiling, 68_000, &[Some(77); 30]).is_empty());
    assert_eq!(
        ceiling.reading(Some(77), 98_000),
        Decision::Released {
            celsius: 77,
            peak: 255,
            ms: 96_000,
        }
    );
    assert!(!ceiling.engaged());
}

#[test]
fn lost_interrupts_active_cooldown_and_requires_full_release_ms() {
    let mut ceiling = Ceiling::new(0);
    run(&mut ceiling, 0, &[Some(82); 3]);
    assert!(ceiling.engaged());
    // 30 cool readings at 1 s intervals = 29 s elapsed since the first cool reading.
    assert!(run(&mut ceiling, 3_000, &[Some(77); 30]).is_empty());
    assert_eq!(ceiling.reading(None, 33_000), Decision::Lost);
    assert!(ceiling.engaged());
    // Resuming cool readings must restart cool_ms and require a full RELEASE_MS (30 s).
    assert!(run(&mut ceiling, 34_000, &[Some(77); 30]).is_empty());
    assert!(ceiling.engaged());
    assert_eq!(
        ceiling.reading(Some(77), 64_000),
        Decision::Released {
            celsius: 77,
            peak: 82,
            ms: 62_000,
        }
    );
    assert!(!ceiling.engaged());
}

#[test]
fn lost_while_engaged_from_overheat_preserves_engaged_ms_and_peak() {
    let mut ceiling = Ceiling::new(0);
    let decisions = run(&mut ceiling, 0, &[Some(84); 3]);
    assert_eq!(decisions, [(2_000, Decision::Engaged { celsius: 84 })]);
    assert_eq!(ceiling.reading(None, 3_000), Decision::Lost);
    assert!(ceiling.engaged());
    let decisions = run(&mut ceiling, 4_000, &[Some(77); 31]);
    assert_eq!(
        decisions,
        [(
            34_000,
            Decision::Released {
                celsius: 77,
                peak: 84,
                ms: 32_000,
            }
        )]
    );
    assert!(!ceiling.engaged());
}

#[test]
fn the_ceiling_stays_small() {
    assert!(core::mem::size_of::<Ceiling>() <= 64);
}

fn run_soft(
    ceiling: &mut SoftCeiling,
    start: u64,
    readings: &[Option<u32>],
    hard_engaged: bool,
) -> Vec<(u64, SoftDecision)> {
    run_soft_bounds(ceiling, start, readings, hard_engaged, true, 1, 1)
}

fn run_soft_bounds(
    ceiling: &mut SoftCeiling,
    start: u64,
    readings: &[Option<u32>],
    hard_engaged: bool,
    settled: bool,
    soft_start: usize,
    soft_min: usize,
) -> Vec<(u64, SoftDecision)> {
    readings
        .iter()
        .enumerate()
        .map(|(index, &reading)| {
            let now = start + 1000 * index as u64;
            (
                now,
                ceiling.reading(reading, hard_engaged, settled, soft_start, soft_min, now),
            )
        })
        .filter(|(_, decision)| *decision != SoftDecision::None)
        .collect()
}

#[test]
fn soft_threshold_follows_hard_threshold_and_stays_small() {
    assert_eq!(SoftCeiling::new(0).threshold(), 77);
    assert_eq!(SoftCeiling::new(80).threshold(), 75);
    assert_eq!(SoftCeiling::new(50).threshold(), 45);
    assert_eq!(SoftCeiling::new(49).threshold(), 77);
    assert_eq!(SoftCeiling::new(83).threshold(), 77);
    assert_eq!(SoftCeiling::new(u32::MAX).threshold(), 77);
    assert_eq!(SoftCeiling::new(80).ceiling(), None);
    assert!(core::mem::size_of::<SoftCeiling>() <= 64);
}

#[test]
fn soft_bounds_match_ladders_and_preserve_sparse_cards() {
    use crate::gpu::gp100_app_clock::floor_rung;
    use crate::gpu::gp100_ladder::{self, PlanTop};

    for (bus, expect_floor, expect_bounds) in [
        (0x07, 9, (16, 9)),
        (0x0a, 15, (27, 15)),
        (0x09, 16, (24, 16)),
        (0x01, 0, (1, 1)),
        (0x02, 0, (1, 1)),
        (0x03, 0, (1, 1)),
    ] {
        for top in [PlanTop::Stock, PlanTop::StageOne] {
            let plan = gp100_ladder::plan(0, bus, 0, 0, top).unwrap();
            let floor = floor_rung(plan.rungs);
            assert_eq!(floor, expect_floor, "bus {bus:#x} {top:?} floor");
            assert_eq!(
                soft_bounds(plan.rungs, plan.top, floor),
                expect_bounds,
                "bus {bus:#x} {top:?} soft_bounds"
            );
        }
    }
    assert_eq!(gp100_ladder::LADDER_07[16].clocks[0], SOFT_START_MAX_KHZ);
    assert_eq!(gp100_ladder::LADDER_07[9].clocks[0], 1_594_000);
}

#[test]
fn soft_three_readings_engage_and_apply_never_raises_lower_ceiling() {
    let mut soft = SoftCeiling::new(80);
    let mut readings = std::vec![Some(74); 5];
    readings.extend([Some(75), Some(76), Some(74), Some(75), Some(75)]);
    assert!(run_soft(&mut soft, 0, &readings, false).is_empty());
    assert!(!soft.engaged());
    assert_eq!(soft.apply(3), 3);
    assert_eq!(
        soft.reading(Some(75), false, true, 1, 1, 10_000),
        SoftDecision::Engaged {
            celsius: 75,
            rung: 1
        }
    );
    assert!(soft.engaged());
    assert_eq!(soft.ceiling(), Some(1));
    assert_eq!(soft.apply(3), 1);
    assert_eq!(soft.apply(1), 1);
    assert_eq!(soft.apply(0), 0);
}

#[test]
fn soft_release_needs_30_s_five_below_soft_threshold_and_handles_u32_max() {
    let mut soft = SoftCeiling::new(80);
    assert_eq!(
        run_soft(&mut soft, 0, &[Some(76); 3], false),
        [(
            2_000,
            SoftDecision::Engaged {
                celsius: 76,
                rung: 1
            }
        )]
    );
    assert!(soft.engaged());
    // 71 C is not 5 C under 75 C: held.
    assert!(run_soft(&mut soft, 3_000, &[Some(71); 60], false).is_empty());
    // Build 29 s of cool-down at 70 C, then reset with 71 C.
    assert!(run_soft(&mut soft, 63_000, &[Some(70); 30], false).is_empty());
    assert_eq!(
        soft.reading(Some(71), false, true, 1, 1, 93_000),
        SoftDecision::None
    );
    // Build 29 s of cool-down again, then reset with u32::MAX (no overflow/panic).
    assert!(run_soft(&mut soft, 94_000, &[Some(70); 30], false).is_empty());
    assert!(run_soft(&mut soft, 124_000, &[Some(u32::MAX); 35], false).is_empty());
    assert!(soft.engaged());
    // A full 30 s at 70 C now releases at the 31st reading.
    assert!(run_soft(&mut soft, 159_000, &[Some(70); 30], false).is_empty());
    assert_eq!(
        soft.reading(Some(70), false, true, 1, 1, 189_000),
        SoftDecision::Released {
            celsius: 70,
            peak: 255,
            ms: 187_000,
        }
    );
    assert!(!soft.engaged());
    assert_eq!(soft.ceiling(), None);
}

#[test]
fn soft_staged_hard_to_soft_recovery_on_overheat_and_sensor_loss() {
    // Jumping straight into hard overheat arms soft silently and holds soft_start after hard
    // releases at 75 C — and even when already <= 70 C at hard release.
    let mut hard = Ceiling::new(80);
    let mut soft = SoftCeiling::new(80);
    let mut t = 0u64;
    for _ in 0..3 {
        let hard_decision = hard.reading(Some(80), t);
        let soft_decision = soft.reading(Some(80), hard.engaged(), true, 16, 9, t);
        assert_eq!(soft_decision, SoftDecision::None);
        if t < 2_000 {
            assert_eq!(hard_decision, Decision::None);
        } else {
            assert_eq!(hard_decision, Decision::Engaged { celsius: 80 });
        }
        t += 1_000;
    }
    assert!(hard.engaged());
    assert!(soft.engaged());
    assert_eq!(soft.ceiling(), Some(16));
    // Cool at 75 C for 30 s: hard releases, soft stays engaged at 16 (75 C >= soft threshold).
    for i in 0..31 {
        let hard_decision = hard.reading(Some(75), t);
        let soft_decision = soft.reading(Some(75), hard.engaged(), true, 16, 9, t);
        assert_eq!(soft_decision, SoftDecision::None);
        if i < 30 {
            assert_eq!(hard_decision, Decision::None);
        } else {
            assert!(matches!(
                hard_decision,
                Decision::Released { celsius: 75, .. }
            ));
        }
        t += 1_000;
    }
    assert!(!hard.engaged());
    assert!(soft.engaged());
    assert_eq!(soft.apply(29), 16);
    // Drop to 70 C: requires full 30 s (31 readings) before soft releases.
    assert!(run_soft_bounds(&mut soft, t, &[Some(70); 30], false, true, 16, 9).is_empty());
    assert!(soft.engaged());
    assert_eq!(
        soft.reading(Some(70), false, true, 16, 9, t + 30_000),
        SoftDecision::Released {
            celsius: 70,
            peak: 80,
            ms: (t + 30_000) - 2_000,
        }
    );
    assert!(!soft.engaged());

    // Sensor loss triggers hard immediately, arms soft silently, and holds soft_start for a full
    // 30 s even when temperature is already <= 70 C when hard releases.
    let mut hard = Ceiling::new(80);
    let mut soft = SoftCeiling::new(80);
    assert_eq!(hard.reading(None, 0), Decision::Lost);
    assert_eq!(
        soft.reading(None, hard.engaged(), false, 16, 9, 0),
        SoftDecision::None
    );
    assert!(hard.engaged());
    assert!(soft.engaged());
    assert_eq!(soft.ceiling(), Some(16));
    for i in 0..31 {
        let now = 1_000 + 1_000 * i;
        let hard_decision = hard.reading(Some(69), now);
        let soft_decision = soft.reading(Some(69), hard.engaged(), true, 16, 9, now);
        assert_eq!(soft_decision, SoftDecision::None);
        if i < 30 {
            assert_eq!(hard_decision, Decision::None);
        } else {
            assert!(matches!(
                hard_decision,
                Decision::Released { celsius: 69, .. }
            ));
        }
    }
    assert!(!hard.engaged());
    assert!(soft.engaged());
    assert_eq!(soft.apply(29), 16);
    // At 31_000 ms hard released and soft started cool_ms at 31_000 ms; 30 s later it releases.
    assert!(run_soft_bounds(&mut soft, 32_000, &[Some(69); 29], false, true, 16, 9).is_empty());
    assert!(soft.engaged());
    assert_eq!(
        soft.reading(Some(69), false, true, 16, 9, 61_000),
        SoftDecision::Released {
            celsius: 69,
            peak: 69,
            ms: 61_000,
        }
    );
    assert!(!soft.engaged());
}

#[test]
fn soft_none_while_hard_disengaged_resets_hot_and_cool_without_engaging() {
    let mut soft = SoftCeiling::new(80);
    // Two hot readings followed by None resets the hot streak and does not engage.
    assert!(run_soft(
        &mut soft,
        0,
        &[Some(75), Some(75), None, Some(75), Some(75)],
        false
    )
    .is_empty());
    assert!(!soft.engaged());
    assert_eq!(
        soft.reading(Some(75), false, true, 1, 1, 5_000),
        SoftDecision::Engaged {
            celsius: 75,
            rung: 1
        }
    );
    assert!(soft.engaged());
    // 29 s of cool-down interrupted by None restarts the 30 s release wait.
    assert!(run_soft(&mut soft, 6_000, &[Some(70); 30], false).is_empty());
    assert_eq!(
        soft.reading(None, false, true, 1, 1, 36_000),
        SoftDecision::None
    );
    assert!(soft.engaged());
    assert!(run_soft(&mut soft, 37_000, &[Some(70); 30], false).is_empty());
    assert!(soft.engaged());
    assert_eq!(
        soft.reading(Some(70), false, true, 1, 1, 67_000),
        SoftDecision::Released {
            celsius: 70,
            peak: 75,
            ms: 62_000,
        }
    );
    assert!(!soft.engaged());
}

#[test]
fn soft_already_engaged_escalation_to_hard_preserves_start_peak_and_lower_rung() {
    let mut soft = SoftCeiling::new(80);
    // Engage soft at t = 2_000 with peak 75 C at rung 16.
    assert_eq!(
        run_soft_bounds(&mut soft, 0, &[Some(75); 3], false, true, 16, 9),
        [(
            2_000,
            SoftDecision::Engaged {
                celsius: 75,
                rung: 16
            }
        )]
    );
    // Step adaptively down 16 -> 14 -> 12 via fast 3-reading bursts at 78 C.
    assert_eq!(
        run_soft_bounds(&mut soft, 3_000, &[Some(78); 3], false, true, 16, 9),
        [(
            5_000,
            SoftDecision::Stepped {
                celsius: 78,
                from: 16,
                to: 14
            }
        )]
    );
    assert_eq!(
        run_soft_bounds(&mut soft, 6_000, &[Some(78); 3], false, true, 16, 9),
        [(
            8_000,
            SoftDecision::Stepped {
                celsius: 78,
                from: 14,
                to: 12
            }
        )]
    );
    assert_eq!(soft.ceiling(), Some(12));
    // Build 29 s of cool-down at 70 C (t = 9_000..=38_000).
    assert!(run_soft_bounds(&mut soft, 9_000, &[Some(70); 30], false, true, 16, 9).is_empty());
    // Escalate to hard with Some(81): preserves rung 12 (not raised to 16), updates peak, resets
    // cool_ms and step_up_ms, preserves engaged_ms.
    assert_eq!(
        soft.reading(Some(81), true, false, 16, 9, 39_000),
        SoftDecision::None
    );
    assert!(soft.engaged());
    assert_eq!(soft.ceiling(), Some(12));
    // Hard stays engaged with None: keeps rung 12 and peak 81 C.
    assert_eq!(
        soft.reading(None, true, false, 16, 9, 40_000),
        SoftDecision::None
    );
    assert!(soft.engaged());
    assert_eq!(soft.ceiling(), Some(12));
    // Drop hard: requires a full 30 s (31 readings) before releasing with original start & peak;
    // rung remains 12 throughout cooldown.
    assert!(run_soft_bounds(&mut soft, 41_000, &[Some(70); 30], false, true, 16, 9).is_empty());
    assert!(soft.engaged());
    assert_eq!(soft.ceiling(), Some(12));
    assert_eq!(
        soft.reading(Some(70), false, true, 16, 9, 71_000),
        SoftDecision::Released {
            celsius: 70,
            peak: 81,
            ms: 69_000,
        }
    );
    assert!(!soft.engaged());
    assert_eq!(soft.ceiling(), None);
}

#[test]
fn soft_adaptive_step_down_fast_step_unsettled_pause_and_clamp() {
    let mut soft = SoftCeiling::new(80);
    // Engage at soft_start = 16.
    assert_eq!(
        run_soft_bounds(&mut soft, 0, &[Some(75); 3], false, true, 16, 9),
        [(
            2_000,
            SoftDecision::Engaged {
                celsius: 75,
                rung: 16
            }
        )]
    );
    // Unsettled readings at 77 C / 78 C must never step down (no double-stepping while moving).
    assert!(run_soft_bounds(&mut soft, 3_000, &[Some(77); 15], false, false, 16, 9).is_empty());
    assert!(run_soft_bounds(&mut soft, 18_000, &[Some(78); 10], false, false, 16, 9).is_empty());
    assert_eq!(soft.ceiling(), Some(16));
    // 9 settled readings at 77 C do not step yet; a 76 C resets; 10 consecutive step 16 -> 14.
    assert!(run_soft_bounds(&mut soft, 28_000, &[Some(77); 9], false, true, 16, 9).is_empty());
    assert_eq!(
        soft.reading(Some(76), false, true, 16, 9, 37_000),
        SoftDecision::None
    );
    assert!(run_soft_bounds(&mut soft, 38_000, &[Some(77); 9], false, true, 16, 9).is_empty());
    assert_eq!(
        soft.reading(Some(77), false, true, 16, 9, 47_000),
        SoftDecision::Stepped {
            celsius: 77,
            from: 16,
            to: 14
        }
    );
    assert_eq!(soft.ceiling(), Some(14));
    // Fast step-down: 3 consecutive settled readings at 78 C step 14 -> 12 -> 10 -> 9 (clamped).
    assert_eq!(
        run_soft_bounds(&mut soft, 48_000, &[Some(78); 9], false, true, 16, 9),
        [
            (
                50_000,
                SoftDecision::Stepped {
                    celsius: 78,
                    from: 14,
                    to: 12
                }
            ),
            (
                53_000,
                SoftDecision::Stepped {
                    celsius: 78,
                    from: 12,
                    to: 10
                }
            ),
            (
                56_000,
                SoftDecision::Stepped {
                    celsius: 78,
                    from: 10,
                    to: 9
                }
            ),
        ]
    );
    assert_eq!(soft.ceiling(), Some(9));
    // Already at soft_min = 9: stays clamped at 9 even under sustained 79 C.
    assert!(run_soft_bounds(&mut soft, 57_000, &[Some(79); 15], false, true, 16, 9).is_empty());
    assert_eq!(soft.ceiling(), Some(9));
}

#[test]
fn soft_adaptive_step_up_and_full_release() {
    let mut soft = SoftCeiling::new(80);
    run_soft_bounds(&mut soft, 0, &[Some(75); 3], false, true, 16, 9);
    // Walk down 16 -> 14 -> 12 -> 10 -> 9.
    assert_eq!(
        run_soft_bounds(&mut soft, 3_000, &[Some(78); 12], false, true, 16, 9).len(),
        4
    );
    assert_eq!(soft.ceiling(), Some(9));
    // 74 C (> 73 C) does not step up; unsettled at 73 C resets step_up_ms.
    assert!(run_soft_bounds(&mut soft, 15_000, &[Some(74); 35], false, true, 16, 9).is_empty());
    assert!(run_soft_bounds(&mut soft, 50_000, &[Some(73); 30], false, true, 16, 9).is_empty());
    assert_eq!(
        soft.reading(Some(73), false, false, 16, 9, 80_000),
        SoftDecision::None
    );
    assert_eq!(soft.ceiling(), Some(9));
    // 30 s settled at 73 C (31 readings) steps 9 -> 11 -> 13 -> 15 -> 16 (clamped).
    let mut t = 81_000u64;
    for (from, to) in [(9, 11), (11, 13), (13, 15), (15, 16)] {
        assert!(run_soft_bounds(&mut soft, t, &[Some(73); 30], false, true, 16, 9).is_empty());
        assert_eq!(
            soft.reading(Some(73), false, true, 16, 9, t + 30_000),
            SoftDecision::Stepped {
                celsius: 73,
                from,
                to
            }
        );
        assert_eq!(soft.ceiling(), Some(to));
        t += 31_000;
    }
    // At soft_start = 16, staying at 73 C does not release or step past 16.
    assert!(run_soft_bounds(&mut soft, t, &[Some(73); 60], false, true, 16, 9).is_empty());
    assert_eq!(soft.ceiling(), Some(16));
    // 30 s at 70 C releases fully.
    let rel_start = t + 60_000;
    assert!(run_soft_bounds(&mut soft, rel_start, &[Some(70); 30], false, true, 16, 9).is_empty());
    assert_eq!(
        soft.reading(Some(70), false, true, 16, 9, rel_start + 30_000),
        SoftDecision::Released {
            celsius: 70,
            peak: 78,
            ms: (rel_start + 30_000) - 2_000,
        }
    );
    assert!(!soft.engaged());
    assert_eq!(soft.ceiling(), None);
}

#[test]
fn effective_ceilings_never_turns_soft_step_into_emergency_on_ladder_07() {
    use crate::gpu::gp100_app_clock::is_safety_reduction;

    let (hard_floor, soft_start, soft_min, plan_ceiling) = (0usize, 16usize, 9usize, 29usize);
    let soft_off = SoftCeiling::new(80);
    let mut soft_16 = SoftCeiling::new(80);
    run_soft_bounds(
        &mut soft_16,
        0,
        &[Some(75); 3],
        false,
        true,
        soft_start,
        soft_min,
    );
    assert_eq!(soft_16.ceiling(), Some(16));
    let mut soft_9 = soft_16;
    run_soft_bounds(
        &mut soft_9,
        3_000,
        &[Some(78); 12],
        false,
        true,
        soft_start,
        soft_min,
    );
    assert_eq!(soft_9.ceiling(), Some(9));
    let cfg07 = passive_cfg_07();
    let mut soft_5 = SoftCeiling::new(80);
    engage_passive(&mut soft_5, cfg07);
    assert_eq!(
        soft_5.reading_with(
            Some(78),
            false,
            false,
            16,
            PowerState::Pending,
            cfg07,
            2_000
        ),
        SoftDecision::Stepped {
            celsius: 78,
            from: 16,
            to: 5,
        }
    );
    assert_eq!(soft_5.ceiling(), Some(5));
    let mut soft_1 = soft_5;
    assert_eq!(
        soft_1.reading_with(Some(79), false, false, 5, PowerState::Pending, cfg07, 3_000),
        SoftDecision::Stepped {
            celsius: 79,
            from: 5,
            to: 1,
        }
    );
    assert_eq!(soft_1.ceiling(), Some(1));
    let hard_off = Ceiling::new(80);
    let mut hard_on = Ceiling::new(80);
    run(&mut hard_on, 0, &[Some(80); 3]);
    assert!(hard_on.engaged());

    // Governor runs first when from = 29, gov = Some(27), soft = 16, hard = false.
    let (lowered, safety_ceiling) = effective_ceilings(27, 27, 29, hard_floor, &soft_16, &hard_off);
    assert_eq!((lowered, safety_ceiling), (27, 27));
    assert!(is_safety_reduction(29, lowered, safety_ceiling));

    // Once at from = 27, soft steps to 16 strictly non-emergency.
    let (lowered, safety_ceiling) = effective_ceilings(27, 27, 27, hard_floor, &soft_16, &hard_off);
    assert_eq!((lowered, safety_ceiling), (16, 27));
    assert!(!is_safety_reduction(27, lowered, safety_ceiling));

    // Exhaustive check across LADDER_07 (0..=29), every governor ceiling (None / 9..=29 / 0),
    // soft states (off, 16, 9, 5, 1), and hard states (off, on).
    for from in 0..=plan_ceiling {
        for gov_ceiling in core::iter::once(None).chain((0..=plan_ceiling).map(Some)) {
            let gov_applied = gov_ceiling.map_or(plan_ceiling, |c| plan_ceiling.min(c));
            for soft in [&soft_off, &soft_16, &soft_9, &soft_5, &soft_1] {
                for hard in [&hard_off, &hard_on] {
                    let (lowered, safety_ceiling) =
                        effective_ceilings(gov_applied, gov_applied, from, hard_floor, soft, hard);
                    let (lowered_no_soft, safety_no_soft) = effective_ceilings(
                        gov_applied,
                        gov_applied,
                        from,
                        hard_floor,
                        &soft_off,
                        hard,
                    );
                    assert_eq!(safety_ceiling, safety_no_soft);
                    if lowered < lowered_no_soft {
                        assert!(
                            !is_safety_reduction(from, lowered, safety_ceiling),
                            "soft lowered {lowered_no_soft} -> {lowered} as emergency (from={from}, gov={gov_ceiling:?}, soft={:?}, hard={}, safety={safety_ceiling})",
                            soft.ceiling(),
                            hard.engaged()
                        );
                    }
                }
            }
        }
    }
}

fn passive_cfg_07() -> SoftConfig {
    use crate::gpu::gp100_app_clock::floor_rung;
    use crate::gpu::gp100_ladder::{self, PlanTop};

    let plan = gp100_ladder::plan(0, 0x07, 0, 0, PlanTop::Stock).unwrap();
    let floor = floor_rung(plan.rungs);
    soft_config(plan.rungs, plan.top, floor, true)
}

fn pwr(latest_mw: u32) -> PowerState {
    PowerState::Fresh {
        latest_mw,
        max2_mw: latest_mw,
    }
}

fn engage_passive(soft: &mut SoftCeiling, cfg: SoftConfig) {
    assert_eq!(
        soft.reading_with(Some(72), false, true, 29, pwr(85_000), cfg, 0),
        SoftDecision::None
    );
    assert_eq!(
        soft.reading_with(Some(72), false, true, 29, pwr(85_000), cfg, 1_000),
        SoftDecision::Engaged {
            celsius: 72,
            rung: 16
        }
    );
}

#[test]
fn recent_power_tracks_two_fresh_positive_readings_and_stays_small() {
    assert!(core::mem::size_of::<RecentPower>() <= 64);
    assert!(core::mem::size_of::<SoftCeiling>() <= 64);

    let mut recent = RecentPower::NEW;
    assert_eq!(recent.sample(0, false), PowerState::Unavailable);
    assert_eq!(recent.sample(u64::MAX, false), PowerState::Unavailable);

    // Invalid readings do not populate or refresh timestamps.
    recent.record(None, 1_000);
    recent.record(Some(0), 2_000);
    assert_eq!(recent.sample(2_000, false), PowerState::Unavailable);

    recent.record(Some(132_000), 1_000);
    assert_eq!(
        recent.sample(1_000, false),
        PowerState::Fresh {
            latest_mw: 132_000,
            max2_mw: 132_000,
        }
    );
    recent.record(Some(91_000), 2_000);
    assert_eq!(
        recent.sample(3_000, false),
        PowerState::Fresh {
            latest_mw: 91_000,
            max2_mw: 132_000,
        }
    );
    // None and 0 keep existing entries and timestamps untouched.
    recent.record(None, 3_500);
    recent.record(Some(0), 3_800);
    assert_eq!(
        recent.sample(4_000, false),
        PowerState::Fresh {
            latest_mw: 91_000,
            max2_mw: 132_000,
        }
    );
    // At 4_001 ms the 132 W sample (recorded at 1_000 ms) has expired while 91 W stays fresh.
    assert_eq!(
        recent.sample(4_001, false),
        PowerState::Fresh {
            latest_mw: 91_000,
            max2_mw: 91_000,
        }
    );
    // At 5_001 ms both entries have expired.
    assert_eq!(recent.sample(5_001, false), PowerState::Unavailable);
}

#[test]
fn recent_power_move_grace_prevents_stale_leak_and_false_unavailable() {
    let mut recent = RecentPower::NEW;
    recent.record(Some(248_000), 1_000);
    recent.record(Some(132_000), 2_000);
    assert_eq!(
        recent.sample(2_000, false),
        PowerState::Fresh {
            latest_mw: 132_000,
            max2_mw: 248_000,
        }
    );

    // Entering watch clears pre-move readings and returns Pending even past POWER_FRESH_MS.
    recent.begin_move();
    assert_eq!(recent.sample(2_000, true), PowerState::Pending);
    assert_eq!(
        recent.sample(2_000 + POWER_FRESH_MS + 1_000, true),
        PowerState::Pending
    );
    // Pre-move samples cannot leak even if queried with watching = false.
    assert_eq!(recent.sample(2_000, false), PowerState::Unavailable);

    // Finishing the move opens POST_MOVE_GRACE_MS (2 s) before falling back to Unavailable.
    recent.end_move(10_000);
    assert_eq!(recent.sample(10_000, false), PowerState::Pending);
    assert_eq!(
        recent.sample(10_000 + POST_MOVE_GRACE_MS, false),
        PowerState::Pending
    );
    assert_eq!(
        recent.sample(10_000 + POST_MOVE_GRACE_MS + 1, false),
        PowerState::Unavailable
    );

    // Invalid readings during grace neither populate nor extend grace.
    recent.end_move(20_000);
    recent.record(None, 20_500);
    recent.record(Some(0), 20_600);
    assert_eq!(recent.sample(21_000, false), PowerState::Pending);
    assert_eq!(
        recent.sample(20_000 + POST_MOVE_GRACE_MS + 1, false),
        PowerState::Unavailable
    );

    // A valid post-move reading replaces grace with Fresh and expires at POWER_FRESH_MS.
    recent.end_move(30_000);
    recent.record(Some(72_000), 30_500);
    assert_eq!(
        recent.sample(30_500, false),
        PowerState::Fresh {
            latest_mw: 72_000,
            max2_mw: 72_000,
        }
    );
    assert_eq!(
        recent.sample(30_500 + POWER_FRESH_MS + 1, false),
        PowerState::Unavailable
    );

    // Saturating end_move near u64::MAX never overflows.
    recent.end_move(u64::MAX);
    assert_eq!(recent.sample(u64::MAX, false), PowerState::Pending);
}

#[test]
fn soft_config_enables_passive_only_for_card_07_and_preserves_other_ladders() {
    use crate::gpu::gp100_app_clock::floor_rung;
    use crate::gpu::gp100_ladder::{self, PlanTop};

    assert!(passive_soft_card(0, 0x07, 0, 0));
    for bus in [0x01, 0x02, 0x03, 0x09, 0x0a] {
        assert!(!passive_soft_card(0, bus, 0, 0));
    }
    assert!(!passive_soft_card(1, 0x07, 0, 0));
    assert!(!passive_soft_card(0, 0x07, 1, 0));
    assert!(!passive_soft_card(0, 0x07, 0, 1));

    let cfg07 = passive_cfg_07();
    assert_eq!(
        cfg07,
        SoftConfig {
            soft_start: 16,
            power_floor: 9,
            mid_rung: 5,
            soft_min: 1,
            passive: true,
        }
    );
    assert_eq!(gp100_ladder::LADDER_07[1].clocks[0], 1_088_000);
    assert_eq!(gp100_ladder::LADDER_07[5].clocks[0], PASSIVE_MID_MAX_KHZ);
    assert_eq!(gp100_ladder::LADDER_07[9].clocks[0], 1_594_000);

    // Non-passive calls on 0a/09 keep standard bounds verbatim.
    for (bus, expect) in [
        (
            0x0a,
            SoftConfig {
                soft_start: 27,
                power_floor: 15,
                mid_rung: 15,
                soft_min: 15,
                passive: false,
            },
        ),
        (
            0x09,
            SoftConfig {
                soft_start: 24,
                power_floor: 16,
                mid_rung: 16,
                soft_min: 16,
                passive: false,
            },
        ),
    ] {
        let plan = gp100_ladder::plan(0, bus, 0, 0, PlanTop::Stock).unwrap();
        let floor = floor_rung(plan.rungs);
        assert_eq!(
            soft_config(plan.rungs, plan.top, floor, passive_soft_card(0, bus, 0, 0)),
            expect
        );
    }

    // Sparse cards 01/02/03 stay non-passive even if `passive = true` is requested.
    for bus in [0x01, 0x02, 0x03] {
        let plan = gp100_ladder::plan(0, bus, 0, 0, PlanTop::StageOne).unwrap();
        let floor = floor_rung(plan.rungs);
        assert_eq!(
            soft_config(plan.rungs, plan.top, floor, true),
            SoftConfig {
                soft_start: 1,
                power_floor: 0,
                mid_rung: 1,
                soft_min: 1,
                passive: false,
            }
        );
    }

    // Defensive guard: power_floor == 0 always disables passive mode even on a tall ladder.
    assert!(!soft_config(&gp100_ladder::LADDER_07, 29, 0, true).passive);
}

#[test]
fn passive_engage_threshold_and_two_hop_voltage_safety_clamp() {
    let cfg = passive_cfg_07();
    let mut soft = SoftCeiling::new(80);
    assert_eq!(soft.threshold_for(false), 75);
    assert_eq!(soft.threshold_for(true), 72);

    // 71 C never engages; a single 72 C followed by 71 C resets; two consecutive 72 C engage at 16.
    assert!(run_soft_passive(&mut soft, 0, &[Some(71); 5], 29, pwr(80_000), cfg).is_empty());
    assert_eq!(
        soft.reading_with(Some(72), false, true, 29, pwr(80_000), cfg, 5_000),
        SoftDecision::None
    );
    assert_eq!(
        soft.reading_with(Some(71), false, true, 29, pwr(80_000), cfg, 6_000),
        SoftDecision::None
    );
    assert_eq!(
        soft.reading_with(Some(72), false, true, 29, pwr(80_000), cfg, 7_000),
        SoftDecision::None
    );
    assert_eq!(
        soft.reading_with(Some(72), false, true, 29, pwr(80_000), cfg, 8_000),
        SoftDecision::Engaged {
            celsius: 72,
            rung: 16
        }
    );

    // From rung 29 (> soft_start = 16), a 77 C / 132 W spike must clamp the first hop to rung 9
    // (never directly to rung 1) and hold rung 9 while still moving from 29 (`!settled`).
    let mut soft = SoftCeiling::new(80);
    assert_eq!(
        soft.reading_with(Some(77), false, true, 29, pwr(132_000), cfg, 0),
        SoftDecision::Engaged {
            celsius: 77,
            rung: 9
        }
    );
    assert_eq!(
        soft.reading_with(Some(77), false, false, 29, pwr(132_000), cfg, 1_000),
        SoftDecision::None
    );
    assert_eq!(soft.ceiling(), Some(9));
    // Once landed on rung 9 (<= soft_start = 16), the second hop immediately drops to rung 1.
    assert_eq!(
        soft.reading_with(Some(77), false, false, 9, pwr(132_000), cfg, 2_000),
        SoftDecision::Stepped {
            celsius: 77,
            from: 9,
            to: 1
        }
    );
    assert_eq!(soft.ceiling(), Some(1));

    // 74 C / 150 W fast-boost rule engages immediately at power_floor (rung 9).
    let mut soft = SoftCeiling::new(80);
    assert_eq!(
        soft.reading_with(Some(74), false, true, 24, pwr(150_000), cfg, 0),
        SoftDecision::Engaged {
            celsius: 74,
            rung: 9
        }
    );
}

#[test]
fn passive_clamp_prevents_in_flight_up_move_direct_drop_to_rung_1() {
    let cfg = passive_cfg_07();
    let mut soft = SoftCeiling::new(80);
    engage_passive(&mut soft, cfg);

    // Exact in-flight 16 -> 29 race: while self.rung is still 16 and `!settled`, a hot spike
    // lowers soft_thermal's ceiling to rung 1.
    assert_eq!(
        soft.reading_with(Some(76), false, false, 16, pwr(132_000), cfg, 2_000),
        SoftDecision::Stepped {
            celsius: 76,
            from: 16,
            to: 1,
        }
    );
    assert_eq!(soft.ceiling(), Some(1));
    // Once 16 -> 29 arrives, move-command clamp forces the first hop to power_floor (rung 9).
    assert_eq!(clamp_passive_move(29, 1, false, false, cfg), 9);
    // From rung 9 (<= soft_start = 16), the second hop proceeds directly to rung 1.
    assert_eq!(clamp_passive_move(9, 1, false, false, cfg), 1);
    assert_eq!(clamp_passive_move(16, 1, false, false, cfg), 1);
    // Idle and emergency reductions to rung 0 are never clamped.
    assert_eq!(clamp_passive_move(29, 0, true, false, cfg), 0);
    assert_eq!(clamp_passive_move(29, 0, false, true, cfg), 0);
    // Non-passive configs are untouched.
    assert_eq!(
        clamp_passive_move(29, 1, false, false, SoftConfig::standard(16, 9)),
        1
    );

    // Same race triggered solely by temperature (79 C) while power is Pending.
    let mut soft = SoftCeiling::new(80);
    engage_passive(&mut soft, cfg);
    assert_eq!(
        soft.reading_with(Some(79), false, false, 16, PowerState::Pending, cfg, 2_000),
        SoftDecision::Stepped {
            celsius: 79,
            from: 16,
            to: 1,
        }
    );
    assert_eq!(clamp_passive_move(29, 1, false, false, cfg), 9);
}

#[test]
fn passive_fast_paths_run_unsettled_handle_decode_prefill_and_missing_power() {
    let cfg = passive_cfg_07();

    // Hot decode -> prefill replay at rung 9: 77 C / 91 W -> 78 C / 132 W jumps straight 9 -> 1
    // in a single reading even when `!settled`.
    let mut soft = SoftCeiling::new(80);
    engage_passive(&mut soft, cfg);
    assert_eq!(
        soft.reading_with(Some(74), false, true, 16, pwr(150_000), cfg, 2_000),
        SoftDecision::Stepped {
            celsius: 74,
            from: 16,
            to: 9
        }
    );
    assert_eq!(
        soft.reading_with(Some(77), false, true, 9, pwr(91_000), cfg, 3_000),
        SoftDecision::None
    );
    assert_eq!(
        soft.reading_with(
            Some(78),
            false,
            false,
            9,
            PowerState::Fresh {
                latest_mw: 132_000,
                max2_mw: 132_000,
            },
            cfg,
            4_000
        ),
        SoftDecision::Stepped {
            celsius: 78,
            from: 9,
            to: 1
        }
    );

    // Unsettled fast-path backstops: 78 C regardless of low power -> mid_rung (5),
    // 79 C regardless of low power -> soft_min (1).
    let mut soft = SoftCeiling::new(80);
    engage_passive(&mut soft, cfg);
    assert_eq!(
        soft.reading_with(Some(78), false, false, 16, pwr(91_000), cfg, 2_000),
        SoftDecision::Stepped {
            celsius: 78,
            from: 16,
            to: 5
        }
    );
    assert_eq!(
        soft.reading_with(Some(79), false, false, 5, pwr(80_000), cfg, 3_000),
        SoftDecision::Stepped {
            celsius: 79,
            from: 5,
            to: 1
        }
    );

    // Unavailable power at 76 C fails safe to soft_min (1) when <= soft_start, or power_floor (9)
    // when > soft_start.
    let mut soft = SoftCeiling::new(80);
    engage_passive(&mut soft, cfg);
    assert_eq!(
        soft.reading_with(
            Some(76),
            false,
            false,
            16,
            PowerState::Unavailable,
            cfg,
            2_000
        ),
        SoftDecision::Stepped {
            celsius: 76,
            from: 16,
            to: 1
        }
    );
    let mut soft = SoftCeiling::new(80);
    assert_eq!(
        soft.reading_with(Some(76), false, false, 29, PowerState::Unavailable, cfg, 0),
        SoftDecision::Engaged {
            celsius: 76,
            rung: 9
        }
    );
}

#[test]
fn passive_pending_keeps_temp_rules_active_without_false_76c_drop() {
    let cfg = passive_cfg_07();
    let mut soft = SoftCeiling::new(80);

    // 72 C x2 engage works while Pending.
    assert_eq!(
        soft.reading_with(Some(72), false, false, 29, PowerState::Pending, cfg, 0),
        SoftDecision::None
    );
    assert_eq!(
        soft.reading_with(Some(72), false, false, 29, PowerState::Pending, cfg, 1_000),
        SoftDecision::Engaged {
            celsius: 72,
            rung: 16,
        }
    );

    // Power-gated rules wait while Pending: neither 74 C nor 76 C fires.
    assert_eq!(
        soft.reading_with(Some(74), false, false, 16, PowerState::Pending, cfg, 2_000),
        SoftDecision::None
    );
    assert_eq!(
        soft.reading_with(Some(76), false, false, 16, PowerState::Pending, cfg, 3_000),
        SoftDecision::None
    );
    assert_eq!(soft.ceiling(), Some(16));

    // 75 C rising (75 -> 76 -> 77) steps down by 2 even while Pending.
    assert_eq!(
        soft.reading_with(Some(75), false, true, 16, PowerState::Pending, cfg, 4_000),
        SoftDecision::None
    );
    assert_eq!(
        soft.reading_with(Some(76), false, true, 16, PowerState::Pending, cfg, 5_000),
        SoftDecision::None
    );
    assert_eq!(
        soft.reading_with(Some(77), false, true, 16, PowerState::Pending, cfg, 6_000),
        SoftDecision::Stepped {
            celsius: 77,
            from: 16,
            to: 14,
        }
    );

    // 78 C -> mid_rung (5) and 79 C -> soft_min (1) fire immediately while Pending.
    assert_eq!(
        soft.reading_with(Some(78), false, false, 14, PowerState::Pending, cfg, 7_000),
        SoftDecision::Stepped {
            celsius: 78,
            from: 14,
            to: 5,
        }
    );
    assert_eq!(
        soft.reading_with(Some(79), false, false, 5, PowerState::Pending, cfg, 8_000),
        SoftDecision::Stepped {
            celsius: 79,
            from: 5,
            to: 1,
        }
    );

    // 70 C for 30 s releases even while Pending.
    assert!(run_soft_passive(
        &mut soft,
        9_000,
        &[Some(70); 30],
        1,
        PowerState::Pending,
        cfg
    )
    .is_empty());
    assert_eq!(
        soft.reading_with(Some(70), false, true, 1, PowerState::Pending, cfg, 39_000),
        SoftDecision::Released {
            celsius: 70,
            peak: 79,
            ms: 38_000,
        }
    );
}

#[test]
fn passive_normal_step_down_and_flat_decode_hold() {
    let cfg = passive_cfg_07();
    let mut soft = SoftCeiling::new(80);
    engage_passive(&mut soft, cfg);

    // Normal 75 C / 95 W step-down is paused while `!settled`.
    assert_eq!(
        soft.reading_with(Some(75), false, false, 16, pwr(95_000), cfg, 2_000),
        SoftDecision::None
    );
    assert_eq!(
        soft.reading_with(Some(75), false, false, 16, pwr(95_000), cfg, 3_000),
        SoftDecision::None
    );
    // Two settled readings at 75 C with >= 95 W step down 16 -> 14.
    assert_eq!(
        soft.reading_with(Some(75), false, true, 16, pwr(95_000), cfg, 4_000),
        SoftDecision::None
    );
    assert_eq!(
        soft.reading_with(Some(75), false, true, 16, pwr(95_000), cfg, 5_000),
        SoftDecision::Stepped {
            celsius: 75,
            from: 16,
            to: 14
        }
    );

    // Rising temperature alone (>= 75 C) for 2 settled readings also steps down 14 -> 12.
    assert_eq!(
        soft.reading_with(Some(76), false, true, 14, pwr(91_000), cfg, 6_000),
        SoftDecision::None
    );
    assert_eq!(
        soft.reading_with(Some(77), false, true, 14, pwr(91_000), cfg, 7_000),
        SoftDecision::Stepped {
            celsius: 77,
            from: 14,
            to: 12
        }
    );

    // Flat 77 C / 91 W holds cleanly without stepping down or up.
    for i in 0..15 {
        assert_eq!(
            soft.reading_with(
                Some(77),
                false,
                true,
                12,
                pwr(91_000),
                cfg,
                8_000 + i * 1_000
            ),
            SoftDecision::None
        );
    }
    assert_eq!(soft.ceiling(), Some(12));

    // At rung 1 (soft_min), flat 77 C / 91 W holds rung 1 indefinitely.
    let mut soft = SoftCeiling::new(80);
    engage_passive(&mut soft, cfg);
    assert_eq!(
        soft.reading_with(Some(79), false, true, 16, pwr(110_000), cfg, 2_000),
        SoftDecision::Stepped {
            celsius: 79,
            from: 16,
            to: 1
        }
    );
    for i in 0..20 {
        assert_eq!(
            soft.reading_with(
                Some(77),
                false,
                true,
                1,
                pwr(91_000),
                cfg,
                3_000 + i * 1_000
            ),
            SoftDecision::None
        );
    }
    assert_eq!(soft.ceiling(), Some(1));
}

#[test]
fn passive_step_up_4s_warm_cool_and_rolling_window_reset() {
    let cfg = passive_cfg_07();
    let mut soft = SoftCeiling::new(80);
    engage_passive(&mut soft, cfg);
    assert_eq!(
        soft.reading_with(Some(79), false, true, 16, pwr(110_000), cfg, 2_000),
        SoftDecision::Stepped {
            celsius: 79,
            from: 16,
            to: 1
        }
    );

    // Warm recovery (<= 76 C, mean <= 80 W): 4 s (5 readings) steps +2 (1 -> 3).
    // First reading drops from 79 -> 76 (not rising); Pending / Unavailable block recovery.
    assert_eq!(
        soft.reading_with(Some(76), false, true, 1, PowerState::Pending, cfg, 3_000),
        SoftDecision::None
    );
    assert_eq!(
        soft.reading_with(
            Some(76),
            false,
            true,
            1,
            PowerState::Unavailable,
            cfg,
            3_500
        ),
        SoftDecision::None
    );
    for i in 0..4 {
        assert_eq!(
            soft.reading_with(
                Some(76),
                false,
                true,
                1,
                pwr(72_000),
                cfg,
                4_000 + i * 1_000
            ),
            SoftDecision::None
        );
    }
    assert_eq!(
        soft.reading_with(Some(76), false, true, 1, pwr(72_000), cfg, 8_000),
        SoftDecision::Stepped {
            celsius: 76,
            from: 1,
            to: 3
        }
    );

    // Rising temperature cancels step-up accumulation.
    for i in 0..4 {
        assert_eq!(
            soft.reading_with(
                Some(75),
                false,
                true,
                3,
                pwr(72_000),
                cfg,
                9_000 + i * 1_000
            ),
            SoftDecision::None
        );
    }
    assert_eq!(
        soft.reading_with(Some(76), false, true, 3, pwr(72_000), cfg, 13_000),
        SoftDecision::None
    );

    // Rolling window reset on 94 W (< PASSIVE_STEP_DOWN_MW = 95 W): [94, 94, 94, 94, 72 W] has
    // mean 89.6 W > 80 W, resets to keep only the 72 W sample at t = 18_000, so 4 more 72 W
    // readings step 3 -> 5 (removing the reset would fail at t = 22_000).
    for i in 0..4 {
        assert_eq!(
            soft.reading_with(
                Some(75),
                false,
                true,
                3,
                pwr(94_000),
                cfg,
                14_000 + i * 1_000
            ),
            SoftDecision::None
        );
    }
    assert_eq!(
        soft.reading_with(Some(75), false, true, 3, pwr(72_000), cfg, 18_000),
        SoftDecision::None
    );
    for i in 0..3 {
        assert_eq!(
            soft.reading_with(
                Some(75),
                false,
                true,
                3,
                pwr(72_000),
                cfg,
                19_000 + i * 1_000
            ),
            SoftDecision::None
        );
    }
    assert_eq!(
        soft.reading_with(Some(75), false, true, 3, pwr(72_000), cfg, 22_000),
        SoftDecision::Stepped {
            celsius: 75,
            from: 3,
            to: 5
        }
    );

    // Cool recovery (<= 74 C, mean <= 95 W): steps +4 (5 -> 9 -> 13 -> 16 clamped).
    let mut t = 23_000u64;
    for (from, to) in [(5, 9), (9, 13), (13, 16)] {
        for i in 0..4 {
            assert_eq!(
                soft.reading_with(Some(74), false, true, from, pwr(90_000), cfg, t + i * 1_000),
                SoftDecision::None
            );
        }
        assert_eq!(
            soft.reading_with(Some(74), false, true, from, pwr(90_000), cfg, t + 4_000),
            SoftDecision::Stepped {
                celsius: 74,
                from,
                to
            }
        );
        t += 5_000;
    }
    assert_eq!(soft.ceiling(), Some(16));
}

#[test]
fn passive_step_up_blocks_prefill_spike_ticks() {
    let cfg = passive_cfg_07();

    // Case 1: 75 C, cur = 3, four 70 W ticks then a 119 W spike on tick 5 must not step up
    // and must reset the step-up window.
    let mut soft = SoftCeiling::new(80);
    engage_passive(&mut soft, cfg);
    assert_eq!(
        soft.reading_with(Some(79), false, true, 16, pwr(110_000), cfg, 2_000),
        SoftDecision::Stepped {
            celsius: 79,
            from: 16,
            to: 1,
        }
    );
    for i in 0..4 {
        assert_eq!(
            soft.reading_with(
                Some(76),
                false,
                true,
                1,
                pwr(70_000),
                cfg,
                3_000 + i * 1_000
            ),
            SoftDecision::None
        );
    }
    assert_eq!(
        soft.reading_with(Some(76), false, true, 1, pwr(70_000), cfg, 7_000),
        SoftDecision::Stepped {
            celsius: 76,
            from: 1,
            to: 3,
        }
    );
    for i in 0..4 {
        assert_eq!(
            soft.reading_with(
                Some(75),
                false,
                true,
                3,
                pwr(70_000),
                cfg,
                8_000 + i * 1_000
            ),
            SoftDecision::None
        );
    }
    assert_eq!(
        soft.reading_with(Some(75), false, true, 3, pwr(119_000), cfg, 12_000),
        SoftDecision::None
    );
    assert_eq!(soft.ceiling(), Some(3));
    for i in 0..4 {
        assert_eq!(
            soft.reading_with(
                Some(75),
                false,
                true,
                3,
                pwr(70_000),
                cfg,
                13_000 + i * 1_000
            ),
            SoftDecision::None
        );
    }
    assert_eq!(
        soft.reading_with(Some(75), false, true, 3, pwr(70_000), cfg, 17_000),
        SoftDecision::Stepped {
            celsius: 75,
            from: 3,
            to: 5,
        }
    );

    // Case 2: 74 C, cur = 1, four 72 W ticks then a 180 W prefill spike on tick 5 must not
    // step up (fast_target is Some(9)) and must reset the step-up window.
    let mut soft = SoftCeiling::new(80);
    engage_passive(&mut soft, cfg);
    assert_eq!(
        soft.reading_with(Some(79), false, true, 16, pwr(110_000), cfg, 2_000),
        SoftDecision::Stepped {
            celsius: 79,
            from: 16,
            to: 1,
        }
    );
    for i in 0..4 {
        assert_eq!(
            soft.reading_with(
                Some(74),
                false,
                true,
                1,
                pwr(72_000),
                cfg,
                3_000 + i * 1_000
            ),
            SoftDecision::None
        );
    }
    assert_eq!(
        soft.reading_with(Some(74), false, true, 1, pwr(180_000), cfg, 7_000),
        SoftDecision::None
    );
    assert_eq!(soft.ceiling(), Some(1));
    for i in 0..4 {
        assert_eq!(
            soft.reading_with(
                Some(74),
                false,
                true,
                1,
                pwr(72_000),
                cfg,
                8_000 + i * 1_000
            ),
            SoftDecision::None
        );
    }
    assert_eq!(
        soft.reading_with(Some(74), false, true, 1, pwr(72_000), cfg, 12_000),
        SoftDecision::Stepped {
            celsius: 74,
            from: 1,
            to: 5,
        }
    );
}

#[test]
fn passive_release_at_70c_30s_and_hard_to_soft_preserves_rung_1() {
    let cfg = passive_cfg_07();
    let mut hard = Ceiling::new(80);
    let mut soft = SoftCeiling::new(80);
    engage_passive(&mut soft, cfg);
    assert_eq!(
        soft.reading_with(Some(79), false, true, 16, pwr(110_000), cfg, 2_000),
        SoftDecision::Stepped {
            celsius: 79,
            from: 16,
            to: 1
        }
    );
    assert_eq!(soft.ceiling(), Some(1));

    // Escalate to hard overheat (80 C x 3); soft stays silently armed at rung 1.
    let mut t = 3_000u64;
    for i in 0..3 {
        let hd = hard.reading(Some(80), t);
        let sd = soft.reading_with(Some(80), hard.engaged(), false, 1, pwr(110_000), cfg, t);
        assert_eq!(sd, SoftDecision::None);
        if i == 2 {
            assert_eq!(hd, Decision::Engaged { celsius: 80 });
        }
        t += 1_000;
    }
    assert!(hard.engaged());
    assert_eq!(soft.ceiling(), Some(1));

    // Cool at 75 C for 30 s (31 readings): hard releases, soft stays engaged at rung 1.
    for i in 0..31 {
        let hd = hard.reading(Some(75), t);
        let sd = soft.reading_with(Some(75), hard.engaged(), false, 0, pwr(70_000), cfg, t);
        assert_eq!(sd, SoftDecision::None);
        if i == 30 {
            assert!(matches!(hd, Decision::Released { celsius: 75, .. }));
        }
        t += 1_000;
    }
    assert!(!hard.engaged());
    assert!(soft.engaged());
    assert_eq!(soft.ceiling(), Some(1));

    // 71 C never releases passive soft (independent of the 72 C engage threshold).
    for i in 0..35 {
        assert_eq!(
            soft.reading_with(
                Some(71),
                false,
                true,
                1,
                PowerState::Unavailable,
                cfg,
                t + i * 1_000
            ),
            SoftDecision::None
        );
    }
    t += 35_000;
    // 29 s at 70 C interrupted by u32::MAX (no overflow/panic) restarts the 30 s wait.
    for i in 0..30 {
        assert_eq!(
            soft.reading_with(
                Some(70),
                false,
                true,
                1,
                PowerState::Pending,
                cfg,
                t + i * 1_000
            ),
            SoftDecision::None
        );
    }
    t += 30_000;
    assert_eq!(
        soft.reading_with(
            Some(u32::MAX),
            false,
            true,
            1,
            PowerState::Unavailable,
            cfg,
            t
        ),
        SoftDecision::None
    );
    t += 1_000;
    for i in 0..30 {
        assert_eq!(
            soft.reading_with(
                Some(70),
                false,
                true,
                1,
                PowerState::Pending,
                cfg,
                t + i * 1_000
            ),
            SoftDecision::None
        );
    }
    assert_eq!(
        soft.reading_with(
            Some(70),
            false,
            true,
            1,
            PowerState::Pending,
            cfg,
            t + 30_000
        ),
        SoftDecision::Released {
            celsius: 70,
            peak: 255,
            ms: (t + 30_000) - 1_000,
        }
    );
    assert!(!soft.engaged());
    assert_eq!(soft.ceiling(), None);
}

fn run_soft_passive(
    ceiling: &mut SoftCeiling,
    start: u64,
    readings: &[Option<u32>],
    current_rung: usize,
    power: PowerState,
    cfg: SoftConfig,
) -> Vec<(u64, SoftDecision)> {
    readings
        .iter()
        .enumerate()
        .map(|(index, &reading)| {
            let now = start + 1000 * index as u64;
            (
                now,
                ceiling.reading_with(reading, false, true, current_rung, power, cfg, now),
            )
        })
        .filter(|(_, decision)| *decision != SoftDecision::None)
        .collect()
}
