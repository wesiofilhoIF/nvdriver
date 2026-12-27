"""Runtime PM refusal (pci_driver.c): a Pascal suspend that refuses D3hot entry must
leave the GPU powered, and its resume rollback must not force D3hot on still-owned hardware.

Regression for the review finding that `nv_rs_pm_suspend_alive()` refused entry for an
unretired signed Pascal runtime while the caller's automatic `nv_rs_pmops_runtime_resume()`
rollback still ran `nv_rs_pm_power_on_and_verify()`, whose unretired-Pascal guard pushed the
device into D3hot with Bus Master disabled although suspend never entered low power and the
DMA drain was never proven. Stock's dynamic-power wrapper (nv.c:4861-4922 and
rm_transition_dynamic_power in nv-kernel.o_binary, SHA-256 43d59d12...) returns the
transition error and leaves the GPU powered; it never forces a low-power state on failure.

The fake PmState below models the real contract in src/nvidia/kernel/gpu.rs: the begin
functions record the suspended flags before any power change, `nv_rs_gpu_pm_suspend_rollback`
forgets them, and `nv_rs_gpu_pm_runtime_resume_begin` only performs while they are set.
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
typedef int suspend_state_t;
#define EIO 5
#define EBUSY 16
#define EAGAIN 11
#define ENOSYS 38
#define PCI_D0 0
#define PCI_D3hot 3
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
#define PM_FLAG_RUNTIME_SUSPENDED 4u
static u32 pm_flags;
static int rt_decision;

/* Scenario controls and observations. */
static bool lost, no_retire, gp107_retired, runtime_lost_flag;
static u32 quarantine_value;
static int stop_rc, save_error, set_power_error, enable_mem_error, bus_master_error;
static int stops, rollbacks, d3hot_calls, clear_master_calls, disable_device_calls;
static int enable_mem_calls, restore_state_calls, saves, userd_revokes, userd_ready;
static int engine_events, modeset_resumes, err_schedules, runtime_starts, gen_advances;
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
static int nv_rs_gpu_pm_verify_alive(void *g) { (void)g; return lost ? -EIO : 0; }
static u32 nv_rs_gpu_pm_quarantine_state(u32 id) { (void)id; return quarantine_value; }
static int nv_rs_gpu_pm_retry_retained_cleanup(u32 id) { (void)id; return 0; }
static int nv_rs_gpu_pm_suspend_cleanup(u32 id, bool removing) { (void)id; (void)removing; return 0; }
static void nv_rs_gpu_pm_mark_suspend_teardown_skipped(u32 id) { (void)id; }
static bool nv_rs_ga10x_asleep(u32 id) { (void)id; return false; }
static u32 nv_rs_pdev_gpu_id(struct pci_dev *p) { (void)p; return 0x100; }
static void nv_rs_rmapi_revoke_runtime_userd(u32 id, bool l) { (void)id; (void)l; userd_revokes++; }
static void nv_rs_rmapi_runtime_userd_ready(u32 id, bool rdy) { (void)id; (void)rdy; userd_ready++; }
static void nv_rs_rmapi_engine_events_later(void) { engine_events++; }
static void nv_rs_modeset_notify_resume(u32 id) { (void)id; modeset_resumes++; }
static bool nv_rs_runtime_engines(void) { return false; }
static bool nv_rs_gpu_is_diagnostic_only(const void *g) { (void)g; return false; }

static void reset(void)
{
    lost = no_retire = gp107_retired = runtime_lost_flag = false;
    quarantine_value = NV_RS_PM_QUARANTINE_NONE;
    rt_decision = 1;
    stop_rc = save_error = set_power_error = enable_mem_error = bus_master_error = 0;
    stops = rollbacks = d3hot_calls = clear_master_calls = disable_device_calls = 0;
    enable_mem_calls = restore_state_calls = saves = userd_revokes = userd_ready = 0;
    engine_events = modeset_resumes = err_schedules = runtime_starts = gen_advances = 0;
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
                "nv_rs_pm_power_on_and_verify", "nv_rs_pmops_runtime_resume",
                "nv_rs_pmops_runtime_suspend")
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
