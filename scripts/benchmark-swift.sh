#!/bin/bash
# Run from anywhere. Optional argument selects an odd sample count (default 5).
# KILN_SWIFT_BENCH_ROUNDS (default 5, odd) repeats the HEAD/checkout pair
# interleaved (ABBA) and reports the median of the per-round medians. A single
# sequential pass per binary is not reproducible on a loaded host: identical
# HEAD and checkout sources measured -29%..+44% that way, which is pure drift
# between the two runs, not a code difference.
set -euo pipefail
cd "$(dirname "$0")/.."
runs=${1:-5}
rounds=${KILN_SWIFT_BENCH_ROUNDS:-5}
if [[ $# -gt 1 || ! $runs =~ ^[1-9][0-9]*$ ]] || (( runs % 2 == 0 )); then
    echo "Usage: $0 [positive odd sample count]" >&2
    exit 2
fi
if [[ ! $rounds =~ ^[1-9][0-9]*$ ]] || (( rounds % 2 == 0 )); then
    echo "KILN_SWIFT_BENCH_ROUNDS must be a positive odd integer" >&2
    exit 2
fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
base=$(git rev-parse HEAD)
swiftc --version
echo "Median milliseconds over $runs samples after one warmup, median of $rounds interleaved rounds, HEAD $base"
for version in HEAD checkout; do
    dir="$tmp/$version"
    mkdir "$dir"
    for model in LogRing PTYProtocol TerminalBuffer VTParser; do
        source="app/Sources/Models/$model.swift"
        if [[ $version == HEAD ]]; then
            git show "$base:$source" > "$dir/$model.swift"
        else
            cp "$source" "$dir/"
        fi
    done
    swiftc -O -whole-module-optimization -parse-as-library "$dir"/*.swift \
        scripts/SwiftBenchmark.swift -o "$dir/bench"
done
: >"$tmp/HEAD/results"
: >"$tmp/checkout/results"
for ((round = 1; round <= rounds; round++)); do
    # ABBA: alternate which binary runs first so host drift is shared rather
    # than charged to whichever version ran second.
    if ((round % 2 == 1)); then
        order=(HEAD checkout)
    else
        order=(checkout HEAD)
    fi
    for version in "${order[@]}"; do
        "$tmp/$version/bench" "$runs" >>"$tmp/$version/results"
    done
done
awk -v headfile="$tmp/HEAD/results" -v checkoutfile="$tmp/checkout/results" '
function median_of(values,    n, i, j, t, parts) {
    n = split(values, parts, " ")
    for (i = 2; i <= n; i++) {
        t = parts[i]; j = i - 1
        while (j >= 1 && parts[j] > t) { parts[j + 1] = parts[j]; j-- }
        parts[j + 1] = t
    }
    return parts[int((n + 1) / 2)]
}
BEGIN {
    for (f = 0; f < 2; f++) {
        file = (f == 0 ? headfile : checkoutfile)
        ver = (f == 0 ? "head" : "checkout")
        while ((getline line < file) > 0) {
            if (split(line, p, /[[:space:]]+/) != 3 || p[2] <= 0) exit 1
            if (!(p[1] in seen)) { seen[p[1]] = 1; order[++nkeys] = p[1] }
            k = p[1] SUBSEP ver
            vals[k] = (k in vals ? vals[k] " " p[2] : p[2])
            counts[k]++
            if (!(k in chk)) chk[k] = p[3]
        }
        close(file)
    }
    printf "%-23s %10s %10s %10s %s\n", "workload", "HEAD", "checkout", "time delta", "checksum"
}
END {
    if (!nkeys) exit 1
    for (i = 1; i <= nkeys; i++) {
        key = order[i]
        hk = key SUBSEP "head"; ck = key SUBSEP "checkout"
        if (counts[hk] != counts[ck]) exit 1
        hm = median_of(vals[hk]); cm = median_of(vals[ck])
        printf "%-23s %10.3f %10.3f %+9.1f%% %s", key, hm, cm, 100 * (cm / hm - 1), chk[hk]
        if (chk[hk] != chk[ck]) { printf " -> %s (changed)", chk[ck]; changed = 1 }
        print ""
    }
    if (changed) exit 1
}'
