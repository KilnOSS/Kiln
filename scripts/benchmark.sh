#!/usr/bin/env bash
# Benchmark Kiln's runtime paths against OrbStack on this Mac.
#
# Safety model:
#   * OrbStack is measured READ-ONLY. This script only runs `docker version`,
#     `docker ps -a` and reads its processes with `ps`. It never creates,
#     starts, stops, pulls or deletes anything on OrbStack.
#   * Every container created here is named kiln-check-bench-<date>-<n> and
#     is deleted by a trap on exit. Nothing else is touched.
#   * No image is ever pulled; a workload whose image is missing is skipped.
#   * No prune, no `orb stop`, no runtime shutdown, no writes to ~/.kiln.
#
# Usage:
#   scripts/benchmark.sh
#
# Environment overrides:
#   KILN_BENCH_RUNS         timed runs per latency/start case (default 10)
#   KILN_BENCH_MOUNT_RUNS   bind-mount runs (default 10)
#   KILN_BENCH_MOUNT_MB     payload per bind-mount run in MiB (default 100)
#   KILN_ENGINE             kiln-engine binary (default engine/target/release)
#   CONTAINER               Apple container CLI (default /usr/local/bin/container)
#   DOCKER                  docker CLI (default docker)

set -euo pipefail

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"

CONTAINER="${CONTAINER:-/usr/local/bin/container}"
DOCKER="${DOCKER:-docker}"
ENGINE="${KILN_ENGINE:-$REPO_ROOT/engine/target/release/kiln-engine}"
RUNS="${KILN_BENCH_RUNS:-10}"
MOUNT_RUNS="${KILN_BENCH_MOUNT_RUNS:-10}"
MOUNT_MB="${KILN_BENCH_MOUNT_MB:-100}"

FIXTURE_PREFIX="kiln-check-bench-$(date +%Y%m%d)"
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/${FIXTURE_PREFIX}.XXXXXX")"
REGISTRY="$WORK_DIR/fixtures.txt"
MOUNT_DIR="$WORK_DIR/mount"
mkdir -p "$MOUNT_DIR"
: >"$REGISTRY"

# Remove only fixtures this run created (recorded in the registry), never
# anything else. The registry is written by the timed driver below.
cleanup() {
  local status=$?
  trap - EXIT INT TERM HUP
  set +e
  if [[ -s "$REGISTRY" ]]; then
    while IFS=' ' read -r runtime name; do
      [[ "$name" =~ ^kiln-check-bench-[0-9]{8}-[0-9]+$ ]] || continue
      case "$runtime" in
        apple) "$CONTAINER" delete --force "$name" >/dev/null 2>&1 ;;
        *) : ;; # never delete anything on another runtime
      esac
    done <"$REGISTRY"
  fi
  rm -rf -- "$WORK_DIR"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

command -v "$DOCKER" >/dev/null 2>&1 || { echo "error: $DOCKER not found" >&2; exit 1; }
[[ -x "$CONTAINER" ]] || { echo "error: $CONTAINER not found" >&2; exit 1; }

echo "== Host =="
sw_vers
echo "arch:    $(uname -m)"
echo "cpu:     $(sysctl -n machdep.cpu.brand_string 2>/dev/null || echo unknown)"
echo "cores:   $(sysctl -n hw.ncpu 2>/dev/null || echo unknown)"
echo "memory:  $(( $(sysctl -n hw.memsize 2>/dev/null || echo 0) / 1024 / 1024 / 1024 )) GiB"
echo

echo "== Runtimes (read-only version queries) =="
echo "Apple container CLI: $("$CONTAINER" --version 2>&1 | head -1 || true)"
echo "Apple apiserver:     $("$CONTAINER" system status 2>/dev/null | awk '/apiserver.version/ {print $2, $3, $4}' || true)"
echo "Docker client:       $("$DOCKER" --version 2>&1 | head -1 || true)"
echo "Docker server:       $("$DOCKER" version --format '{{.Server.Version}} ({{.Server.Os}}/{{.Server.Arch}})' 2>/dev/null || echo 'engine not reachable')"
echo "OrbStack app:        $(orb version 2>/dev/null | head -1 || echo unknown)"
if [[ -x "$ENGINE" ]]; then
  echo "Kiln engine:         $ENGINE ($(stat -f%z "$ENGINE" 2>/dev/null || echo '?') bytes)"
else
  echo "Kiln engine:         not built at $ENGINE"
fi
echo

# Idle cost. OrbStack's helper holds its VM; Kiln runs the Rust engine only
# per request, so at idle there should be no kiln-engine process at all.
# %CPU from ps is an average over each process's lifetime, not an instant
# sample, and RSS does not include memory a VM maps but never touches.
sum_ps() {
  ps -Ao pid=,rss=,%cpu=,comm= |
    awk -v pat="$1" '
      {
        cmd = ""
        for (i = 4; i <= NF; i++) cmd = cmd (i > 4 ? " " : "") $i
        if (tolower(cmd) ~ pat) { n++; rss += $2; cpu += $3 }
      }
      END { printf "%d %d %.1f\n", n, rss, cpu }'
}

echo "== Idle cost after 5 s settle (ps RSS/CPU; CPU is lifetime average) =="
sleep 5
read -r n rss cpu <<<"$(sum_ps orbstack)"
printf 'OrbStack:            n=%s RSS=%s MiB CPU=%s%%\n' "$n" "$((rss / 1024))" "$cpu"
read -r n rss cpu <<<"$(sum_ps kiln-engine)"
printf 'Kiln engine:         n=%s RSS=%s MiB CPU=%s%%  (no daemon; 0 processes expected)\n' "$n" "$((rss / 1024))" "$cpu"
read -r n rss cpu <<<"$(sum_ps container-apiserver)"
printf 'Apple apiserver:     n=%s RSS=%s MiB CPU=%s%%  (Apple runtime daemon, not Kiln)\n' "$n" "$((rss / 1024))" "$cpu"
read -r n rss cpu <<<"$(sum_ps '/Kiln.app/Contents/MacOS/Kiln')"
printf 'Kiln app UI:         n=%s RSS=%s MiB CPU=%s%%  (desktop UI, if open)\n' "$n" "$((rss / 1024))" "$cpu"
echo

export PREFIX="$FIXTURE_PREFIX" RUNS MOUNT_RUNS MOUNT_MB
export CONTAINER DOCKER ENGINE MOUNT_DIR REGISTRY

python3 - <<'PY'
import json
import os
import re
import socket
import statistics
import subprocess
import time
import urllib.request

PREFIX = os.environ["PREFIX"]
RUNS = int(os.environ["RUNS"])
MOUNT_RUNS = int(os.environ["MOUNT_RUNS"])
MOUNT_MB = int(os.environ["MOUNT_MB"])
CONTAINER = os.environ["CONTAINER"]
DOCKER = os.environ["DOCKER"]
ENGINE = os.environ["ENGINE"]
MOUNT_DIR = os.environ["MOUNT_DIR"]
REGISTRY = os.environ["REGISTRY"]
ALPINE = "alpine:3.22"
NGINX = "nginx:alpine"
DEVNULL = subprocess.DEVNULL


def timed(cmd):
    start = time.perf_counter()
    rc = subprocess.run(cmd, stdout=DEVNULL, stderr=DEVNULL).returncode
    return (time.perf_counter() - start) * 1000.0, rc


def register(runtime, name):
    with open(REGISTRY, "a", encoding="utf-8") as fh:
        fh.write(f"{runtime} {name}\n")


def apple_container_names():
    result = subprocess.run(
        [CONTAINER, "ls", "-a", "--format", "json"],
        capture_output=True, text=True,
    )
    try:
        return {item["configuration"]["id"] for item in json.loads(result.stdout)}
    except Exception:
        return set()


_counter = 0


def new_name():
    global _counter
    while True:
        _counter += 1
        name = f"{PREFIX}-{_counter}"
        if name not in apple_container_names():
            return name


def has_image(ref):
    return subprocess.run(
        [CONTAINER, "image", "inspect", ref], stdout=DEVNULL, stderr=DEVNULL
    ).returncode == 0


def free_port():
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


cases = []


def add_case(label, fn, enabled=True, reason=""):
    cases.append({"label": label, "fn": fn, "enabled": enabled,
                  "reason": reason, "samples": []})


# --- CLI listing latency -------------------------------------------------
def list_docker():
    ms, rc = timed([DOCKER, "ps", "-a"])
    return ms if rc == 0 else None


def list_apple():
    ms, rc = timed([CONTAINER, "ls", "-a", "--format", "json"])
    return ms if rc == 0 else None


add_case("docker ps -a (OrbStack, read-only)", list_docker)
add_case("container ls -a --format json (Apple)", list_apple)

if os.access(ENGINE, os.X_OK):
    def list_kiln_containers():
        ms, rc = timed([ENGINE, "apple", "containers"])
        return ms if rc == 0 else None

    def list_kiln_images():
        ms, rc = timed([ENGINE, "apple", "images"])
        return ms if rc == 0 else None

    add_case("kiln-engine apple containers (Kiln path)", list_kiln_containers)
    add_case("kiln-engine apple images (Kiln path)", list_kiln_images)

# --- Cold start of a trivial container -----------------------------------
add_case("docker run --rm alpine true (cold start)", None, False,
         "OrbStack is read-only in this harness; no containers are created there")

if has_image(ALPINE):
    warm = new_name()
    register("apple", warm)
    subprocess.run([CONTAINER, "run", "--rm", "--name", warm, ALPINE, "true"],
                   stdout=DEVNULL, stderr=DEVNULL)

    def cold_start_apple():
        name = new_name()
        register("apple", name)
        ms, rc = timed([CONTAINER, "run", "--rm", "--name", name, ALPINE, "true"])
        return ms if rc == 0 else None

    add_case("container run --rm alpine true (cold start)", cold_start_apple)
else:
    add_case("container run --rm alpine true (cold start)", None, False,
             f"{ALPINE} not present; this harness never pulls images")

# --- Start-to-HTTP-ready for nginx:alpine --------------------------------
def http_ready_apple():
    port = free_port()
    name = new_name()
    register("apple", name)
    start = time.perf_counter()
    run = subprocess.run(
        [CONTAINER, "run", "-d", "--rm", "--name", name,
         "-p", f"127.0.0.1:{port}:80", NGINX],
        stdout=DEVNULL, stderr=DEVNULL,
    )
    if run.returncode != 0:
        return None
    ready = False
    deadline = start + 30
    while time.perf_counter() < deadline:
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/", timeout=1) as resp:
                if resp.status == 200:
                    ready = True
                    break
        except Exception:
            time.sleep(0.05)
    elapsed = (time.perf_counter() - start) * 1000.0
    subprocess.run([CONTAINER, "delete", "--force", name],
                   stdout=DEVNULL, stderr=DEVNULL)
    return elapsed if ready else None


add_case("docker nginx:alpine start-to-HTTP-ready", None, False,
         "OrbStack is read-only in this harness; no containers are created there")
if has_image(NGINX):
    add_case("container nginx:alpine start-to-HTTP-ready", http_ready_apple)
else:
    add_case("container nginx:alpine start-to-HTTP-ready", None, False,
             f"{NGINX} not present; this harness never pulls images")

# --- Interleaved timed runs ----------------------------------------------
for _ in range(RUNS):
    for case in cases:
        if not case["enabled"]:
            continue
        value = case["fn"]()
        if value is not None:
            case["samples"].append(value)


def summary(values):
    if not values:
        return "n=0 (no successful samples)"
    values = sorted(values)
    return (f"n={len(values)} min={values[0]:.2f} "
            f"median={statistics.median(values):.2f} max={values[-1]:.2f}")


print(f"== Results ({RUNS} interleaved runs per case; ms) ==")
for case in cases:
    if case["enabled"]:
        print(f"  {case['label']:<52} {summary(case['samples'])}")
    else:
        print(f"  {case['label']:<52} skipped: {case['reason']}")
print()

# --- Bind-mount throughput ----------------------------------------------
print(f"== Bind-mount throughput ({MOUNT_MB} MiB dd, {MOUNT_RUNS} runs; MB/s) ==")
if has_image(ALPINE):
    writes, reads = [], []
    script = (
        f"dd if=/dev/zero of=/mnt/write.bin bs=1M count={MOUNT_MB} 2>&1; "
        "sync; "
        "dd if=/mnt/write.bin of=/dev/null bs=1M 2>&1"
    )
    for _ in range(MOUNT_RUNS):
        name = new_name()
        register("apple", name)
        result = subprocess.run(
            [CONTAINER, "run", "--rm", "--name", name,
             "-v", f"{MOUNT_DIR}:/mnt", ALPINE, "sh", "-c", script],
            capture_output=True, text=True,
        )
        seconds = [float(v) for v in
                   re.findall(r"copied,\s*([0-9.]+)\s*seconds?", result.stdout)]
        if len(seconds) >= 2 and seconds[0] > 0 and seconds[1] > 0:
            writes.append(MOUNT_MB / seconds[0])
            reads.append(MOUNT_MB / seconds[1])
    print(f"  {'container -v shared dir, write':<52} {summary(writes)}")
    print(f"  {'container -v shared dir, read':<52} {summary(reads)}")
else:
    print(f"  {'container -v shared dir':<52} skipped: {ALPINE} not present")
print(f"  {'docker -v shared dir (OrbStack)':<52} skipped: OrbStack is read-only in this harness")
print()

load = os.getloadavg()
print(f"== Host load at end: {load[0]:.2f} {load[1]:.2f} {load[2]:.2f} ==")
PY

echo
echo "Fixtures created by this run were removed by the cleanup trap."
echo "OrbStack was not modified: no containers, images, networks or volumes were created."
