#!/bin/bash
# Run from anywhere. Optional argument selects an odd sample count (default 5).
set -euo pipefail
cd "$(dirname "$0")/.."
runs=${1:-5}
if [[ $# -gt 1 || ! $runs =~ ^[1-9][0-9]*$ ]] || (( runs % 2 == 0 )); then
    echo "Usage: $0 [positive odd sample count]" >&2
    exit 2
fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
base=$(git rev-parse HEAD)
swiftc --version
echo "Median milliseconds over $runs samples after one warmup, HEAD $base"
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
for version in HEAD checkout; do
    "$tmp/$version/bench" "$runs" > "$tmp/$version/results"
done
paste "$tmp/HEAD/results" "$tmp/checkout/results" | awk '
BEGIN { printf "%-23s %10s %10s %10s %s\n", "workload", "HEAD", "checkout", "time delta", "checksum" }
{
    if (NF != 6 || $1 != $4 || $2 <= 0) exit 1
    printf "%-23s %10.3f %10.3f %+9.1f%% %s", $1, $2, $5, 100*($5/$2-1), $3
    if ($3 != $6) { printf " -> %s (changed)", $6; changed=1 }
    print ""
}
END { if (!NR || changed) exit 1 }'
