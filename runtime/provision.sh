#!/bin/bash
# Create a private, persistent ARM guest; no global Docker context changes.
set -euo pipefail
umask 077
mkdir -p "$HOME/.kiln/shares"
chmod 700 "$HOME/.kiln/shares"
cd "$HOME/.kiln"

# A disk without its backing image cannot boot; qemu-img would only report it cryptically.
if [[ -f disk.qcow2 && ! -f ubuntu.img ]]; then
  echo "error: $PWD/disk.qcow2 exists but its backing image $PWD/ubuntu.img is missing." >&2
  echo "Remove disk.qcow2 to reprovision from scratch, or restore ubuntu.img beside it." >&2
  exit 1
fi

if [[ ! -f disk.qcow2 ]]; then
  if ! command -v qemu-img >/dev/null 2>&1; then
    echo "error: qemu-img is required to create the guest disk. Install QEMU (for example: brew install qemu) and retry." >&2
    exit 1
  fi
  url=https://cloud-images.ubuntu.com/noble/current
  image=noble-server-cloudimg-arm64.img
  if [[ ! -f ubuntu.img ]]; then
    if ! command -v curl >/dev/null 2>&1; then
      echo "error: curl is required to download the Ubuntu image. Install curl and retry." >&2
      exit 1
    fi
    hash=$(curl -fsSL "$url/SHA256SUMS" | awk -v name="*$image" '$2==name {print $1}')
    if [[ ${#hash} != 64 ]]; then
      echo "error: could not read a valid SHA256 for $image from $url/SHA256SUMS." >&2
      exit 1
    fi
    part=$(mktemp ubuntu.part.XXXXXX)
    trap 'rm -f "$part"' EXIT
    curl -fsSL --retry 3 "$url/$image" -o "$part"
    echo "$hash  $part" | shasum -a 256 -c -
    mv "$part" ubuntu.img
    trap - EXIT
  fi
  qemu-img create -f qcow2 -F qcow2 -b "$PWD/ubuntu.img" disk.qcow2 32G
fi
if [[ ! -f id_ed25519 ]]; then
  ssh-keygen -q -t ed25519 -f id_ed25519 -N '' -C kiln
fi
# Rebuild the seed when it is missing or older than the public key, so a rotated key is not stale.
if [[ ! -f seed.iso || ( -f id_ed25519.pub && id_ed25519.pub -nt seed.iso ) ]]; then
  mkdir -p seed
  printf 'instance-id: kiln-1\nlocal-hostname: kiln\n' >seed/meta-data
  cat >seed/user-data <<CLOUD
#cloud-config
ssh_pwauth: false
ssh_authorized_keys:
  - $(cat id_ed25519.pub)
CLOUD
  # The public key above is expanded by the host; keep this part literal so the
  # guest shell syntax (quotes, $, ${}) reaches cloud-init unchanged.
  cat >>seed/user-data <<'CLOUD'
apt:
  primary:
    - arches: [default]
      uri: https://ports.ubuntu.com/ubuntu-ports
  security:
    - arches: [default]
      uri: https://ports.ubuntu.com/ubuntu-ports
  # Retry transient failures instead of failing the whole first boot.
  conf: |
    Acquire::Retries "5";
    Acquire::http::Timeout "30";
    Acquire::https::Timeout "30";
    Acquire::http::Pipeline-Depth "0";
package_update: true
# Install only what the guest cannot boot without: docker.io (daemon, CLI,
# containerd, runc) and docker-compose-v2 for Compose files. sshd comes from the
# base cloud image and 9p from the kernel, so neither needs a package here.
# Base-image extras (lxd-installer, ubuntu-fan, multipath-tools) are purged in
# runcmd once Docker is up; the reasons each is safe to drop are there.
packages: [docker.io, docker-compose-v2]
# Stop services this guest never uses before they start. Masking is
# idempotent, `--now` also stops anything already running, and `|| true`
# tolerates units this image does not ship.
bootcmd:
  - |
    systemctl mask --now \
      snapd.service snapd.socket snapd.seeded.service \
      snapd.refresh.timer snapd.refresh.service \
      ModemManager.service udisks2.service multipathd.service iscsid.service \
      lxd-installer.socket ubuntu-fan.service apport.service \
      unattended-upgrades.service apt-daily.timer apt-daily-upgrade.timer || true
runcmd:
  # Raise kernel limits once, so a user's own sysctl edits survive.
  - |
    set -eu
    if [ ! -e /etc/sysctl.d/99-kiln.conf ]; then
      printf '%s\n' \
        'vm.max_map_count = 262144' \
        'fs.inotify.max_user_instances = 1024' \
        'fs.inotify.max_user_watches = 1048576' \
        'net.core.somaxconn = 4096' \
        'net.ipv4.tcp_tw_reuse = 1' \
        >/etc/sysctl.d/99-kiln.conf
    fi
    sysctl -q -p /etc/sysctl.d/99-kiln.conf >/dev/null 2>&1 || true
  # Write daemon config only if absent, so guest data and a user's edits survive.
  # Log growth is bounded by the json-file max-size/max-file cap below. The
  # housekeeping stops there on purpose: no `docker system prune`, no volume or
  # builder cleanup, because images, containers, volumes and build cache are
  # user data.
  - |
    set -eu
    install -d -m 0755 /etc/docker
    wrote=
    fresh=
    # A default pool only affects new networks; skip it if Docker already has state.
    if [ ! -d /var/lib/docker ]; then
      fresh=1
    fi
    if [ ! -e /etc/docker/daemon.json ]; then
      pool=
      if [ -n "$fresh" ]; then
        pool='"default-address-pools": [{"base": "10.201.0.0/16", "size": 24}],'
      fi
      printf '{\n  %s"log-driver": "json-file",\n  "log-opts": {"max-size": "10m", "max-file": "3"},\n  "default-ulimits": {"nofile": {"Name": "nofile", "Hard": 1048576, "Soft": 1048576}}\n}\n' "$pool" >/etc/docker/daemon.json
      wrote=1
    fi
    # Enable socket and service together so activation and startup agree.
    systemctl enable --now docker.socket docker
    if [ -n "${wrote:-}" ]; then
      systemctl restart docker
    fi
    # Let the default user reach the socket directly, so engine calls do not
    # pay for a sudo hop. Running sessions pick the group up on next login.
    default_user=$(getent passwd 1000 | cut -d: -f1)
    if [ -n "$default_user" ]; then
      usermod -aG docker "$default_user"
    fi
    # The containerd image store needs an empty store and a Docker that supports
    # it; roll back if the daemon rejects it so the guest still boots.
    if [ -n "${wrote:-}" ] && [ -n "$fresh" ] && ! grep -q containerd-snapshotter /etc/docker/daemon.json; then
      major=$(docker version --format '{{.Server.Version}}' 2>/dev/null | cut -d. -f1 || true)
      if [ "${major:-0}" -ge 25 ] 2>/dev/null; then
        cp /etc/docker/daemon.json /etc/docker/daemon.json.kiln
        python3 -c 'import json; p="/etc/docker/daemon.json"; d=json.load(open(p)); d.setdefault("features", {})["containerd-snapshotter"]=True; json.dump(d, open(p, "w"), indent=2)'
        if systemctl restart docker && docker info >/dev/null 2>&1; then
          rm -f /etc/docker/daemon.json.kiln
        else
          mv /etc/docker/daemon.json.kiln /etc/docker/daemon.json
          systemctl restart docker || true
        fi
      fi
    fi
    # host.docker.internal must reach the Mac: Docker's host-gateway has to
    # point at slirp's host address (10.0.2.2), and the guest shell gets the
    # same name. Idempotent, and rolled back if the daemon rejects the change.
    if ! grep -q host-gateway-ip /etc/docker/daemon.json; then
      cp /etc/docker/daemon.json /etc/docker/daemon.json.kiln
      python3 -c 'import json; p="/etc/docker/daemon.json"; d=json.load(open(p)); d.setdefault("host-gateway-ip","10.0.2.2"); json.dump(d, open(p,"w"), indent=2)'
      if systemctl restart docker && docker info >/dev/null 2>&1; then
        rm -f /etc/docker/daemon.json.kiln
      else
        mv /etc/docker/daemon.json.kiln /etc/docker/daemon.json
        systemctl restart docker || true
      fi
    fi
    grep -qs host.docker.internal /etc/hosts || echo "10.0.2.2 host.docker.internal" >> /etc/hosts
  # Reclaim qcow2 clusters freed by deleted files. fstrim only discards blocks
  # the filesystem already reports free, so it never touches live data. The
  # weekly timer batches discards; a oneshot at boot catches space freed while
  # the guest was up. Both steps are idempotent: enabling an enabled unit and
  # starting an active timer are no-ops.
  - |
    set -eu
    unit=/etc/systemd/system/kiln-fstrim.service
    if [ ! -e "$unit" ]; then
      cat >"$unit" <<'UNIT'
    [Unit]
    Description=Trim free blocks once at boot (Kiln)
    Documentation=man:fstrim(8)
    # Only the real read-write root, never a rescue shell, read-only root or
    # container view where trimming would be pointless or surprising.
    ConditionPathIsMountPoint=/
    ConditionPathIsReadWrite=/
    After=local-fs.target
    RequiresMountsFor=/
    [Service]
    Type=oneshot
    ExecStart=/usr/sbin/fstrim -av
    Nice=19
    IOSchedulingClass=idle
    [Install]
    WantedBy=multi-user.target
    UNIT
    fi
    systemctl daemon-reload
    systemctl enable fstrim.timer 2>/dev/null || true
    systemctl start fstrim.timer 2>/dev/null || true
    systemctl enable kiln-fstrim.service 2>/dev/null || true
  # Online discard is a tradeoff, not a replacement for the timer: it frees
  # clusters at unlink time but turns every delete into a discard that can
  # stall a busy virtual disk, so fstrim.timer stays the primary mechanism.
  # Only remount with discard when root is ext4 and the backing device
  # advertises support; a failed remount leaves the mount untouched. Nothing is
  # written to /etc/fstab, so an option the device stops accepting can never
  # break the next boot.
  - |
    set -eu
    root_src=$(findmnt -n -o SOURCE / || true)
    root_fs=$(findmnt -n -o FSTYPE / || true)
    root_dev=$(readlink -f "${root_src:-}" 2>/dev/null || true)
    root_disk=
    discard_max=0
    if [ -n "$root_dev" ]; then
      root_disk=$(lsblk -no PKNAME "$root_dev" 2>/dev/null | head -n1 || true)
      [ -n "$root_disk" ] || root_disk=$(basename "$root_dev")
    fi
    if [ -n "$root_disk" ] && [ -r "/sys/block/$root_disk/queue/discard_max_bytes" ]; then
      discard_max=$(cat "/sys/block/$root_disk/queue/discard_max_bytes")
    fi
    if [ "$root_fs" = ext4 ] && [ "$discard_max" -gt 0 ] 2>/dev/null; then
      if ! findmnt -n -o OPTIONS / | grep -qw discard; then
        mount -o remount,discard / 2>/dev/null || true
      fi
    fi
  # Shrink the initramfs to the modules the root disk actually needs. Most of
  # the initramfs time was loading md/raid and running its xor benchmark for a
  # guest with one virtio disk and no RAID. Only rebuild when the setting is
  # not already in place, and drop it again if the rebuild fails so the next
  # boot retries instead of leaving a half-applied config.
  - |
    set -eu
    conf=/etc/initramfs-tools/conf.d/99-kiln-modules.conf
    if command -v update-initramfs >/dev/null 2>&1 && [ ! -e "$conf" ]; then
      printf 'MODULES=dep\n' >"$conf"
      if ! update-initramfs -u -k all; then
        rm -f "$conf"
      fi
    fi
  # Drop base-image packages this guest never uses. They are already masked in
  # bootcmd, so removing them only reclaims disk and apt/update bandwidth, and
  # Docker, Compose, sshd and 9p do not link against any of them:
  # - lxd-installer: a shim that installs LXD from snap on first use. Kiln runs
  #   Docker, never LXD, so the shim and its snap seed have no consumer.
  # - ubuntu-fan: the Fan network overlay for routing across many hosts. The
  #   guest has one virtio NIC on a private, host-forwarded QEMU network.
  # - multipath-tools: multipathd and iSCSI/SAN path failover. The guest has a
  #   single virtio disk, so a device never has more than one path.
  # Runs after the initramfs step so any rebuild the removal triggers already
  # uses MODULES=dep. No --auto-remove: dependencies are left to apt, and this
  # never touches /var/lib/docker or user files. A missing package or a busy
  # dpkg must never fail provisioning.
  - |
    set -eu
    victims=
    for pkg in lxd-installer ubuntu-fan multipath-tools; do
      if dpkg -s "$pkg" >/dev/null 2>&1; then
        victims="$victims $pkg"
      fi
    done
    if [ -n "$victims" ]; then
      # Unquoted $victims is intended: fixed package-name literals, one per word.
      DEBIAN_FRONTEND=noninteractive apt-get -y -q purge $victims >/dev/null 2>&1 || true
    fi
  # Mount the read-only 9p export of ~/.kiln/shares. The device is fixed at VM
  # boot, so a guest that was created before sharing existed simply skips it;
  # the engine mounts it on demand or asks for a restart.
  #
  # Every staged path is immutable: it is published only when complete, named
  # after its content, never rewritten, and a source change creates a new path.
  # Caching can therefore never serve stale data for a path, so the faster
  # cache=fscache is used instead of cache=none.
  - |
    set -eu
    if ! grep -qs ' /mnt/kiln ' /proc/mounts; then
      install -d -m 0755 /mnt/kiln
      mount -t 9p -o trans=virtio,version=9p2000.L,ro,cache=fscache,msize=1048576,access=any kiln /mnt/kiln || true
    fi
  - [touch, /var/lib/kiln-ready]
  # Once the first boot has succeeded, stop re-running cloud-init's first-boot
  # final modules on every boot. runcmd stays because it re-mounts /mnt/kiln
  # and enables Docker; the rest already persisted to disk.
  - |
    set -eu
    marker=/etc/cloud/cloud.cfg.d/99-kiln-steady.cfg
    if [ -e /var/lib/kiln-ready ] && [ ! -e "$marker" ]; then
      printf '%s\n' \
        'cloud_final_modules:' \
        '  - [runcmd, always]' \
        '  - [final-message, always]' \
        >"$marker"
    fi
CLOUD
  # Build beside the destination (same filesystem) so replacing an old seed is atomic.
  seed_tmp=$(mktemp -d seed.tmp.XXXXXX)
  trap 'rm -rf "$seed_tmp"' EXIT
  hdiutil makehybrid -quiet -o "$seed_tmp/seed.iso" seed -iso -joliet -default-volume-name cidata
  mv "$seed_tmp/seed.iso" seed.iso
  rm -rf "$seed_tmp"
  trap - EXIT
fi
