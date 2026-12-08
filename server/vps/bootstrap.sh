#!/usr/bin/env bash
# First-boot setup for a Buzz VPS on Ubuntu 26.04 LTS: the generic base
# buzz-server setup builds on. No secrets, no domain. Safe to run again.
#
# From the recipe (cloud-init.sh): first-boot.sh runs it from buzz-agents'
# latest release. On a bare VPS, as root:
#   bash bootstrap.sh <user> "<ssh public key>"
# Block storage attached later (Euronodes adds it only after ordering;
# `buzz-server backup-disk` runs this):
#   sudo bash ~<user>/src/buzz-agents/server/vps/bootstrap.sh --backup-disk <user> [--password-file <file>]
# runs the disk step alone, moving any backups already in /mnt/backup onto it.
# A disk that already holds Buzz backups (another server's backup volume)
# is adopted instead: with that repository's password in <file>, its stale
# locks cleared, this server's own snapshots copied into it, and its
# password made this server's restic password. Without the file it exits
# 3; with a password that doesn't open it, 4 (nothing changed either way).
#
# Sets up: the admin user (sudo without a password, docker, the SSH key);
# no IPv6 on the public interface (loopback keeps ::1);
# SSH by key only with no root login; fail2ban on SSH; ufw allowing 22, 80
# and 443 (the Euronodes panel firewall holds the same rules, and also
# covers ports Docker publishes past ufw); unattended security updates that
# reboot at 04:30 UTC when needed, after the 03:30 backup (buzz-server
# turns that off once it has the data volume); Docker with
# Compose and Buildx from Ubuntu's archive; git, curl, jq, rsync, restic and
# build tools; nak (Nostr keys from the terminal, pinned); 4 GB of swap; the journald cap; UTC; and an empty second
# disk, if one is attached, as /mnt/backup (formatted only when empty).
set -euo pipefail

usage="usage: bootstrap.sh <user> <ssh public key> | --backup-disk <user> [--password-file <file>]"
disk_only=0 password_file=""
if [[ "${1:-}" == --backup-disk ]]; then
  disk_only=1
  shift
  if [[ "${2:-}" == --password-file ]]; then
    password_file="${3:?$usage}"
    [[ -s "$password_file" ]] || { echo "bootstrap: no password in $password_file" >&2; exit 1; }
  fi
fi
user="${1:?$usage}"
[[ $EUID -eq 0 ]] || { echo "bootstrap: run as root" >&2; exit 1; }
[[ "$user" =~ ^[a-z_][a-z0-9_-]{0,31}$ ]] || { echo "bootstrap: bad user name" >&2; exit 1; }

log() { echo "bootstrap: $*"; }
export DEBIAN_FRONTEND=noninteractive

# An empty second disk (or ours from an earlier run) as /mnt/backup, the
# BACKUP_DIR parent. Backups already in /mnt/backup on the main disk move
# onto it first, so the mount doesn't hide them.
# /mnt/backup is root's and open (755) so the admin user reaches buzz/,
# which holds keys and tokens and so is the admin user's only (700): the
# BACKUP_DIR of server/backup.sh. Made whether or not a disk is attached.
backup_dirs() {
  install -d -m 755 /mnt/backup
  chmod 755 /mnt/backup
  install -d -m 700 -o "$user" -g "$user" /mnt/backup/buzz
}

# adopt <disk>: the restic repository on /mnt/buzz-backup-new becomes this
# server's: its password checked (4 when wrong), its stale locks cleared
# (the old server may have died mid-backup), this server's own snapshots
# copied in, the admin user made its owner, and its password this server's.
adopt() {
  local new=/mnt/buzz-backup-new/buzz/restic old=/mnt/backup/buzz/restic home config image
  home="$(getent passwd "$user" | cut -d: -f6)"
  config="$home/.config/buzz-server"
  image=buzz-backup:2
  docker image inspect "$image" >/dev/null 2>&1 ||
    docker build -q -t "$image" - < "$home/src/buzz-agents/server/backup.Dockerfile" >/dev/null
  restic_in() {
    docker run --rm --cap-add DAC_READ_SEARCH -e RESTIC_PASSWORD_FILE=/password \
      -v "$password_file:/password:ro" -v "$new:/repo" "$@"
  }
  local code=0
  restic_in "$image" restic -r /repo --no-cache cat config >/dev/null || code=$?
  # restic's exit code 12: a wrong password.
  if ((code == 12)); then
    echo "bootstrap: that password doesn't open the backups on $1" >&2
    return 4
  elif ((code)); then
    echo "bootstrap: restic couldn't read the backups on $1 (exit $code)" >&2
    return 1
  fi
  # No backup or restore may run meanwhile.
  # Called under ||, so set -e is off in here: every step checks itself.
  if [[ -d /mnt/backup/buzz ]]; then
    exec 9> /mnt/backup/buzz/.lock
    flock -w 3600 9 || { echo "bootstrap: a backup or restore is still running" >&2; return 1; }
  fi
  log "clearing the old server's locks"
  restic_in "$image" restic -r /repo --no-cache unlock --remove-all || return 1
  if [[ -f "$old/config" && -s "$config/restic-password" ]]; then
    log "copying this server's snapshots onto $1"
    # Not read-only: restic locks the repository it copies from too.
    restic_in -v "$old:/from" -v "$config/restic-password:/from-password:ro" "$image" \
      restic -r /repo --no-cache copy --from-repo /from --from-password-file /from-password || {
      echo "bootstrap: copying this server's snapshots failed; nothing changed here" >&2
      return 1
    }
  fi
  chown -R "$user:$user" /mnt/buzz-backup-new/buzz &&
    chmod 700 /mnt/buzz-backup-new/buzz &&
    install -m 600 -o "$user" -g "$user" "$password_file" "$config/restic-password" &&
    install -m 600 -o "$user" -g "$user" /dev/null "$config/restic-password-saved" || return 1
  log "the backups on $1 are this server's now; their password is this server's restic password"
}

backup_disk() {
  log "backup disk"
  local root_disk backup="" disk fstype uuid
  root_disk="$(lsblk -no PKNAME "$(findmnt -no SOURCE /)" 2>/dev/null || true)"
  for disk in $(lsblk -dno NAME,TYPE | awk '$2 == "disk" {print $1}'); do
    [[ "$disk" == "$root_disk" ]] && continue
    # A whole, unpartitioned, unmounted disk only.
    [[ -z "$(lsblk -no MOUNTPOINT "/dev/$disk" | tr -d '[:space:]')" ]] || continue
    [[ "$(lsblk -no NAME "/dev/$disk" | wc -l)" -eq 1 ]] || continue
    # Empty, or ours from an earlier run; never a config drive or other data.
    fstype="$(blkid -s TYPE -o value "/dev/$disk" || true)"
    [[ -z "$fstype" || "$(blkid -s LABEL -o value "/dev/$disk" || true)" == buzz-backup ]] || continue
    backup="/dev/$disk"
    break
  done
  if [[ -z "$backup" ]]; then
    if mountpoint -q /mnt/backup; then
      log "/mnt/backup is already mounted"
    else
      log "no second disk; /mnt/backup stays on the main disk"
    fi
    backup_dirs
    return
  fi
  blkid "$backup" >/dev/null || mkfs.ext4 -q -L buzz-backup "$backup"
  uuid="$(blkid -s UUID -o value "$backup")"
  install -d -m 755 /mnt/backup
  install -d /mnt/buzz-backup-new
  mount "$backup" /mnt/buzz-backup-new
  local done_with_new='umount /mnt/buzz-backup-new; rmdir /mnt/buzz-backup-new'
  if [[ -f /mnt/buzz-backup-new/buzz/restic/config ]]; then
    # Another server's backup volume (unless a wipe emptied it): adopted
    # by buzz-server backup-disk, which asks for its password.
    if ((!disk_only)); then
      eval "$done_with_new"
      log "$backup holds Buzz backups; to use them here run: buzz-server backup-disk"
      backup_dirs
      return
    fi
    [[ -n "$password_file" ]] || {
      eval "$done_with_new"
      echo "bootstrap: $backup holds Buzz backups; their password is needed" >&2
      exit 3
    }
    adopt "$backup" || {
      local code=$?
      eval "$done_with_new"
      exit "$code"
    }
    find /mnt/backup -mindepth 1 -delete
  elif [[ -n "$(ls -A /mnt/backup)" ]]; then
    log "moving the backups in /mnt/backup onto $backup"
    rsync -aHAX /mnt/backup/ /mnt/buzz-backup-new/
    find /mnt/backup -mindepth 1 -delete
  fi
  eval "$done_with_new"
  grep -q " /mnt/backup " /etc/fstab ||
    echo "UUID=$uuid /mnt/backup ext4 defaults,nofail 0 2" >>/etc/fstab
  systemctl daemon-reload
  mountpoint -q /mnt/backup || mount /mnt/backup
  backup_dirs
  log "backup disk $backup at /mnt/backup"
}

if ((disk_only)); then
  backup_disk
  exit 0
fi

key="${2:?$usage}"
[[ "$key" =~ ^(ssh-ed25519|ssh-rsa|ecdsa-sha2-nistp256|sk-ssh-ed25519@openssh.com)\  ]] ||
  { echo "bootstrap: that isn't an SSH public key" >&2; exit 1; }

log "packages"
# On first boot the image's own unattended-upgrades often holds the dpkg
# lock; wait for it rather than fail.
apt_get() { apt-get -o DPkg::Lock::Timeout=600 "$@"; }
apt_get update -q
# full-upgrade: a new kernel needs new packages, which plain upgrade keeps
# back; first boot's reboot then starts the server on it.
apt_get -q -y full-upgrade
apt_get -q -y install --no-install-recommends \
  ca-certificates curl git jq rsync restic build-essential pkg-config \
  ufw fail2ban python3-systemd unattended-upgrades \
  docker.io docker-compose-v2 docker-buildx

log "nak"
# nak (github.com/fiatjaf/nak): buzz-server turns the owner's npub into hex
# with it, and an owner can make a key with `nak key generate`. The nodb
# build keeps no local stores, so nothing of a key is written anywhere.
nak_version=v0.22.3
nak_sha256=a0d2b7be59572cddeb63f216fd5b0d4b63f73b4a0ae2216114ffc35a3e6c4b2b
if ! /usr/local/bin/nak --version 2>/dev/null | grep -qxF "nak version $nak_version"; then
  nak_tmp="$(mktemp)"
  curl -fsSL --retry 3 -o "$nak_tmp" \
    "https://github.com/fiatjaf/nak/releases/download/$nak_version/nak-nodb-$nak_version-linux-amd64"
  echo "$nak_sha256  $nak_tmp" | sha256sum -c --quiet -
  install -m 755 "$nak_tmp" /usr/local/bin/nak
  rm -f "$nak_tmp"
fi

log "time zone and journal"
timedatectl set-timezone UTC
install -d /etc/systemd/journald.conf.d
cat >/etc/systemd/journald.conf.d/buzz.conf <<'EOF'
# Caps the journal, which holds the agents' logs (buzz-agents and its timers).
[Journal]
SystemMaxUse=500M
SystemMaxFileSize=50M
MaxRetentionSec=1month
EOF
systemctl restart systemd-journald

log "user $user"
id "$user" &>/dev/null || useradd --create-home --shell /bin/bash "$user"
usermod -aG sudo,docker "$user"
echo "$user ALL=(ALL) NOPASSWD:ALL" >"/etc/sudoers.d/90-$user"
chmod 440 "/etc/sudoers.d/90-$user"
home="$(getent passwd "$user" | cut -d: -f6)"
install -d -m 700 -o "$user" -g "$user" "$home/.ssh"
touch "$home/.ssh/authorized_keys"
grep -qxF "$key" "$home/.ssh/authorized_keys" || echo "$key" >>"$home/.ssh/authorized_keys"
chown "$user:$user" "$home/.ssh/authorized_keys"
chmod 600 "$home/.ssh/authorized_keys"

log "IPv4 only on the public interface"
# Nothing is served over IPv6, and some services refuse hosting providers'
# IPv6 ranges (Google's token service does, which breaks mage's sign-in), so
# the public interface has no IPv6; loopback keeps ::1. netplan stops router
# advertisements bringing it back at boot; sysctl turns it off now.
iface="$(ip -4 route show default | awk '{print $5; exit}')"
if [[ -n "$iface" ]]; then
  printf '%s\n' \
    "# Buzz: no IPv6 on the public interface. IPv4 stays as cloud-init set it." \
    "network:" "  version: 2" "  ethernets:" "    $iface:" \
    "      accept-ra: false" "      link-local: []" >/etc/netplan/90-buzz-no-ipv6.yaml
  chmod 600 /etc/netplan/90-buzz-no-ipv6.yaml
  netplan generate
  echo "net.ipv6.conf.$iface.disable_ipv6 = 1" >/etc/sysctl.d/90-buzz-no-ipv6.conf
  sysctl -q -p /etc/sysctl.d/90-buzz-no-ipv6.conf
fi
# Programs that still look up IPv6 addresses try IPv4 first.
grep -q '^precedence ::ffff:0:0/96' /etc/gai.conf 2>/dev/null ||
  echo 'precedence ::ffff:0:0/96  100' >>/etc/gai.conf

log "ssh: keys only, no root"
cat >/etc/ssh/sshd_config.d/10-buzz.conf <<EOF
PermitRootLogin no
PasswordAuthentication no
KbdInteractiveAuthentication no
PubkeyAuthentication yes
MaxAuthTries 3
AllowUsers $user
EOF
sshd -t
systemctl reload ssh 2>/dev/null || systemctl restart ssh

log "fail2ban"
cat >/etc/fail2ban/jail.d/buzz.local <<'EOF'
[sshd]
enabled = true
backend = systemd
maxretry = 5
findtime = 10m
bantime = 1h
EOF
systemctl enable --now fail2ban
systemctl restart fail2ban

log "firewall"
ufw --force reset >/dev/null
ufw default deny incoming
ufw default allow outgoing
ufw allow 22/tcp
ufw allow 80/tcp
ufw allow 443/tcp
ufw allow 443/udp
ufw --force enable

log "automatic security updates"
cat >/etc/apt/apt.conf.d/20auto-upgrades <<'EOF'
APT::Periodic::Update-Package-Lists "1";
APT::Periodic::Unattended-Upgrade "1";
APT::Periodic::AutocleanInterval "7";
EOF
cat >/etc/apt/apt.conf.d/52buzz-unattended <<'EOF'
Unattended-Upgrade::Remove-Unused-Dependencies "true";
Unattended-Upgrade::Automatic-Reboot "true";
Unattended-Upgrade::Automatic-Reboot-Time "04:30";
EOF
systemctl enable --now unattended-upgrades

log "docker"
systemctl enable --now docker

log "swap"
if ! swapon --show=NAME --noheadings | grep -q .; then
  fallocate -l 4G /swapfile
  chmod 600 /swapfile
  mkswap /swapfile >/dev/null
  swapon /swapfile
  grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >>/etc/fstab
fi
echo 'vm.swappiness=10' >/etc/sysctl.d/90-buzz-swap.conf
sysctl -q -p /etc/sysctl.d/90-buzz-swap.conf

backup_disk

log "done; reboot if /var/run/reboot-required exists"
