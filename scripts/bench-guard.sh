#!/usr/bin/env bash
# Same-runner A/B benchmark regression guard (#65).
#
# Builds `profile-pipeline` at BASE_REF and at the current checkout, generates one fixed-seed
# project with the current checkout's generator, then runs both binaries interleaved and compares
# median end-to-end wall time. Exits 1 when the head median exceeds the base median by more than
# BENCH_GUARD_THRESHOLD_PERCENT.
#
# Usage: scripts/bench-guard.sh BASE_REF
# Environment (defaults in parentheses):
#   BENCH_GUARD_TIER (large)               xtask size tier
#   BENCH_GUARD_SEED (630063)              project seed
#   BENCH_GUARD_SAMPLES (15)               runs per binary
#   BENCH_GUARD_THRESHOLD_PERCENT (15)     allowed median slowdown
#   BENCH_GUARD_TIMEOUT_SECONDS (120)      limit for one run
#   BENCH_GUARD_DIR (target/bench-guard)   scratch directory
#   BENCH_GUARD_BASE_TARGET (target/bench-guard-base)  Cargo target directory for the base build
set -euo pipefail

if [[ $# != 1 ]]; then
    echo "usage: $0 BASE_REF" >&2
    exit 2
fi
base_ref=$1
tier=${BENCH_GUARD_TIER:-large}
seed=${BENCH_GUARD_SEED:-630063}
samples=${BENCH_GUARD_SAMPLES:-15}
threshold=${BENCH_GUARD_THRESHOLD_PERCENT:-15}
run_timeout=${BENCH_GUARD_TIMEOUT_SECONDS:-120}
root=$(git rev-parse --show-toplevel)
dir=${BENCH_GUARD_DIR:-$root/target/bench-guard}

base_sha=$(git rev-parse --verify "$base_ref^{commit}")
head_sha=$(git rev-parse HEAD)
echo "base=$base_sha head=$head_sha tier=$tier seed=$seed samples=$samples threshold=${threshold}%"

rm -rf "$dir"
mkdir -p "$dir"
base_tree=$dir/base-src
cleanup()
{
    git -C "$root" worktree remove --force "$base_tree" >/dev/null 2>&1 || true
}
trap cleanup EXIT
git -C "$root" worktree add --detach "$base_tree" "$base_sha" >/dev/null

build=(cargo build --locked --release -p convex-typegen-bench --bin profile-pipeline)
(cd "$root" && "${build[@]}" && cargo build --locked --release -p xtask)
cp "$root/target/release/profile-pipeline" "$dir/head-bin"
# The base builds in its own target directory. Sharing one would let Cargo reuse the head's
# workspace artifacts, because fingerprints for the same package path compare file mtimes.
base_target=${BENCH_GUARD_BASE_TARGET:-$root/target/bench-guard-base}
(cd "$base_tree" && CARGO_TARGET_DIR="$base_target" "${build[@]}")
cp "$base_target/release/profile-pipeline" "$dir/base-bin"
if cmp -s "$dir/base-bin" "$dir/head-bin" && [[ $base_sha != "$head_sha" ]]; then
    echo "note: base and head binaries are identical"
fi

"$root/target/release/xtask" "$tier" --seed "$seed" --out "$dir/project"

run_once()
{
    local bin=$1 out=$2
    local line
    if ! line=$(timeout "$run_timeout" "$bin" "$dir/project" "$out" | grep '^PIPELINE_WALL_NS='); then
        echo "run failed or exceeded ${run_timeout}s: $bin" >&2
        return 1
    fi
    echo "${line#PIPELINE_WALL_NS=}"
}

# Warm the file cache and check both binaries agree on output before timing.
run_once "$dir/base-bin" "$dir/base.rs" >/dev/null
run_once "$dir/head-bin" "$dir/head.rs" >/dev/null
if ! cmp -s "$dir/base.rs" "$dir/head.rs"; then
    echo "note: generated output differs between base and head (expected for codegen changes)"
fi

: >"$dir/base.ns"
: >"$dir/head.ns"
for ((i = 0; i < samples; i++)); do
    # Alternate which binary goes first so drift affects both equally.
    if ((i % 2 == 0)); then
        run_once "$dir/base-bin" "$dir/base.rs" >>"$dir/base.ns"
        run_once "$dir/head-bin" "$dir/head.rs" >>"$dir/head.ns"
    else
        run_once "$dir/head-bin" "$dir/head.rs" >>"$dir/head.ns"
        run_once "$dir/base-bin" "$dir/base.rs" >>"$dir/base.ns"
    fi
done

median()
{
    sort -n "$1" | awk '{v[NR] = $1} END {print (NR % 2) ? v[(NR + 1) / 2] : int((v[NR / 2] + v[NR / 2 + 1]) / 2)}'
}
base_median=$(median "$dir/base.ns")
head_median=$(median "$dir/head.ns")
change=$(awk -v b="$base_median" -v h="$head_median" 'BEGIN {printf "%.2f", (h - b) * 100 / b}')

summary=$(
    cat <<EOF
| | Median wall | Samples |
| --- | ---: | ---: |
| base \`${base_sha:0:12}\` | $(awk -v n="$base_median" 'BEGIN {printf "%.1f ms", n / 1e6}') | $samples |
| head \`${head_sha:0:12}\` | $(awk -v n="$head_median" 'BEGIN {printf "%.1f ms", n / 1e6}') | $samples |

Change: **${change}%** (threshold +${threshold}%, tier \`$tier\`, seed \`$seed\`).
EOF
)
echo "$summary"
if [[ -n ${GITHUB_STEP_SUMMARY:-} ]]; then
    {
        echo "### Benchmark regression guard"
        echo
        echo "$summary"
    } >>"$GITHUB_STEP_SUMMARY"
fi

if awk -v c="$change" -v t="$threshold" 'BEGIN {exit !(c > t)}'; then
    echo "REGRESSION: head median is ${change}% slower than base (threshold ${threshold}%)" >&2
    exit 1
fi
echo "OK: within threshold"
