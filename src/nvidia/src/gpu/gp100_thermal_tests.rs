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
    // soft states (off, 16, 9), and hard states (off, on).
    for from in 0..=plan_ceiling {
        for gov_ceiling in core::iter::once(None).chain((0..=plan_ceiling).map(Some)) {
            let gov_applied = gov_ceiling.map_or(plan_ceiling, |c| plan_ceiling.min(c));
            for soft in [&soft_off, &soft_16, &soft_9] {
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
