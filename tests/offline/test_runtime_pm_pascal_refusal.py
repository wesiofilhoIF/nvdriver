"""Runtime/system PM refusal (pci_driver.c): what a suspend that refuses D3hot entry must
leave behind, and what its rollback may and may not touch.

Regression coverage for two review findings:

1. A Pascal runtime suspend that refused entry because the signed runtime did not retire
   ran the caller's automatic ``nv_rs_pmops_runtime_resume()`` rollback; with the suspended
   flags recorded before any power change, that rollback reached
   ``nv_rs_pm_power_on_and_verify()``'s unretired-Pascal guard and forced the still-owned
   device into D3hot with Bus Master disabled although suspend never entered low power and
   the DMA drain was never proven. Stock returns the transition error and leaves the GPU
   powered (nv.c:4861-4922; rm_transition_dynamic_power disassembly of nv-kernel.o_binary,
   SHA-256 43d59d125312df2cfed9231deb1b77a4dd17fa142470a1f9e46e08eff9a046e5, REA objdump
   evidence ev_7990fbed21a4b9c8354d8e4ed5012530e8d8de67f9e3c7504252584697c18c78). The
   refusal rolls the PmState machine back through ``nv_rs_gpu_pm_suspend_rollback`` so the
   resume rollback is a no-op and the device stays in D0.

2. On the system-sleep path the attempt takes two adapter-level actions before the engine
   teardown can refuse: ``nv_rs_modeset_notify_suspend()`` (marks the GPU suspended in
   DISP_IRQS) and ``nv_rs_rmapi_revoke_runtime_userd()`` (closes USERD admission). Stock
   pairs its modeset notifier only with the successful power restoration (nvidia_resume,
   nv.c:4586-4591), and a refusal never gets there: the refused-entry rollback now pairs
   the notifier back and reopens USERD admission through the unverified path
   (``ready(false)`` never claims a verification that did not happen, and never touches a
   PM-lost latch). Bus Master deliberately stays exactly as it was: the unretired runtime
   still owns its DMA and firmware, and revoking Bus Master from a live owner would stall
   its in-flight transactions.

The fake PmState below models the real contract in src/nvidia/kernel/gpu.rs: the begin
functions record the suspended flags before any power change, ``..._rollback`` forgets
them, ``begin_resume`` only performs while they are set, and ``finish`` commits.
"""
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

_VM_TESTS = str(Path(__file__).resolve().parents[1] / "vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd, run_probe  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
PRELUDE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
typedef uint32_t u32;
#define EIO 5
#define EBUSY 16
#define EAGAIN 11
#define PCI_D0 0
#define PCI_D3hot 3
#define NV_RS_PM_ACTION_HIBERNATE 0u
#define NV_RS_PM_ACTION_STANDBY   1u
#define NV_RS_PM_QUARANTINE_NONE 0u
#define NV_RS_PM_QUARANTINE_PERMANENT 2u
#define NV_RS_PM_QUARANTINE_BOOT_IN_PROGRESS 3u
#define NV_RS_PM_RESUME_RESTART_RUNTIME (1u << 1)
#define NV_RS_PM_RESUME_FROM_SYSTEM (1u << 2)
#define READ_ONCE(x) (x)
#define dev_info(d, ...) ((void)(d), (void)snprintf(NULL, 0, __VA_ARGS__))
#define dev_err dev_info
#define dev_warn dev_info
struct device { int unused; };
typedef int pci_power_t;
struct pci_dev { struct device dev; int current_state; bool state_saved; };
struct nv_rs_gpu_owner { int unused; };
struct nv_rs_pci { bool revoked; };
#define to_pci_dev(d) ((struct pci_dev *)(d))
static struct pci_dev g_pdev;
static struct nv_rs_gpu_owner g_owner;
static struct nv_rs_pci g_lease;

/* Fake PmState contract (src/nvidia/kernel/gpu.rs). */
#define PM_FLAG_SUSPENDED 1u
#define PM_FLAG_RUNTIME_SUSPENDED 4u
static u32 pm_flags;
static int rt_decision, sys_decision;

/* Scenario controls and observations. */
static bool lost, no_retire, gp107_retired, runtime_lost_flag;
static u32 quarantine_value;
static int stop_rc, save_error, set_power_error, enable_mem_error, bus_master_error;
static int stops, rollbacks, d3hot_calls, clear_master_calls, disable_device_calls;
static int enable_mem_calls, restore_state_calls, saves, userd_revokes, userd_ready;
static int engine_events, modeset_resumes, err_schedules, runtime_starts, gen_advances;
static int modeset_suspend_notifies, finishes, forget_heap_zeroes, resume_fails;
static int reconciles, err_flushes;
static bool last_userd_lost, last_userd_verified;
static bool master_enabled, device_enabled;

static void *pci_get_drvdata(struct pci_dev *p) { (void)p; return &g_owner; }
static void *nv_rs_gpu_owner_state(struct nv_rs_gpu_owner *o) { (void)o; return &g_owner; }
static struct nv_rs_pci *nv_rs_gpu_owner_pci_get(struct nv_rs_gpu_owner *o) { (void)o; return &g_lease; }
static void nv_rs_pci_put(struct nv_rs_pci *p) { (void)p; }
static void nv_rs_pci_advance_suspend_dma_gen(struct nv_rs_pci *p) { (void)p; gen_advances++; }
static bool nv_rs_pci_is_suspend_dma_revoked(struct nv_rs_pci *p) { return p != NULL && p->revoked; }
static bool nv_rs_pci_clear_suspend_dma_revoked(struct nv_rs_pci *p) { bool old = p->revoked; p->revoked = false; return old; }
static void nv_rs_pci_revoke_bus_master_for_suspend(struct nv_rs_pci *p)
{
    if (p) { p->revoked = true; master_enabled = false; }
}
static int nv_rs_pci_bus_master(struct nv_rs_pci *p, bool on)
{
    (void)p;
    if (bus_master_error) return bus_master_error;
    master_enabled = on;
    return 0;
}
static void nv_rs_pci_pm_resume_enter(struct nv_rs_pci *p) { (void)p; }
static void nv_rs_pci_pm_resume_leave(struct nv_rs_pci *p) { (void)p; }
static void nv_rs_pci_pm_runtime_err_flush(struct nv_rs_pci *p) { (void)p; err_flushes++; }
#define nv_rs_pci_pm_runtime_err_schedule(pci, cb) \
    do { (void)(pci); (void)(cb); err_schedules++; } while (0)
static int nv_rs_pm_runtime_can_retry(void) { return 1; }
static int nv_rs_pci_save_state_master_disabled(struct pci_dev *pdev)
{
    (void)pdev;
    saves++;
    return save_error;
}

static void pci_clear_master(struct pci_dev *p) { (void)p; master_enabled = false; clear_master_calls++; }
static int pci_set_power_state(struct pci_dev *p, int state)
{
    (void)p;
    if (state == PCI_D3hot) {
        d3hot_calls++;
        if (set_power_error) return set_power_error;
        p->current_state = PCI_D3hot;
        return 0;
    }
    p->current_state = state;
    return 0;
}
static bool pci_is_enabled(struct pci_dev *p) { (void)p; return device_enabled; }
static int pci_disable_device(struct pci_dev *p) { (void)p; device_enabled = false; disable_device_calls++; return 0; }
static int pci_enable_device_mem(struct pci_dev *p)
{
    (void)p;
    enable_mem_calls++;
    if (enable_mem_error) return enable_mem_error;
    device_enabled = true;
    return 0;
}
static int pci_restore_state(struct pci_dev *p) { (void)p; restore_state_calls++; return 0; }

static void pm_runtime_disable(struct device *d) { (void)d; reconciles++; }
static void pm_runtime_enable(struct device *d) { (void)d; reconciles++; }
static void pm_runtime_set_active(struct device *d) { (void)d; reconciles++; }
static int pm_runtime_set_suspended(struct device *d) { (void)d; reconciles++; return 0; }

static int nv_rs_gpu_owner_runtime_stop(struct nv_rs_gpu_owner *o)
{
    (void)o;
    stops++;
    if (!no_retire) gp107_retired = true;
    return stop_rc;
}
static bool nv_rs_gpu_owner_gp107_runtime_retired(struct nv_rs_gpu_owner *o) { (void)o; return gp107_retired; }
static bool nv_rs_gpu_owner_runtime_active(struct nv_rs_gpu_owner *o) { (void)o; return true; }
static const bool *nv_rs_gpu_owner_runtime_pm_parked(struct nv_rs_gpu_owner *o)
{
    (void)o;
    static const bool parked = false;
    return &parked;
}
static bool nv_rs_gpu_owner_trylock_diagnostic_open(struct nv_rs_gpu_owner *o) { (void)o; return true; }
static void nv_rs_gpu_owner_unlock_diagnostic_open(struct nv_rs_gpu_owner *o) { (void)o; }
static int nv_rs_gpu_owner_runtime_start(struct nv_rs_gpu_owner *o) { (void)o; runtime_starts++; return 0; }
static bool nv_rs_gpu_owner_runtime_stop_bounded(struct nv_rs_gpu_owner *o, unsigned int ms)
{
    (void)o; (void)ms;
    return !no_retire;
}
static bool nv_rs_gpu_owner_runtime_lost(struct nv_rs_gpu_owner *o) { (void)o; return runtime_lost_flag; }
static bool nv_rs_gpu_owner_stop_lost_runtime(struct nv_rs_gpu_owner *o) { (void)o; return !lost; }
static bool nv_rs_gpu_owner_is_gp107(struct nv_rs_gpu_owner *o) { (void)o; return true; }

static int nv_rs_gpu_pm_runtime_suspend(void *g, bool active, const bool *parked)
{
    (void)g; (void)active; (void)parked;
    if (rt_decision == 1) pm_flags |= PM_FLAG_RUNTIME_SUSPENDED;
    return rt_decision;
}
static int nv_rs_gpu_pm_suspend_begin(void *g, u32 action, bool runtime_was_active, u32 *gpu_id)
{
    (void)g; (void)action; (void)runtime_was_active;
    if (gpu_id) *gpu_id = 0x100;
    if (sys_decision == 1) pm_flags |= PM_FLAG_SUSPENDED;
    return sys_decision;
}
static void nv_rs_gpu_pm_suspend_rollback(void *g) { (void)g; pm_flags = 0; rollbacks++; }
static int nv_rs_gpu_pm_runtime_resume_begin(void *g, u32 *flags)
{
    (void)g;
    if (flags) *flags = 0;
    return (pm_flags & PM_FLAG_RUNTIME_SUSPENDED) != 0 ? 1 : 0;
}
static void nv_rs_gpu_pm_runtime_resume_finish(void *g)
{
    (void)g;
    pm_flags &= ~PM_FLAG_RUNTIME_SUSPENDED;
}
static int nv_rs_gpu_pm_resume_begin(void *g, u32 *flags, u32 *gpu_id)
{
    (void)g;
    if (gpu_id) *gpu_id = 0x100;
    if (flags) *flags = 0;
    return (pm_flags & PM_FLAG_SUSPENDED) != 0 ? 1 : 0;
}
static void nv_rs_gpu_pm_resume_finish(void *g)
{
    (void)g;
    pm_flags &= ~PM_FLAG_SUSPENDED;
    finishes++;
}
static void nv_rs_gpu_pm_resume_fail(void *g) { (void)g; resume_fails++; }
static void nv_rs_gpu_pm_forget_heap_zero(u32 id) { (void)id; forget_heap_zeroes++; }
static bool nv_rs_gpu_pm_is_suspended(const void *g)
{
    (void)g;
    return (pm_flags & PM_FLAG_SUSPENDED) != 0;
}
static int nv_rs_gpu_pm_verify_alive(void *g) { (void)g; return lost ? -EIO : 0; }
static u32 nv_rs_gpu_pm_quarantine_state(u32 id) { (void)id; return quarantine_value; }
static int nv_rs_gpu_pm_retry_retained_cleanup(u32 id) { (void)id; return 0; }
static int nv_rs_gpu_pm_suspend_cleanup(u32 id, bool removing) { (void)id; (void)removing; return 0; }
static void nv_rs_gpu_pm_mark_suspend_teardown_skipped(u32 id) { (void)id; }
static bool nv_rs_ga10x_asleep(u32 id) { (void)id; return false; }
static u32 nv_rs_pdev_gpu_id(struct pci_dev *p) { (void)p; return 0x100; }
static void nv_rs_rmapi_revoke_runtime_userd(u32 id, bool pm_lost)
{
    (void)id;
    userd_revokes++;
    last_userd_lost = pm_lost;
}
static void nv_rs_rmapi_runtime_userd_ready(u32 id, bool verified_pm_resume)
{
    (void)id;
    userd_ready++;
    last_userd_verified = verified_pm_resume;
}
static void nv_rs_rmapi_engine_events_later(void) { engine_events++; }
static void nv_rs_modeset_notify_suspend(u32 id) { (void)id; modeset_suspend_notifies++; }
static void nv_rs_modeset_notify_resume(u32 id) { (void)id; modeset_resumes++; }
static bool nv_rs_runtime_engines(void) { return false; }
static bool nv_rs_gpu_is_diagnostic_only(const void *g) { (void)g; return false; }

static void reset(void)
{
    lost = no_retire = gp107_retired = runtime_lost_flag = false;
    last_userd_lost = last_userd_verified = false;
    quarantine_value = NV_RS_PM_QUARANTINE_NONE;
    rt_decision = sys_decision = 1;
    stop_rc = save_error = set_power_error = enable_mem_error = bus_master_error = 0;
    stops = rollbacks = d3hot_calls = clear_master_calls = disable_device_calls = 0;
    enable_mem_calls = restore_state_calls = saves = userd_revokes = userd_ready = 0;
    engine_events = modeset_resumes = err_schedules = runtime_starts = gen_advances = 0;
    modeset_suspend_notifies = finishes = forget_heap_zeroes = resume_fails = 0;
    reconciles = err_flushes = 0;
    master_enabled = true;
    device_enabled = true;
    pm_flags = 0;
    g_lease.revoked = false;
    g_pdev.current_state = PCI_D0;
    g_pdev.state_saved = true;
}
"""

MAIN = r"""
int main(void)
{
    /* A refusal: the signed Pascal runtime did not retire, so suspend must refuse D3hot
     * entry, roll the PM state machine back, and the automatic resume rollback must be
     * a no-op that leaves the still-owned device powered in D0. */
    reset();
    no_retire = true;
    assert(nv_rs_pmops_runtime_suspend(&g_pdev.dev) == -EBUSY);
    assert(stops == 1 && rollbacks == 1);
    assert(d3hot_calls == 0 && clear_master_calls == 0);
    assert(g_pdev.current_state == PCI_D0);
    assert(enable_mem_calls == 0 && restore_state_calls == 0);
    assert(master_enabled && device_enabled);
    assert(gen_advances == 0 && pm_flags == 0);

    /* Happy path: a retired runtime suspends (Bus Master off, device disabled, state left
     * to the PCI core) and the next runtime resume powers back on and restores Bus Master. */
    reset();
    assert(nv_rs_pmops_runtime_suspend(&g_pdev.dev) == 0);
    assert(gp107_retired && stops == 1 && rollbacks == 0);
    assert(!master_enabled && !device_enabled && saves == 1 && gen_advances == 1);
    assert(!g_pdev.state_saved && d3hot_calls == 0);
    /* Model the PCI core entering D3hot after the callback succeeded. */
    g_pdev.current_state = PCI_D3hot;
    assert(nv_rs_pmops_runtime_resume(&g_pdev.dev) == 0);
    assert(g_pdev.current_state == PCI_D0 && enable_mem_calls >= 1);
    assert(master_enabled && device_enabled && restore_state_calls >= 1);
    assert(pm_flags == 0 && d3hot_calls == 0);

    /* Partial entry failure: the state save failed after Bus Master was cleared and the
     * device disabled. The flags stay recorded (no refusal happened), so the automatic
     * rollback resume runs inside the callback and restores service instead of pushing
     * the device to D3hot. */
    reset();
    save_error = -EIO;
    assert(nv_rs_pmops_runtime_suspend(&g_pdev.dev) == -EBUSY);
    assert(rollbacks == 0 && saves == 1 && d3hot_calls == 0);
    assert(g_pdev.current_state == PCI_D0);
    assert(enable_mem_calls >= 1 && master_enabled && device_enabled);
    assert(restore_state_calls >= 1 && pm_flags == 0);

    /* Anomalous genuine resume: the device really is in D3hot but the Pascal runtime is
     * unretired again. The safety guard must still refuse Bus Master and leave the device
     * in D3hot with recovery scheduled (branch behaviour, unchanged by the fix). */
    reset();
    assert(nv_rs_pmops_runtime_suspend(&g_pdev.dev) == 0);
    g_pdev.current_state = PCI_D3hot;
    gp107_retired = false;
    assert(nv_rs_pmops_runtime_resume(&g_pdev.dev) == -EIO);
    assert(d3hot_calls == 1 && !master_enabled && !device_enabled);
    assert(err_schedules >= 1 && g_pdev.current_state == PCI_D3hot);
    assert(pm_flags & PM_FLAG_RUNTIME_SUSPENDED);

    /* System-suspend refusal: the attempt took the modeset notifier and closed USERD
     * admission before the refusal. The rolled-back state makes nv_rs_pm_do_resume() a
     * no-op, so the refusal itself must pair the notifier back and reopen admission
     * through the unverified path. Bus Master stays untouched: the unretired runtime
     * still owns its DMA, and yanking it from a live owner would stall in-flight
     * transactions. */
    reset();
    no_retire = true;
    assert(nv_rs_pm_do_suspend(&g_pdev.dev, NV_RS_PM_ACTION_STANDBY) == -EIO);
    assert(rollbacks == 1 && d3hot_calls == 0 && clear_master_calls == 0 && gen_advances == 0);
    assert(g_pdev.current_state == PCI_D0 && master_enabled && device_enabled);
    assert(modeset_suspend_notifies == 1 && modeset_resumes == 1);
    assert(userd_revokes == 1 && !last_userd_lost);
    assert(userd_ready == 1 && !last_userd_verified);
    assert(pm_flags == 0 && reconciles == 0);

    /* Control, partial entry failure on the system path: the flags stay recorded, so the
     * unwind predicate excludes it and nv_rs_pm_do_resume()'s full restore performs the
     * pairing itself (verified USERD ready + notifier + runtime PM reconciliation). */
    reset();
    save_error = -EIO;
    assert(nv_rs_pm_do_suspend(&g_pdev.dev, NV_RS_PM_ACTION_STANDBY) == -EIO);
    assert(rollbacks == 0 && saves == 1 && d3hot_calls == 0);
    assert(modeset_suspend_notifies == 1 && modeset_resumes == 1);
    assert(userd_revokes == 1 && userd_ready == 1 && last_userd_verified);
    assert(master_enabled && device_enabled && g_pdev.current_state == PCI_D0);
    assert(reconciles >= 1 && pm_flags == 0);
    return 0;
}
"""


class RuntimePmPascalRefusal(unittest.TestCase):
    def test_refusal_rolls_back_and_never_forces_d3hot(self) -> None:
        source = (ROOT / "kernel-open/nvidia/pci_driver.c").read_text()
        functions = [
            re.search(rf"^static \w+ {name}\([^;{{]*\n{{.*?^}}\n", source, re.S | re.M).group(0)
            for name in (
                "nv_rs_pm_return_to_d3hot", "nv_rs_pm_schedule_runtime_err_recovery",
                "nv_rs_pm_enter_d3hot", "nv_rs_pm_suspend_alive", "nv_rs_pm_suspend_lost",
                "nv_rs_pm_power_on_and_verify", "nv_rs_pm_flush_runtime_err_recovery",
                "nv_rs_pm_mark_runtime_suspended_for_retry",
                "nv_rs_pmops_runtime_resume", "nv_rs_pmops_runtime_suspend",
                "nv_rs_pm_do_resume", "nv_rs_pm_do_suspend")
        ]
        with tempfile.TemporaryDirectory() as directory:
            program = Path(directory, "test")
            Path(directory, "test.c").write_text(PRELUDE + "\n".join(functions) + MAIN)
            subprocess.run(
                [*cc_cmd(), "-std=c2x", "-Wall", "-Wextra", "-Werror",
                 f"{directory}/test.c", "-o", program], check=True)
            run_probe(program, "runtime_pm_pascal_refusal")


if __name__ == "__main__":
    unittest.main()
