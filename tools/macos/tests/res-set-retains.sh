#!/bin/sh
# Checks what MACBOX_RES_REMOVE_LAZY relies on (metal-bridge.sh, res_queue_apply):
# an MTLResidencySet keeps an allocation it holds alive after the caller lets
# its own reference go, also once its removal is staged, until the commit
# that applies the removal; then the allocation is freed. Native, x86_64
# (Rosetta, as the bridge runs) and arm64; needs a Metal device; no Wine.
set -eu
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-res-retains.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
cat > "$tmp/t.m" <<'OBJC'
#import <Metal/Metal.h>
#include <stdio.h>
int main(void)
{
    @autoreleasepool {
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        if (!device) { puts("res-set-retains: no Metal device"); return 1; }
        NSError *error = nil;
        id<MTLResidencySet> set = [device newResidencySetWithDescriptor:[MTLResidencySetDescriptor new] error:&error];
        if (!set) { puts("res-set-retains: no residency set"); return 1; }
        [set requestResidency];
        __weak id<MTLBuffer> kept, removed;
        @autoreleasepool {
            id<MTLBuffer> a = [device newBufferWithLength:1 << 20 options:MTLResourceStorageModeShared];
            id<MTLBuffer> b = [device newBufferWithLength:1 << 20 options:MTLResourceStorageModeShared];
            kept = a;
            removed = b;
            [set addAllocation:a];
            [set addAllocation:b];
            [set commit];
            [set removeAllocation:b];
        }
        if (!kept || !removed) { puts("res-set-retains: FAIL: freed while the set held it (removal not committed)"); return 1; }
        @autoreleasepool { [set commit]; }
        if (!kept || removed) { puts("res-set-retains: FAIL: the committed removal did not free it, or freed the other"); return 1; }
        puts("res-set-retains: ok (alive until the removal's commit, freed by it)");
    }
    return 0;
}
OBJC
for arch in x86_64 arm64; do
    /usr/bin/clang -arch "$arch" -fobjc-arc -O1 -framework Metal -framework Foundation "$tmp/t.m" -o "$tmp/t-$arch"
    printf '%s: ' "$arch"
    "$tmp/t-$arch"
done
