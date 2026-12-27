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

/// CHARACTERIZATION of audited defect F1 (gp100_pmu.rs:1826-1832) against REAL
/// production code over emulated IO - NOT an endorsement of the behaviour and NOT
/// a regression expectation: `retire_reset_and_restore` retires the guard, runs
/// the real `reset_pmu`, and when the reset FAILS it keeps `running` set, still
/// reaches the best-effort rail step (a documented no-op while the boot snapshot
/// is unset on a freshly allocated Rtos), and records nothing about the failure.
/// Phase 1 is the control positive proving the assertions pin the failure branch
/// specifically; phase 2 injects the fault through the register fixture (every
/// PMC_ENABLE read fails) so the real error path runs. Any future fix MUST update
/// phase 2 BY DESIGN - the comments carry the defect reference so the evidence
/// cannot drift into silence. Nothing here touches hardware: every read/write
/// lands in the dma-mock emulation. Clock/rail safety questions remain explicitly
/// unproven offline; latch/gating is never thermal protection.
#[test]
fn retire_reset_failed_injection_characterization() {
    use super::super::{reset_pmu};
    unsafe extern "C" {
        fn fixture_pci_create() -> *mut core::ffi::c_void;
        fn fixture_pci_close(value: *mut core::ffi::c_void) -> i32;
        fn fixture_mmio_enable();
        fn fixture_mmio_disable();
        fn fixture_mmio_set(offset: u64, value: u32);
        fn fixture_mmio_fail_read(offset: u64);
        fn fixture_mmio_writes() -> u64;
    }
    unsafe extern "C" fn noop_destroy(_: *mut c_void) {}
    unsafe extern "C" fn noop_retry(_: *mut c_void) {}
    unsafe extern "C" fn ok_lock(_: *mut c_void) -> i32 {
        0
    }
    unsafe extern "C" fn noop_unlock(_: *mut c_void) {}

    let token = unsafe { fixture_pci_create() };
    assert!(!token.is_null());
    unsafe {
        fixture_mmio_disable();
        fixture_mmio_enable();
        fixture_mmio_set(0x200, 0x0000_2100);
    }
    let info = crate::gpu::ProbeInfo {
        vendor: 0x10de,
        device: 0x1c20,
        subvendor: 0x10de,
        subdevice: 0x1c20,
        boot0: 0x1360_00a1,
        boot1: 0,
        boot42: 0x1360_0000,
    };
    let mut storage = core::mem::MaybeUninit::uninit();
    let gpu = storage.as_mut_ptr();
    // SAFETY: serialized kernel-unit process; `gpu` stays live until release below.
    let prepared = unsafe {
        crate::gpu::nv_rs_gpu_prepare_owned(
            token,
            &info,
            gpu,
            token,
            Some(noop_destroy),
            Some(noop_retry),
            Some(ok_lock),
            Some(noop_unlock),
        )
    };
    assert_eq!(prepared, 0, "prepare_owned must accept the fixture token");
    assert_eq!(unsafe { crate::gpu::nv_rs_gpu_set_probe_identity(gpu, 0, 1, 0, 0, 0) }, 0);
    // SAFETY: `gpu` was initialized by prepare_owned above.
    let lease = unsafe { crate::gpu::GpuLease::acquire_pinned(gpu) }.expect("acquire test GPU lease");
    // SAFETY: as above; this serialized process owns the storage.
    let mut guard = unsafe { lease.lock_register_io() }.expect("lock_register_io");

    let mut rtos_storage = match RtosStorage::allocate(
        token,
        &synthetic_wpr_image(0x5e00),
        0x4000_0000,
    ) {
        Ok(storage) => storage,
        Err(error) => panic!("allocation failed: {error}"),
    };

    // Phase 1 - control positive: no injection, the real reset succeeds.
    let writes_before = unsafe { fixture_mmio_writes() };
    {
        let rtos = rtos_storage.get();
        rtos.running = true; // pre-set: the assertion must have teeth
        // SAFETY: production private method of Rtos; disjoint borrows owned here.
        rtos.retire_reset_and_restore(&mut guard);
        assert!(!rtos.running, "control: a successful real reset clears running");
    }
    assert!(
        unsafe { fixture_mmio_writes() } > writes_before,
        "control: the real reset sequence wrote emulated registers"
    );

    // Phase 2 - injection (defect F1 characterization): every PMC_ENABLE read
    // fails, so the REAL reset_pmu propagates its error; retire_reset_and_restore
    // keeps running=true and logs nothing about the failure.
    unsafe { fixture_mmio_fail_read(0x200) };
    assert!(
        guard.read(0x200).is_err(),
        "the injection must actually fail reads"
    );
    let rt_inj = reset_pmu(&mut guard);
    assert!(rt_inj.is_err(), "the injected fault must reach the real reset_pmu");
    {
        let rtos = rtos_storage.get();
        rtos.running = true;
        // SAFETY: production private method of Rtos; disjoint borrows owned here.
        rtos.retire_reset_and_restore(&mut guard);
        assert!(
            rtos.running,
            "CHARACTERIZATION defect F1: the failed real reset leaves running set \
             and silent - a future fix must change this assertion by design"
        );
    }

    // Phase 3 - record the rail restoration itself. Synthesize the arm-time window
    // and PWM snapshot (the same internally consistent values the core Window tests
    // use: Pwm([0xa0,0x50,0xa0,0x3b]), cap 62, driven lines decoding to code 85,
    // floor 82), seed the emulated registers so every watched word matches the
    // snapshot EXCEPT the channel-0 period (deliberately wrong at 0xb0, to prove the
    // restore write lands), keep the reset failure armed, and run the REAL
    // retire_reset_and_restore once more. CHARACTERIZATION only: the production code
    // restores rails AFTER a failed reset - existing behaviour, explicitly NOT
    // desirable and NOT silicon proof; every register lives in the dma-mock
    // emulation, no hardware is touched.
    {
        let rtos = rtos_storage.get();
        let mut synthetic_window = Window::default();
        synthetic_window
            .rails(
                &Pwm([0xa0, 0x50, 0xa0, 0x3b]),
                62,
                &[0x7000, 0x2000, 0x7000, 0x2000, 0x7000, 0x2000, 0x7000],
                82,
            )
            .expect("synthetic window values must be internally consistent");
        rtos.window = synthetic_window;
        rtos.snapshot = Some(Pwm([0xa0, 0x50, 0xa0, 0x3b]));
        rtos.running = true;
    }
    // Seed the emulated registers: PWM words per the snapshot (channel-0 period
    // deliberately wrong), VID lines per the snapshot pattern. Offsets mirror the
    // core gp100_guard test board (PWM register list + pub VID_LINES).
    unsafe {
        fixture_mmio_set(0x20340, 0xb0); // WRONG on purpose: restore must overwrite
        fixture_mmio_set(0x20344, 0x50);
        fixture_mmio_set(0x20348, 0xa0);
        fixture_mmio_set(0x2034c, 0x3b);
        for (index, &register) in nv_rs_core::gpu::gp100_guard::VID_LINES.iter().enumerate() {
            let value = [0x7000u32, 0x2000, 0x7000, 0x2000, 0x7000, 0x2000, 0x7000][index];
            fixture_mmio_set(u64::from(register), value);
        }
    }
    let writes_before_phase3 = unsafe { fixture_mmio_writes() };
    {
        let rtos = rtos_storage.get();
        // SAFETY: production private method of Rtos; disjoint borrows owned here.
        rtos.retire_reset_and_restore(&mut guard);
        assert!(
            rtos.running,
            "CHARACTERIZATION defect F1 (again): failed reset still leaves running set"
        );
    }
    assert!(
        unsafe { fixture_mmio_writes() } >= writes_before_phase3 + 4,
        "the rail restore wrote the PWM words after the FAILED reset"
    );
    let restored_period = guard.read(0x20340).expect("readback emulated");
    assert_eq!(
        restored_period, 0xa0,
        "CHARACTERIZATION: the snapshot period word was written over the seeded wrong \
         value despite the failed reset (emulated evidence of the rail-restore write)"
    );


    drop(rtos_storage);
    drop(guard);
    drop(lease);
    // SAFETY: releases the prepared storage after the lease, then the fixtures.
    unsafe {
        crate::gpu::nv_rs_gpu_release_driver(gpu);
        fixture_mmio_disable();
        let _ = fixture_pci_close(token);
    }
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

/// Plumbing probe for the live-harness effort: prove (or disprove) that a real
/// `LockedGpuRegisters` can be acquired over a fixture token and route production
/// register access into the dma-mock emulation - the coupling every IO-touching
/// Rtos primitive needs. Deliberately tiny so a failure here pinpoints the seam.
#[test]
fn lease_guard_reaches_the_emulated_registers() {
    use crate::gpu::{
        GpuLease, ProbeInfo, nv_rs_gpu_prepare_owned, nv_rs_gpu_release_driver,
        nv_rs_gpu_set_probe_identity,
    };
    unsafe extern "C" {
        fn fixture_mmio_enable();
        fn fixture_mmio_disable();
        fn fixture_mmio_set(offset: u64, value: u32);
        fn fixture_mmio_fail_read(offset: u64);
    }
    unsafe extern "C" fn noop_destroy(_: *mut c_void) {}
    unsafe extern "C" fn noop_retry(_: *mut c_void) {}
    unsafe extern "C" fn ok_lock(_: *mut c_void) -> i32 {
        0
    }
    unsafe extern "C" fn noop_unlock(_: *mut c_void) {}

    let token = unsafe { fixture_pci_create() };
    assert!(!token.is_null());
    unsafe {
        fixture_mmio_enable();
        fixture_mmio_set(0x200, 0x0000_2100); // PMC_ENABLE-ish word we can read back
    }
    let info = ProbeInfo {
        vendor: 0x10de,
        device: 0x1c20,
        subvendor: 0x10de,
        subdevice: 0x1c20,
        boot0: 0x1360_00a1,
        boot1: 0,
        boot42: 0x1360_0000,
    };
    let mut storage = core::mem::MaybeUninit::uninit();
    let gpu = storage.as_mut_ptr();
    // SAFETY: serialized single-threaded kernel-unit process; `gpu` stays live until
    // `nv_rs_gpu_release_driver` below and `token` outlives it.
    let prepared = unsafe {
        nv_rs_gpu_prepare_owned(
            token,
            &info,
            gpu,
            token,
            Some(noop_destroy),
            Some(noop_retry),
            Some(ok_lock),
            Some(noop_unlock),
        )
    };
    assert_eq!(prepared, 0, "prepare_owned must accept the fixture token");
    assert_eq!(unsafe { nv_rs_gpu_set_probe_identity(gpu, 0, 1, 0, 0, 0) }, 0);
    // SAFETY: `gpu` was initialized by prepare_owned above.
    let lease = unsafe { GpuLease::acquire_pinned(gpu) }.expect("acquire test GPU lease");
    // SAFETY: `gpu` was initialized by prepare_owned above and stays live until
    // `nv_rs_gpu_release_driver`; this single-threaded fixture process owns it.
    let mut guard = unsafe { lease.lock_register_io() }.expect("lock_register_io");
    let word = guard.read(0x200).expect("emulated read routes to the fixture");
    assert_eq!(word, 0x0000_2100, "the guard sees the injected register value");
    drop(guard);
    drop(lease);
    // SAFETY: releases the test-prepared KernelGpu after dropping the lease.
    unsafe {
        nv_rs_gpu_release_driver(gpu);
        fixture_mmio_disable();
        fixture_pci_close(token);
    }
}

/// (gp100_pmu.rs:5519-5530), the documented zero-register-I/O floor for ending a
/// hold. Fault injection here is state-level - fields of the allocated Rtos -
/// which is exactly what this primitive consumes (no Aperture, no transport, no
/// guard involved on its paths). What it proves, precisely: calling it while NOT
/// holding is a no-op; an injected active hold clears `holding` AND a pre-set
/// `ctrl_on`, and latches the safety fault through the existing
/// latch_safety_fault path. What it does NOT prove: guard retirement or watch
/// buffer cleanup doing anything meaningful (a fresh allocation leaves both empty,
/// so their paths run over null/empty state), any register IO (the primitive
/// performs none by contract), and nothing about rails, clocks or temperature.
/// Latch/gating is never characterized as thermal protection.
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
    // ctrl_on is PRE-SET so its clearing assertion has teeth instead of passing on
    // a default-false field; guard/buffer cleanup is deliberately not asserted (a
    // fresh allocation leaves them empty - see the doc above). rung_mhz bounds its
    // lookup (:4218-4224), so a rung with no fixture ladder table resolves to
    // 0 MHz safely.
    rtos.holding = true;
    rtos.ctrl_on = true;
    rtos.rung = 3;
    rtos.abort_hold_no_io();
    assert!(!rtos.holding, "the hold ends");
    assert!(!rtos.ctrl_on, "controllers-off flag cleared by the ending");
    assert!(rtos.safety_fault, "finish_aborted_hold latches the safety fault");
    drop(storage);
    let _ = unsafe { fixture_pci_close(token) };
}