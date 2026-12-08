#!/bin/sh
# Native test of the memory account's bridge half (metal-bridge.sh, the block
# between "acct: begin" and "acct: end"), compiled alone with a test program:
# no Wine, no title. x86_64 (as the bridge runs, under Rosetta) by default;
# arm64 may be given for comparison.
#   1. every reader returns plausible values; the ledger names all resolve
#   2. the identity the PE side relies on: phys_footprint = internal +
#      internal_compressed + iokit_mapped - alternate_accounting(+_compressed)
#      + purgeable_nonvolatile(+_compress) + page_table + the tagged
#      footprints (network, media, graphics, neural; + compressed), within
#      1 MiB, at every step below
#   3. which ledger each kind of memory lands in, 128 MiB each, written
#      through and freed again before the next (never more than 256 MiB
#      live): malloc, an mmap'd file read (file-backed, clean), the same file
#      mapped private and written, a shared MTLBuffer, a private MTLBuffer
#      filled by the GPU, a private MTLTexture, an IOSurface, a shared
#      MTLHeap with one buffer in it, anonymous memory written, then wrapped
#      no-copy (as the bridge's `wrap`), then in a committed residency set;
#      the deltas of every ledger that moved, of task_vm_info's and rusage's
#      footprint, rusage's wired, the malloc zones and the walk's tags;
#      asserted: malloc in internal and in the zones, the file read in
#      external and not in the footprint, the private file write in internal,
#      the wrap adding nothing to the footprint
#   4. the cost of each reader (median and max of 200 reads, us), and the walk
#      on this process and with 50000 extra regions
#   tools/macos/tests/acct.sh [x86_64|arm64 ...]
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-acct.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
sed -n '/acct: begin/,/acct: end/p' "$root/tools/macos/metal-bridge.sh" > "$tmp/acct.h"
grep -q 'acct_led_read' "$tmp/acct.h" || { echo "acct: the block was not found" >&2; exit 1; }
cat > "$tmp/test.m" <<'OBJC'
#import <Metal/Metal.h>
#import <IOSurface/IOSurface.h>
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <sys/mman.h>
#include "acct.h"
#define MIB (1024.0 * 1024.0)
#define STEP (128ull << 20)
static struct acct_led led;
struct snap { int64_t l[AL_N]; uint64_t v[AV_N], r[AR_N]; uint64_t mz_use, mz_alloc; struct acct_tag t[ACCT_TAGS]; };
static uint64_t now(void) { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW); }
static int64_t ledger_sum(const int64_t *l)
{
    int64_t s = 0;
    const int plus[] = { AL_INT, AL_INTC, AL_IOKIT, AL_PNV, AL_PNVC, AL_PT, AL_NETNV, AL_NETNVC, AL_MEDF, AL_MEDFC,
                         AL_GFXF, AL_GFXFC, AL_NEUF, AL_NEUFC };
    for (unsigned i = 0; i < sizeof(plus) / sizeof(plus[0]); i++) if (l[plus[i]] > 0) s += l[plus[i]];
    if (l[AL_ALT] > 0) s -= l[AL_ALT];
    if (l[AL_ALTC] > 0) s -= l[AL_ALTC];
    return s;
}
static void take(struct snap *s)
{
    usleep(300000);
    static struct acct_mz mz[64];
    assert(acct_led_read(&led, s->l));
    assert(acct_vm_read(s->v));
    assert(acct_ru_read(0, s->r));
    unsigned n = acct_mz_read(mz, 64);
    s->mz_use = s->mz_alloc = 0;
    for (unsigned i = 0; i < n && i < 64; i++) { s->mz_use += mz[i].in_use; s->mz_alloc += mz[i].allocated; }
    uint64_t regions, maxc;
    acct_walk(s->t, &regions, &maxc);
    int64_t sum = ledger_sum(s->l);
    int64_t foot = s->l[AL_FOOT];
    if (llabs(sum - foot) > (1 << 20)) {
        fprintf(stderr, "identity: sum %lld != phys_footprint %lld (diff %lld)\n", sum, foot, sum - foot);
        exit(1);
    }
}
static const char *tagname(int t)
{
    switch (t) {
    case 0: return "untagged"; case 1: return "malloc"; case 2: return "malloc_small"; case 3: return "malloc_large";
    case 7: return "malloc_tiny"; case 11: return "malloc_nano"; case 12: return "malloc_medium"; case 21: return "iokit";
    case 30: return "stack"; case 33: return "dylib"; case 88: return "iosurface"; case 100: return "ioaccelerator";
    default: return "";
    }
}
// Prints every ledger that moved by 4 MiB or more, the footprint, zones and tags.
static void delta(const char *what, const struct snap *a, const struct snap *b, int64_t *moved)
{
    printf("%-28s", what);
    for (int k = 0; k < AL_N; k++) {
        int64_t d = b->l[k] - a->l[k];
        moved[k] = d;
        if (k != AL_FOOT && (d >= (4 << 20) || d <= -(4 << 20))) printf(" %s=%+.0f", acct_led_names[k], d / MIB);
    }
    printf(" | foot=%+.0f vm.foot=%+.0f ru.foot=%+.0f ru.wired=%+.0f zones=%+.0f/%+.0f",
           (b->l[AL_FOOT] - a->l[AL_FOOT]) / MIB, ((int64_t)b->v[AV_FOOT] - (int64_t)a->v[AV_FOOT]) / MIB,
           ((int64_t)b->r[AR_FOOT] - (int64_t)a->r[AR_FOOT]) / MIB, ((int64_t)b->r[AR_WIRED] - (int64_t)a->r[AR_WIRED]) / MIB,
           ((int64_t)b->mz_use - (int64_t)a->mz_use) / MIB, ((int64_t)b->mz_alloc - (int64_t)a->mz_alloc) / MIB);
    printf(" | tags(dirty+swapped):");
    for (int t = 0; t < ACCT_TAGS; t++) {
        int64_t d = (int64_t)(b->t[t].dirty + b->t[t].swapped) - (int64_t)(a->t[t].dirty + a->t[t].swapped);
        int64_t dr = (int64_t)b->t[t].resident - (int64_t)a->t[t].resident;
        if (d >= (4 << 20) || d <= -(4 << 20) || dr >= (4 << 20) || dr <= -(4 << 20))
            printf(" %d%s%s=%+.0f(res %+.0f)", t, *tagname(t) ? ":" : "", tagname(t), d / MIB, dr / MIB);
    }
    printf("\n");
}
static void touch(volatile char *p, uint64_t len) { for (uint64_t i = 0; i < len; i += 4096) p[i] = (char)(i >> 12 | 1); }
static uint64_t sink;
static void readall(volatile const char *p, uint64_t len) { for (uint64_t i = 0; i < len; i += 4096) sink += p[i]; }
static int cmp64(const void *a, const void *b) { uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b; return (x > y) - (x < y); }
static void cost(const char *what, int which)
{
    static uint64_t ns[200];
    static struct acct_mz mz[64];
    static struct acct_tag tags[ACCT_TAGS];
    int64_t l[AL_N];
    uint64_t v[AV_N], r[AR_N], regions = 0, maxc = 0, maxall = 0;
    int reps = which == 4 ? 20 : 200;
    for (int i = 0; i < reps; i++) {
        uint64_t t0 = now();
        switch (which) {
        case 0: acct_led_read(&led, l); break;
        case 1: acct_vm_read(v); break;
        case 2: acct_ru_read(0, r); break;
        case 3: acct_mz_read(mz, 64); break;
        case 4: acct_walk(tags, &regions, &maxc); if (maxc > maxall) maxall = maxc; break;
        }
        ns[i] = now() - t0;
    }
    qsort(ns, reps, sizeof(ns[0]), cmp64);
    printf("cost %-34s median %8.1f us  max %8.1f us%s", what, ns[reps / 2] / 1e3, ns[reps - 1] / 1e3,
           which == 4 ? "" : "\n");
    if (which == 4) printf("  (%llu regions, longest call %.1f us)\n", regions, maxall / 1e3);
}
int main(int argc, char **argv)
{
    (void)argc; (void)argv;
    @autoreleasepool {
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        assert(dev);
        id<MTLCommandQueue> q = [dev newCommandQueue];
        int64_t m[AL_N];
        struct snap *a = calloc(1, sizeof(*a)), *b = calloc(1, sizeof(*b));
        // 1. plausible values
        take(a);
        int missing = 0;
        for (int k = 0; k < AL_N; k++) if (a->l[k] < 0) { printf("ledger %s: not on this kernel\n", acct_led_names[k]); missing++; }
        assert(missing == 0);
        assert(a->l[AL_FOOT] > (1 << 20) && a->l[AL_INT] > 0 && a->l[AL_PT] > 0);
        assert(a->v[AV_FOOT] > 0 && a->v[AV_RES] > 0 && a->v[AV_REV] == TASK_VM_INFO_COUNT);
        assert(a->r[AR_FOOT] > 0 && a->r[AR_RES] > 0);
        assert(a->mz_use > 0 && a->mz_alloc >= a->mz_use);
        printf("start: foot=%.1f int=%.1f iokit=%.1f pt=%.1f wired=%.1f gfx=%.1f MiB, task_vm_info rev count %u, zones %.1f/%.1f MiB\n",
               a->l[AL_FOOT] / MIB, a->l[AL_INT] / MIB, a->l[AL_IOKIT] / MIB, a->l[AL_PT] / MIB, a->l[AL_WIRED] / MIB,
               a->l[AL_GFXF] / MIB, (unsigned)a->v[AV_REV], a->mz_use / MIB, a->mz_alloc / MIB);
        // 3. where each kind lands
        @autoreleasepool {   // malloc
            take(a);
            char *p = malloc(STEP);
            touch(p, STEP);
            take(b);
            delta("malloc 128 MiB", a, b, m);
            assert(m[AL_INT] > (int64_t)(STEP * 9 / 10) && m[AL_FOOT] > (int64_t)(STEP * 9 / 10));
            assert((int64_t)(b->mz_use - a->mz_use) > (int64_t)(STEP * 9 / 10));
            free(p);
        }
        const char *dir = getenv("TMPDIR");
        char fpath[1024];
        snprintf(fpath, sizeof(fpath), "%s/macbox-acct-file.XXXXXX", dir && *dir ? dir : "/tmp");
        int fd = mkstemp(fpath);
        assert(fd >= 0);
        unlink(fpath);
        {
            static char chunk[1 << 20];
            memset(chunk, 0x5a, sizeof(chunk));
            for (uint64_t i = 0; i < STEP; i += sizeof(chunk)) assert(write(fd, chunk, sizeof(chunk)) == (ssize_t)sizeof(chunk));
            fsync(fd);
        }
        @autoreleasepool {   // file mapped shared, read
            take(a);
            char *p = mmap(NULL, STEP, PROT_READ, MAP_SHARED, fd, 0);
            assert(p != MAP_FAILED);
            readall(p, STEP);
            take(b);
            delta("file mmap shared, read", a, b, m);
            assert(m[AL_EXT] > (int64_t)(STEP / 2) && m[AL_FOOT] < (int64_t)(STEP / 10));
            munmap(p, STEP);
        }
        @autoreleasepool {   // file mapped private, written
            take(a);
            char *p = mmap(NULL, STEP, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
            assert(p != MAP_FAILED);
            touch(p, STEP);
            take(b);
            delta("file mmap private, written", a, b, m);
            assert(m[AL_INT] > (int64_t)(STEP * 9 / 10));
            munmap(p, STEP);
        }
        close(fd);
        @autoreleasepool {   // shared MTLBuffer written by the CPU
            take(a);
            id<MTLBuffer> buf = [dev newBufferWithLength:STEP options:MTLResourceStorageModeShared];
            touch(buf.contents, STEP);
            take(b);
            delta("MTLBuffer shared, CPU", a, b, m);
            buf = nil;
        }
        @autoreleasepool {   // private MTLBuffer filled by the GPU
            take(a);
            id<MTLBuffer> buf = [dev newBufferWithLength:STEP options:MTLResourceStorageModePrivate];
            id<MTLCommandBuffer> cb = [q commandBuffer];
            id<MTLBlitCommandEncoder> e = [cb blitCommandEncoder];
            [e fillBuffer:buf range:NSMakeRange(0, STEP) value:7];
            [e endEncoding];
            [cb commit];
            [cb waitUntilCompleted];
            take(b);
            delta("MTLBuffer private, GPU fill", a, b, m);
            buf = nil;
        }
        @autoreleasepool {   // private MTLTexture cleared by the GPU (4096 x 8192 RGBA8 = 128 MiB)
            take(a);
            MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm
                                                                                         width:4096 height:8192 mipmapped:NO];
            d.storageMode = MTLStorageModePrivate;
            d.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
            id<MTLTexture> t = [dev newTextureWithDescriptor:d];
            MTLRenderPassDescriptor *rp = [MTLRenderPassDescriptor renderPassDescriptor];
            rp.colorAttachments[0].texture = t;
            rp.colorAttachments[0].loadAction = MTLLoadActionClear;
            rp.colorAttachments[0].storeAction = MTLStoreActionStore;
            id<MTLCommandBuffer> cb = [q commandBuffer];
            [[cb renderCommandEncoderWithDescriptor:rp] endEncoding];
            [cb commit];
            [cb waitUntilCompleted];
            take(b);
            delta("MTLTexture private, GPU clear", a, b, m);
            t = nil;
        }
        @autoreleasepool {   // IOSurface written by the CPU (8192 x 4096 x 4 B = 128 MiB)
            take(a);
            NSDictionary *props = @{ (id)kIOSurfaceWidth: @8192, (id)kIOSurfaceHeight: @4096,
                                     (id)kIOSurfaceBytesPerElement: @4, (id)kIOSurfacePixelFormat: @(0x42475241) };
            IOSurfaceRef s = IOSurfaceCreate((__bridge CFDictionaryRef)props);
            assert(s);
            IOSurfaceLock(s, 0, NULL);
            touch(IOSurfaceGetBaseAddress(s), IOSurfaceGetAllocSize(s));
            IOSurfaceUnlock(s, 0, NULL);
            take(b);
            delta("IOSurface, CPU", a, b, m);
            CFRelease(s);
        }
        @autoreleasepool {   // a shared MTLHeap (as the bridge's 256 MiB buffer heaps) with one buffer, CPU-written
            take(a);
            MTLHeapDescriptor *hd = [MTLHeapDescriptor new];
            hd.storageMode = MTLStorageModeShared;
            hd.size = STEP;
            id<MTLHeap> h = [dev newHeapWithDescriptor:hd];
            id<MTLBuffer> buf = [h newBufferWithLength:STEP / 2 options:MTLResourceStorageModeShared];
            touch(buf.contents, STEP / 2);
            take(b);
            delta("MTLHeap shared 128, 64 written", a, b, m);
            buf = nil;
            h = nil;
        }
        @autoreleasepool {   // title memory wrapped no-copy (as the bridge's `wrap`), written, then made resident in a residency set
            take(a);
            char *p = mmap(NULL, STEP, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
            assert(p != MAP_FAILED);
            touch(p, STEP);
            take(b);
            delta("anon mmap, written", a, b, m);
            take(a);
            id<MTLBuffer> w = [dev newBufferWithBytesNoCopy:p length:STEP options:MTLResourceStorageModeShared deallocator:nil];
            assert(w);
            take(b);
            delta("  + wrapped no-copy", a, b, m);
            assert(llabs(m[AL_FOOT]) < (8 << 20));
            take(a);
            MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
            id<MTLResidencySet> rs = [dev newResidencySetWithDescriptor:rd error:nil];
            [rs addAllocation:w];
            [rs commit];
            [rs requestResidency];
            take(b);
            delta("  + in a committed set", a, b, m);
            printf("  set allocatedSize %.1f MiB, device currentAllocatedSize %.1f MiB\n", rs.allocatedSize / MIB,
                   dev.currentAllocatedSize / MIB);
            [rs endResidency];
            rs = nil;
            w = nil;
            munmap(p, STEP);
        }
        take(a);
        printf("end: foot=%.1f iokit=%.1f gfx=%.1f wired=%.1f MiB\n", a->l[AL_FOOT] / MIB, a->l[AL_IOKIT] / MIB,
               a->l[AL_GFXF] / MIB, a->l[AL_WIRED] / MIB);
        // 4. cost
        cost("ledger (acct_led_read)", 0);
        cost("task_vm_info (acct_vm_read)", 1);
        cost("proc_pid_rusage (acct_ru_read)", 2);
        cost("malloc zones (acct_mz_read)", 3);
        cost("walk (acct_walk)", 4);
        // 50000 extra regions: alternate pages of a 100000-page mapping read-only.
        uint64_t len = 100000ull * 16384;
        char *frag = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
        assert(frag != MAP_FAILED);
        for (uint64_t i = 0; i < 100000; i += 2) mprotect(frag + i * 16384, 16384, PROT_READ);
        cost("walk, +50000 regions", 4);
        munmap(frag, len);
        free(a);
        free(b);
    }
    printf("acct: ok\n");
    return 0;
}
OBJC
for arch in "${@:-x86_64}"; do
    /usr/bin/clang -arch "$arch" -O2 -fobjc-arc -Wall -Werror -I"$tmp" -o "$tmp/test-$arch" "$tmp/test.m" \
        -framework Metal -framework IOSurface -framework Foundation
    echo "== $arch"
    "$tmp/test-$arch"
done
