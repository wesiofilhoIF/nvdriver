"""Runtime/system PM refusal (pci_driver.c): containment, containment, and what a refused
suspend must leave behind.

Regression coverage for review findings across rounds:

1. Refusal rollback (round 1): a Pascal runtime suspend that refused D3hot entry ran the
   caller's automatic ``nv_rs_pmops_runtime_resume()`` rollback; with the suspended flags
   recorded before any power change, that rollback reached
   ``nv_rs_pm_power_on_and_verify()``'s unretired-Pascal guard and forced the device into
   D3hot although suspend never entered low power. Stock returns the transition error and
   leaves the GPU powered (nv.c:4861-4922; rm_transition_dynamic_power disassembly of
   nv-kernel.o_binary, SHA-256 43d59d125312df2cfed9231deb1b77a4dd17fa142470a1f9e46e08eff9a046e5,
   REA objdump evidence ev_7990fbed21a4b9c8354d8e4ed5012530e8d8de67f9e3c7504252584697c18c78).
   The refusal rolls the PmState machine back so the resume rollback is a no-op.

2. Refusal containment (round 3, A1): ``nv_rs_gpu_owner_runtime_stop()`` waits forever and
   JOINS the worker, so at refusal retired=false means the worker is gone with its firmware
   quarantined - the removal path's containment case, never a proven live owner. The
   refusal branch must therefore contain DMA with the existing primitives instead of
   leaving Bus Master enabled: verify the fence (``quiesce_retained_dma``), revoke Bus
   Master for suspend (``revoke_bus_master_for_suspend``, which the next genuine resume
   consumes through its retained-DMA machinery while the automatic rollback's bounded stop
   still succeeds because the worker is joined), keep D0, and report the stop error and
   the fence result. Covered here for BOTH the runtime and the system-sleep path, including
   the fence-unverified variant.

3. Notification unwind (rounds 2-3, M1/minor): the refused system-suspend attempt already
   took the modeset notifier and closed USERD admission. Stock pairs its notifier only with
   the successful power restoration (nvidia_resume, nv.c:4586-4591), which a refusal never
   reaches, so the refusal pairs the notifier back. It must NOT reopen runtime USERD
   admission: only a successful runtime activation publishes it (rmapi_node.c contract; a
   verified PM resume clears the lost latch but never republishes an old runtime), and the
   common refusal state is a joined worker with quarantined firmware that will never run
   again on this boot.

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
#include <string.h>
#include <stdarg.h>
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
/* Capture the last device message so scenarios can assert the diagnostic says
 * exactly what the helpers proved - attempt versus confirmed containment. */
static char g_last_msg[2048];
static void nv_capture_msg(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    (void)vsnprintf(g_last_msg, sizeof(g_last_msg), fmt, ap);
    va_end(ap);
}
#define dev_info(d, fmt, ...) \
    do { \
        (void)(d); \
        nv_capture_msg(fmt, ##__VA_ARGS__); \
    } while (0)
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
static bool quiesce_fence_ok, stop_bounded_fails;
static u32 quarantine_value;
static int stop_rc, save_error, set_power_error, enable_mem_error, bus_master_error;
static int stops, rollbacks, d3hot_calls, clear_master_calls, disable_device_calls;
static int enable_mem_calls, restore_state_calls, saves, userd_revokes, userd_ready;
static int engine_events, modeset_resumes, err_schedules, runtime_starts, gen_advances;
static int modeset_suspend_notifies, finishes, forget_heap_zeroes, resume_fails;
static int reconciles, err_flushes, quiesce_calls, revoke_calls;
static bool last_userd_lost, last_userd_verified;
static bool master_enabled, device_enabled;

static void *pci_get_drvdata(struct pci_dev *p) { (void)p; return &g_owner; }
static void *nv_rs_gpu_owner_state(struct nv_rs_gpu_owner *o) { (void)o; return &g_owner; }
static struct nv_rs_pci *nv_rs_gpu_owner_pci_get(struct nv_rs_gpu_owner *o) { (void)o; return &g_lease; }
static void nv_rs_pci_put(struct nv_rs_pci *p) { (void)p; }
static void nv_rs_pci_advance_suspend_dma_gen(struct nv_rs_pci *p) { (void)p; gen_advances++; }
static bool nv_rs_pci_is_suspend_dma_revoked(struct nv_rs_pci *p) { return p != NULL && p->revoked; }
static bool nv_rs_pci_clear_suspend_dma_revoked(struct nv_rs_pci *p) { bool old = p->revoked; p->revoked = false; return old; }
__attribute__((unused)) static void nv_rs_pci_revoke_bus_master_for_suspend(struct nv_rs_pci *p)
{
    revoke_calls++;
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
/* Removal-path containment primitive: true only when the worker is fully gone AND the
 * DMA fence verified. The worker always is gone here (runtime_stop joins it), so the
 * knob models the fence outcome only. Marked unused-tolerant so this harness also
 * compiles against driver revisions whose refusal branch predates the containment. */
__attribute__((unused)) static bool nv_rs_gpu_owner_quiesce_retained_dma(struct nv_rs_gpu_owner *o)
{
    (void)o;
    quiesce_calls++;
    return quiesce_fence_ok;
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
/* The worker was joined by the wait-forever stop above, so a bounded stop of it always
 * succeeds; the knob models a genuinely stuck worker for other paths. */
static bool nv_rs_gpu_owner_runtime_stop_bounded(struct nv_rs_gpu_owner *o, unsigned int ms)
{
    (void)o; (void)ms;
    return !stop_bounded_fails;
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
__attribute__((unused)) static void nv_rs_rmapi_runtime_userd_ready(u32 id, bool verified_pm_resume)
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
    quiesce_fence_ok = true;
    stop_bounded_fails = false;
    g_last_msg[0] = '\0';
    quarantine_value = NV_RS_PM_QUARANTINE_NONE;
    rt_decision = sys_decision = 1;
    stop_rc = save_error = set_power_error = enable_mem_error = bus_master_error = 0;
    stops = rollbacks = d3hot_calls = clear_master_calls = disable_device_calls = 0;
    enable_mem_calls = restore_state_calls = saves = userd_revokes = userd_ready = 0;
    engine_events = modeset_resumes = err_schedules = runtime_starts = gen_advances = 0;
    modeset_suspend_notifies = finishes = forget_heap_zeroes = resume_fails = 0;
    reconciles = err_flushes = quiesce_calls = revoke_calls = 0;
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
    /* Runtime refusal: the signed Pascal runtime did not retire (worker joined, firmware
     * quarantined), so suspend refuses D3hot entry, CONTAINS DMA with the existing
     * primitives (fence verification + Bus Master revocation), rolls the PM state machine
     * back, and the automatic resume rollback stays a no-op: the device stays powered in
     * D0, never pushed to D3hot, with DMA authority cut. The revoked flag is consumed by
     * the rollback's retained-DMA machinery; the bounded stop of the joined worker
     * succeeds, so no D3hot push happens there either. */
    reset();
    no_retire = true;
    assert(nv_rs_pmops_runtime_suspend(&g_pdev.dev) == -EBUSY);
    assert(stops == 1 && rollbacks == 1);
    assert(quiesce_calls == 1 && revoke_calls == 1);
    assert(!master_enabled && g_lease.revoked);
    assert(d3hot_calls == 0 && g_pdev.current_state == PCI_D0);
    assert(enable_mem_calls == 0 && restore_state_calls == 0 && gen_advances == 0);
    assert(device_enabled && pm_flags == 0);
    /* The diagnostic claims only what the fence helper proved: with a verified
     * fence, drain+readback are reported (plus the disconnected-device caveat)
     * and nothing says "attempted". */
    assert(strstr(g_last_msg, "transactions drained") != NULL);
    assert(strstr(g_last_msg, "succeeds without those checks") != NULL); /* the disconnected-device caveat must be present in the success text */
    assert(strstr(g_last_msg, "WITHOUT confirmation") == NULL);
    assert(strstr(g_last_msg, "left in D0") == NULL); /* no unproven power-state claim */
    assert(strstr(g_last_msg, "not contained") == NULL); /* never claim physical absence of containment */

    /* Runtime refusal with an UNVERIFIED fence: containment still runs (Bus Master is
     * revoked regardless), the state machine still rolls back, and the device still stays
     * in D0 - the fence failure is reported, not guessed away. */
    reset();
    no_retire = true;
    quiesce_fence_ok = false;
    assert(nv_rs_pmops_runtime_suspend(&g_pdev.dev) == -EBUSY);
    assert(quiesce_calls == 1 && revoke_calls == 1 && !master_enabled && g_lease.revoked);
    assert(rollbacks == 1 && d3hot_calls == 0 && g_pdev.current_state == PCI_D0);
    /* Unverified fence: the message must say NOT verified / attempted WITHOUT
     * confirmation and the retained-backing caveat - never claim containment. */
    assert(strstr(g_last_msg, "NOT verified") != NULL);
    assert(strstr(g_last_msg, "ATTEMPTED WITHOUT confirmation") != NULL);
    assert(strstr(g_last_msg, "DMA containment unconfirmed") != NULL); /* indeterminate state must read as unconfirmed containment */
    assert(strstr(g_last_msg, "retaining DMA backing until reboot") != NULL);
    assert(strstr(g_last_msg, "transactions drained") == NULL);
    assert(strstr(g_last_msg, "not contained") == NULL); /* never claim physical absence of containment */
    assert(strstr(g_last_msg, "left in D0") == NULL); /* no unproven power-state claim */
    assert(strstr(g_last_msg, "refused before any D3hot transition") != NULL); /* the path fact that IS provable must be stated */

    /* Happy path: a retired runtime suspends (Bus Master off, device disabled, state left
     * to the PCI core) and the next runtime resume powers back on and restores Bus Master.
     * No containment call belongs on this path. */
    reset();
    assert(nv_rs_pmops_runtime_suspend(&g_pdev.dev) == 0);
    assert(gp107_retired && stops == 1 && rollbacks == 0);
    assert(quiesce_calls == 0 && revoke_calls == 0);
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
     * the device to D3hot. No containment call either: entry began, so the normal restore
     * owns recovery. */
    reset();
    save_error = -EIO;
    assert(nv_rs_pmops_runtime_suspend(&g_pdev.dev) == -EBUSY);
    assert(rollbacks == 0 && saves == 1 && d3hot_calls == 0);
    assert(quiesce_calls == 0 && revoke_calls == 0);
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

    /* System-suspend refusal: same containment as the runtime path, plus the notification
     * unwind - the modeset notifier pairs back, and USERD admission stays CLOSED (only a
     * successful runtime activation publishes it; a joined worker with quarantined firmware
     * must not get USERD mappings back). */
    reset();
    no_retire = true;
    assert(nv_rs_pm_do_suspend(&g_pdev.dev, NV_RS_PM_ACTION_STANDBY) == -EIO);
    assert(rollbacks == 1 && d3hot_calls == 0 && gen_advances == 0);
    assert(quiesce_calls == 1 && revoke_calls == 1 && !master_enabled && g_lease.revoked);
    assert(g_pdev.current_state == PCI_D0 && device_enabled);
    assert(modeset_suspend_notifies == 1 && modeset_resumes == 1);
    assert(userd_revokes == 1 && !last_userd_lost);
    assert(userd_ready == 0 && !last_userd_verified);
    assert(pm_flags == 0 && reconciles == 0);
    /* Same honest diagnostic on the system path (verified fence by default). */
    assert(strstr(g_last_msg, "transactions drained") != NULL);
    assert(strstr(g_last_msg, "succeeds without those checks") != NULL);
    assert(strstr(g_last_msg, "WITHOUT confirmation") == NULL);
    assert(strstr(g_last_msg, "left in D0") == NULL);
    assert(strstr(g_last_msg, "not contained") == NULL);
    assert(strstr(g_last_msg, "refused before any D3hot transition") != NULL);

    /* Control, partial entry failure on the system path: the flags stay recorded, so the
     * unwind predicate excludes it and nv_rs_pm_do_resume()'s full restore performs the
     * pairing itself (verified USERD ready + notifier + runtime PM reconciliation). No
     * containment call: entry began. */
    reset();
    save_error = -EIO;
    assert(nv_rs_pm_do_suspend(&g_pdev.dev, NV_RS_PM_ACTION_STANDBY) == -EIO);
    assert(rollbacks == 0 && saves == 1 && d3hot_calls == 0);
    assert(quiesce_calls == 0 && revoke_calls == 0);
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
