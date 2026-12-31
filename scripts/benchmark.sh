#!/usr/bin/env bash
# Benchmark Kiln's runtime paths against OrbStack on this Mac.
#
# Safety model:
#   * OrbStack is measured READ-ONLY. This script only runs `docker version`,
#     `docker ps -a` and reads its processes with `ps`. It never creates,
#     starts, stops, pulls or deletes anything on OrbStack.
#   * Every fixture is named kiln-check-bench-<date>-<pid>-<n> (containers) or
#     kiln-check-bench-<date>-<pid>-mount (the host directory staged for the
#     Docker host-share case). A trap deletes exactly the names recorded in a
#     per-run registry. Nothing else is touched, and the prefix makes repeated
#     runs independent.
#   * The Kiln Docker VM is only used if it is ALREADY running. This script
#     never boots it (`kiln-engine docker boot` / QEMU are never invoked).
#   * No image is ever pulled; a workload whose image is missing is skipped.
#   * No prune, no `orb stop`, no runtime shutdown, no pruning of ~/.kiln.
#   * Host-share staging goes through the engine's own run path, which writes a
#     content-addressed copy under the Kiln state dir. This script records the
#     staged ids it created and removes only those; it never prunes the share
#     root. The 9p export itself is read-only.
#   * Docker endpoints are identified before measuring: the local CLI must
#     really be OrbStack to be labelled OrbStack, and the Kiln VM daemon must
#     be the VM's own daemon (matching the guest hostname), never a forwarded
#     OrbStack socket. Otherwise the affected section is refused and explained.
#   * Failed samples are counted and reported, never silently dropped.
#
# Measurement model (see docs/BENCHMARK-METHODOLOGY.md):
#   * Warmups per case are discarded, then every case runs in randomised
#     rounds with a recorded seed. Paired cases alternate ABBA between rounds.
#   * Headline Docker cases default to n=30. Every case reports n_ok/attempted,
#     failures, median, IQR (Q1-Q3), min and max. Comparable cases also report
#     a paired median delta, IQR, sign counts and an exact sign test.
#   * Host load, power source, Low Power Mode, CPU speed limit and swap are
#     recorded before AND after the run.
#
# Usage:
#   scripts/benchmark.sh
#
# Environment overrides:
#   KILN_BENCH_RUNS          timed runs per non-Docker case (default 10)
#   KILN_BENCH_DOCKER_RUNS   timed runs per headline Docker case (default 30)
#   KILN_BENCH_WARMUP        discarded warmup samples per case (default 3, max 10)
#   KILN_BENCH_SEED          RNG seed for round order (default: current epoch second)
#   KILN_BENCH_COMPOSE_RUNS timed Docker Compose cycles, config/up/ps/down
#                        (default: RUNS)
#   KILN_BENCH_MOUNT_RUNS    Apple bind-mount runs (default 10)
#   KILN_BENCH_DOCKER_MOUNT_RUNS  Docker 9p host-share read runs (default:
#                        DOCKER_RUNS, never fewer than 5)
#   KILN_BENCH_MOUNT_MB      payload per bind-mount run in MiB (default 100)
#   KILN_ENGINE             kiln-engine binary (default engine/target/release)
#   CONTAINER               Apple container CLI (default /usr/local/bin/container)
#   DOCKER                  docker CLI (default docker)
#   KILN_HOME               Kiln state directory (default ~/.kiln)

set -euo pipefail

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"

CONTAINER="${CONTAINER:-/usr/local/bin/container}"
DOCKER="${DOCKER:-docker}"
ENGINE="${KILN_ENGINE:-$REPO_ROOT/engine/target/release/kiln-engine}"
KILN_HOME="${KILN_HOME:-$HOME/.kiln}"
RUNS="${KILN_BENCH_RUNS:-10}"
DOCKER_RUNS="${KILN_BENCH_DOCKER_RUNS:-30}"
WARMUP="${KILN_BENCH_WARMUP:-3}"
SEED="${KILN_BENCH_SEED:-$(date +%s)}"
COMPOSE_RUNS="${KILN_BENCH_COMPOSE_RUNS:-$RUNS}"
MOUNT_RUNS="${KILN_BENCH_MOUNT_RUNS:-10}"
DOCKER_MOUNT_RUNS="${KILN_BENCH_DOCKER_MOUNT_RUNS:-$DOCKER_RUNS}"
MOUNT_MB="${KILN_BENCH_MOUNT_MB:-100}"

# Date plus pid: two runs never share a prefix, even on the same day.
FIXTURE_PREFIX="kiln-check-bench-$(date +%Y%m%d)-$$"
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/${FIXTURE_PREFIX}.XXXXXX")"
REGISTRY="$WORK_DIR/fixtures.txt"
SHARE_STAGE_REGISTRY="$WORK_DIR/share-stages.txt"
PROJECT_REGISTRY="$WORK_DIR/compose-projects.txt"
MOUNT_DIR="$WORK_DIR/mount"
# The engine multiplexes SSH. The app-path cases reuse one master, but its
# socket lives here (not in ~/.kiln) so it is removed with this run's fixtures.
# Unix socket paths are limited to ~104 bytes on macOS, so this short-lived
# directory is under /tmp rather than the possibly deep TMPDIR.
SSH_CONTROL_DIR="$(mktemp -d /tmp/kiln-bench-ssh.XXXXXX)"
mkdir -p "$MOUNT_DIR"
: >"$REGISTRY"
: >"$SHARE_STAGE_REGISTRY"
: >"$PROJECT_REGISTRY"

# SSH into the Kiln Docker VM exactly the way the engine does, but without a
# persistent control socket so the harness never leaves state behind. Only
# called after the VM is known to be running.
kiln_ssh() {
  local timeout="$1"
  shift
  (
    cd -- "$KILN_HOME" || exit 1
    ssh -F /dev/null \
      -o "ConnectTimeout=$timeout" \
      -o BatchMode=yes \
      -o IdentitiesOnly=yes \
      -o StrictHostKeyChecking=accept-new \
      -o UserKnownHostsFile=known_hosts \
      -o ControlMaster=no \
      -o ControlPath=none \
      -i id_ed25519 \
      -p 55229 \
      ubuntu@127.0.0.1 "$@"
  )
}

# Best-effort close of the multiplexed master opened by the app-path cases.
# The control socket is under SSH_CONTROL_DIR, so the exit command must use the
# same ControlPath (%C expands identically for the same host/port/user).
close_ssh_master() {
  [[ -d "$SSH_CONTROL_DIR" ]] || return 0
  (
    cd -- "$KILN_HOME" 2>/dev/null || exit 0
    ssh -F /dev/null -o BatchMode=yes -o IdentitiesOnly=yes \
      -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile=known_hosts \
      -o "ControlPath=$SSH_CONTROL_DIR/master-%C" \
      -i id_ed25519 -p 55229 ubuntu@127.0.0.1 -O exit
  ) >/dev/null 2>&1 || true
}

# True only when the VM is already up and reachable. Never starts anything.
docker_vm_ready() {
  local pid
  [[ -r "$KILN_HOME/vm.pid" ]] || return 1
  pid="$(tr -d '[:space:]' <"$KILN_HOME/vm.pid")" || return 1
  [[ "$pid" =~ ^[0-9]+$ ]] || return 1
  kill -0 "$pid" 2>/dev/null || return 1
  kiln_ssh 2 true >/dev/null 2>&1
}

if docker_vm_ready; then
  DOCKER_VM=1
  DOCKER_VM_REASON="Kiln Docker VM is running"
else
  DOCKER_VM=0
  DOCKER_VM_REASON="Kiln Docker VM is not running; this harness never boots it"
fi

# Remove only fixtures this run created (recorded in the registries), never
# anything else. The registries are written by the driver below.
cleanup() {
  local status=$?
  trap - EXIT INT TERM HUP
  set +e
  if [[ -s "$REGISTRY" ]]; then
    while IFS=' ' read -r runtime name; do
      [[ "$name" =~ ^kiln-check-bench-[0-9]{8}-[0-9]+-[0-9]+$ ]] || continue
      case "$runtime" in
        apple) "$CONTAINER" delete --force "$name" >/dev/null 2>&1 ;;
        docker)
          if docker_vm_ready; then
            kiln_ssh 4 "sudo -n docker rm -f '$name'" >/dev/null 2>&1
          else
            echo "warning: Kiln Docker VM unreachable; left container $name" >&2
          fi
          ;;
        *) : ;; # never delete anything on another runtime
      esac
    done <"$REGISTRY"
  fi
  if [[ -s "$SHARE_STAGE_REGISTRY" ]]; then
    while IFS= read -r id; do
      # The engine names staged shares by a 32-hex content id. Only remove ids
      # recorded by this run, and only directly under the share root.
      [[ "$id" =~ ^[0-9a-f]{32}$ ]] || continue
      # The engine stages under $HOME/.kiln/shares regardless of KILN_HOME.
      rm -rf -- "$HOME/.kiln/shares/$id"
    done <"$SHARE_STAGE_REGISTRY"
  fi
  if [[ -s "$PROJECT_REGISTRY" ]]; then
    while IFS= read -r project; do
      # Exact project name only: `down` removes just that project's resources.
      [[ "$project" =~ ^kiln-check-bench-[0-9]{8}-[0-9]+-compose$ ]] || continue
      if docker_vm_ready; then
        kiln_ssh 8 "sudo -n docker compose -p '$project' down --volumes --remove-orphans" >/dev/null 2>&1
        kiln_ssh 4 "rm -rf -- '/tmp/$project'" >/dev/null 2>&1
      else
        echo "warning: Kiln Docker VM unreachable; left compose project $project" >&2
      fi
    done <"$PROJECT_REGISTRY"
  fi
  close_ssh_master
  rm -rf -- "$SSH_CONTROL_DIR"
  rm -rf -- "$WORK_DIR"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

command -v "$DOCKER" >/dev/null 2>&1 || { echo "error: $DOCKER not found" >&2; exit 1; }
[[ -x "$CONTAINER" ]] || { echo "error: $CONTAINER not found" >&2; exit 1; }
command -v python3 >/dev/null 2>&1 || { echo "error: python3 not found" >&2; exit 1; }

echo "== Host =="
sw_vers
echo "arch:    $(uname -m)"
echo "cpu:     $(sysctl -n machdep.cpu.brand_string 2>/dev/null || echo unknown)"
echo "cores:   $(sysctl -n hw.ncpu 2>/dev/null || echo unknown)"
echo "memory:  $(( $(sysctl -n hw.memsize 2>/dev/null || echo 0) / 1024 / 1024 / 1024 )) GiB"
echo

echo "== Runtimes (read-only version queries) =="
echo "Apple container CLI: $("$CONTAINER" --version 2>&1 | head -1 || true)"
echo "Apple apiserver:     $("$CONTAINER" system status 2>/dev/null | awk '/^(apiserver|server)\.version[[:space:]]/ {print $2; exit}' || true)"
echo "Docker client:       $("$DOCKER" --version 2>&1 | head -1 || true)"
echo "Docker server:       $("$DOCKER" version --format '{{.Server.Version}} ({{.Server.Os}}/{{.Server.Arch}})' 2>/dev/null || echo 'engine not reachable')"
echo "OrbStack app:        $(orb version 2>/dev/null | head -1 || echo unknown)"
if [[ "$DOCKER_VM" == 1 ]]; then
  echo "Kiln Docker VM:      running ($(kiln_ssh 4 'sudo -n docker version --format "{{.Server.Version}}" 2>/dev/null' || echo 'docker not answering'))"
else
  echo "Kiln Docker VM:      not running (skipped; not started by this script)"
fi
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

# Idle check: the app spawns the engine per request, so with no action in
# flight there must be no kiln-engine process. A warning (not a failure) is
# used because another session may legitimately be running an action.
read -r n rss cpu <<<"$(sum_ps kiln-engine)"
if [[ "$n" -eq 0 ]]; then
  echo "Kiln engine idle check: PASS (0 kiln-engine processes, no action running)"
else
  echo "Kiln engine idle check: WARN ($n kiln-engine process(es); an action may be running)" >&2
fi

# Apple container count sanity check (read-only): the JSON inventory must
# parse, every entry must carry an id, and the ids must be unique.
apple_check="$(
  printf '%s' "$("$CONTAINER" ls -a --format json 2>/dev/null)" |
  python3 -c '
import json, sys
try:
    items = json.load(sys.stdin)
    ids = [item["configuration"]["id"] for item in items]
except Exception as exc:
    print(f"unparsable: {exc}")
else:
    if len(ids) != len(set(ids)):
        print(f"mismatch: {len(ids)} entries but {len(set(ids))} unique ids")
    else:
        print(f"PASS ({len(ids)} containers, unique ids)")
' 2>/dev/null || echo unparsable
)"
if [[ "$apple_check" == PASS* ]]; then
  echo "Apple container count check: $apple_check"
else
  echo "Apple container count check: WARN ($apple_check)" >&2
fi
echo

export PREFIX="$FIXTURE_PREFIX" RUNS DOCKER_RUNS WARMUP SEED MOUNT_RUNS DOCKER_MOUNT_RUNS MOUNT_MB COMPOSE_RUNS
export CONTAINER DOCKER ENGINE MOUNT_DIR REGISTRY PROJECT_REGISTRY
export DOCKER_VM DOCKER_VM_REASON KILN_HOME SHARE_STAGE_REGISTRY CONTROL_DIR="$SSH_CONTROL_DIR"

python3 - <<'PY'
import json
import math
import os
import random
import re
import shlex
import socket
import statistics
import subprocess
import time
import urllib.request

PREFIX = os.environ["PREFIX"]
RUNS = max(1, int(os.environ["RUNS"]))
DOCKER_RUNS = max(1, int(os.environ["DOCKER_RUNS"]))
WARMUP = max(0, min(10, int(os.environ["WARMUP"])))
SEED = int(os.environ["SEED"])
COMPOSE_RUNS = max(1, int(os.environ["COMPOSE_RUNS"]))
MOUNT_RUNS = max(1, int(os.environ["MOUNT_RUNS"]))
DOCKER_MOUNT_RUNS = max(1, int(os.environ["DOCKER_MOUNT_RUNS"]))
MOUNT_MB = int(os.environ["MOUNT_MB"])
CONTAINER = os.environ["CONTAINER"]
DOCKER = os.environ["DOCKER"]
ENGINE = os.environ["ENGINE"]
MOUNT_DIR = os.environ["MOUNT_DIR"]
REGISTRY = os.environ["REGISTRY"]
DOCKER_VM = os.environ["DOCKER_VM"] == "1"
DOCKER_VM_REASON = os.environ["DOCKER_VM_REASON"]
KILN_HOME = os.environ["KILN_HOME"]
SHARE_STAGE_REGISTRY = os.environ["SHARE_STAGE_REGISTRY"]
PROJECT_REGISTRY = os.environ["PROJECT_REGISTRY"]
ALPINE = "alpine:3.22"
NGINX = "nginx:alpine"
DEVNULL = subprocess.DEVNULL
CORES = os.cpu_count() or 1

# Same connection details as the engine, but without multiplexing. Used for
# fixture setup and as the no-master baseline.
SSH_COMMON = [
    "ssh", "-F", "/dev/null",
    "-o", "ConnectTimeout=4", "-o", "BatchMode=yes",
    "-o", "IdentitiesOnly=yes",
    "-o", "StrictHostKeyChecking=accept-new",
    "-o", "UserKnownHostsFile=known_hosts",
]
SSH_HOST = ["-i", "id_ed25519", "-p", "55229", "ubuntu@127.0.0.1"]
SSH_BASE = SSH_COMMON + ["-o", "ControlMaster=no", "-o", "ControlPath=none"] + SSH_HOST
# The engine's options (engine/src/providers/vm.rs): reuse one SSH master.
# The socket is under this run's work dir, not ~/.kiln, so cleanup removes it.
CONTROL_DIR = os.environ["CONTROL_DIR"]
SSH_WARM = SSH_COMMON + [
    "-o", "ControlMaster=auto",
    "-o", f"ControlPath={CONTROL_DIR}/master-%C",
    "-o", "ControlPersist=60",
    "-o", "ServerAliveInterval=15",
] + SSH_HOST


def guest(remote, timeout=180, argv=None):
    return subprocess.run(
        (argv or SSH_BASE) + [remote], cwd=KILN_HOME,
        capture_output=True, text=True, timeout=timeout,
    )


def guest_warm(remote, timeout=180):
    return guest(remote, timeout=timeout, argv=SSH_WARM)


def docker_cmd(args, timeout=180):
    remote = "sudo -n docker " + " ".join(shlex.quote(str(a)) for a in args)
    return guest(remote, timeout=timeout)


def docker_cmd_warm(args, timeout=180):
    remote = "sudo -n docker " + " ".join(shlex.quote(str(a)) for a in args)
    return guest_warm(remote, timeout=timeout)


def timed(cmd, timeout=60):
    start = time.perf_counter()
    try:
        rc = subprocess.run(cmd, stdout=DEVNULL, stderr=DEVNULL,
                            timeout=timeout).returncode
    except subprocess.TimeoutExpired:
        return (time.perf_counter() - start) * 1000.0, 124
    return (time.perf_counter() - start) * 1000.0, rc


def timed_docker(args, timeout=60):
    start = time.perf_counter()
    try:
        rc = docker_cmd(args, timeout=timeout).returncode
    except subprocess.TimeoutExpired:
        return (time.perf_counter() - start) * 1000.0, 124
    return (time.perf_counter() - start) * 1000.0, rc


def timed_docker_warm(args, timeout=60):
    start = time.perf_counter()
    try:
        rc = docker_cmd_warm(args, timeout=timeout).returncode
    except subprocess.TimeoutExpired:
        return (time.perf_counter() - start) * 1000.0, 124
    return (time.perf_counter() - start) * 1000.0, rc


# --- Host state before and after -----------------------------------------
def run_text(cmd, timeout=15):
    try:
        return subprocess.run(cmd, capture_output=True, text=True,
                              timeout=timeout).stdout.strip()
    except Exception:
        return ""


def host_snapshot():
    load = os.getloadavg()
    swap = run_text(["sysctl", "-n", "vm.swapusage"])
    batt = run_text(["pmset", "-g", "batt"])
    therm = run_text(["pmset", "-g", "therm"])
    pmset = run_text(["pmset", "-g"])
    lpm_match = re.search(r"lowpowermode\s+(\d+)", pmset, re.I)
    lpm = "unknown"
    if lpm_match:
        lpm = "on" if lpm_match.group(1) == "1" else "off"
    power = "unknown"
    if "AC Power" in batt:
        power = "AC"
    elif "Battery Power" in batt:
        power = "battery"
    cpu_limit = "unknown"
    limit_match = re.search(r"CPU_Speed_Limit\s*=\s*(\d+)", therm)
    if limit_match:
        cpu_limit = f"{limit_match.group(1)}%"
    swap_used = 0.0
    swap_match = re.search(r"used\s*=\s*([0-9.]+)([KMG])", swap)
    if swap_match:
        factor = {"K": 1 / 1024, "M": 1, "G": 1024}[swap_match.group(2)]
        swap_used = float(swap_match.group(1)) * factor
    ps_out = run_text(["ps", "-Ao", "%cpu=,comm="])
    top = []
    for line in ps_out.splitlines():
        parts = line.strip().split(None, 1)
        if len(parts) == 2:
            try:
                top.append((float(parts[0]), parts[1]))
            except ValueError:
                pass
    top.sort(reverse=True)
    return {
        "load": load, "swap": swap, "swap_used_mib": swap_used,
        "power": power, "lpm": lpm, "cpu_limit": cpu_limit,
        "top": [f"{cpu:.0f}% {cmd}" for cpu, cmd in top[:3]],
    }


def print_snapshot(label, snap):
    l1, l5, l15 = snap["load"]
    print(f"-- host {label}: load {l1:.2f}/{l5:.2f}/{l15:.2f}; "
          f"power={snap['power']}; low-power-mode={snap['lpm']}; "
          f"cpu-speed-limit={snap['cpu_limit']}; swap={snap['swap'] or 'unknown'}")
    if snap["top"]:
        print(f"   top CPU: {'; '.join(snap['top'])}")
    reasons = []
    if l1 > CORES / 2:
        reasons.append(f"1-min load {l1:.2f} > half of {CORES} cores")
    if snap["swap_used_mib"] > 0:
        reasons.append(f"swap in use ({snap['swap_used_mib']:.0f} MiB)")
    if snap["lpm"] == "on":
        reasons.append("Low Power Mode on")
    if snap["power"] == "battery":
        reasons.append("on battery")
    if snap["cpu_limit"] not in ("unknown", "100%"):
        reasons.append(f"CPU speed limit {snap['cpu_limit']}")
    if reasons:
        print(f"   CONTENDED: {'; '.join(reasons)}")
        print("   Contended runs support paired deltas only, never absolute claims or rankings.")
    else:
        print("   no contention gate tripped")


# Absolute-number gate. A contended host may still be used for paired deltas
# (same round, same conditions) but never for absolute medians or rankings.
ABSOLUTE_GATE = {}


def gate_reasons(snap):
    reasons = []
    if snap["load"][0] > CORES / 2:
        reasons.append(f"1-min load {snap['load'][0]:.2f} > half of {CORES} cores")
    if snap["swap_used_mib"] > 0:
        reasons.append(f"swap in use ({snap['swap_used_mib']:.0f} MiB)")
    return reasons


def update_gate(snap):
    for reason in gate_reasons(snap):
        ABSOLUTE_GATE[reason] = True


def gate_text():
    return "; ".join(ABSOLUTE_GATE)


def report_gate(stage):
    if not ABSOLUTE_GATE:
        print(f"== Absolute-number gate ({stage}): clear ==")
        return
    print(f"== Absolute-number gate ({stage}): ABORTED ==")
    for reason in ABSOLUTE_GATE:
        print(f"   reason: {reason}")
    print("   Absolute medians/IQR/min/max are suppressed; paired deltas still print.")


before_snapshot = host_snapshot()
print_snapshot("before", before_snapshot)
update_gate(before_snapshot)
report_gate("before measurement")
print()

# --- Docker endpoint verification ---------------------------------------
def local_docker_identity():
    context = "unknown"
    name = os_name = version = ""
    try:
        result = subprocess.run([DOCKER, "context", "show"], capture_output=True,
                                text=True, timeout=20)
        if result.returncode == 0:
            context = result.stdout.strip() or "default"
        info = subprocess.run(
            [DOCKER, "info", "--format", "{{.Name}}|{{.OperatingSystem}}|{{.ServerVersion}}"],
            capture_output=True, text=True, timeout=30)
        if info.returncode == 0:
            parts = (info.stdout.strip().split("|") + ["", "", ""])[:3]
            name, os_name, version = parts
    except Exception as exc:
        return context, "", "", "", f"identity query failed: {exc!r}"
    return context, name, os_name, version, ""


def docker_vm_identity():
    if not DOCKER_VM:
        return False, DOCKER_VM_REASON
    try:
        host = guest("hostname", timeout=10).stdout.strip()
        ctx = docker_cmd(["context", "show"], timeout=15)
        context = ctx.stdout.strip() if ctx.returncode == 0 else "unknown"
        info = docker_cmd(
            ["info", "--format", "{{.Name}}|{{.OperatingSystem}}|{{.ServerVersion}}"],
            timeout=20)
        name = os_name = version = ""
        if info.returncode == 0:
            parts = (info.stdout.strip().split("|") + ["", "", ""])[:3]
            name, os_name, version = parts
    except Exception as exc:
        return False, f"could not identify the Kiln VM Docker endpoint: {exc!r}"
    if context not in ("default", ""):
        return False, f"guest Docker context is {context!r}, not the VM's own default context"
    if not name:
        return False, "could not read Docker server identity inside the Kiln VM"
    if host and name != host:
        return False, (f"guest Docker daemon reports name {name!r} but the guest "
                       f"hostname is {host!r}; refusing (possible forwarded socket)")
    if "orbstack" in (name + " " + os_name).lower():
        return False, f"guest Docker daemon identifies as OrbStack ({name} / {os_name})"
    return True, f"daemon {name!r} ({os_name} {version}) matches guest hostname {host!r}"


local_ctx, local_name, local_os, local_ver, local_err = local_docker_identity()
# A context *named* orbstack whose server does not answer proves nothing about
# the daemon behind it. Require an actual server identity, mirroring the Kiln
# VM check below, instead of labelling an unreachable daemon "VERIFIED" and
# then recording ten guaranteed failures against it.
orbstack_ok = ("orbstack" in (local_ctx + " " + local_name + " " + local_os).lower()
               and bool(local_name) and bool(local_ver))
if orbstack_ok:
    orb_reason = ""
elif "orbstack" in local_ctx.lower():
    orb_reason = ("active context is OrbStack but its server identity is "
                  "unreadable (daemon unreachable); not labelled OrbStack")
else:
    orb_reason = "active Docker context is not OrbStack"
docker_ok, docker_reason = docker_vm_identity()

print("== Docker context verification (before any Docker measurement) ==")
print(f"  local docker context: {local_ctx} "
      f"(server {local_name or '?'}, {local_os or '?'} {local_ver or '?'})")
if local_err:
    print(f"    note: {local_err}")
if orbstack_ok:
    print("  -> OrbStack baseline: VERIFIED (active context is OrbStack)")
else:
    print(f"  -> OrbStack baseline: REFUSED - {orb_reason}; "
          "it will not be labelled OrbStack")
print(f"  Kiln VM docker:       {'VERIFIED' if docker_ok else 'REFUSED'} - {docker_reason}")
print()

# --- Fixtures ------------------------------------------------------------
_docker_names = None
_apple_names = None
_docker_images = {}
_apple_images = {}


def register(runtime, name):
    with open(REGISTRY, "a", encoding="utf-8") as fh:
        fh.write(f"{runtime} {name}\n")
    if runtime == "docker" and _docker_names is not None:
        _docker_names.add(name)
    if runtime == "apple" and _apple_names is not None:
        _apple_names.add(name)


def apple_container_names():
    # Cached like docker_container_names: new_name() runs this for every
    # fixture, and an uncached `container ls` (~20 ms, far more under load)
    # per name was pure untimed harness overhead at n=30+. The fixture prefix
    # embeds this run's pid, so names generated after the first snapshot are
    # the only ones that can collide with later ones, and register() adds
    # each of those to the cache.
    global _apple_names
    if _apple_names is None:
        try:
            result = subprocess.run(
                [CONTAINER, "ls", "-a", "--format", "json"],
                capture_output=True, text=True, timeout=30)
            _apple_names = {item["configuration"]["id"]
                            for item in json.loads(result.stdout)}
        except Exception:
            _apple_names = set()
    return _apple_names


def docker_container_names():
    global _docker_names
    if _docker_names is None:
        try:
            result = docker_cmd(["container", "ls", "-a", "--format", "{{.Names}}"],
                                timeout=30)
            _docker_names = set(result.stdout.split()) if result.returncode == 0 else set()
        except Exception:
            _docker_names = set()
    return _docker_names


_counter = 0


def new_name():
    global _counter
    while True:
        _counter += 1
        name = f"{PREFIX}-{_counter}"
        if name in apple_container_names():
            continue
        if DOCKER_VM and name in docker_container_names():
            continue
        return name


def has_image(ref):
    # Cached like docker_has_image: the cold-start, HTTP-ready and bind-mount
    # sections each probe the same refs, and each probe is a CLI spawn.
    if ref not in _apple_images:
        try:
            _apple_images[ref] = subprocess.run(
                [CONTAINER, "image", "inspect", ref], stdout=DEVNULL,
                stderr=DEVNULL, timeout=30).returncode == 0
        except Exception:
            _apple_images[ref] = False
    return _apple_images[ref]


def docker_has_image(ref):
    if ref not in _docker_images:
        try:
            _docker_images[ref] = docker_cmd(["image", "inspect", ref],
                                             timeout=30).returncode == 0
        except Exception:
            _docker_images[ref] = False
    return _docker_images[ref]


def free_port():
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


# dd prints e.g. "104857600 bytes (105 MB, 100 MiB) copied, 0.12 s, 852 MB/s"
# but the rate can be in B, kB, MB, GB, TB or the binary units. Parse the unit
# and normalise everything to decimal MB/s (1 GB/s = 1000 MB/s).
_DD_UNITS = {
    "B": 1e-6, "kB": 1e-3, "KB": 1e-3, "MB": 1.0, "GB": 1e3, "TB": 1e6,
    "KiB": 1024 / 1e6, "MiB": 1024 * 1024 / 1e6, "GiB": 1024 ** 3 / 1e6,
}
_DD_RATE = re.compile(
    r"([0-9]+(?:\.[0-9]+)?)\s*(B|kB|KB|MB|GB|TB|KiB|MiB|GiB)/s"
)


def parse_dd_rates(text):
    return [float(value) * _DD_UNITS[unit]
            for value, unit in _DD_RATE.findall(text)]


# --- Cases ---------------------------------------------------------------
cases = []


def add_case(label, fn, enabled=True, reason="", key=None, runs=None, pair=None):
    cases.append({
        "label": label, "fn": fn, "enabled": enabled, "reason": reason,
        "samples": [], "key": key, "pair": pair,
        "runs": RUNS if runs is None else runs,
        "warmup_n": 0, "warmup_fail": 0, "errors": [],
    })


# --- CLI listing latency -------------------------------------------------
def list_docker():
    ms, rc = timed([DOCKER, "ps", "-a"])
    return ms if rc == 0 else None


def list_apple():
    ms, rc = timed([CONTAINER, "ls", "-a", "--format", "json"])
    return ms if rc == 0 else None


add_case("docker ps -a (OrbStack, read-only)", list_docker, enabled=orbstack_ok,
         reason=orb_reason,
         key="orb_list")
add_case("container ls -a --format json (Apple)", list_apple, key="apple_list",
         pair="engine_vs_cli")

if os.access(ENGINE, os.X_OK):
    def list_kiln_containers():
        ms, rc = timed([ENGINE, "apple", "containers"])
        return ms if rc == 0 else None

    def list_kiln_images():
        ms, rc = timed([ENGINE, "apple", "images"])
        return ms if rc == 0 else None

    add_case("kiln-engine apple containers (Kiln path)", list_kiln_containers,
             key="kiln_containers", pair="engine_vs_cli")
    add_case("kiln-engine apple images (Kiln path)", list_kiln_images,
             key="kiln_images")

# --- Cold start of a trivial container -----------------------------------
add_case("docker run --rm alpine true (OrbStack cold start)", None, False,
         "OrbStack is read-only in this harness; no containers are created there",
         key="orb_cold")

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

    add_case("container run --rm alpine true (Apple cold start)", cold_start_apple,
             key="apple_cold")
else:
    add_case("container run --rm alpine true (Apple cold start)", None, False,
             f"{ALPINE} not present; this harness never pulls images",
             key="apple_cold")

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


add_case("docker nginx:alpine start-to-HTTP-ready (OrbStack)", None, False,
         "OrbStack is read-only in this harness; no containers are created there",
         key="orb_http")
if has_image(NGINX):
    add_case("container nginx:alpine start-to-HTTP-ready (Apple)", http_ready_apple,
             key="apple_http")
else:
    add_case("container nginx:alpine start-to-HTTP-ready (Apple)", None, False,
             f"{NGINX} not present; this harness never pulls images",
             key="apple_http")

# --- Kiln Docker provider (only when its VM is already running) ----------
def list_docker_ps_kiln():
    ms, rc = timed_docker(["ps"])
    return ms if rc == 0 else None


def list_docker_kiln():
    ms, rc = timed_docker(["ps", "-a"])
    return ms if rc == 0 else None


add_case("docker ps (Kiln Docker VM)", list_docker_ps_kiln, enabled=docker_ok,
         reason=docker_reason, key="docker_ps", runs=DOCKER_RUNS)
add_case("docker ps -a (Kiln Docker VM)", list_docker_kiln, enabled=docker_ok,
         reason=docker_reason, key="docker_list", runs=DOCKER_RUNS)

if docker_ok and docker_has_image(ALPINE):
    def cold_start_docker():
        name = new_name()
        register("docker", name)
        ms, rc = timed_docker(["run", "--rm", "--name", name, ALPINE, "true"])
        return ms if rc == 0 else None

    add_case("docker run --rm alpine true (Kiln Docker cold start)",
             cold_start_docker, key="docker_cold", runs=DOCKER_RUNS)

    exec_name = new_name()
    register("docker", exec_name)
    try:
        created = docker_cmd(["run", "-d", "--name", exec_name, ALPINE,
                              "sleep", "7200"])
        created_ok = created.returncode == 0
    except Exception:
        created_ok = False
    if created_ok:
        # Prime the multiplexed master once; the warm case also re-primes
        # untimed before each sample so a ControlPersist expiry between rounds
        # is not charged to exec.
        try:
            guest_warm("true", timeout=10)
        except Exception:
            pass

        def exec_docker_warm():
            try:
                guest_warm("true", timeout=10)
            except Exception:
                pass
            ms, rc = timed_docker_warm(["exec", exec_name, "true"])
            return ms if rc == 0 else None

        def exec_docker_nomaster():
            ms, rc = timed_docker(["exec", exec_name, "true"])
            return ms if rc == 0 else None

        add_case("docker exec <warm alpine> true (Kiln Docker, warm SSH master)",
                 exec_docker_warm, key="docker_exec", pair="docker_exec_master",
                 runs=DOCKER_RUNS)
        add_case("docker exec <warm alpine> true (Kiln Docker, no SSH master)",
                 exec_docker_nomaster, key="docker_exec_nomaster",
                 pair="docker_exec_master", runs=DOCKER_RUNS)
    else:
        for label, key in [
            ("docker exec <warm alpine> true (Kiln Docker, warm SSH master)",
             "docker_exec"),
            ("docker exec <warm alpine> true (Kiln Docker, no SSH master)",
             "docker_exec_nomaster"),
        ]:
            add_case(label, None, False, "could not start the warm container",
                     key=key, pair="docker_exec_master", runs=DOCKER_RUNS)
else:
    reason = (docker_reason if not docker_ok else
              f"{ALPINE} not present in the Kiln Docker VM; never pulled")
    for label, key in [
        ("docker run --rm alpine true (Kiln Docker cold start)", "docker_cold"),
        ("docker exec <warm alpine> true (Kiln Docker, warm SSH master)",
         "docker_exec"),
        ("docker exec <warm alpine> true (Kiln Docker, no SSH master)",
         "docker_exec_nomaster"),
    ]:
        add_case(label, None, False, reason, key=key, runs=DOCKER_RUNS)

http_image = http_args = None
if docker_ok:
    if docker_has_image(NGINX):
        http_image, http_args = NGINX, []
    elif docker_has_image(ALPINE):
        http_image = ALPINE
        # alpine's busybox has no httpd applet, so answer one request per
        # connection with nc (which the image does ship).
        http_args = ["sh", "-c",
                     "while true; do printf "
                     "'HTTP/1.1 200 OK\\r\\nContent-Length: 2\\r\\nConnection: close\\r\\n\\r\\nok' "
                     "| nc -l -p 80; done"]

if http_image:
    def http_ready_docker():
        port = free_port()
        name = new_name()
        register("docker", name)
        # Use the engine-style warm master for the run and every probe, so the
        # readiness poll is not dominated by an SSH handshake per iteration.
        try:
            guest_warm("true", timeout=10)
        except Exception:
            pass
        start = time.perf_counter()
        try:
            run = docker_cmd_warm(["run", "-d", "--name", name,
                                   "-p", f"127.0.0.1:{port}:80",
                                   http_image] + http_args)
            if run.returncode != 0:
                return None
            deadline = start + 30
            probe = (f"curl -fsS http://127.0.0.1:{port}/ >/dev/null 2>&1 || "
                     f"wget -qO- http://127.0.0.1:{port}/ >/dev/null 2>&1")
            while time.perf_counter() < deadline:
                try:
                    if guest_warm(probe, timeout=10).returncode == 0:
                        return (time.perf_counter() - start) * 1000.0
                except subprocess.TimeoutExpired:
                    pass
                time.sleep(0.05)
            return None
        finally:
            try:
                docker_cmd_warm(["rm", "-f", name], timeout=30)
            except Exception:
                pass

    add_case("docker start-to-HTTP-ready (published port, Kiln Docker)",
             http_ready_docker, key="docker_http", runs=DOCKER_RUNS)
else:
    reason = (docker_reason if not docker_ok else
              "no nginx:alpine or alpine image in the Kiln Docker VM; never pulled")
    add_case("docker start-to-HTTP-ready (published port, Kiln Docker)",
             None, False, reason, key="docker_http", runs=DOCKER_RUNS)

# --- Warmup, randomised rounds, ABBA for pairs ---------------------------
def attempt(case):
    try:
        return case["fn"]()
    except Exception as exc:
        case["errors"].append(repr(exc))
        return None


def warm_case(case):
    values = []
    failures = 0
    if WARMUP <= 0:
        return 0, 0
    for _ in range(10):
        value = attempt(case)
        if value is None:
            failures += 1
        else:
            values.append(value)
        if len(values) >= WARMUP:
            if len(values) < 5:
                break
            recent = statistics.median(values[-5:])
            previous = statistics.median(values[-6:-1])
            if previous and abs(recent - previous) / previous < 0.05:
                break
    return len(values), failures


rng = random.Random(SEED)
print(f"== Measurement plan: seed={SEED}, warmup={WARMUP} (discarded), "
      f"runs={RUNS}, docker runs={DOCKER_RUNS} ==")
warm_order = [case for case in cases if case["enabled"]]
rng.shuffle(warm_order)
for case in warm_order:
    case["warmup_n"], case["warmup_fail"] = warm_case(case)
print()

rounds = max((case["runs"] for case in cases if case["enabled"]), default=0)
for round_index in range(rounds):
    order = [case for case in cases
             if case["enabled"] and round_index < case["runs"]]
    rng.shuffle(order)
    groups = {}
    for case in order:
        if case["pair"]:
            groups.setdefault(case["pair"], []).append(case)
    for group in groups.values():
        if len(group) != 2:
            continue
        a, b = sorted(group, key=lambda case: case["label"])
        ia, ib = order.index(a), order.index(b)
        want_a_first = (round_index % 2 == 0)
        if (ia < ib) != want_a_first:
            order[ia], order[ib] = b, a
    for case in order:
        case["samples"].append(
            {"value": attempt(case), "round": round_index})

for case in cases:
    for sample in case["samples"]:
        sample["ok"] = sample["value"] is not None


# --- Statistics ----------------------------------------------------------
def quantile_pair(values):
    if len(values) < 2:
        return values[0], values[0]
    q1, _, q3 = statistics.quantiles(values, n=4, method="inclusive")
    return q1, q3


def summary(samples):
    values = sorted(s["value"] for s in samples if s["ok"])
    attempts = len(samples)
    failures = attempts - len(values)
    rate = (100.0 * failures / attempts) if attempts else 0.0
    counts = f"n={len(values)}/{attempts} fail={failures} ({rate:.0f}%)"
    if not values:
        head = f"{counts} (no successful samples)"
        return (f"{head} absolute values suppressed: {gate_text()}"
                if ABSOLUTE_GATE else head)
    median = statistics.median(values)
    if len(values) >= 2:
        q1, q3 = quantile_pair(values)
        spread = f"IQR={q3 - q1:.2f} [{q1:.2f}-{q3:.2f}]"
    else:
        spread = "IQR=n/a"
    if ABSOLUTE_GATE:
        return f"{counts} absolute median/IQR/min/max suppressed: {gate_text()}"
    return (f"{counts} median={median:.2f} {spread} "
            f"min={values[0]:.2f} max={values[-1]:.2f}")


def sign_test(positive, negative):
    n = positive + negative
    if n == 0:
        return 1.0
    k = min(positive, negative)
    tail = sum(math.comb(n, i) for i in range(k + 1)) / (2 ** n)
    return min(1.0, 2 * tail)


print("== Results (ms; n_ok/attempted, IQR = Q1-Q3, min/max are single samples) ==")
for case in cases:
    if case["enabled"]:
        warm = (f"  [warmup discarded: {case['warmup_n']} ok/"
                f"{case['warmup_fail']} fail]")
        print(f"  {case['label']:<58} {summary(case['samples'])}{warm}")
    else:
        print(f"  {case['label']:<58} skipped: {case['reason']}")
    for error in case["errors"][:3]:
        print(f"      error: {error}")
print()

# --- Paired deltas (only same-operation, same-implementation pairs) ------
by_key = {case["key"]: case for case in cases if case["key"]}
print("== Paired deltas (paired by round, ABBA; positive = A slower than B) ==")
printed_pair = False
for a_key, b_key in [("kiln_containers", "apple_list"),
                     ("docker_exec_nomaster", "docker_exec")]:
    a, b = by_key.get(a_key), by_key.get(b_key)
    if not a or not b:
        continue
    a_values = {s["round"]: s["value"] for s in a["samples"] if s["ok"]}
    b_values = {s["round"]: s["value"] for s in b["samples"] if s["ok"]}
    shared = sorted(set(a_values) & set(b_values))
    dropped = len((set(a_values) | set(b_values)) - set(shared))
    deltas = [a_values[r] - b_values[r] for r in shared]
    if not deltas:
        print(f"  A={a['label']}")
        print(f"  B={b['label']}")
        print("    n_pairs=0 (not measured)")
        continue
    median = statistics.median(deltas)
    if len(deltas) >= 2:
        q1, q3 = quantile_pair(sorted(deltas))
        spread = f"IQR={q3 - q1:.2f} [{q1:.2f}-{q3:.2f}]"
    else:
        spread = "IQR=n/a"
    positive = sum(1 for d in deltas if d > 0)
    negative = sum(1 for d in deltas if d < 0)
    zero = sum(1 for d in deltas if d == 0)
    p_value = sign_test(positive, negative)
    base = statistics.median([b_values[r] for r in shared])
    relative = f"{median / base * 100:+.1f}% of median(B)" if base else "n/a"
    print(f"  A={a['label']}")
    print(f"  B={b['label']}")
    print(f"    n_pairs={len(deltas)} dropped_pairs={dropped} "
          f"delta median={median:+.2f} {spread} "
          f"min={min(deltas):+.2f} max={max(deltas):+.2f}")
    print(f"    relative={relative}; sign: {positive} slower / {zero} tie / "
          f"{negative} faster; exact sign test p={p_value:.3g}")
    print("    class: C1 (same operation, same implementation, paired) - "
          "the only valid A-vs-B claim here")
    printed_pair = True
if not printed_pair:
    print("  no comparable pair was measured")
print()


# --- Comparison table ----------------------------------------------------
def median_for(key):
    case = by_key.get(key)
    if not case:
        return None
    values = [s["value"] for s in case["samples"] if s["ok"]]
    return statistics.median(values) if values else None


def cell(value):
    if value is None:
        return "not measured"
    if ABSOLUTE_GATE:
        return "suppressed"
    return f"{value:.2f}"


print("== Comparison (median; ms unless noted; NOT a ranking) ==")
print(f"  {'metric':<26} {'OrbStack':>12} {'Kiln/Apple':>12} {'Kiln/Docker':>12}")
for label, orb, apple, docker in [
    ("CLI list (ps -a)", "orb_list", "apple_list", "docker_list"),
    ("Docker ps (running)", None, None, "docker_ps"),
    ("Kiln engine list", None, "kiln_containers", None),
    ("Cold start alpine", "orb_cold", "apple_cold", "docker_cold"),
    ("Exec (warm, SSH master)", None, None, "docker_exec"),
    ("Exec (warm, no master)", None, None, "docker_exec_nomaster"),
    ("Start-to-HTTP-ready", "orb_http", "apple_http", "docker_http"),
]:
    print(f"  {label:<26} {cell(median_for(orb)):>12} "
          f"{cell(median_for(apple)):>12} {cell(median_for(docker)):>12}")
print()
print("Every row above crosses a runtime or a mechanism (C2), or is absent (C4):")
print("not comparable. OrbStack ran no workloads (read-only), so its workload")
print("cells are absent, not zero. Only the paired delta above is a valid A-vs-B")
print("claim. The Kiln/Docker column is Docker in a VM reached over SSH.")
print()

# --- Bind-mount throughput ----------------------------------------------
print(f"== Bind-mount throughput ({MOUNT_MB} MiB dd; warmups discarded; MB/s) ==")
dd_script = (
    f"dd if=/dev/zero of=/mnt/write.bin bs=1M count={MOUNT_MB} 2>&1; "
    "sync; "
    "dd if=/mnt/write.bin of=/dev/null bs=1M 2>&1"
)
mount_medians = {}


def mount_summary(values, attempts, unit="MB/s"):
    failures = attempts - len(values)
    counts = f"n={len(values)}/{attempts} fail={failures}"
    if not values:
        return (f"{counts} absolute {unit} suppressed: {gate_text()}"
                if ABSOLUTE_GATE else counts)
    median = statistics.median(values)
    if len(values) >= 2:
        q1, q3 = quantile_pair(sorted(values))
        spread = f"IQR={q3 - q1:.2f} [{q1:.2f}-{q3:.2f}]"
    else:
        spread = "IQR=n/a"
    if ABSOLUTE_GATE:
        return f"{counts} absolute {unit} suppressed: {gate_text()}"
    return (f"{counts} median={median:.2f} "
            f"{spread} min={min(values):.2f} max={max(values):.2f}")


if has_image(ALPINE):
    writes, reads = [], []
    for index in range(2 + MOUNT_RUNS):
        name = new_name()
        register("apple", name)
        try:
            result = subprocess.run(
                [CONTAINER, "run", "--rm", "--name", name,
                 "-v", f"{MOUNT_DIR}:/mnt", ALPINE, "sh", "-c", dd_script],
                capture_output=True, text=True, timeout=300,
            )
            rates = parse_dd_rates(result.stdout)
        except Exception:
            rates = []
        if index < 2:  # discarded warmup
            continue
        if len(rates) >= 2:
            writes.append(rates[0])
            reads.append(rates[1])
    print(f"  {'container -v host dir, write':<58} "
          f"{mount_summary(writes, MOUNT_RUNS)}")
    print(f"  {'container -v host dir, read':<58} "
          f"{mount_summary(reads, MOUNT_RUNS)}")
    if writes:
        mount_medians["apple_write"] = statistics.median(writes)
    if reads:
        mount_medians["apple_read"] = statistics.median(reads)
else:
    print(f"  {'container -v host dir':<58} skipped: {ALPINE} not present")


# The Docker provider path stages the host folder through the engine's own
# `docker run` rewrite, which copies it under ~/.kiln/shares/<id>, mounts the
# read-only 9p export at /mnt/kiln and hands Docker the guest path. The fixture
# carries a per-sample marker so every sample stages a new content id: the
# first read of that path is cold in the guest, the second is warm.
SHARE_RUNS = max(5, DOCKER_MOUNT_RUNS)
share_fixture = os.path.join(MOUNT_DIR, f"{PREFIX}-mount")
share_payload = os.path.join(share_fixture, "payload.bin")
dd_read_script = (
    f"dd if=/mnt/payload.bin of=/dev/null bs=1M count={MOUNT_MB} 2>&1; "
    "echo KILN-READ-SPLIT; "
    f"dd if=/mnt/payload.bin of=/dev/null bs=1M count={MOUNT_MB} 2>&1"
)


def record_staged(name):
    try:
        result = docker_cmd(
            ["inspect", "-f", "{{range .Mounts}}{{.Source}}\n{{end}}", name],
            timeout=30)
    except Exception:
        return
    if result.returncode != 0:
        return
    with open(SHARE_STAGE_REGISTRY, "a", encoding="utf-8") as fh:
        for line in result.stdout.splitlines():
            source = line.strip()
            if not source.startswith("/mnt/kiln/"):
                continue
            staged_id = source.rsplit("/", 1)[-1]
            if re.fullmatch(r"[0-9a-f]{32}", staged_id):
                fh.write(staged_id + "\n")


if not docker_ok:
    print(f"  {'docker 9p host share':<58} skipped: {docker_reason}")
elif not os.access(ENGINE, os.X_OK):
    print(f"  {'docker 9p host share':<58} skipped: engine not built at {ENGINE}")
elif not docker_has_image(ALPINE):
    print(f"  {'docker 9p host share':<58} skipped: {ALPINE} not present")
else:
    os.makedirs(share_fixture, exist_ok=True)
    subprocess.run(["dd", "if=/dev/zero", f"of={share_payload}", "bs=1048576",
                    f"count={MOUNT_MB}"], stdout=DEVNULL, stderr=DEVNULL)
    cold_reads, warm_reads = [], []
    for index in range(2 + SHARE_RUNS):
        with open(os.path.join(share_fixture, "marker"), "w",
                  encoding="utf-8") as fh:
            fh.write(f"{PREFIX}-{index}\n")
        name = new_name()
        register("docker", name)
        rates = []
        try:
            started = subprocess.run(
                [ENGINE, "docker", "run", name, ALPINE,
                 "-v", f"{share_fixture}:/mnt:ro", "sh", "-c", dd_read_script],
                stdout=DEVNULL, stderr=DEVNULL, timeout=300)
            if started.returncode == 0:
                record_staged(name)
                waited = docker_cmd(["wait", name], timeout=300)
                logs = docker_cmd(["logs", name], timeout=60)
                codes = waited.stdout.strip().splitlines()
                if waited.returncode == 0 and codes and codes[-1] == "0":
                    rates = parse_dd_rates(logs.stdout + "\n" + logs.stderr)
        except Exception:
            rates = []
        finally:
            try:
                docker_cmd(["rm", "-f", name], timeout=60)
            except Exception:
                pass
        if index < 2:  # discarded warmup
            continue
        if len(rates) >= 2:
            cold_reads.append(rates[0])
            warm_reads.append(rates[1])
    print(f"  {'docker 9p host share, cold read':<58} "
          f"{mount_summary(cold_reads, SHARE_RUNS)}")
    print(f"  {'docker 9p host share, warm read':<58} "
          f"{mount_summary(warm_reads, SHARE_RUNS)}")
    if cold_reads:
        mount_medians["docker_share_cold"] = statistics.median(cold_reads)
    if warm_reads:
        mount_medians["docker_share_warm"] = statistics.median(warm_reads)

print(f"  {'docker -v shared dir (OrbStack)':<58} skipped: OrbStack is read-only in this harness")
print()

print("== Bind-mount comparison (median MB/s; NOT a ranking) ==")
print(f"  {'metric':<26} {'OrbStack':>12} {'Kiln/Apple':>12} {'Kiln/Docker':>12}")
for label, apple_key, docker_key in [
    ("write (100 MiB)", "apple_write", None),
    ("read, warm (100 MiB)", "apple_read", "docker_share_warm"),
    ("read, cold (100 MiB)", None, "docker_share_cold"),
]:
    print(f"  {label:<26} {'not measured':>12} "
          f"{cell(mount_medians.get(apple_key)):>12} "
          f"{cell(mount_medians.get(docker_key)):>12}")
print("  Not comparable (C2): Apple shared dir vs Docker read-only 9p host share")
print("  are different mechanisms, and OrbStack's VirtioFS numbers are not")
print("  measured here (read-only policy). dd read may be page cache and the")
print("  write rate excludes durability.")
print()

# --- Docker Compose project startup --------------------------------------
# One tiny disposable project: a single alpine service with a relative bind
# mount (./data:/data). config, up -d, ps and down are timed separately;
# warmup cycles are discarded and each phase reports n/attempted, failures,
# median and IQR. The project name is recorded in PROJECT_REGISTRY so the
# shell trap removes exactly that project and its guest directory.
print(f"== Docker Compose startup (one alpine service, relative bind mount; "
      f"warmups discarded; ms) ==")
compose_project = f"{PREFIX}-compose"
compose_dir = f"/tmp/{compose_project}"
compose_file = f"{compose_dir}/compose.yml"
compose_yaml = (
    "services:\n"
    "  app:\n"
    f"    image: {ALPINE}\n"
    "    command: [\"sleep\", \"600\"]\n"
    "    volumes:\n"
    "      - ./data:/data\n"
)


def compose_remote(args):
    return " ".join(shlex.quote(part) for part in
                    ["sudo", "-n", "docker", "compose", "-p", compose_project,
                     "-f", compose_file] + list(args))


def timed_compose(args, timeout=180):
    start = time.perf_counter()
    try:
        rc = guest_warm(compose_remote(args), timeout=timeout).returncode
    except subprocess.TimeoutExpired:
        return (time.perf_counter() - start) * 1000.0, 124
    except Exception:
        return (time.perf_counter() - start) * 1000.0, 1
    return (time.perf_counter() - start) * 1000.0, rc


compose_ok = False
compose_reason = ""
if not docker_ok:
    compose_reason = docker_reason
elif not docker_has_image(ALPINE):
    compose_reason = f"{ALPINE} not present in the Kiln Docker VM; never pulled"
else:
    try:
        compose_probe = docker_cmd(["compose", "version"], timeout=30)
        compose_ok = compose_probe.returncode == 0
    except Exception as exc:
        compose_reason = f"docker compose probe failed: {exc!r}"
    if not compose_ok and not compose_reason:
        compose_reason = "docker compose is not available in the Kiln Docker VM"

if compose_ok:
    # Register before setup so a partial fixture is still cleaned up.
    with open(PROJECT_REGISTRY, "a", encoding="utf-8") as fh:
        fh.write(compose_project + "\n")
    setup_script = (
        f"mkdir -p {shlex.quote(compose_dir + '/data')} && "
        f"cat > {shlex.quote(compose_file)} <<'KILN_COMPOSE_EOF'\n"
        f"{compose_yaml}KILN_COMPOSE_EOF")
    try:
        setup_ok = guest(setup_script, timeout=30).returncode == 0
    except Exception:
        setup_ok = False
    if not setup_ok:
        print(f"  {'compose fixture':<58} skipped: could not write the project in the VM")
    else:
        phases = [
            ("config", ["config"]),
            ("up", ["up", "-d"]),
            ("ps", ["ps"]),
            ("down", ["down", "--volumes", "--remove-orphans"]),
        ]
        values = {name: [] for name, _ in phases}
        attempts = {name: 0 for name, _ in phases}
        for index in range(WARMUP + COMPOSE_RUNS):
            try:
                guest_warm("true", timeout=10)
            except Exception:
                pass
            # Start clean: a failed down must not poison the next cycle.
            try:
                guest_warm(compose_remote(["down", "--volumes", "--remove-orphans"]),
                           timeout=120)
            except Exception:
                pass
            for name, args in phases:
                ms, rc = timed_compose(args)
                if index < WARMUP:
                    continue
                attempts[name] += 1
                if rc == 0:
                    values[name].append(ms)
        for name, _ in phases:
            print(f"  {'docker compose ' + name:<58} "
                  f"{mount_summary(values[name], attempts[name], unit='ms')}")
        print(f"  project: {compose_project} (removed by the cleanup trap)")
else:
    for name in ["config", "up", "ps", "down"]:
        print(f"  {'docker compose ' + name:<58} skipped: {compose_reason}")
print()

print_snapshot("after", host_snapshot())
print(f"== Randomisation seed: {SEED} ==")
PY

echo
echo "Fixtures created by this run were removed by the cleanup trap."
echo "OrbStack was not modified: no containers, images, networks or volumes were created."
if [[ "$DOCKER_VM" == 1 ]]; then
  echo "The Kiln Docker VM was already running and was left running."
else
  echo "The Kiln Docker VM was not running and was not started."
fi
