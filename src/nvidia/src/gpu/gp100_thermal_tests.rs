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
    readings
        .iter()
        .enumerate()
        .map(|(index, &reading)| {
            let now = start + 1000 * index as u64;
            (now, ceiling.reading(reading, hard_engaged, now))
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
    assert!(core::mem::size_of::<SoftCeiling>() <= 64);
}

#[test]
fn soft_three_readings_engage_and_apply_never_raises_lower_ceiling() {
    let mut soft = SoftCeiling::new(80);
    let mut readings = std::vec![Some(74); 5];
    readings.extend([Some(75), Some(76), Some(74), Some(75), Some(75)]);
    assert!(run_soft(&mut soft, 0, &readings, false).is_empty());
    assert!(!soft.engaged());
    assert_eq!(soft.apply(3, 1), 3);
    assert_eq!(
        soft.reading(Some(75), false, 10_000),
        SoftDecision::Engaged { celsius: 75 }
    );
    assert!(soft.engaged());
    assert_eq!(soft.apply(3, 1), 1);
    assert_eq!(soft.apply(1, 1), 1);
    assert_eq!(soft.apply(0, 1), 0);
}

#[test]
fn soft_release_needs_30_s_five_below_soft_threshold_and_handles_u32_max() {
    let mut soft = SoftCeiling::new(80);
    assert_eq!(
        run_soft(&mut soft, 0, &[Some(76); 3], false),
        [(2_000, SoftDecision::Engaged { celsius: 76 })]
    );
    assert!(soft.engaged());
    // 71 C is not 5 C under 75 C: held.
    assert!(run_soft(&mut soft, 3_000, &[Some(71); 60], false).is_empty());
    // Build 29 s of cool-down at 70 C, then reset with 71 C.
    assert!(run_soft(&mut soft, 63_000, &[Some(70); 30], false).is_empty());
    assert_eq!(soft.reading(Some(71), false, 93_000), SoftDecision::None);
    // Build 29 s of cool-down again, then reset with u32::MAX (no overflow/panic).
    assert!(run_soft(&mut soft, 94_000, &[Some(70); 30], false).is_empty());
    assert!(run_soft(&mut soft, 124_000, &[Some(u32::MAX); 35], false).is_empty());
    assert!(soft.engaged());
    // A full 30 s at 70 C now releases at the 31st reading.
    assert!(run_soft(&mut soft, 159_000, &[Some(70); 30], false).is_empty());
    assert_eq!(
        soft.reading(Some(70), false, 189_000),
        SoftDecision::Released {
            celsius: 70,
            peak: 255,
            ms: 187_000,
        }
    );
    assert!(!soft.engaged());
}

#[test]
fn soft_staged_hard_to_soft_recovery_on_overheat_and_sensor_loss() {
    // Jumping straight into hard overheat arms soft silently and holds soft_rung after hard
    // releases at 75 C — and even when already <= 70 C at hard release.
    let mut hard = Ceiling::new(80);
    let mut soft = SoftCeiling::new(80);
    let mut t = 0u64;
    for _ in 0..3 {
        let hard_decision = hard.reading(Some(80), t);
        let soft_decision = soft.reading(Some(80), hard.engaged(), t);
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
    // Cool at 75 C for 30 s: hard releases, soft stays engaged (75 C >= soft threshold).
    for i in 0..31 {
        let hard_decision = hard.reading(Some(75), t);
        let soft_decision = soft.reading(Some(75), hard.engaged(), t);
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
    assert_eq!(soft.apply(3, 1), 1);
    // Drop to 70 C: requires full 30 s (31 readings) before soft releases.
    assert!(run_soft(&mut soft, t, &[Some(70); 30], false).is_empty());
    assert!(soft.engaged());
    assert_eq!(
        soft.reading(Some(70), false, t + 30_000),
        SoftDecision::Released {
            celsius: 70,
            peak: 80,
            ms: (t + 30_000) - 2_000,
        }
    );
    assert!(!soft.engaged());

    // Sensor loss triggers hard immediately, arms soft silently, and holds soft_rung for a full
    // 30 s even when temperature is already <= 70 C when hard releases.
    let mut hard = Ceiling::new(80);
    let mut soft = SoftCeiling::new(80);
    assert_eq!(hard.reading(None, 0), Decision::Lost);
    assert_eq!(soft.reading(None, hard.engaged(), 0), SoftDecision::None);
    assert!(hard.engaged());
    assert!(soft.engaged());
    for i in 0..31 {
        let now = 1_000 + 1_000 * i;
        let hard_decision = hard.reading(Some(69), now);
        let soft_decision = soft.reading(Some(69), hard.engaged(), now);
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
    assert_eq!(soft.apply(3, 1), 1);
    // At 31_000 ms hard released and soft started cool_ms at 31_000 ms; 30 s later it releases.
    assert!(run_soft(&mut soft, 32_000, &[Some(69); 29], false).is_empty());
    assert!(soft.engaged());
    assert_eq!(
        soft.reading(Some(69), false, 61_000),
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
        soft.reading(Some(75), false, 5_000),
        SoftDecision::Engaged { celsius: 75 }
    );
    assert!(soft.engaged());
    // 29 s of cool-down interrupted by None restarts the 30 s release wait.
    assert!(run_soft(&mut soft, 6_000, &[Some(70); 30], false).is_empty());
    assert_eq!(soft.reading(None, false, 36_000), SoftDecision::None);
    assert!(soft.engaged());
    assert!(run_soft(&mut soft, 37_000, &[Some(70); 30], false).is_empty());
    assert!(soft.engaged());
    assert_eq!(
        soft.reading(Some(70), false, 67_000),
        SoftDecision::Released {
            celsius: 70,
            peak: 75,
            ms: 62_000,
        }
    );
    assert!(!soft.engaged());
}

#[test]
fn soft_already_engaged_escalation_to_hard_preserves_start_and_peak() {
    let mut soft = SoftCeiling::new(80);
    // Engage soft at t = 2_000 with peak 75 C.
    assert_eq!(
        run_soft(&mut soft, 0, &[Some(75); 3], false),
        [(2_000, SoftDecision::Engaged { celsius: 75 })]
    );
    assert!(soft.engaged());
    // Build 29 s of cool-down at 70 C (t = 3_000..=32_000).
    assert!(run_soft(&mut soft, 3_000, &[Some(70); 30], false).is_empty());
    // Escalate to hard with Some(81): updates peak, resets cool_ms, preserves engaged_ms.
    assert_eq!(soft.reading(Some(81), true, 33_000), SoftDecision::None);
    assert!(soft.engaged());
    // Hard stays engaged with None: keeps peak 81 C, cool_ms remains reset.
    assert_eq!(soft.reading(None, true, 34_000), SoftDecision::None);
    assert!(soft.engaged());
    // Drop hard: requires a full 30 s (31 readings) before releasing with original start & peak.
    assert!(run_soft(&mut soft, 35_000, &[Some(70); 30], false).is_empty());
    assert!(soft.engaged());
    assert_eq!(
        soft.reading(Some(70), false, 65_000),
        SoftDecision::Released {
            celsius: 70,
            peak: 81,
            ms: 63_000,
        }
    );
    assert!(!soft.engaged());
}

#[test]
fn effective_ceilings_never_turns_soft_step_into_emergency() {
    use crate::gpu::gp100_app_clock::is_safety_reduction;

    let (floor, soft_rung, plan_ceiling) = (0usize, 1usize, 3usize);
    let soft_off = SoftCeiling::new(80);
    let mut soft_on = SoftCeiling::new(80);
    run_soft(&mut soft_on, 0, &[Some(75); 3], false);
    assert!(soft_on.engaged());
    let hard_off = Ceiling::new(80);
    let mut hard_on = Ceiling::new(80);
    run(&mut hard_on, 0, &[Some(80); 3]);
    assert!(hard_on.engaged());

    // Governor runs first when from = 3, gov = Some(2), soft = true, hard = false.
    let (lowered, safety_ceiling) =
        effective_ceilings(2, 2, 3, floor, soft_rung, &soft_on, &hard_off);
    assert_eq!((lowered, safety_ceiling), (2, 2));
    assert!(is_safety_reduction(3, lowered, safety_ceiling));

    // Once at from = 2, soft steps to 1 strictly non-emergency.
    let (lowered, safety_ceiling) =
        effective_ceilings(2, 2, 2, floor, soft_rung, &soft_on, &hard_off);
    assert_eq!((lowered, safety_ceiling), (1, 2));
    assert!(!is_safety_reduction(2, lowered, safety_ceiling));

    // Exhaustive check across every (from, gov_ceiling, soft_engaged, hard_engaged) combination.
    for from in 0..=plan_ceiling {
        for gov_ceiling in [None, Some(0), Some(1), Some(2), Some(3)] {
            let gov_applied = gov_ceiling.map_or(plan_ceiling, |c| plan_ceiling.min(c));
            for soft_engaged in [false, true] {
                for hard_engaged in [false, true] {
                    let soft = if soft_engaged { &soft_on } else { &soft_off };
                    let hard = if hard_engaged { &hard_on } else { &hard_off };
                    let (lowered, safety_ceiling) = effective_ceilings(
                        gov_applied,
                        gov_applied,
                        from,
                        floor,
                        soft_rung,
                        soft,
                        hard,
                    );
                    let (lowered_no_soft, safety_no_soft) = effective_ceilings(
                        gov_applied,
                        gov_applied,
                        from,
                        floor,
                        soft_rung,
                        &soft_off,
                        hard,
                    );
                    assert_eq!(safety_ceiling, safety_no_soft);
                    if lowered < lowered_no_soft {
                        assert!(
                            !is_safety_reduction(from, lowered, safety_ceiling),
                            "soft lowered {lowered_no_soft} -> {lowered} as emergency (from={from}, gov={gov_ceiling:?}, soft={soft_engaged}, hard={hard_engaged}, safety={safety_ceiling})"
                        );
                    }
                }
            }
        }
    }
}
