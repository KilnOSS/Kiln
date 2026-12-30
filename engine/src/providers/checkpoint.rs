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

fn remote_command() -> String {
    let mut remote = String::from("sudo -n sh -c ");
    push_quoted(&mut remote, ENABLE_SCRIPT);
    remote
}

pub(crate) fn enable() -> Result<String> {
    let mut command = vm::ssh()?;
    command.arg(remote_command());
    checked(&mut command).with_context(|| "Enabling Docker checkpoint support")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn remote_command_passes_the_script_as_one_shell_word() {
        let remote = remote_command();
        assert!(remote.starts_with("sudo -n sh -c '"));
        let output = Command::new("/bin/sh")
            .args([
                "-c",
                &format!("set -- {remote}; printf '%s\\n%s' \"$#\" \"$5\""),
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let (count, script) = stdout.split_once('\n').unwrap();
        assert_eq!(count, "5");
        assert_eq!(script, ENABLE_SCRIPT);
    }

    #[test]
    fn enable_script_guards_running_containers_on_both_sides_of_install() {
        let first_guard = ENABLE_SCRIPT
            .find("if [ -n \"$(docker ps -q)\" ]")
            .expect("pre-install running-container guard");
        let install = ENABLE_SCRIPT
            .find("apt-get install -y criu")
            .expect("CRIU install");
        let second_guard = ENABLE_SCRIPT[install..]
            .find("if [ -n \"$(docker ps -q)\" ]")
            .map(|offset| install + offset)
            .expect("post-install running-container guard");
        let restart = ENABLE_SCRIPT
            .find("if ! systemctl restart docker")
            .expect("daemon restart");
        assert!(first_guard < install);
        assert!(install < second_guard);
        assert!(second_guard < restart);
        assert!(
            ENABLE_SCRIPT.contains("Stop running containers before enabling checkpoint support")
        );
        assert!(
            ENABLE_SCRIPT.contains("A container started during setup; refusing to restart Docker.")
        );
    }

    #[test]
    fn enable_script_backs_up_and_restores_daemon_configuration() {
        let backup = ENABLE_SCRIPT
            .find("cp -p \"$config\" \"$backup\"")
            .expect("backup");
        let edit = ENABLE_SCRIPT
            .find("json.load(source)")
            .expect("daemon config edit");
        assert!(backup < edit);
        assert!(ENABLE_SCRIPT.contains("had_config=1"));
        assert!(ENABLE_SCRIPT.contains("cp -p \"$backup\" \"$config\""));
        assert!(ENABLE_SCRIPT.contains("rm -f \"$config\""));
        assert!(ENABLE_SCRIPT.contains("trap 'rm -f \"$backup\"' EXIT"));
        // Every failure after the edit restores the previous configuration.
        assert!(ENABLE_SCRIPT.contains("if ! systemctl restart docker; then\n  restore_config"));
        assert!(ENABLE_SCRIPT.contains(
            "if ! docker info --format '{{.ExperimentalBuild}}' | grep -qi true; then\n  restore_config"
        ));
        assert!(ENABLE_SCRIPT.contains("os.chmod(temporary, mode)"));
        assert!(ENABLE_SCRIPT.contains("config[\"experimental\"] = True"));
        assert!(ENABLE_SCRIPT
            .contains("raise SystemExit(\"Docker daemon configuration must be a JSON object\")"));
        assert!(ENABLE_SCRIPT.contains("os.replace(temporary, path)"));
    }
}
