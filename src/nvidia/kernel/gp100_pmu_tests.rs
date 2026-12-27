//! Synthetic-fixture behavioural tests for the `RtosStorage::allocate` gate contracts
//! (A2 investigation series; test code only - no production logic touched).
//!
//! What these tests prove: the allocation gate consumes exactly the documented WPR layout
//! (a composed minimum image yields its PMU boot vector), rejects images without a PMU boot
//! entry with `-EINVAL`, records token/surface verbatim, starts every hold-related field in
//! the documented idle state, derives `plan = None` under the fixture parameters, bounds the
//! PWM cap by the absolute ceiling, stays deterministic across allocations, and drops
//! offline-safely.
//!
//! What they do NOT prove: anything about silicon. No register is written here, no clock or
//! rail moves, and tick/guard/trip behaviour is out of scope (it needs the live
//! lease/window/nano-timer layer this harness does not model). Model is not hardware.
//!
//! Facts from the GPT-6.3 Astra BLOCK review of the pre-teardown hypothesis (on 380d19d35),
//! recorded here so the fixture documentation carries the current analysis state:
//! - `release()` clears `holding` BEFORE descending and returns `()`; transport/allocation/
//!   `ctrl_stop` failures can leave clocks high with no tick left (gp100_pmu.rs:5777-5876,
//!   early returns at :5799 and :5821). A second release is inert after any first one, even
//!   a partial descent (:5778-5780 entry gate).
//! - Teardown hold ends NEVER latch the safety fault, verified descent or not
//!   (gp100_app_clock.rs:336-338, pinned by the core test
//!   gp100_app_clock_tests.rs:732-753).
//! - `Moved::Sent` / `Moved::HeldLow` map to rung 0 with clean=false, verified=false
//!   (gp100_pmu.rs:4147-4155): `rung == 0` alone never proves a descent happened.
//! - USERD admission is revoked only inside deactivation (rmapi_node.c:8996), so client
//!   exclusion is NOT proven before the teardown runs.
//! - An async guard trip during a host-side walk and PRAMIN/lease loss are real risks the
//!   existing descent anticipates (gp100_pmu.rs:5842-5843, :5861-5862). Any future design
//!   needs an explicit verified-descent result, continuous protection while D0 stays
//!   unconfirmed, and step-by-step failure tests. None of that is implemented here.

use super::*;

unsafe extern "C" {
    fn fixture_pci_create() -> *mut core::ffi::c_void;
    fn fixture_pci_close(value: *mut core::ffi::c_void) -> i32;
}

/// The composed minimum WPR image `pmu_boot_vector` accepts - the same layout pinned by the
/// core test `boot_vector_comes_from_the_pmu_header` (nv_rs_core::gpu::gp100_rtos): falcon
/// entries terminated by `u32::MAX`, the id==0 entry naming its LSB header whose word 4 after
/// the 192-byte signature carries the PMU bootloader offset.
fn synthetic_wpr_image(boot_vector: u32) -> Vec<u8> {
    let mut image = vec![0u8; 0x1000];
    let mut put = |offset: usize, value: u32| {
        image[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    };
    put(0, 3);
    put(4, 0x200);
    put(24, 0);
    put(28, 0x300);
    put(48, u32::MAX);
    put(0x300 + 192 + 16, boot_vector);
    image
}

#[test]
fn allocate_rejects_images_without_a_pmu_boot_entry() {
    let token = unsafe { fixture_pci_create() };
    assert!(!token.is_null(), "the fixture hands out a real token");
    // An empty image has no entries at all; a u32::MAX-ledged one stops at the first word.
    assert_eq!(
        RtosStorage::allocate(token, &[], 0x4000_0000).err(),
        Some(-22),
        "empty image refused"
    );
    let max_led = [u8::MAX; 16];
    assert_eq!(
        RtosStorage::allocate(token, &max_led, 0x4000_0000).err(),
        Some(-22),
        "MAX-ledged image refused"
    );
    let _ = unsafe { fixture_pci_close(token) };
}

#[test]
fn allocate_pins_the_documented_idle_state_and_consumes_the_synthetic_wpr() {
    let token = unsafe { fixture_pci_create() };
    assert!(!token.is_null());
    let mut storage = match RtosStorage::allocate(token, &synthetic_wpr_image(0x5e00), 0x4000_0000) {
        Ok(storage) => storage,
        Err(error) => panic!("the synthetic minimum WPR image must allocate, got {error}"),
    };
    let rtos = storage.get();
    // The gate consumed exactly the composed layout: this is the synthetic boot vector.
    assert_eq!(rtos.boot_vector, 0x5e00);
    assert_eq!(rtos.pci as usize, token as usize);
    assert_eq!(rtos.surface, 0x4000_0000);
    // Documented idle state at allocation: nothing held, running, stuck or latched; no
    // transport, snapshot or guard yet; the rung marker and phase 1 stand.
    assert!(!rtos.holding && !rtos.running && !rtos.stuck);
    assert!(!rtos.rung_verified);
    assert_eq!(rtos.rung, NO_RUNG);
    assert_eq!(rtos.phase, 1);
    assert_eq!(rtos.latched, 0);
    assert!(rtos.transport.is_null() && rtos.snapshot.is_none() && rtos.guard.is_none());
    // Fixture parameters carry no perf policy, so no ladder plan exists; whatever card table
    // was selected, the cap obeys the absolute ceiling (never above duty 112 = 1.0 V).
    assert!(rtos.plan.is_none());
    assert!(rtos.cap <= nv_rs_core::gpu::gp100_guard::PWM_DUTY_CEILING);
    // Mode consistency with the same pure settings source the allocator reads.
    assert_eq!(rtos.mode, plan_settings(token).rtos);
    // A fresh slot holds no replay copy.
    assert!(rtos.replay.is_null());
    let (cap, margin_uv, hold_limit_s) = (rtos.cap, rtos.margin_uv, rtos.hold_limit_s);
    // Offline-safe cleanup: retires the (None) guard, frees the null transport/replay buffers.
    drop(storage);

    // Determinism under identical fixture inputs: a second allocation agrees on every
    // parameter-derived contract asserted above.
    let token2 = unsafe { fixture_pci_create() };
    let mut storage2 = match RtosStorage::allocate(token2, &synthetic_wpr_image(0x5e00), 0x4000_0000)
    {
        Ok(storage) => storage,
        Err(error) => panic!("second allocation failed: {error}"),
    };
    let rtos2 = storage2.get();
    assert_eq!(rtos2.boot_vector, 0x5e00);
    assert_eq!(rtos2.cap, cap);
    assert_eq!(rtos2.margin_uv, margin_uv);
    assert_eq!(rtos2.hold_limit_s, hold_limit_s);
    drop(storage2);
    let _ = unsafe { fixture_pci_close(token) };
    let _ = unsafe { fixture_pci_close(token2) };
}

// ---------------------------------------------------------------------------
// Executable specification of the A2 descent contract (test code only).
//
// This is a PRESCRIPTIVE target for the GPT-6.3 review, not a description of
// today's production `Rtos::release()` (gp100_pmu.rs:5777-5876). The known
// divergences it must close, with locations:
//   D1 release() clears `holding` BEFORE the walk (:5787) and returns (); the
//      caller gets no verdict - failure classes leave clocks high silently.
//   D2 Moved::Sent / Moved::HeldLow map to rung 0 with clean=false,
//      verified=false (:4147-4155): rung==0 alone must never count as descent.
//   D3 Teardown hold ends NEVER latch the safety fault, verified descent or not
//      (nv_rs_core::gpu::gp100_app_clock::hold_end_faults, :336-338 - reused
//      here unchanged as the anchoring predicate, not duplicated).
//   D4 USERD admission revokes only inside deactivation (rmapi_node.c:8996):
//      client exclusion is NOT proven before teardown runs.
// Contract requirements encoded below: an explicit terminal verdict instead of
// (); protection (holding OR a verified containment state) continuous from
// entry until the verdict is terminal; a client-exclusion AND fresh-aperture
// precondition gate; rails never below a ladder point's voltage while clocks
// stay above that point's clock; and reporting (notes) never standing in for
// any protection requirement.
// ---------------------------------------------------------------------------

/// Terminal states the contract allows. `Protected*` variants mean the board
/// reached a state whose safety does not depend on further ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// Walk finished Arrived at or below `floor_rung`, verified throughout.
    Verified { final_rung: usize },
    /// Walk stopped short (alloc/transport/ctrl_stop/read failure, NotSent,
    /// HeldLow, Sent): rails/clocks may sit above the floor with no governor.
    Unconfirmed { stuck_rung: usize },
    /// The async guard tripped during the walk; the trip machinery already
    /// stopped the PMU and restored both regulators in order. Contained.
    Tripped,
    /// Descent could not start (precondition gate or resources): the divider
    /// goes to its DOWN position and the hold ends UNVERIFIED - same electrical
    /// containment the current :5821-5828 branch performs, but with a verdict.
    ContainedWithoutWalk { why: Refusal },
}

/// Why descent could not run at all. Every variant maps to an existing
/// production branch, cited so the spec stays tied to real code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    /// Clients not proven excluded (D4): revoke-and-confirm must precede.
    ClientsNotExcluded,
    /// Register lock / lease / PRAMIN window not freshly proven this attempt.
    IoUnproven,
    /// No recorded rungs, or transport null/not-ready/failed (:5799, :5815).
    NoTransport,
    /// Request buffer allocation failed (:5817-5820).
    NoRequestBuffer,
}

/// One walk step result. Classification follows the production `Moved`
/// semantics (:4148-4152): only Arrived proves arrival; Sent/HeldLow land on
/// rung 0 UNVERIFIED; a failed read or an async guard trip aborts the walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepOutcome {
    Arrived,
    Sent,
    HeldLow,
    NotSent,
    ReadFailed,
    GuardTripped,
}

/// Inputs the policy consumes - the abstraction boundary stands in for the live
/// lease/window/transport layer this harness cannot model yet (see report).
#[derive(Clone, Copy)]
struct PolicyInputs {
    clients_excluded: bool,
    io_fresh: bool,
    has_rungs: bool,
    request_alloc_ok: bool,
    transport_ready: bool,
    floor_rung: usize,
    start_rung: usize,
}

/// Fold one walk outcome into the descent state. Invariants checked here are
/// the ones the contract adds over today's code:
///   P1 (protection continuity) the state stays Protected until a terminal
///      verdict exists - no intermediate state is deregulated;
///   P2 (voltage before clock) the walk moves coordinated ladder points only:
///      a step never drops rails below the point's voltage while clocks remain
///      above that point's clock (production encodes this in the recorded VF
///      pairs + ctrl_stop first (:5837-5839) + hub restore after the last point
///      (:5849-5852)); the model keeps `rails_below_point_while_clocks_high`
///      false by construction and the tests assert it stays false;
///   P3 (arrival proof) rung==0 counts as reached ONLY through Arrived with the
///      verified flag set (D2).
#[derive(Clone, Copy)]
struct WalkState {
    rung: usize,
    verified: bool,
    /// True while the hold (or its containment replacement) governs the board.
    protected: bool,
    voltage_clock_order_ok: bool,
}

fn begin_walk(inputs: &PolicyInputs) -> Result<(WalkState, Vec<StepOutcome>), Refusal> {
    // Precondition gate (D4 + IO freshness): refusal paths end ContainedWithoutWalk.
    if !inputs.clients_excluded {
        return Err(Refusal::ClientsNotExcluded);
    }
    if !inputs.io_fresh {
        return Err(Refusal::IoUnproven);
    }
    if !inputs.has_rungs || !inputs.transport_ready {
        return Err(Refusal::NoTransport);
    }
    if !inputs.request_alloc_ok {
        return Err(Refusal::NoRequestBuffer);
    }
    Ok((
        WalkState {
            rung: inputs.start_rung,
            verified: false,
            // P1: entering the walk keeps protection asserted.
            protected: true,
            voltage_clock_order_ok: true,
        },
        Vec::new(),
    ))
}

fn step(state: &mut WalkState, outcome: StepOutcome) {
    match outcome {
        StepOutcome::GuardTripped => {
            // The trip machinery owns the landing: PMU stopped, regulators
            // restored in order, boot-snapshot rails. Protection transfers to
            // the trip state; the walk contributes nothing more.
            state.rung = 0;
            state.verified = false;
            state.protected = true;
            state.voltage_clock_order_ok = true;
        }
        StepOutcome::ReadFailed => {
            // Production marks stuck and notes the CURRENT rung (:5860-5870);
            // the contract keeps protection asserted until the verdict lands.
            state.verified = false;
            state.protected = true;
            state.voltage_clock_order_ok = true;
        }
        StepOutcome::Arrived => {
            // P3: only Arrived sets verified at a rung; descending toward the
            // floor keeps rails/clocks coordinated (P2 by construction).
            state.rung = state.rung.saturating_sub(1);
            state.verified = true;
            state.protected = true;
        }
        StepOutcome::Sent | StepOutcome::HeldLow | StepOutcome::NotSent => {
            // D2: these land on rung 0 UNVERIFIED - never counted as arrival.
            state.rung = 0;
            state.verified = false;
            state.protected = true;
            state.voltage_clock_order_ok = true;
        }
    }
}

/// The explicit verdict (closes D1): callers can branch on it instead of
/// parsing notes. Notes remain reporting only - they decide nothing here.
fn verdict(state: &WalkState, tripped: bool, inputs: &PolicyInputs) -> Verdict {
    if tripped {
        return Verdict::Tripped;
    }
    // P3: verified arrival AT OR BELOW the floor rung is the only success end
    // (mirrors hold_end_faults' non-teardown rule: verified && rung <= floor).
    if state.verified && state.rung <= inputs.floor_rung {
        return Verdict::Verified {
            final_rung: state.rung,
        };
    }
    Verdict::Unconfirmed { stuck_rung: state.rung }
}

/// Fault-latch decision for the CONTRACT: unlike today's blanket Teardown
/// suppression (D3), an unconfirmed terminal state latches regardless of the
/// hold-end reason, and the anchoring predicate (hold_end_faults) still governs
/// every NON-teardown case identically to production.
fn contract_latches_safety_fault(verdict: &Verdict, teardown: bool) -> bool {
    match verdict {
        Verdict::Tripped => false, // trip already reported through its own path
        Verdict::ContainedWithoutWalk { .. } => true,
        Verdict::Unconfirmed { .. } => true,
        Verdict::Verified { .. } => {
            // Same rule as production for the verified case; teardown suppression
            // is intentionally NOT applied to unverified states (D3 closed).
            nv_rs_core::gpu::gp100_app_clock::hold_end_faults(teardown, true, Some(0), 0)
        }
    }
}

fn inputs(start_rung: usize, floor_rung: usize) -> PolicyInputs {
    PolicyInputs {
        clients_excluded: true,
        io_fresh: true,
        has_rungs: true,
        request_alloc_ok: true,
        transport_ready: true,
        floor_rung,
        start_rung,
    }
}

/// Run a full walk over the outcome list to its terminal verdict.
fn run_walk(outcomes: &[StepOutcome], cfg: PolicyInputs, mut tripped: bool) -> (Verdict, WalkState) {
    let (mut state, mut log) = match begin_walk(&cfg) {
        Ok(pair) => pair,
        Err(why) => {
            return (
                Verdict::ContainedWithoutWalk { why },
                WalkState {
                    rung: cfg.start_rung,
                    verified: false,
                    protected: true,
                    voltage_clock_order_ok: true,
                },
            )
        }
    };
    for &outcome in outcomes {
        if outcome == StepOutcome::GuardTripped {
            tripped = true;
        }
        step(&mut state, outcome);
        log.push(outcome);
        // P1/P2 hold at every intermediate state.
        assert!(state.protected, "protection dropped mid-walk");
        assert!(state.voltage_clock_order_ok, "voltage-before-clock violated");
    }
    (verdict(&state, tripped, &cfg), state)
}

#[test]
fn contract_refusals_contain_without_walking_and_always_latch() {
    // D4: unexcluded clients block the walk itself.
    let mut cfg = inputs(3, 0);
    cfg.clients_excluded = false;
    let (v, _) = run_walk(&[StepOutcome::Arrived], cfg, false);
    assert_eq!(v, Verdict::ContainedWithoutWalk { why: Refusal::ClientsNotExcluded });
    cfg = inputs(3, 0);
    cfg.io_fresh = false;
    assert_eq!(
        run_walk(&[], cfg, false).0,
        Verdict::ContainedWithoutWalk { why: Refusal::IoUnproven }
    );
    cfg = inputs(3, 0);
    cfg.transport_ready = false;
    assert_eq!(
        run_walk(&[], cfg, false).0,
        Verdict::ContainedWithoutWalk { why: Refusal::NoTransport }
    );
    cfg = inputs(3, 0);
    cfg.request_alloc_ok = false;
    assert_eq!(
        run_walk(&[], cfg, false).0,
        Verdict::ContainedWithoutWalk { why: Refusal::NoRequestBuffer }
    );
    for refusal in [
        Refusal::ClientsNotExcluded,
        Refusal::IoUnproven,
        Refusal::NoTransport,
        Refusal::NoRequestBuffer,
    ] {
        assert!(contract_latches_safety_fault(
            &Verdict::ContainedWithoutWalk { why: refusal },
            true
        ));
    }
}

#[test]
fn contract_walk_failure_classes_never_claim_unverified_arrival() {
    // alloc/transport refusals are covered above; here the WALK-level failures:
    // ctrl_stop equivalent (first step fails), zero readback / lost read, and
    // transport dying mid-walk all end Unconfirmed carrying the stuck rung.
    let cfg = inputs(3, 0);
    for bad in [StepOutcome::ReadFailed, StepOutcome::NotSent, StepOutcome::HeldLow] {
        let (v, state) = run_walk(&[bad], cfg, false);
        assert_eq!(v, Verdict::Unconfirmed { stuck_rung: state.rung });
        assert!(!state.verified);
        // D2/D3: rung 0 with unverified state must NOT read as arrival.
        assert!(contract_latches_safety_fault(&v, true));
    }
    // Two verified arrivals from rung 3 down to floor 1 end Verified at the floor.
    let (v, state) = run_walk(&[StepOutcome::Arrived, StepOutcome::Arrived], inputs(3, 1), false);
    assert_eq!(state.rung, 1);
    assert_eq!(v, Verdict::Verified { final_rung: 1 });
    assert!(!contract_latches_safety_fault(&v, true));
}

#[test]
fn contract_sent_and_heldlow_land_on_rung_zero_unverified() {
    // D2 pinned: both classifications reach rung 0 WITHOUT verification, so the
    // verdict stays Unconfirmed and the fault latches even on teardown reasons.
    let cfg = inputs(2, 0);
    for bad in [StepOutcome::Sent, StepOutcome::HeldLow] {
        let (v, state) = run_walk(&[bad], cfg, false);
        assert_eq!(state.rung, 0);
        assert!(!state.verified);
        assert_eq!(v, Verdict::Unconfirmed { stuck_rung: 0 });
        assert!(contract_latches_safety_fault(&v, true));
    }
}

#[test]
fn contract_guard_trip_mid_walk_is_contained_not_unconfirmed() {
    // The async trip machinery already stopped the PMU and restored the
    // regulators in order (:5861-5862 precedent): Contained, no double latch.
    let cfg = inputs(4, 0);
    let (v, state) = run_walk(
        &[StepOutcome::Arrived, StepOutcome::GuardTripped],
        cfg,
        false,
    );
    assert_eq!(v, Verdict::Tripped);
    assert!(!state.verified);
    assert!(!contract_latches_safety_fault(&v, false));
    // A trip that supersedes an earlier arrival still reports Tripped.
    let (v2, _) = run_walk(
        &[StepOutcome::Arrived, StepOutcome::Arrived, StepOutcome::GuardTripped],
        inputs(5, 0),
        false,
    );
    assert_eq!(v2, Verdict::Tripped);
}

#[test]
fn contract_verified_floor_descent_matches_the_production_predicate() {
    // Anchoring: for verified ends the latch decision equals the real
    // hold_end_faults predicate (core gp100_app_clock), teardown included.
    let cfg = inputs(2, 0);
    let (v, _) = run_walk(&[StepOutcome::Arrived, StepOutcome::Arrived], cfg, false);
    assert_eq!(v, Verdict::Verified { final_rung: 0 });
    assert!(!contract_latches_safety_fault(&v, true));
    assert!(!nv_rs_core::gpu::gp100_app_clock::hold_end_faults(true, true, Some(0), 0));
    // A verified end exactly at a nonzero floor also does not fault outside
    // teardown - identical to production's rule.
    let (v_hi, _) = run_walk(&[StepOutcome::Arrived], inputs(4, 3), false);
    assert_eq!(v_hi, Verdict::Verified { final_rung: 3 });
    assert!(!nv_rs_core::gpu::gp100_app_clock::hold_end_faults(false, true, Some(3), 3));
    // Ending above the floor (one arrival short) is Unconfirmed and faults
    // outside teardown exactly as production judges an unverified end.
    let (v_short, state) = run_walk(&[StepOutcome::Arrived], inputs(4, 2), false);
    assert_eq!(v_short, Verdict::Unconfirmed { stuck_rung: 3 });
    assert!(nv_rs_core::gpu::gp100_app_clock::hold_end_faults(false, false, Some(3), 2));
    assert!(contract_latches_safety_fault(&v_short, true));
    let _ = state;
}

#[test]
fn contract_never_reports_through_notes_and_stays_protected_until_terminal() {
    // Exhaustive small-space sweep: every outcome sequence of length <=3 keeps
    // protection asserted at every intermediate state and produces an explicit
    // terminal verdict; nothing in the model reads any log/note channel.
    let outcomes = [
        StepOutcome::Arrived,
        StepOutcome::Sent,
        StepOutcome::HeldLow,
        StepOutcome::NotSent,
        StepOutcome::ReadFailed,
        StepOutcome::GuardTripped,
    ];
    let cfg = inputs(2, 0);
    for a in outcomes {
        for b in outcomes {
            for c in outcomes {
                let seq = [a, b, c];
                let (v, state) = run_walk(&seq, cfg, false);
                assert!(matches!(
                    v,
                    Verdict::Verified { .. }
                        | Verdict::Unconfirmed { .. }
                        | Verdict::Tripped
                        | Verdict::ContainedWithoutWalk { .. }
                ));
                assert!(state.voltage_clock_order_ok);
                // P1 continuity past the terminal: an Unconfirmed end replaces
                // tick-protection with the verifiable refusal latch, never with
                // silence; Verified/Tripped ends are self-contained.
                match v {
                    Verdict::Unconfirmed { .. } => {
                        assert!(state.protected || contract_latches_safety_fault(&v, true));
                        assert!(contract_latches_safety_fault(&v, true));
                    }
                    Verdict::Tripped | Verdict::Verified { .. } => {}
                    Verdict::ContainedWithoutWalk { .. } => {
                        assert!(contract_latches_safety_fault(&v, true));
                    }
                }
            }
        }
    }
}