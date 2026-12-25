use super::{push_quoted, vm};
use crate::engine::output::checked;
use anyhow::{Context, Result};

const ENABLE_SCRIPT: &str = r#"set -eu
if docker info --format '{{.ExperimentalBuild}}' 2>/dev/null | grep -qi true \
    && command -v criu >/dev/null 2>&1; then
  echo "Docker checkpoint support is already enabled."
  exit 0
fi
docker info >/dev/null
if [ -n "$(docker ps -q)" ]; then
  echo "Stop running containers before enabling checkpoint support; restarting Docker would interrupt them." >&2
  exit 1
fi
apt-get update
DEBIAN_FRONTEND=noninteractive apt-get install -y criu
if [ -n "$(docker ps -q)" ]; then
  echo "A container started during setup; refusing to restart Docker." >&2
  exit 1
fi
config=/etc/docker/daemon.json
backup=$(mktemp)
had_config=0
if [ -f "$config" ]; then
  cp -p "$config" "$backup"
  had_config=1
fi
trap 'rm -f "$backup"' EXIT
restore_config() {
  if [ "$had_config" -eq 1 ]; then
    cp -p "$backup" "$config"
  else
    rm -f "$config"
  fi
  systemctl restart docker || true
}
python3 - <<'PY'
import json
import os
import stat
import tempfile

path = "/etc/docker/daemon.json"
try:
    with open(path, encoding="utf-8") as source:
        config = json.load(source)
except FileNotFoundError:
    config = {}
if not isinstance(config, dict):
    raise SystemExit("Docker daemon configuration must be a JSON object")
mode = stat.S_IMODE(os.stat(path).st_mode) if os.path.exists(path) else 0o644
config["experimental"] = True
fd, temporary = tempfile.mkstemp(dir="/etc/docker", prefix=".daemon.json.")
try:
    with os.fdopen(fd, "w", encoding="utf-8") as destination:
        json.dump(config, destination, indent=2)
        destination.write("\n")
    os.chmod(temporary, mode)
    os.replace(temporary, path)
finally:
    if os.path.exists(temporary):
        os.unlink(temporary)
PY
if ! systemctl restart docker; then
  restore_config
  echo "Docker did not restart with checkpoint support; the previous daemon configuration was restored." >&2
  exit 1
fi
if ! docker info --format '{{.ExperimentalBuild}}' | grep -qi true; then
  restore_config
  echo "Docker did not report experimental support; the previous daemon configuration was restored." >&2
  exit 1
fi
echo "Docker checkpoint support enabled."
"#;

pub(crate) fn enable() -> Result<String> {
    let mut remote = String::from("sudo -n sh -c ");
    push_quoted(&mut remote, ENABLE_SCRIPT);
    let mut command = vm::ssh()?;
    command.arg(remote);
    checked(&mut command).with_context(|| "Enabling Docker checkpoint support")
}
