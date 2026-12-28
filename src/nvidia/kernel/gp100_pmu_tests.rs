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
    fn fixture_mmio_enable();
    fn fixture_mmio_disable();
    fn fixture_mmio_set(offset: u64, value: u32);
    fn fixture_mmio_get(offset: u64) -> u32;
    fn fixture_mmio_fail_read(offset: u64);
    fn fixture_mmio_after_reads(offset: u64, reads: u32, value: u32);
    fn fixture_mmio_halt_on_write(offset: u64, mask: u32);
    fn fixture_mmio_writes() -> u32;
    fn fixture_nano_virtual(on: bool);
    fn fixture_nano_fire_last() -> i32;
    fn fixture_nano_armed_last() -> i32;
    fn fixture_irq_regs(
        model: Option<unsafe extern "C" fn(*mut c_void, u64, *mut u32, bool) -> i32>,
    );
}

unsafe extern "C" fn noop_destroy(_: *mut c_void) {}
unsafe extern "C" fn noop_retry(_: *mut c_void) {}
unsafe extern "C" fn ok_lock(_: *mut c_void) -> i32 {
    0
}
unsafe extern "C" fn noop_unlock(_: *mut c_void) {}

/// Fail-closed REGRESSION suite for the F1 area against REAL production code over
/// emulated IO - never hardware; every read/write lands in the dma-mock emulation.
/// Phase order matters: the failure-injection knob is persistent once armed, so all
/// success phases run first. Post-fix expectations (GPT-6.2 audit round): an
/// UNCONFIRMED reset must NOT write rails (a seeded wrong period word survives),
/// must latch the safety fault (reason 8), and must preserve `running`; a CONFIRMED
/// reset still restores rails. On the pre-fix baseline these behaviours are inverted
/// (rails written after failed reset, silently) - the baseline pair was demonstrated
/// separately with the previous characterization test, which asserted the bug as it
/// stood. Nothing here claims thermal protection: skipping a write, latching, and
/// notes are reporting/containment-of-change only. Clock-compatibility evidence
/// before ANY restore remains a separate open blocker.
#[test]
fn retire_reset_fail_closed_regression() {
    // SAFETY: serialized kernel-unit process; token is released before returning.
    let token = unsafe { fixture_pci_create() };
    assert!(!token.is_null());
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

    // Synthetic arm-time window + PWM snapshot on the real object (core-tested
    // consistent values: Pwm([0xa0,0x50,0xa0,0x3b]), cap 62, driven lines decoding
    // to code 85, floor 82). Seeding helper: everything matches the snapshot except
    // the channel-0 period, which callers set deliberately.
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
    }
    // Every watched PWM word and VID line seeded WRONG (period/duty values deviating
    // from the snapshot; VID OUT bits inverted so decoded code and pins differ), so a
    // successful restore must visibly rewrite ALL of them and a failed reset must
    // leave ALL of them untouched. fault_word_index injects a PRI fault marker on one
    // VID register for phase 2.
    let wrong_pwm = [0xc0u32, 0x60, 0xc0, 0x4b];
    // Unique per-register seeds far outside any line-value class: gp100_guard::restore
    // applies masked merges ((old & !mask) | (value & mask)), so exact-snapshot
    // equality cannot be asserted against arbitrary seeds - instead every watched VID
    // register must end DIFFERENT from its unique seed, proving the write landed
    // whatever the per-register mask layout.
    let seeded_vid = [
        0x4000_0000u32,
        0x4000_0111,
        0x4000_0222,
        0x4000_0333,
        0x4000_0444,
        0x4000_0555,
        0x4000_0666,
    ];
    let seed = |fault_word_index: Option<usize>| {
        unsafe {
            fixture_mmio_disable();
            fixture_mmio_enable();
            fixture_mmio_set(0x20340, wrong_pwm[0]);
            fixture_mmio_set(0x20344, wrong_pwm[1]);
            fixture_mmio_set(0x20348, wrong_pwm[2]);
            fixture_mmio_set(0x2034c, wrong_pwm[3]);
            for (index, &register) in nv_rs_core::gpu::gp100_guard::VID_LINES.iter().enumerate() {
                let value = match fault_word_index {
                    Some(faulty) if faulty == index => 0xbad0_0000,
                    _ => seeded_vid[index],
                };
                fixture_mmio_set(u64::from(register), value);
            }
        }
    };

    // Phase 1 - success control: the confirmed reset restores the rails (the seeded
    // wrong period word is overwritten back to the snapshot value).
    seed(None);
    let writes_before = unsafe { fixture_mmio_writes() };
    {
        let rtos = rtos_storage.get();
        rtos.running = true;
        // SAFETY: production private method; disjoint borrows owned by this test.
        let result = rtos.retire_reset_and_restore(&mut guard);
        assert!(result.is_ok(), "control: the clean reset must confirm");
        assert!(!rtos.running, "control: a confirmed reset clears running");
    }
    assert!(
        unsafe { fixture_mmio_writes() } > writes_before,
        "control: the restore wrote emulated registers"
    );
    assert_eq!(
        guard.read(0x20340).ok(),
        Some(0xa0),
        "control: the snapshot period word was restored over the seeded wrong value"
    );
    // Full write coverage on the success control: every VID line register ends
    // different from its unique seed and every remaining PWM word differs from its
    // seeded wrong value. Mock limits documented: gp100_guard::restore applies masked
    // merges ((old & !mask) | (value & mask)), so exact-snapshot equality against
    // arbitrary seeds is not assertable at register level; and the emulated registers
    // have no VID pin-follow behavior, so internal pins_after verification may record
    // a mismatch (RESTORE notes) even though every written value landed.
    for (index, &register) in nv_rs_core::gpu::gp100_guard::VID_LINES.iter().enumerate() {
        assert_ne!(
            guard.read(register).ok(),
            Some(seeded_vid[index]),
            "control: every VID line register was rewritten over its unique seed"
        );
    }
    for (register, seeded) in [(0x20344u32, wrong_pwm[1]), (0x20348, wrong_pwm[2]), (0x2034c, wrong_pwm[3])]
    {
        assert_ne!(
            guard.read(register).ok(),
            Some(seeded),
            "control: every PWM word was rewritten over its seeded wrong value"
        );
    }

    // Phase 2 - invalid readback CONTENT under a confirmed reset: one VID line
    // register answers a PRI fault word; the best-effort rail restore must still
    // complete (records its failures internally via the RESTORE notes) without
    // corrupting the settled state. Mock-level limit: the note payloads themselves
    // are not readable across modules here.
    seed(Some(1));
    {
        let rtos = rtos_storage.get();
        rtos.running = true;
        // SAFETY: as above.
        let result = rtos.retire_reset_and_restore(&mut guard);
        assert!(result.is_ok(), "the reset confirms independently of rail contents");
        assert!(!rtos.running);
    }

    // Phase 3 - FAIL-Closed (the fixed behaviour): the reset is unconfirmed, so the
    // rails are NOT touched - the seeded wrong period word survives - `running` is
    // preserved, and the uncertain state is latched through the safety-fault path.
    seed(None);
    // Arm AFTER the seed: fixture_mmio_disable() inside seed() would clear the knob.
    unsafe { fixture_mmio_fail_read(0x200) };
    {
        let rtos = rtos_storage.get();
        rtos.running = true;
        // SAFETY: as above.
        let result = rtos.retire_reset_and_restore(&mut guard);
        assert!(result.is_err(), "the injected fault must reach the real reset_pmu");
        assert!(
            rtos.running,
            "F1 preservation: running stays set while the reset is unconfirmed"
        );
    }
    assert_eq!(
        guard.read(0x20340).ok(),
        Some(wrong_pwm[0]),
        "FAIL-CLOSED: no rail write lands after an unconfirmed reset (pre-fix baseline \
         wrote the snapshot value here - the bug this test now forbids)"
    );
    for (register, seeded) in [(0x20344u32, wrong_pwm[1]), (0x20348, wrong_pwm[2]), (0x2034c, wrong_pwm[3])]
    {
        assert_eq!(
            guard.read(register).ok(),
            Some(seeded),
            "FAIL-CLOSED: every PWM word survived untouched after the failed reset"
        );
    }
    for (index, &register) in nv_rs_core::gpu::gp100_guard::VID_LINES.iter().enumerate() {
        assert_eq!(
            guard.read(register).ok(),
            Some(seeded_vid[index]),
            "FAIL-CLOSED: every VID line survived untouched after the failed reset"
        );
    }
    assert!(
        rtos_storage.get().safety_fault,
        "the uncertain state is latched (safety-fault reason 8) - reporting, never protection"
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
    // SAFETY: serialized kernel-unit process; token is released before returning.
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

/// Virtual-timer offline harness for the real `gp100_guard` hardirq callback (`Shared::fire` /
/// `trip`). Uses the test-only `fixture_nano_virtual` timer in `tests/kernel-unit/ffi.c` and the
/// existing `fixture_irq_regs` interceptor for `nv_rs_pci_{read,write}32_irq`.
///
/// Single-threaded simulation only: verifies the production stop-proof state machine, error
/// ordering, write gating and process-context re-confirmation over injected MMIO faults. Does NOT
/// model real hrtimer preemption, concurrency, IRQ latency, VID pin-following or clock domains.
mod guard_trip_virtual_timer {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    const SNAPSHOT_PWM: Pwm = Pwm([0xa0, 0x50, 0xa0, 0x3b]);
    const SNAPSHOT_LINES: [u32; 7] = [0x7000, 0x2000, 0x7000, 0x2000, 0x7000, 0x2000, 0x7000];
    const WRONG_PWM: [u32; 4] = [0xc0, 0x60, 0xc0, 0x4b];
    const SEEDED_VID: [u32; 7] = [
        0x4000_0000,
        0x4000_0111,
        0x4000_0222,
        0x4000_0333,
        0x4000_0444,
        0x4000_0555,
        0x4000_0666,
    ];
    const PMC_ENABLE_REG: u32 = 0x200;
    const PMC_ENABLE_PMU_BIT: u32 = 1 << 13;
    const PMU_ITFEN: u32 = PMU + 0x048;
    const PMU_INTR_CLEAR: u32 = PMU + 0x014;
    const PMU_CPUCTL: u32 = PMU + 0x100;

    #[derive(Default)]
    struct IrqModel {
        regs: BTreeMap<u32, u32>,
        fail_write_itfen: bool,
        fail_write_intr: bool,
        fail_write_pmc: bool,
        /// Return this value on `PMC_ENABLE` read after the stop write path was reached.
        pmc_after_override: Option<u32>,
        /// Return this errno on `PMC_ENABLE` read after the stop write path was reached.
        pmc_after_err: Option<i32>,
        /// Return this word on the `PMC_ENABLE` read inside `masked()`.
        pmc_rmw_read_override: Option<u32>,
        /// Tracks how many reads of `PMC_ENABLE_REG` occurred: 0 is inside `masked()`,
        /// >= 1 is the post-stop verification read-back.
        pmc_reads: u32,
        ops: Vec<(bool, u32, u32, i32)>,
    }

    static IRQ_MODEL: Mutex<Option<IrqModel>> = Mutex::new(None);

    unsafe extern "C" fn irq_handler(
        _pci: *mut c_void,
        offset: u64,
        value: *mut u32,
        write: bool,
    ) -> i32 {
        let reg = offset as u32;
        let mut slot = IRQ_MODEL.lock().expect("IRQ_MODEL lock");
        let model = slot.as_mut().expect("IRQ_MODEL installed");
        if write {
            // SAFETY: `value` points to the caller's word in `nv_rs_pci_write32_irq`.
            let word = unsafe { *value };
            if (reg == PMU_ITFEN && model.fail_write_itfen)
                || (reg == PMU_INTR_CLEAR && model.fail_write_intr)
                || (reg == PMC_ENABLE_REG && model.fail_write_pmc)
            {
                model.ops.push((true, reg, word, -5));
                return -5;
            }
            model.regs.insert(reg, word);
            model.ops.push((true, reg, word, 0));
            return 0;
        }
        if reg == PMC_ENABLE_REG {
            let read_idx = model.pmc_reads;
            model.pmc_reads += 1;
            if read_idx == 0 {
                if let Some(word) = model.pmc_rmw_read_override {
                    // SAFETY: `value` points to the caller's output slot.
                    unsafe { *value = word };
                    model.ops.push((false, reg, word, 0));
                    return 0;
                }
            } else {
                if let Some(err) = model.pmc_after_err {
                    model.ops.push((false, reg, 0, err));
                    return err;
                }
                if let Some(word) = model.pmc_after_override {
                    // SAFETY: `value` points to the caller's output slot.
                    unsafe { *value = word };
                    model.ops.push((false, reg, word, 0));
                    return 0;
                }
            }
        }
        let word = model.regs.get(&reg).copied().unwrap_or(0);
        // SAFETY: `value` points to the caller's output slot.
        unsafe { *value = word };
        model.ops.push((false, reg, word, 0));
        0
    }

    struct EnvReset;
    impl Drop for EnvReset {
        fn drop(&mut self) {
            // SAFETY: serialized test process; restores default stub/no-model state even on panic.
            unsafe {
                fixture_irq_regs(None);
                fixture_nano_virtual(false);
                fixture_mmio_disable();
            }
            *IRQ_MODEL.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    fn is_rail_reg(reg: u32) -> bool {
        matches!(reg, 0x20340 | 0x20344 | 0x20348 | 0x2034c)
            || reg == nv_rs_core::gpu::gp100_guard::VID_TRIGGER
            || nv_rs_core::gpu::gp100_guard::VID_LINES.contains(&reg)
    }

    fn test_window() -> Window {
        let mut window = Window::default();
        window
            .rails(&SNAPSHOT_PWM, 62, &SNAPSHOT_LINES, 82)
            .expect("consistent synthetic window");
        window
    }

    fn base_irq_model(pwm: &[u32; 4], lines: &[u32; 7], cpuctl: u32) -> IrqModel {
        let mut model = IrqModel::default();
        for (&reg, &val) in PWM.iter().zip(pwm.iter()) {
            model.regs.insert(reg, val);
        }
        for (&reg, &val) in nv_rs_core::gpu::gp100_guard::VID_LINES.iter().zip(lines.iter()) {
            model.regs.insert(reg, val);
        }
        model.regs.insert(PMC_ENABLE_REG, PMC_ENABLE_PMU_BIT | 0x100);
        model.regs.insert(PMU_ITFEN, 3);
        model.regs.insert(PMU_CPUCTL, cpuctl);
        model
    }

    struct Harness {
        token: *mut c_void,
        gpu: Box<core::mem::MaybeUninit<crate::gpu::KernelGpu>>,
        _env: EnvReset,
    }

    impl Harness {
        fn new(model: IrqModel) -> Self {
            let env = EnvReset;
            *IRQ_MODEL.lock().expect("IRQ_MODEL lock") = Some(model);
            // SAFETY: serialized kernel-unit process; token closed in `Drop`.
            let token = unsafe { fixture_pci_create() };
            assert!(!token.is_null());
            // SAFETY: serialized kernel-unit process; reset by `EnvReset::drop`.
            unsafe {
                fixture_nano_virtual(true);
                fixture_irq_regs(Some(irq_handler));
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
            let mut gpu = Box::new(core::mem::MaybeUninit::<crate::gpu::KernelGpu>::uninit());
            // SAFETY: `gpu` is pinned on the heap and released in `Harness::drop`.
            let prepared = unsafe {
                crate::gpu::nv_rs_gpu_prepare_owned(
                    token,
                    &info,
                    gpu.as_mut_ptr(),
                    token,
                    Some(noop_destroy),
                    Some(noop_retry),
                    Some(ok_lock),
                    Some(noop_unlock),
                )
            };
            assert_eq!(prepared, 0);
            // SAFETY: `gpu` was initialized by `nv_rs_gpu_prepare_owned` above.
            assert_eq!(
                unsafe {
                    crate::gpu::nv_rs_gpu_set_probe_identity(gpu.as_mut_ptr(), 0, 1, 0, 0, 0)
                },
                0
            );
            Self {
                token,
                gpu,
                _env: env,
            }
        }

        fn lease(&self) -> crate::gpu::GpuLease {
            // SAFETY: `self.gpu` stays initialized until `Harness::drop`.
            unsafe { crate::gpu::GpuLease::acquire_pinned(self.gpu.as_ptr() as *mut _) }
                .expect("acquire test GPU lease")
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            // SAFETY: all leases are dropped before `Harness`; closes test token.
            unsafe {
                crate::gpu::nv_rs_gpu_release_driver(self.gpu.as_mut_ptr());
                let _ = fixture_pci_close(self.token);
            }
        }
    }

    fn seed_dma_rails(pmc: u32) {
        // SAFETY: serialized kernel-unit process; resets dma-mock MMIO table.
        unsafe {
            fixture_mmio_disable();
            fixture_mmio_enable();
            fixture_mmio_set(u64::from(PMC_ENABLE_REG), pmc);
            for (reg, val) in PWM.iter().zip(WRONG_PWM.iter()) {
                fixture_mmio_set(u64::from(*reg), *val);
            }
            for (&reg, &val) in nv_rs_core::gpu::gp100_guard::VID_LINES
                .iter()
                .zip(SEEDED_VID.iter())
            {
                fixture_mmio_set(u64::from(reg), val);
            }
        }
    }

    fn assert_dma_rails_untouched(guard: &mut LockedGpuRegisters, label: &str) {
        for (&reg, &seeded) in PWM.iter().zip(WRONG_PWM.iter()) {
            assert_eq!(guard.read(reg).ok(), Some(seeded), "{label}: PWM {reg:#x}");
        }
        for (&reg, &seeded) in nv_rs_core::gpu::gp100_guard::VID_LINES
            .iter()
            .zip(SEEDED_VID.iter())
        {
            assert_eq!(guard.read(reg).ok(), Some(seeded), "{label}: VID {reg:#x}");
        }
    }

    fn assert_dma_rails_restored(
        guard: &mut LockedGpuRegisters,
        window: &Window,
        label: &str,
    ) {
        let mut vals = [0u32; gp100_guard::MAX_WATCHED];
        let n = window.watched().len();
        for (slot, watched) in vals[..n].iter_mut().zip(window.watched()) {
            *slot = guard
                .read(watched.register)
                .unwrap_or_else(|e| panic!("{label}: read {:#x} failed: {e}", watched.register));
        }
        assert_eq!(
            window.verify(&vals[..n]),
            0,
            "{label}: every watched PWM/VID field must match the snapshot"
        );
        assert_eq!(guard.read(PWM[0]).ok(), Some(SNAPSHOT_PWM.0[0]), "{label}: PWM[0]");
        assert_eq!(guard.read(PWM[2]).ok(), Some(SNAPSHOT_PWM.0[2]), "{label}: PWM[2]");
    }

    #[test]
    fn guard_trip_proves_stop_before_restoring_rails() {
        let harness = Harness::new(base_irq_model(&WRONG_PWM, &SEEDED_VID, 0));
        let window = test_window();
        let guard = Guard::start(harness.lease(), harness.token, &window, 0, 0, false, 0)
            .expect("virtual timer starts real Guard");
        // SAFETY: serialized virtual-timer fixture queries and manual callback fire.
        unsafe {
            assert_eq!(fixture_nano_armed_last(), 1);
            assert_eq!(fixture_nano_fire_last(), 0);
            // Trip must not re-arm the timer.
            assert_eq!(fixture_nano_armed_last(), 0);
            assert_eq!(fixture_nano_fire_last(), -1);
        }
        assert_eq!(guard.latch().latched(), gp100_guard::state::TRIPPED);

        let (ops, final_regs) = {
            let slot = IRQ_MODEL.lock().unwrap();
            let model = slot.as_ref().unwrap();
            (model.ops.clone(), model.regs.clone())
        };
        let itfen_w = ops
            .iter()
            .position(|&(w, r, v, rc)| w && r == PMU_ITFEN && v == 0 && rc == 0)
            .expect("ITFEN cleared");
        let intr_w = ops
            .iter()
            .position(|&(w, r, v, rc)| w && r == PMU_INTR_CLEAR && v == u32::MAX && rc == 0)
            .expect("INTR masked");
        let pmc_w = ops
            .iter()
            .position(|&(w, r, v, rc)| {
                w && r == PMC_ENABLE_REG && v & PMC_ENABLE_PMU_BIT == 0 && rc == 0
            })
            .expect("PMC_ENABLE PMU bit cleared");
        let pmc_proof_r = ops
            .iter()
            .enumerate()
            .position(|(i, &(w, r, v, rc))| {
                i > pmc_w && !w && r == PMC_ENABLE_REG && v & PMC_ENABLE_PMU_BIT == 0 && rc == 0
            })
            .expect("PMC_ENABLE read-back proved PMU reset");
        let first_rail_w = ops
            .iter()
            .position(|&(w, r, _, _)| w && is_rail_reg(r))
            .expect("proven stop proceeds to rail restore writes");
        assert!(itfen_w < intr_w && intr_w < pmc_w && pmc_w < pmc_proof_r);
        assert!(
            pmc_proof_r < first_rail_w,
            "every rail write must follow the proven PMC_ENABLE read-back"
        );
        for reg in PWM {
            assert!(
                ops.iter().any(|&(w, r, _, rc)| w && r == reg && rc == 0),
                "PWM {reg:#x} restored after proven stop"
            );
        }
        for reg in nv_rs_core::gpu::gp100_guard::VID_LINES {
            assert!(
                ops.iter().any(|&(w, r, _, rc)| w && r == reg && rc == 0),
                "VID {reg:#x} restored after proven stop"
            );
        }
        // Verify exact snapshot values landed in the emulated register map (not just writes).
        let mut final_vals = [0u32; gp100_guard::MAX_WATCHED];
        let n = window.watched().len();
        for (slot, watched) in final_vals[..n].iter_mut().zip(window.watched()) {
            *slot = *final_regs
                .get(&watched.register)
                .unwrap_or_else(|| panic!("missing final register {:#x}", watched.register));
        }
        assert_eq!(
            window.verify(&final_vals[..n]),
            0,
            "every restored PWM/VID register value must match the snapshot"
        );
        assert_eq!(final_regs.get(&PWM[0]).copied(), Some(SNAPSHOT_PWM.0[0]));
        assert_eq!(final_regs.get(&PWM[2]).copied(), Some(SNAPSHOT_PWM.0[2]));
        let bits = guard.retire();
        assert_eq!(bits, gp100_guard::state::TRIPPED);
    }

    #[test]
    fn guard_trip_unproven_stop_skips_every_rail_write() {
        let cases: [(&str, fn(&mut IrqModel)); 7] = [
            ("itfen_write_failed_even_if_pmc_reads_zero", |m| {
                m.fail_write_itfen = true;
                m.pmc_after_override = Some(0);
            }),
            ("intr_write_failed_even_if_pmc_reads_zero", |m| {
                m.fail_write_intr = true;
                m.pmc_after_override = Some(0);
            }),
            ("pmc_write_failed_even_if_pmc_reads_zero", |m| {
                m.fail_write_pmc = true;
                m.pmc_after_override = Some(0);
            }),
            ("pmc_readback_pmu_bit_still_set", |m| {
                m.pmc_after_override = Some(PMC_ENABLE_PMU_BIT);
            }),
            ("pmc_readback_pri_fault_with_pmu_bit_clear", |m| {
                m.pmc_after_override = Some(0xbad0_0000);
            }),
            ("pmc_readback_err_enodev", |m| {
                m.pmc_after_err = Some(-19);
            }),
            ("pmc_rmw_read_pri_fault_aborts_before_write", |m| {
                m.pmc_rmw_read_override = Some(0xbadf_5040);
            }),
        ];
        for (name, configure) in cases {
            let mut model = base_irq_model(&WRONG_PWM, &SEEDED_VID, 0);
            configure(&mut model);
            let harness = Harness::new(model);
            let window = test_window();
            let guard = Guard::start(harness.lease(), harness.token, &window, 0, 0, false, 0)
                .unwrap_or_else(|e| panic!("{name}: Guard::start failed: {e}"));
            // SAFETY: serialized virtual-timer fixture fire and armed query.
            unsafe {
                assert_eq!(fixture_nano_fire_last(), 0, "{name}: callback fired");
                assert_eq!(fixture_nano_armed_last(), 0, "{name}: timer disarmed");
            }
            assert_eq!(
                guard.latch().latched(),
                gp100_guard::state::TRIP_UNPROVEN,
                "{name}: must latch TRIP_UNPROVEN, never TRIPPED"
            );
            let ops = IRQ_MODEL.lock().unwrap().as_ref().unwrap().ops.clone();
            assert!(
                !ops.iter().any(|&(w, r, _, _)| w && is_rail_reg(r)),
                "{name}: ZERO PWM/VID/trigger writes permitted on unproven stop"
            );
            if name == "pmc_rmw_read_pri_fault_aborts_before_write" {
                assert!(
                    !ops.iter().any(|&(w, r, _, _)| w && r == PMC_ENABLE_REG),
                    "{name}: PRI fault word must never be masked and written back to PMC_ENABLE"
                );
            }
            let bits = guard.retire();
            assert_eq!(bits, gp100_guard::state::TRIP_UNPROVEN, "{name}");
        }
    }

    #[test]
    fn guard_restore_on_halt_unproven_latches_halted_and_trip_unproven() {
        let mut model = base_irq_model(&SNAPSHOT_PWM.0, &SNAPSHOT_LINES, 0x10);
        model.pmc_after_override = Some(PMC_ENABLE_PMU_BIT);
        let harness = Harness::new(model);
        let window = test_window();
        let guard = Guard::start(harness.lease(), harness.token, &window, 0, 0, true, 0)
            .expect("virtual timer starts real Guard");
        // SAFETY: serialized virtual-timer fixture fire and armed query.
        unsafe {
            assert_eq!(fixture_nano_fire_last(), 0);
            assert_eq!(fixture_nano_armed_last(), 0);
        }
        assert_eq!(
            guard.latch().latched(),
            gp100_guard::state::HALTED | gp100_guard::state::TRIP_UNPROVEN
        );
        let ops = IRQ_MODEL.lock().unwrap().as_ref().unwrap().ops.clone();
        assert!(!ops.iter().any(|&(w, r, _, _)| w && is_rail_reg(r)));
        let _ = guard.retire();
    }

    #[test]
    fn check_and_stop_reconfirm_pmc_and_reset_pmu_rejects_pri_fault_scrub() {
        // Subcase A: TRIP_UNPROVEN seen by Rtos::check() while reset_pmu fails -> no rail writes.
        {
            let mut model = base_irq_model(&WRONG_PWM, &SEEDED_VID, 0);
            model.pmc_after_override = Some(PMC_ENABLE_PMU_BIT);
            let harness = Harness::new(model);
            let lease = harness.lease();
            // SAFETY: serialized test lease; `reg_guard` dropped before `lease`.
            let mut reg_guard = unsafe { lease.lock_register_io() }.expect("lock_register_io");
            let mut rtos_storage =
                RtosStorage::allocate(harness.token, &synthetic_wpr_image(0x5e00), 0x4000_0000)
                    .expect("allocate");
            seed_dma_rails(PMC_ENABLE_PMU_BIT);
            // SAFETY: serialized dma-mock fault injection.
            unsafe { fixture_mmio_fail_read(u64::from(PMC_ENABLE_REG)) };
            let window = test_window();
            let live_guard = Guard::start(harness.lease(), harness.token, &window, 0, 0, false, 0)
                .expect("start guard");
            // SAFETY: serialized virtual-timer fire.
            assert_eq!(unsafe { fixture_nano_fire_last() }, 0);
            assert_eq!(live_guard.latch().latched(), gp100_guard::state::TRIP_UNPROVEN);
            {
                let rtos = rtos_storage.get();
                rtos.window = window;
                rtos.snapshot = Some(SNAPSHOT_PWM);
                rtos.running = true;
                rtos.guard = Some(live_guard);
                assert!(rtos.check(&mut reg_guard, 10).is_err());
                assert_eq!(rtos.latched, gp100_guard::state::TRIP_UNPROVEN);
                assert!(rtos.running);
                assert!(rtos.safety_fault);
                assert!(rtos.guard.is_none(), "current limitation: guard retired before failed reset");
            }
            // Inspect surviving emulated register state directly before disabling MMIO.
            for (&reg, &seeded) in PWM.iter().zip(WRONG_PWM.iter()) {
                // SAFETY: serialized dma-mock table query while MMIO is enabled.
                assert_eq!(
                    unsafe { fixture_mmio_get(u64::from(reg)) },
                    seeded,
                    "check() after TRIP_UNPROVEN + failed reset: PWM {reg:#x} untouched"
                );
            }
            for (&reg, &seeded) in nv_rs_core::gpu::gp100_guard::VID_LINES
                .iter()
                .zip(SEEDED_VID.iter())
            {
                // SAFETY: serialized dma-mock table query while MMIO is enabled.
                assert_eq!(
                    unsafe { fixture_mmio_get(u64::from(reg)) },
                    seeded,
                    "check() after TRIP_UNPROVEN + failed reset: VID {reg:#x} untouched"
                );
            }
            // SAFETY: serialized dma-mock cleanup.
            unsafe { fixture_mmio_disable() };
            drop(rtos_storage);
            drop(reg_guard);
            drop(lease);
        }

        // Subcase B: TRIPPED latched in hardirq, then PMC_ENABLE reverts to PMU running & reset
        // fails -> Rtos::check() MUST NOT blindly restore rails.
        {
            let harness = Harness::new(base_irq_model(&WRONG_PWM, &SEEDED_VID, 0));
            let lease = harness.lease();
            // SAFETY: serialized test lease; `reg_guard` dropped before `lease`.
            let mut reg_guard = unsafe { lease.lock_register_io() }.expect("lock_register_io");
            let mut rtos_storage =
                RtosStorage::allocate(harness.token, &synthetic_wpr_image(0x5e00), 0x4000_0000)
                    .expect("allocate");
            seed_dma_rails(PMC_ENABLE_PMU_BIT);
            let window = test_window();
            let live_guard = Guard::start(harness.lease(), harness.token, &window, 0, 0, false, 0)
                .expect("start guard");
            // SAFETY: serialized virtual-timer fire.
            assert_eq!(unsafe { fixture_nano_fire_last() }, 0);
            assert_eq!(live_guard.latch().latched(), gp100_guard::state::TRIPPED);
            // Make PMU look running on process-context check, and make reset_pmu scrub fail with
            // a PRI fault marker (0xbad0_0000 has bits 2:1 clear!).
            // SAFETY: serialized dma-mock register seed.
            unsafe { fixture_mmio_set(u64::from(PMU + 0x10c), 0xbad0_0000) };
            {
                let rtos = rtos_storage.get();
                rtos.window = window;
                rtos.snapshot = Some(SNAPSHOT_PWM);
                rtos.running = true;
                rtos.guard = Some(live_guard);
                assert!(rtos.check(&mut reg_guard, 10).is_err());
                assert_eq!(rtos.latched, gp100_guard::state::TRIPPED);
                assert!(rtos.running, "PRI-fault scrub must not confirm reset");
                assert!(rtos.safety_fault);
            }
            assert_dma_rails_untouched(&mut reg_guard, "check() after TRIPPED + PMU not reset");
            drop(rtos_storage);
            drop(reg_guard);
            drop(lease);
        }

        // Subcase C: same TRIPPED re-confirmation inside Rtos::stop() when no check saw the latch.
        {
            let harness = Harness::new(base_irq_model(&WRONG_PWM, &SEEDED_VID, 0));
            let lease = harness.lease();
            // SAFETY: serialized test lease; `reg_guard` dropped before `lease`.
            let mut reg_guard = unsafe { lease.lock_register_io() }.expect("lock_register_io");
            let mut rtos_storage =
                RtosStorage::allocate(harness.token, &synthetic_wpr_image(0x5e00), 0x4000_0000)
                    .expect("allocate");
            seed_dma_rails(PMC_ENABLE_PMU_BIT);
            let window = test_window();
            let live_guard = Guard::start(harness.lease(), harness.token, &window, 0, 0, false, 0)
                .expect("start guard");
            // SAFETY: serialized virtual-timer fire.
            assert_eq!(unsafe { fixture_nano_fire_last() }, 0);
            assert_eq!(live_guard.latch().latched(), gp100_guard::state::TRIPPED);
            // SAFETY: serialized dma-mock register seed.
            unsafe { fixture_mmio_set(u64::from(PMU + 0x10c), 0xbad0_0000) };
            {
                let rtos = rtos_storage.get();
                rtos.window = window;
                rtos.snapshot = Some(SNAPSHOT_PWM);
                rtos.running = true;
                rtos.guard = Some(live_guard);
                assert!(rtos.stop(&mut reg_guard).is_err());
                assert_eq!(rtos.latched, gp100_guard::state::TRIPPED);
                assert!(rtos.running);
                assert!(rtos.safety_fault);
            }
            assert_dma_rails_untouched(&mut reg_guard, "stop() after TRIPPED + PMU not reset");
            drop(rtos_storage);
            drop(reg_guard);
            drop(lease);
        }
    }

    #[test]
    fn restore_after_tripped_direct_branch_and_stop_from_pmu_already_in_reset() {
        // Covers BOTH `TRIPPED` and `TRIP_UNPROVEN` (where an earlier stop write failed, e.g.
        // ITFEN, yet PMC_ENABLE bit 13 cleanly proves PMU held in reset and PMU+0x048 reads
        // 0xbadf1201 while held in reset).
        for (label, fail_itfen, expected_latch) in [
            ("proven_trip", false, gp100_guard::state::TRIPPED),
            ("unproven_itfen_but_pmc_clear", true, gp100_guard::state::TRIP_UNPROVEN),
        ] {
            let mut model = base_irq_model(&WRONG_PWM, &SEEDED_VID, 0);
            if fail_itfen {
                model.fail_write_itfen = true;
                model.pmc_after_override = Some(0);
            }
            let harness = Harness::new(model);
            let lease = harness.lease();
            // SAFETY: serialized test lease; `reg_guard` dropped before `lease`.
            let mut reg_guard = unsafe { lease.lock_register_io() }.expect("lock_register_io");
            let mut rtos_storage =
                RtosStorage::allocate(harness.token, &synthetic_wpr_image(0x5e00), 0x4000_0000)
                    .expect("allocate");
            // PMU held in reset on process-context BAR0: PMC_ENABLE bit 13 == 0 and PMU+0x048
            // reads hardware reset fault marker 0xbadf1201.
            seed_dma_rails(0);
            // SAFETY: serialized dma-mock register seed.
            unsafe {
                fixture_mmio_set(u64::from(PMU_ITFEN), 0xbadf_1201);
                fixture_mmio_set(u64::from(PMU + 0x040), 0);
                fixture_mmio_set(u64::from(PMU + 0x10c), 0);
            }
            let window = test_window();
            let live_guard = Guard::start(harness.lease(), harness.token, &window, 0, 0, false, 0)
                .expect("start guard");
            // SAFETY: serialized virtual-timer fire.
            assert_eq!(unsafe { fixture_nano_fire_last() }, 0);
            assert_eq!(live_guard.latch().latched(), expected_latch);
            {
                let rtos = rtos_storage.get();
                rtos.window = window;
                rtos.snapshot = Some(SNAPSHOT_PWM);
                rtos.running = true;
                rtos.guard = Some(live_guard);
                // Direct branch of restore_after_tripped restores rails immediately while
                // keeping `running` set so `stop()` still re-enables PMU for ACR unload.
                assert!(rtos.check(&mut reg_guard, 10).is_err());
                assert_eq!(rtos.latched, expected_latch);
                assert!(rtos.running);
            }
            assert_dma_rails_restored(&mut reg_guard, &window, label);
            {
                let rtos = rtos_storage.get();
                // `stop()` runs `reset_pmu`, which must succeed from PMU already in reset
                // despite `PMU+0x048 == 0xbadf1201`, bringing bit 13 back up for ACR unload.
                assert_eq!(
                    rtos.stop(&mut reg_guard),
                    Ok(()),
                    "{label}: stop() must re-enable PMU from PMC bit 13 == 0"
                );
                assert!(!rtos.running);
            }
            assert_ne!(
                reg_guard.read(PMC_ENABLE_REG).unwrap_or(0) & PMC_ENABLE_PMU_BIT,
                0,
                "{label}: PMC_ENABLE bit 13 re-enabled for ACR unload"
            );
            drop(rtos_storage);
            drop(reg_guard);
            drop(lease);
        }
    }

    #[test]
    fn trip_unproven_recovers_through_confirmed_reset_pmu() {
        let mut model = base_irq_model(&WRONG_PWM, &SEEDED_VID, 0);
        model.pmc_after_override = Some(PMC_ENABLE_PMU_BIT);
        let harness = Harness::new(model);
        let lease = harness.lease();
        // SAFETY: serialized test lease; `reg_guard` dropped before `lease`.
        let mut reg_guard = unsafe { lease.lock_register_io() }.expect("lock_register_io");
        let mut rtos_storage =
            RtosStorage::allocate(harness.token, &synthetic_wpr_image(0x5e00), 0x4000_0000)
                .expect("allocate");
        // PMU still running on process-context BAR0, but healthy so confirmed reset succeeds.
        seed_dma_rails(PMC_ENABLE_PMU_BIT);
        // SAFETY: serialized dma-mock register seed.
        unsafe {
            fixture_mmio_set(u64::from(PMU_ITFEN), 3);
            fixture_mmio_set(u64::from(PMU + 0x040), 0);
            fixture_mmio_set(u64::from(PMU + 0x10c), 0);
        }
        let window = test_window();
        let live_guard = Guard::start(harness.lease(), harness.token, &window, 0, 0, false, 0)
            .expect("start guard");
        // SAFETY: serialized virtual-timer fire.
        assert_eq!(unsafe { fixture_nano_fire_last() }, 0);
        assert_eq!(live_guard.latch().latched(), gp100_guard::state::TRIP_UNPROVEN);
        {
            let rtos = rtos_storage.get();
            rtos.window = window;
            rtos.snapshot = Some(SNAPSHOT_PWM);
            rtos.running = true;
            rtos.guard = Some(live_guard);
            assert!(rtos.check(&mut reg_guard, 10).is_err());
            assert_eq!(rtos.latched, gp100_guard::state::TRIP_UNPROVEN);
            assert!(!rtos.running, "confirmed fallback reset clears running");
        }
        assert_dma_rails_restored(&mut reg_guard, &window, "trip_unproven_confirmed_reset");
        drop(rtos_storage);
        drop(reg_guard);
        drop(lease);
    }

    #[test]
    fn reset_pmu_rejects_itfen_pri_fault_and_unconfirmed_pmc_readbacks() {
        let harness = Harness::new(base_irq_model(&WRONG_PWM, &SEEDED_VID, 0));
        let lease = harness.lease();
        // SAFETY: serialized test lease; `reg_guard` dropped before `lease`.
        let mut reg_guard = unsafe { lease.lock_register_io() }.expect("lock_register_io");
        let mut rtos_storage =
            RtosStorage::allocate(harness.token, &synthetic_wpr_image(0x5e00), 0x4000_0000)
                .expect("allocate");
        let window = test_window();
        {
            let rtos = rtos_storage.get();
            rtos.window = window;
            rtos.snapshot = Some(SNAPSHOT_PWM);
        }

        // Case 1: PRI fault on PMU+0x048 while PMU is running (bit 13 set) -> fail-closed.
        seed_dma_rails(PMC_ENABLE_PMU_BIT);
        // SAFETY: serialized dma-mock register seed.
        unsafe { fixture_mmio_set(u64::from(PMU_ITFEN), 0xbadf_1201) };
        {
            let rtos = rtos_storage.get();
            rtos.running = true;
            rtos.safety_fault = false;
            assert_eq!(rtos.retire_reset_and_restore(&mut reg_guard), Err(-5));
            assert!(rtos.running);
            assert!(rtos.safety_fault);
        }
        assert_dma_rails_untouched(&mut reg_guard, "pri_fault_on_itfen");

        // Case 2: PMC_ENABLE bit 13 stays SET after clear write -> fail-closed (N1).
        seed_dma_rails(PMC_ENABLE_PMU_BIT);
        // SAFETY: serialized dma-mock fault injection keeping bit 13 forced set on write.
        unsafe {
            fixture_mmio_set(u64::from(PMU_ITFEN), 3);
            fixture_mmio_halt_on_write(u64::from(PMC_ENABLE_REG), PMC_ENABLE_PMU_BIT);
        }
        {
            let rtos = rtos_storage.get();
            rtos.running = true;
            rtos.safety_fault = false;
            assert_eq!(rtos.retire_reset_and_restore(&mut reg_guard), Err(-5));
            assert!(rtos.running);
            assert!(rtos.safety_fault);
        }
        assert_dma_rails_untouched(&mut reg_guard, "pmc_bit13_stuck_set");

        // Case 3: PMC_ENABLE bit 13 stays CLEAR on re-enable readback -> fail-closed (N1).
        seed_dma_rails(0);
        // Read 1: pmc_before (=0), Read 2: masked_write (=0), Read 3: post-enable check (=0).
        // SAFETY: serialized dma-mock fault injection clearing bit 13 on the 3rd PMC read.
        unsafe { fixture_mmio_after_reads(u64::from(PMC_ENABLE_REG), 3, 0) };
        {
            let rtos = rtos_storage.get();
            rtos.running = true;
            rtos.safety_fault = false;
            assert_eq!(rtos.retire_reset_and_restore(&mut reg_guard), Err(-5));
            assert!(rtos.running);
            assert!(rtos.safety_fault);
        }
        assert_dma_rails_untouched(&mut reg_guard, "pmc_bit13_stuck_clear");

        // Case 4 (N4): abort_hold_with_io latches TRIP_UNPROVEN (never TRIPPED) on failed reset.
        seed_dma_rails(PMC_ENABLE_PMU_BIT);
        // SAFETY: serialized dma-mock register seed forcing reset_pmu to fail on ITFEN.
        unsafe { fixture_mmio_set(u64::from(PMU_ITFEN), 0xbadf_1201) };
        {
            let rtos = rtos_storage.get();
            rtos.holding = true;
            rtos.running = true;
            rtos.latched = 0;
            rtos.abort_hold_with_io(&mut reg_guard);
            assert_eq!(rtos.latched, gp100_guard::state::TRIP_UNPROVEN);
            assert!(rtos.running);
        }
        assert_dma_rails_untouched(&mut reg_guard, "abort_hold_with_io_failed_reset");

        drop(rtos_storage);
        drop(reg_guard);
        drop(lease);
    }
}