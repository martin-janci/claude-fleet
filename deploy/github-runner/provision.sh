#!/bin/bash
# Provisions the dedicated `gha-runner` WSL distro on APOLLO as a GitHub
# Actions self-hosted runner host. Run as root, once, on the distro's first
# boot (while /mnt/c is still mounted, so this script can be read from it).
set -euo pipefail

RUNNER_VERSION=2.338.2
RUNNER_SHA256=baebf204307bac6193480852732f0aba2ae97b6c5597c244f4d5558390147c40
TOKENS_FILE="$1"   # lines: <repo> <count> <registration-token>

export DEBIAN_FRONTEND=noninteractive

# --- isolation: no Windows drives, no Windows exe interop, systemd on -------
cat >/etc/wsl.conf <<'EOF'
[boot]
systemd=true

[automount]
enabled=false
mountFsTab=false

[interop]
enabled=false
appendWindowsPath=false

[user]
default=runner
EOF

# --- packages the ubuntu-24.04 hosted image has and the CI jobs rely on ------
apt-get update -q
apt-get install -yq --no-install-recommends \
  ca-certificates curl wget git jq unzip zip xz-utils file sudo tmux python3 \
  sqlite3 shellcheck minisign build-essential pkg-config libssl-dev \
  libwebkit2gtk-4.1-dev libxdo-dev libayatana-appindicator3-dev librsvg2-dev \
  libgtk-3-dev libsoup-3.0-dev libjavascriptcoregtk-4.1-dev \
  docker.io docker-buildx iptables openssh-client libicu74 cron
systemctl enable docker cron

# --- the unprivileged user the runners run as ------------------------------
if ! id runner >/dev/null 2>&1; then
  useradd -m -s /bin/bash runner
fi
usermod -aG docker runner
getent group kvm >/dev/null && usermod -aG kvm runner || true
# Hosted runners give the job passwordless sudo and several jobs `sudo
# apt-get install`. Root here is root of THIS distro only: no /mnt/c, no
# interop, no access to the Ubuntu-24.04 distro's files.
echo 'runner ALL=(ALL) NOPASSWD:ALL' >/etc/sudoers.d/runner
chmod 440 /etc/sudoers.d/runner

# rustup (dtolnay/rust-toolchain installs the pinned toolchain on top)
if [ ! -x /home/runner/.cargo/bin/rustup ]; then
  sudo -u runner -H bash -c 'curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none'
fi

# --- the runner binaries ----------------------------------------------------
tarball=/opt/actions-runner-${RUNNER_VERSION}.tar.gz
if [ ! -f "$tarball" ]; then
  curl -sSfL -o "$tarball" "https://github.com/actions/runner/releases/download/v${RUNNER_VERSION}/actions-runner-linux-x64-${RUNNER_VERSION}.tar.gz"
fi
echo "${RUNNER_SHA256}  ${tarball}" | sha256sum -c -
mkdir -p /opt/actions-runner

while read -r repo count token; do
  [ -n "$repo" ] || continue
  short=$(case "$repo" in claude-fleet) echo cf;; fleet-mobile) echo fm;; *) echo "$repo";; esac)
  for i in $(seq 1 "$count"); do
    name="apollo-${short}-${i}"
    dir="/opt/actions-runner/${name}"
    if [ -f "$dir/.runner" ]; then echo "already configured: $name"; continue; fi
    mkdir -p "$dir"
    tar -xzf "$tarball" -C "$dir"
    chown -R runner: "$dir"
    sudo -u runner -H "$dir/config.sh" --unattended \
      --url "https://github.com/martin-janci/${repo}" --token "$token" \
      --name "$name" --labels apollo --work _work --replace
    # Each runner its own rustup home: four jobs installing the pinned
    # toolchain into one ~/.rustup at once collide ("could not rename
    # component file ... Directory not empty"). CARGO_HOME (the registry,
    # installed tools) stays shared; cargo locks it across processes.
    echo "RUSTUP_HOME=/home/runner/.rustup-${name}" >>"$dir/.env"
    (cd "$dir" && ./svc.sh install runner && ./svc.sh start)
  done
done <"$TOKENS_FILE"

# --- weekly reset of the persistent cargo target dirs (they only grow) -----
cat >/etc/cron.d/ci-target-prune <<'EOF'
# Sundays 04:00: drop persistent build dirs; the next run rebuilds them.
0 4 * * 0 runner rm -rf /home/runner/ci-target /home/runner/.cache/ci-target; docker system prune -af --filter until=168h >/dev/null 2>&1
EOF
echo "provisioned"
