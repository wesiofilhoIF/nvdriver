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

/// A real production call, not a model: `Rtos::abort_hold_no_io`
/// (gp100_pmu.rs:5519-5530), the documented zero-register-I/O floor for ending a
/// hold. Fault injection here is state-level - fields of the allocated Rtos -
/// which is exactly what this primitive consumes (no Aperture, no transport, no
/// guard involved on its paths). What it proves: calling it while NOT holding is
/// a verified no-op, and an injected active hold ends cleanly in software only
/// (holding/ctrl_on cleared, safety fault latched through the existing
/// latch_safety_fault path). It proves NOTHING about rails, clocks or
/// temperature - those paths need register IO and firmware this harness does not
/// model, and latch/gating is never thermal protection.
#[test]
fn abort_hold_no_io_ends_an_injected_hold_in_software_only() {
    let token = unsafe { fixture_pci_create() };
    assert!(!token.is_null());
    let mut storage = match RtosStorage::allocate(token, &synthetic_wpr_image(0x5e00), 0x4000_0000) {
        Ok(storage) => storage,
        Err(error) => panic!("allocation failed: {error}"),
    };
    let rtos = storage.get();
    // Freshly allocated: not holding, no fault. The entry gate returns without effect.
    assert!(!rtos.holding && !rtos.safety_fault);
    rtos.abort_hold_no_io();
    assert!(!rtos.holding && !rtos.safety_fault);
    // Injected active hold (state-level injection): the software-only ending runs.
    // rung_mhz bounds its lookup (:4218-4224), so a rung with no fixture ladder
    // table resolves to 0 MHz safely.
    rtos.holding = true;
    rtos.rung = 3;
    rtos.abort_hold_no_io();
    assert!(!rtos.holding && !rtos.ctrl_on);
    assert!(rtos.safety_fault, "finish_aborted_hold latches the safety fault");
    drop(storage);
    let _ = unsafe { fixture_pci_close(token) };
}