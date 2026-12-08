#!/bin/sh
# Native test of the heartbeat probe's bridge half (metal-bridge.sh, the block
# between "heartbeat: begin" and "heartbeat: end"), compiled alone: no Metal,
# no Wine, no title. For each architecture given (default x86_64, which runs
# under Rosetta as the bridge does; arm64 for comparison):
#   1. checks: hb_select against qsort, the p99 rank, a full ring dropping
#      the newest sample, no thread before hb_start and one after it
#   2. 2 s idle: each leg's median / p99 / max (us), and T's touches against
#      the task's fault counter (one zero-fill fault per touch)
#   3. 2 s with a second thread doing bursts of HB_BURST (20000) mprotect
#      toggles on an HB_SLOTS (100000)-entry fragmented mapping (16 KiB
#      aliases of a 16 MiB source, as VM-ZASTOJ's vmlock.c): each leg in the
#      bursts and between them, and its ratio to idle
#   4. the probe thread's processor time (% of one core) and its drops,
#      overruns and errors
# Timings are printed, not asserted (they depend on the machine); the
# checks in 1 and the fault count in 2 are asserted.
#   tools/macos/tests/heartbeat.sh [x86_64|arm64 ...]
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-heartbeat.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
sed -n '/heartbeat: begin/,/heartbeat: end/p' "$root/tools/macos/metal-bridge.sh" > "$tmp/hb.h"
grep -q 'hb_loop' "$tmp/hb.h" || { echo "heartbeat: the probe's block was not found" >&2; exit 1; }
cat > "$tmp/test.c" <<'C'
#include <assert.h>
#include <stdlib.h>
#include <unistd.h>
#include "hb.h"
static struct hb h;
static uint64_t faults(void)
{
    task_events_info_data_t ev;
    mach_msg_type_number_t n = TASK_EVENTS_INFO_COUNT;
    if (task_info(mach_task_self(), TASK_EVENTS_INFO, (task_info_t)&ev, &n) != KERN_SUCCESS) return 0;
    return (uint32_t)ev.faults;
}
static unsigned threads(void)
{
    thread_act_array_t list;
    mach_msg_type_number_t n = 0;
    if (task_threads(mach_task_self(), &list, &n) != KERN_SUCCESS) return 0;
    for (mach_msg_type_number_t i = 0; i < n; i++) mach_port_deallocate(mach_task_self(), list[i]);
    vm_deallocate(mach_task_self(), (vm_address_t)list, n * sizeof(list[0]));
    return n;
}
static int cmpu(const void *a, const void *b)
{
    uint32_t x = *(const uint32_t *)a, y = *(const uint32_t *)b;
    return (x > y) - (x < y);
}
static uint64_t rng = 88172645463325252ull;
static uint64_t xr(void) { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; return rng; }

static void checks(void)
{
    static uint32_t a[400], b[400], c[400];
    for (int n = 1; n <= 400; n += (n < 40 ? 1 : 17)) {
        for (int trial = 0; trial < 20; trial++) {
            for (int i = 0; i < n; i++) a[i] = (uint32_t)(xr() % (trial & 1 ? 7 : 100000));
            memcpy(c, a, n * sizeof(a[0]));
            qsort(c, n, sizeof(c[0]), cmpu);
            int64_t ks[4] = { 0, hb_p99_rank(n), n / 2, n - 1 };
            for (int k = 0; k < 4; k++) {
                memcpy(b, a, n * sizeof(a[0]));
                assert(hb_select(b, n, ks[k]) == c[ks[k]]);
            }
        }
    }
    assert(hb_p99_rank(1) == 0 && hb_p99_rank(4) == 3 && hb_p99_rank(5) == 4 && hb_p99_rank(99) == 98);
    assert(hb_p99_rank(100) == 98 && hb_p99_rank(101) == 99 && hb_p99_rank(200) == 197 && hb_p99_rank(1000) == 989);
    // A full ring drops the new sample, keeps the old ones, counts the drop.
    static struct hb r;
    static struct hb_sample ring[4], out[4];
    r.cap = 4;
    r.ring = ring;
    for (uint64_t t = 1; t <= 6; t++) {
        struct hb_sample s = { t, { 0 } };
        hb_push(&r, &s);
    }
    assert(atomic_load(&r.dropped) == 2);
    assert(hb_drain(&r, out) == 4 && out[0].t == 1 && out[3].t == 4);
    struct hb_sample s7 = { 7, { 0 } };
    hb_push(&r, &s7);
    assert(hb_drain(&r, out) == 1 && out[0].t == 7 && atomic_load(&r.dropped) == 2);
    // hb_stats: max, p99 and the single largest value.
    struct hb_sample f[10];
    memset(f, 0, sizeof(f));
    for (int i = 0; i < 10; i++) {
        f[i].t = 100 + i;
        for (int leg = 0; leg < HB_LEGS; leg++) f[i].v[leg] = (uint32_t)(1000 * (leg + 1) + i);
    }
    f[6].v[HB_T] = 900000;
    uint32_t scratch[10];
    struct hb_stats st;
    hb_stats(f, 10, scratch, &st);
    assert(st.n == 10 && st.n_s == 10 && st.max[HB_R] == 1009 && st.p99[HB_R] == 1009 && st.max[HB_T] == 900000);
    assert(st.worst_leg == HB_T && st.worst_ns == 900000 && st.worst_t == 106);
    // The worst sample is the largest rise above its own leg's minimum: a
    // leg that is high all along (L here) does not win over a T spike.
    for (int i = 0; i < 10; i++) f[i].v[HB_L] = 1000000 + i;
    hb_stats(f, 10, scratch, &st);
    assert(st.worst_leg == HB_T && st.worst_ns == 900000 && st.worst_rise == 900000 - 4000 && st.max[HB_L] == 1000009);
    // S counts only the wakes that spun.
    for (int i = 0; i < 10; i++) f[i].v[HB_S] = (i % 4 == 0) ? (uint32_t)(20000 + i) : 0;
    hb_stats(f, 10, scratch, &st);
    assert(st.n == 10 && st.n_s == 3 && st.max[HB_S] == 20008 && st.p99[HB_S] == 20008);
    puts("heartbeat: checks passed (select, p99 rank, ring drops the newest, stats, worst = largest rise, S only where it spun)");
}

#define MAXS 40000
static struct hb_sample all[MAXS];
static uint8_t tag[MAXS];  // 1 idle, 2 in a burst, 3 between bursts
static uint64_t n_all;
static _Atomic int bursting;
static uint64_t bursts[4096][2];
static _Atomic uint64_t n_bursts;
static mach_vm_address_t src, R;
static uint64_t slots, burst_len;
#define SLOT 16384ull
#define SRC_PAGES 1024ull

static void take(int phase)
{
    uint64_t n = hb_drain(&h, h.copy);
    for (uint64_t i = 0; i < n && n_all < MAXS; i++) {
        all[n_all] = h.copy[i];
        tag[n_all++] = (uint8_t)phase;
    }
}
// "Frames" of 16 ms for `ms`, draining after each.
static void run_phase(int phase, unsigned ms)
{
    for (unsigned t = 0; t < ms; t += 16) {
        usleep(16000);
        take(phase);
    }
}
static void *burster(void *unused)
{
    (void)unused;
    uint64_t k = 0;
    while (atomic_load(&bursting)) {
        uint64_t i = atomic_load(&n_bursts);
        if (i >= 4096) break;
        bursts[i][0] = hb_ns(&h, mach_absolute_time());
        for (uint64_t j = 0; j < burst_len; j++, k++)
            mprotect((void *)(uintptr_t)(R + (xr() % slots) * SLOT), SLOT, (k & 1) ? PROT_READ : (PROT_READ | PROT_WRITE));
        bursts[i][1] = hb_ns(&h, mach_absolute_time());
        atomic_store(&n_bursts, i + 1);
        usleep(100000);
    }
    return NULL;
}
static void stats(const char *arch, const char *what, int want, const double *idle_med, const double *idle_p99,
                  double *med_out, double *p99_out)
{
    static const char *names[HB_LEGS] = { "R", "P", "M", "T", "S", "L" };
    static uint32_t v[MAXS];
    printf("%s %-8s", arch, what);
    uint64_t m = 0;
    for (uint64_t i = 0; i < n_all; i++) m += tag[i] == want;
    printf(" n=%-5llu", (unsigned long long)m);
    if (!m) { puts(""); return; }
    for (int leg = 0; leg < HB_LEGS; leg++) {
        uint64_t k = 0;
        for (uint64_t i = 0; i < n_all; i++)
            if (tag[i] == want && (leg != HB_S || all[i].v[leg] != 0)) v[k++] = all[i].v[leg];
        if (!k) continue;
        qsort(v, k, sizeof(v[0]), cmpu);
        double med = v[k / 2] / 1000.0, p99 = v[hb_p99_rank(k)] / 1000.0, mx = v[k - 1] / 1000.0;
        if (med_out) { med_out[leg] = med; p99_out[leg] = p99; }
        printf(" %s=%.1f/%.1f/%.1f", names[leg], med, p99, mx);
        if (idle_med) printf("(x%.1f/x%.1f)", med / idle_med[leg], p99 / idle_p99[leg]);
    }
    puts("");
}
int main(int argc, char **argv)
{
    (void)argc;
    const char *arch = argv[1];
    slots = strtoull(getenv("HB_SLOTS") ? getenv("HB_SLOTS") : "100000", NULL, 10);
    burst_len = strtoull(getenv("HB_BURST") ? getenv("HB_BURST") : "20000", NULL, 10);
    int translated = 0;
    size_t tl = sizeof(translated);
    if (sysctlbyname("sysctl.proc_translated", &translated, &tl, NULL, 0) != 0) translated = 0;
    checks();
    memset(all, 0, sizeof(all));
    memset(tag, 0, sizeof(tag));
    // Off: nothing runs or is mapped until hb_start; then exactly one thread more
    // (under Rosetta the process has a thread of its own besides main).
    unsigned before = threads();
    assert(before >= 1 && !h.started && !h.ring);
    char err[128] = "";
    if (!hb_start(&h, 2000, err, sizeof(err))) { printf("heartbeat: %s\n", err); return 1; }
    assert(threads() == before + 1);
    memset(h.copy, 0, h.cap * sizeof(h.copy[0]));
    memset(h.scratch, 0, h.cap * sizeof(h.scratch[0]));
    printf("%s start: translated=%d period=%lluus cap=%llu spin=%lluns qos=%#x/%#x\n", arch, translated,
           (unsigned long long)(h.period_ns / 1000), (unsigned long long)h.cap, (unsigned long long)h.spin_ns,
           HB_QOS, h.qos_got);
    usleep(300000);
    take(0);
    uint64_t cpu0 = 0, cpu1 = 0;
    hb_cpu_ns(&h, &cpu0);
    uint64_t w0 = hb_ns(&h, mach_absolute_time());
    uint64_t f0 = faults(), h0 = atomic_load(&h.head), e0 = atomic_load(&h.errors);
    run_phase(1, 2000);
    uint64_t f1 = faults(), h1 = atomic_load(&h.head), e1 = atomic_load(&h.errors);
    uint64_t w1 = hb_ns(&h, mach_absolute_time());
    hb_cpu_ns(&h, &cpu1);
    uint64_t touches = (h1 - h0) - (e1 - e0);
    printf("%s idle: touches=%llu faults=%llu (%.3f per touch) recycles=%llu recycle_max=%.1fus\n", arch,
           (unsigned long long)touches, (unsigned long long)(f1 - f0), (double)(f1 - f0) / (double)touches,
           (unsigned long long)atomic_load(&h.recycles), atomic_load(&h.recycle_max) / 1000.0);
    assert(f1 - f0 + 1 >= touches && f1 - f0 <= touches + 64);
    printf("%s cost: probe cpu %.2f ms over %.2f s = %.2f%% of one core (%.1f us a wake)\n", arch,
           (cpu1 - cpu0) / 1e6, (w1 - w0) / 1e9, 100.0 * (cpu1 - cpu0) / (w1 - w0),
           (cpu1 - cpu0) / 1000.0 / (double)(h1 - h0));
    if (getenv("HB_IDLE_ONLY")) {
        double med[HB_LEGS], p99[HB_LEGS];
        stats(arch, "idle", 1, NULL, NULL, med, p99);
        return 0;
    }
    // The fragmented mapping (not timed by the probe: set up between phases).
    if (mach_vm_allocate(mach_task_self(), &src, SRC_PAGES * SLOT, VM_FLAGS_ANYWHERE)) return 1;
    memset((void *)(uintptr_t)src, 7, SRC_PAGES * SLOT);
    if (mach_vm_allocate(mach_task_self(), &R, slots * SLOT, VM_FLAGS_ANYWHERE)) return 1;
    uint64_t s0 = hb_ns(&h, mach_absolute_time());
    for (uint64_t i = 0; i < slots; i++) {
        mach_vm_address_t a = R + i * SLOT;
        vm_prot_t cur, max;
        if (mach_vm_remap(mach_task_self(), &a, SLOT, 0, VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE, mach_task_self(),
                          src + ((i * 7 + 3) % SRC_PAGES) * SLOT, FALSE, &cur, &max, VM_INHERIT_DEFAULT))
            return 1;
    }
    for (uint64_t i = 0; i < slots; i++) hb_sink += *(volatile char *)(uintptr_t)(R + i * SLOT);
    uint64_t entries = 0;
    for (mach_vm_address_t a = R; a < R + slots * SLOT;) {
        mach_vm_size_t sz = 0;
        vm_region_basic_info_data_64_t info;
        mach_msg_type_number_t cnt = VM_REGION_BASIC_INFO_COUNT_64;
        mach_port_t o;
        mach_vm_address_t q = a;
        if (mach_vm_region(mach_task_self(), &q, &sz, VM_REGION_BASIC_INFO_64, (vm_region_info_t)&info, &cnt, &o)) break;
        if (q >= R + slots * SLOT) break;
        entries++;
        a = q + sz;
    }
    printf("%s mapping: %llu slots, %llu entries, set up in %.0f ms; bursts of %llu mprotect toggles, 100 ms apart\n",
           arch, (unsigned long long)slots, (unsigned long long)entries, (hb_ns(&h, mach_absolute_time()) - s0) / 1e6,
           (unsigned long long)burst_len);
    take(0);
    pthread_t th;
    atomic_store(&bursting, 1);
    pthread_create(&th, NULL, burster, NULL);
    run_phase(2, 2000);
    atomic_store(&bursting, 0);
    pthread_join(th, NULL);
    take(2);
    // Each burst-phase sample: in a burst (2) or between bursts (3).
    uint64_t nb = atomic_load(&n_bursts), burst_ns = 0;
    for (uint64_t b = 0; b < nb; b++) burst_ns += bursts[b][1] - bursts[b][0];
    for (uint64_t i = 0; i < n_all; i++) {
        if (tag[i] != 2) continue;
        int in = 0;
        for (uint64_t b = 0; b < nb && !in; b++) in = all[i].t >= bursts[b][0] && all[i].t <= bursts[b][1];
        tag[i] = in ? 2 : 3;
    }
    printf("%s bursts: %llu, %.1f ms each on average (%.2f us a call)\n", arch, (unsigned long long)nb,
           nb ? burst_ns / 1e6 / nb : 0.0, nb ? burst_ns / 1e3 / (double)(nb * burst_len) : 0.0);
    printf("%s legs in us as median/p99/max (in bursts: (x median ratio/x p99 ratio) against idle)\n", arch);
    double med[HB_LEGS], p99[HB_LEGS];
    stats(arch, "idle", 1, NULL, NULL, med, p99);
    stats(arch, "in-burst", 2, med, p99, NULL, NULL);
    stats(arch, "between", 3, med, p99, NULL, NULL);
    printf("%s totals: samples=%llu dropped=%llu overruns=%llu errors=%llu\n", arch,
           (unsigned long long)atomic_load(&h.head), (unsigned long long)atomic_load(&h.dropped),
           (unsigned long long)atomic_load(&h.overruns), (unsigned long long)atomic_load(&h.errors));
    assert(atomic_load(&h.errors) == 0);
    atomic_store(&h.stop, 1);
    mach_vm_deallocate(mach_task_self(), R, slots * SLOT);
    mach_vm_deallocate(mach_task_self(), src, SRC_PAGES * SLOT);
    return 0;
}
C
[ $# -gt 0 ] || set -- x86_64
for arch in "$@"; do
    # HB_CFLAGS: e.g. -DHB_QOS=QOS_CLASS_USER_INTERACTIVE to try another QoS than the bridge's.
    /usr/bin/clang -arch "$arch" -O2 -Wall -Wno-unused-function ${HB_CFLAGS:-} -I "$tmp" -o "$tmp/hb-$arch" "$tmp/test.c"
    "$tmp/hb-$arch" "$arch"
done
