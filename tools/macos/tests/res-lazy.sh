#!/bin/sh
# Unit test of the residency commit rule (metal-bridge.sh, the block between
# "res_lazy: begin" and "res_lazy: end": res_commit_sets, which the bridge's
# commit_residency_locked calls on every path), compiled alone with fake set
# operations. Checks MACBOX_RES_REMOVE_LAZY off (today's rule, the gate) and
# on (slices with additions, small slices on short presents only, nothing on
# long frames, everything past the shared byte limit). Native clang, no
# Metal, no Wine.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/macbox-res-lazy.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
sed -n '/res_lazy: begin/,/res_lazy: end/p' "$root/tools/macos/metal-bridge.sh" > "$tmp/rule.h"
grep -q 'res_commit_sets' "$tmp/rule.h" || { echo "res-lazy: the rule's block was not found" >&2; exit 1; }
cat > "$tmp/test.c" <<'C'
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include "rule.h"
typedef unsigned long long u64;
// The fakes record what the rule asked of the sets.
struct log { u64 applied[2]; int commits[2]; int last_path; };
static void apply(void *ctx, int set, u64 n) { ((struct log *)ctx)->applied[set] += n; }
static void commit(void *ctx, int set, int path) { struct log *l = ctx; l->commits[set]++; l->last_path = path; }
static const u64 MiB = 1ull << 20, MS = 1000000ull;
static int present(struct res_lazy *z, struct res_set *s, struct log *l, u64 frame, u64 frame_ns, u64 held)
{
    struct res_ops_cb ops = { l, apply, commit };
    return res_commit_sets(z, s, (frame & 31) == 0 ? 1 : 64, RP_PRESENT, frame_ns, held, &ops);
}
static int batch(struct res_lazy *z, struct res_set *s, struct log *l, u64 held)
{
    struct res_ops_cb ops = { l, apply, commit };
    return res_commit_sets(z, s, 0, RP_BATCH, 0, held, &ops);
}
int main(void)
{
    // Off: today's rule. Applied removals commit at 64 (1 on every 32nd
    // frame); additions always; nothing is applied by the rule; a queue (which
    // cannot fill with it off) is never touched.
    {
        struct res_lazy z = { 0, 256, 1024 * MiB, 50 * MS, { 0 } };
        struct res_set s[2] = { { 0, 0, 0, 0 }, { 0, 2773, 0, 0 } };
        struct log l = { { 0 }, { 0 }, 0 };
        assert(present(&z, s, &l, 2586, 500 * MS, 0) == 1 && l.commits[1] == 1 && s[1].removed == 0);
        s[1].removed = 10;
        assert(present(&z, s, &l, 2587, 0, 0) == 0);
        assert(present(&z, s, &l, 2592, 0, 0) == 1);
        s[0].added = 1;
        s[1].queued = 5000;
        assert(batch(&z, s, &l, 1ull << 40) == 1 && l.commits[0] == 1 && s[1].queued == 5000);
        assert(l.applied[0] == 0 && l.applied[1] == 0);
        assert(z.stat[0] == 0 && z.stat[1] == 0 && z.stat[2] == 0 && z.stat[3] == 0);
    }
    // On: 3102 queued removals. A long frame's present commits none; short
    // presents commit them 256 at a time; a commit with additions carries a slice.
    {
        struct res_lazy z = { 1, 256, 1024 * MiB, 50 * MS, { 0 } };
        struct res_set s[2] = { { 0, 0, 0, 0 }, { 0, 0, 3102, 870 * MiB } };
        struct log l = { { 0 }, { 0 }, 0 };
        assert(present(&z, s, &l, 2586, 400 * MS, 870 * MiB) == 0);
        assert(l.applied[1] == 0 && z.stat[3] == 1);
        assert(present(&z, s, &l, 2587, 30 * MS, 870 * MiB) == 1);
        assert(l.applied[1] == 256 && s[1].queued == 3102 - 256 && l.last_path == RP_PRESENT && z.stat[0] == 1);
        s[1].added = 1;
        assert(batch(&z, s, &l, 0) == 1);
        assert(l.applied[1] == 512 && z.stat[1] == 256 && l.last_path == RP_BATCH);
        // Short presents drain the rest in slices; never more than 256 a commit.
        u64 f = 2588, before;
        while (s[1].queued >= 64) {
            before = l.applied[1];
            assert(present(&z, s, &l, f++, 20 * MS, 0) == 1);
            assert(l.applied[1] - before <= 256);
        }
        // Fewer than 64 wait for every 32nd frame, as today.
        assert(s[1].queued > 0);
        while ((f & 31) != 0) assert(present(&z, s, &l, f++, 20 * MS, 0) == 0);
        assert(present(&z, s, &l, f, 20 * MS, 0) == 1 && s[1].queued == 0 && l.applied[1] == 3102);
    }
    // On: past the shared byte limit everything queued is committed, on any path, long frame or not.
    {
        struct res_lazy z = { 1, 256, 1024 * MiB, 50 * MS, { 0 } };
        struct res_set s[2] = { { 0, 0, 100, 30 * MiB }, { 0, 0, 3000, 900 * MiB } };
        struct log l = { { 0 }, { 0 }, 0 };
        assert(present(&z, s, &l, 7, 400 * MS, 1023 * MiB) == 0 && z.stat[3] == 2);
        assert(present(&z, s, &l, 8, 400 * MS, 1024 * MiB) == 2);
        assert(l.applied[0] == 100 && l.applied[1] == 3000 && z.stat[2] == 1);
        s[1].queued = 10;
        assert(batch(&z, s, &l, 2048 * MiB) == 1 && s[1].queued == 0 && l.last_path == RP_BATCH);
    }
    // On: a set's additions carry its own queue only; the other set's waits.
    {
        struct res_lazy z = { 1, 256, 1024 * MiB, 50 * MS, { 0 } };
        struct res_set s[2] = { { 0, 0, 70, 0 }, { 1, 0, 0, 0 } };
        struct log l = { { 0 }, { 0 }, 0 };
        assert(batch(&z, s, &l, 0) == 1 && l.commits[1] == 1 && l.commits[0] == 0 && s[0].queued == 70);
    }
    puts("res-lazy: ok");
    return 0;
}
C
/usr/bin/clang -std=c11 -Wall -Wextra -Werror -O1 -I"$tmp" -o "$tmp/test" "$tmp/test.c"
"$tmp/test"
