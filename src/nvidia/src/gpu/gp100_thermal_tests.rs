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
