#!/usr/bin/env bash
# Benchmark Kiln's runtime paths against OrbStack on this Mac.
#
# Safety model:
#   * OrbStack is measured READ-ONLY. This script only runs `docker version`,
#     `docker ps -a` and reads its processes with `ps`. It never creates,
#     starts, stops, pulls or deletes anything on OrbStack.
#   * Every fixture is named kiln-check-bench-<date>-<pid>-<n> (containers) or
#     /tmp/kiln-check-bench-<date>-<pid>-mount (a guest directory). A trap
#     deletes exactly the names recorded in a per-run registry. Nothing else
#     is touched, and the prefix makes repeated runs independent.
#   * The Kiln Docker VM is only used if it is ALREADY running. This script
#     never boots it (`kiln-engine docker boot` / QEMU are never invoked).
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
#   KILN_HOME               Kiln state directory (default ~/.kiln)

set -euo pipefail

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"

CONTAINER="${CONTAINER:-/usr/local/bin/container}"
DOCKER="${DOCKER:-docker}"
ENGINE="${KILN_ENGINE:-$REPO_ROOT/engine/target/release/kiln-engine}"
KILN_HOME="${KILN_HOME:-$HOME/.kiln}"
RUNS="${KILN_BENCH_RUNS:-10}"
MOUNT_RUNS="${KILN_BENCH_MOUNT_RUNS:-10}"
MOUNT_MB="${KILN_BENCH_MOUNT_MB:-100}"

# Date plus pid: two runs never share a prefix, even on the same day.
FIXTURE_PREFIX="kiln-check-bench-$(date +%Y%m%d)-$$"
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/${FIXTURE_PREFIX}.XXXXXX")"
REGISTRY="$WORK_DIR/fixtures.txt"
DOCKER_MOUNT_REGISTRY="$WORK_DIR/docker-mounts.txt"
MOUNT_DIR="$WORK_DIR/mount"
mkdir -p "$MOUNT_DIR"
: >"$REGISTRY"
: >"$DOCKER_MOUNT_REGISTRY"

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
  if [[ -s "$DOCKER_MOUNT_REGISTRY" ]]; then
    while IFS= read -r dir; do
      [[ "$dir" =~ ^/tmp/kiln-check-bench-[0-9]{8}-[0-9]+-mount$ ]] || continue
      if docker_vm_ready; then
        kiln_ssh 4 "rm -rf -- '$dir'" >/dev/null 2>&1
      else
        echo "warning: Kiln Docker VM unreachable; left directory $dir" >&2
      fi
    done <"$DOCKER_MOUNT_REGISTRY"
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

export PREFIX="$FIXTURE_PREFIX" RUNS MOUNT_RUNS MOUNT_MB
export CONTAINER DOCKER ENGINE MOUNT_DIR REGISTRY
export DOCKER_VM DOCKER_VM_REASON KILN_HOME DOCKER_MOUNT_REGISTRY

python3 - <<'PY'
import json
import os
import re
import shlex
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
DOCKER_VM = os.environ["DOCKER_VM"] == "1"
DOCKER_VM_REASON = os.environ["DOCKER_VM_REASON"]
KILN_HOME = os.environ["KILN_HOME"]
DOCKER_MOUNT_REGISTRY = os.environ["DOCKER_MOUNT_REGISTRY"]
ALPINE = "alpine:3.22"
NGINX = "nginx:alpine"
DEVNULL = subprocess.DEVNULL

# Same connection details as the engine, but no multiplexing socket.
SSH_BASE = [
    "ssh", "-F", "/dev/null",
    "-o", "ConnectTimeout=4", "-o", "BatchMode=yes",
    "-o", "IdentitiesOnly=yes",
    "-o", "StrictHostKeyChecking=accept-new",
    "-o", "UserKnownHostsFile=known_hosts",
    "-o", "ControlMaster=no", "-o", "ControlPath=none",
    "-i", "id_ed25519", "-p", "55229", "ubuntu@127.0.0.1",
]


def guest(remote, timeout=180):
    return subprocess.run(
        SSH_BASE + [remote], cwd=KILN_HOME,
        capture_output=True, text=True, timeout=timeout,
    )


def docker_cmd(args, timeout=180):
    remote = "sudo -n docker " + " ".join(shlex.quote(str(a)) for a in args)
    return guest(remote, timeout=timeout)


def timed(cmd):
    start = time.perf_counter()
    rc = subprocess.run(cmd, stdout=DEVNULL, stderr=DEVNULL).returncode
    return (time.perf_counter() - start) * 1000.0, rc


def timed_docker(args):
    start = time.perf_counter()
    rc = docker_cmd(args).returncode
    return (time.perf_counter() - start) * 1000.0, rc


def register(runtime, name):
    with open(REGISTRY, "a", encoding="utf-8") as fh:
        fh.write(f"{runtime} {name}\n")
    if runtime == "docker" and _docker_names is not None:
        _docker_names.add(name)


def apple_container_names():
    result = subprocess.run(
        [CONTAINER, "ls", "-a", "--format", "json"],
        capture_output=True, text=True,
    )
    try:
        return {item["configuration"]["id"] for item in json.loads(result.stdout)}
    except Exception:
        return set()


_docker_names = None
_docker_images = {}


def docker_container_names():
    global _docker_names
    if _docker_names is None:
        result = docker_cmd(["container", "ls", "-a", "--format", "{{.Names}}"],
                            timeout=30)
        _docker_names = set(result.stdout.split()) if result.returncode == 0 else set()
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
    return subprocess.run(
        [CONTAINER, "image", "inspect", ref], stdout=DEVNULL, stderr=DEVNULL
    ).returncode == 0


def docker_has_image(ref):
    if ref not in _docker_images:
        _docker_images[ref] = docker_cmd(["image", "inspect", ref], timeout=30).returncode == 0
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


cases = []


def add_case(label, fn, enabled=True, reason="", key=None):
    cases.append({"label": label, "fn": fn, "enabled": enabled,
                  "reason": reason, "samples": [], "key": key})


# --- CLI listing latency -------------------------------------------------
def list_docker():
    ms, rc = timed([DOCKER, "ps", "-a"])
    return ms if rc == 0 else None


def list_apple():
    ms, rc = timed([CONTAINER, "ls", "-a", "--format", "json"])
    return ms if rc == 0 else None


add_case("docker ps -a (OrbStack, read-only)", list_docker, key="orb_list")
add_case("container ls -a --format json (Apple)", list_apple, key="apple_list")

if os.access(ENGINE, os.X_OK):
    def list_kiln_containers():
        ms, rc = timed([ENGINE, "apple", "containers"])
        return ms if rc == 0 else None

    def list_kiln_images():
        ms, rc = timed([ENGINE, "apple", "images"])
        return ms if rc == 0 else None

    add_case("kiln-engine apple containers (Kiln path)", list_kiln_containers,
             key="kiln_containers")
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
if DOCKER_VM:
    def list_docker_kiln():
        ms, rc = timed_docker(["ps", "-a"])
        return ms if rc == 0 else None

    add_case("docker ps -a (Kiln Docker VM)", list_docker_kiln, key="docker_list")

    if docker_has_image(ALPINE):
        def cold_start_docker():
            name = new_name()
            register("docker", name)
            ms, rc = timed_docker(["run", "--rm", "--name", name, ALPINE, "true"])
            return ms if rc == 0 else None

        add_case("docker run --rm alpine true (Kiln Docker cold start)",
                 cold_start_docker, key="docker_cold")

        exec_name = new_name()
        register("docker", exec_name)
        created = docker_cmd(["run", "-d", "--name", exec_name, ALPINE, "sleep", "600"])
        if created.returncode == 0:
            def exec_docker():
                ms, rc = timed_docker(["exec", exec_name, "true"])
                return ms if rc == 0 else None

            add_case("docker exec <warm alpine> true (Kiln Docker)", exec_docker,
                     key="docker_exec")
        else:
            add_case("docker exec <warm alpine> true (Kiln Docker)", None, False,
                     "could not start the warm container", key="docker_exec")
    else:
        for label, key in [
            ("docker run --rm alpine true (Kiln Docker cold start)", "docker_cold"),
            ("docker exec <warm alpine> true (Kiln Docker)", "docker_exec"),
        ]:
            add_case(label, None, False,
                     f"{ALPINE} not present in the Kiln Docker VM; never pulled",
                     key=key)

    http_image = http_args = None
    if docker_has_image(NGINX):
        http_image, http_args = NGINX, []
    elif docker_has_image(ALPINE):
        http_image = ALPINE
        http_args = ["sh", "-c",
                     "mkdir -p /var/www && echo ok > /var/www/index.html && "
                     "exec httpd -f -p 80 -h /var/www"]

    if http_image:
        def http_ready_docker():
            port = free_port()
            name = new_name()
            register("docker", name)
            start = time.perf_counter()
            try:
                run = docker_cmd(["run", "-d", "--name", name,
                                  "-p", f"127.0.0.1:{port}:80",
                                  http_image] + http_args)
                if run.returncode != 0:
                    return None
                deadline = start + 30
                probe = (f"curl -fsS http://127.0.0.1:{port}/ >/dev/null 2>&1 || "
                         f"wget -qO- http://127.0.0.1:{port}/ >/dev/null 2>&1")
                while time.perf_counter() < deadline:
                    if guest(probe, timeout=10).returncode == 0:
                        return (time.perf_counter() - start) * 1000.0
                    time.sleep(0.05)
                return None
            finally:
                docker_cmd(["rm", "-f", name])

        add_case("docker start-to-HTTP-ready (published port, Kiln Docker)",
                 http_ready_docker, key="docker_http")
    else:
        add_case("docker start-to-HTTP-ready (published port, Kiln Docker)",
                 None, False,
                 "no nginx:alpine or alpine image in the Kiln Docker VM; never pulled",
                 key="docker_http")
else:
    for label, key in [
        ("docker ps -a (Kiln Docker VM)", "docker_list"),
        ("docker run --rm alpine true (Kiln Docker cold start)", "docker_cold"),
        ("docker exec <warm alpine> true (Kiln Docker)", "docker_exec"),
        ("docker start-to-HTTP-ready (published port, Kiln Docker)", "docker_http"),
    ]:
        add_case(label, None, False, DOCKER_VM_REASON, key=key)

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
        print(f"  {case['label']:<56} {summary(case['samples'])}")
    else:
        print(f"  {case['label']:<56} skipped: {case['reason']}")
print()

# --- Bind-mount throughput ----------------------------------------------
print(f"== Bind-mount throughput ({MOUNT_MB} MiB dd, {MOUNT_RUNS} runs; MB/s) ==")
dd_script = (
    f"dd if=/dev/zero of=/mnt/write.bin bs=1M count={MOUNT_MB} 2>&1; "
    "sync; "
    "dd if=/mnt/write.bin of=/dev/null bs=1M 2>&1"
)
mount_medians = {}

if has_image(ALPINE):
    writes, reads = [], []
    for _ in range(MOUNT_RUNS):
        name = new_name()
        register("apple", name)
        result = subprocess.run(
            [CONTAINER, "run", "--rm", "--name", name,
             "-v", f"{MOUNT_DIR}:/mnt", ALPINE, "sh", "-c", dd_script],
            capture_output=True, text=True,
        )
        rates = parse_dd_rates(result.stdout)
        if len(rates) >= 2:
            writes.append(rates[0])
            reads.append(rates[1])
    print(f"  {'container -v shared dir, write':<56} {summary(writes)}")
    print(f"  {'container -v shared dir, read':<56} {summary(reads)}")
    if writes:
        mount_medians["apple_write"] = statistics.median(writes)
    if reads:
        mount_medians["apple_read"] = statistics.median(reads)
else:
    print(f"  {'container -v shared dir':<56} skipped: {ALPINE} not present")

if DOCKER_VM and docker_has_image(ALPINE):
    docker_mount_dir = f"/tmp/{PREFIX}-mount"
    with open(DOCKER_MOUNT_REGISTRY, "a", encoding="utf-8") as fh:
        fh.write(docker_mount_dir + "\n")
    guest(f"mkdir -p {shlex.quote(docker_mount_dir)}", timeout=30)
    writes, reads = [], []
    for _ in range(MOUNT_RUNS):
        name = new_name()
        register("docker", name)
        result = docker_cmd(["run", "--rm", "--name", name,
                             "-v", f"{docker_mount_dir}:/mnt", ALPINE,
                             "sh", "-c", dd_script])
        rates = parse_dd_rates(result.stdout)
        if len(rates) >= 2:
            writes.append(rates[0])
            reads.append(rates[1])
    print(f"  {'docker -v guest dir, write (Kiln Docker)':<56} {summary(writes)}")
    print(f"  {'docker -v guest dir, read (Kiln Docker)':<56} {summary(reads)}")
    if writes:
        mount_medians["docker_write"] = statistics.median(writes)
    if reads:
        mount_medians["docker_read"] = statistics.median(reads)
elif DOCKER_VM:
    print(f"  {'docker -v guest dir (Kiln Docker)':<56} skipped: {ALPINE} not present")
else:
    print(f"  {'docker -v guest dir (Kiln Docker)':<56} skipped: {DOCKER_VM_REASON}")
print(f"  {'docker -v shared dir (OrbStack)':<56} skipped: OrbStack is read-only in this harness")
print()

# --- Comparison table ----------------------------------------------------
by_key = {case["key"]: case for case in cases if case["key"]}


def median_for(key):
    case = by_key.get(key)
    if not case or not case["samples"]:
        return None
    return statistics.median(case["samples"])


def cell(value):
    return "not measured" if value is None else f"{value:.2f}"


print("== Comparison (median; ms unless noted) ==")
print(f"  {'metric':<26} {'OrbStack':>12} {'Kiln/Apple':>12} {'Kiln/Docker':>12}")
for label, orb, apple, docker in [
    ("CLI list", "orb_list", "apple_list", "docker_list"),
    ("Kiln engine list", None, "kiln_containers", None),
    ("Cold start alpine", "orb_cold", "apple_cold", "docker_cold"),
    ("Exec (warm container)", None, None, "docker_exec"),
    ("Start-to-HTTP-ready", "orb_http", "apple_http", "docker_http"),
]:
    print(f"  {label:<26} {cell(median_for(orb)):>12} "
          f"{cell(median_for(apple)):>12} {cell(median_for(docker)):>12}")
print(f"  {'Bind-mount write (MB/s)':<26} {'not measured':>12} "
      f"{cell(mount_medians.get('apple_write')):>12} "
      f"{cell(mount_medians.get('docker_write')):>12}")
print(f"  {'Bind-mount read (MB/s)':<26} {'not measured':>12} "
      f"{cell(mount_medians.get('apple_read')):>12} "
      f"{cell(mount_medians.get('docker_read')):>12}")
print()
print("Not comparable: OrbStack ran no workloads (read-only), so its workload")
print("cells are absent, not zero. Kiln/Apple and Kiln/Docker use different")
print("runtime and mount mechanisms; treat columns as separate measurements.")
print()

load = os.getloadavg()
print(f"== Host load at end: {load[0]:.2f} {load[1]:.2f} {load[2]:.2f} ==")
PY

echo
echo "Fixtures created by this run were removed by the cleanup trap."
echo "OrbStack was not modified: no containers, images, networks or volumes were created."
if [[ "$DOCKER_VM" == 1 ]]; then
  echo "The Kiln Docker VM was already running and was left running."
else
  echo "The Kiln Docker VM was not running and was not started."
fi
