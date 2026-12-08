#!/usr/bin/env bash
# First boot of a Buzz server, from the recipe (recipe.yaml fetches this
# from the latest release, which publishes it beside the build):
# the admin user with its SSH key first, then buzz-agents' latest release,
# bootstrap.sh from it, and buzz-setup.service, which runs `buzz-server
# setup` until the server is done (it survives the first-boot reboot).
# Reads /etc/buzz-server/setup.env: ADMIN_USER, SSH_PUBLIC_KEY, BUZZ_DOMAIN,
# OWNER_NPUB (and GITHUB_OWNER, default sumit-m).
set -euo pipefail

# shellcheck disable=SC1091
source /etc/buzz-server/setup.env
log() { echo "first-boot: $*"; }
for value in ADMIN_USER SSH_PUBLIC_KEY BUZZ_DOMAIN OWNER_NPUB; do
  [[ -n "${!value:-}" ]] || { log "$value is blank in the recipe; fill it and order again" >&2; exit 1; }
done
user="$ADMIN_USER"
key="$SSH_PUBLIC_KEY"
[[ "$key" =~ ^(ssh-ed25519|ssh-rsa|ecdsa-sha2-nistp256|sk-ssh-ed25519@openssh.com)\  ]] ||
  { log "SSH_PUBLIC_KEY needs the whole .pub line, starting with its type (ssh-ed25519 AAAA...)" >&2; exit 1; }
owner="${GITHUB_OWNER:-sumit-m}"

# The admin user before anything that can fail, so SSH always gets in.
id "$user" &>/dev/null || useradd --create-home --shell /bin/bash "$user"
usermod -aG sudo "$user"
echo "$user ALL=(ALL) NOPASSWD:ALL" >"/etc/sudoers.d/90-$user"
chmod 440 "/etc/sudoers.d/90-$user"
home="$(getent passwd "$user" | cut -d: -f6)"
install -d -m 700 -o "$user" -g "$user" "$home/.ssh"
grep -qxF "$key" "$home/.ssh/authorized_keys" 2>/dev/null || echo "$key" >>"$home/.ssh/authorized_keys"
chown "$user:$user" "$home/.ssh/authorized_keys"
chmod 600 "$home/.ssh/authorized_keys"

log "buzz-agents' latest release"
tmp="$(mktemp -d)"
asset=buzz-agents-linux-x86_64.tar.gz
for f in "$asset" SHA256SUMS; do
  curl -fsSL --retry 5 --retry-all-errors -o "$tmp/$f" \
    "https://github.com/$owner/buzz-agents/releases/latest/download/$f"
done
(cd "$tmp" && sha256sum -c --quiet SHA256SUMS)
install -d -o "$user" -g "$user" "$home/src" "$home/src/buzz-agents"
tar -xzf "$tmp/$asset" -C "$home/src/buzz-agents"
chown -R "$user:$user" "$home/src/buzz-agents"
rm -rf -- "$tmp"

bash "$home/src/buzz-agents/server/vps/bootstrap.sh" "$user" "$key"

log "buzz-setup.service"
cat >/etc/systemd/system/buzz-setup.service <<EOF
# Written by buzz-agents server/vps/first-boot.sh.
[Unit]
Description=Buzz server setup (buzz-server setup)
Wants=network-online.target
# Not after cloud-final: that runs after multi-user.target, which wants this.
After=network-online.target docker.service
ConditionPathExists=!/var/lib/buzz-server/setup-done
StartLimitIntervalSec=0

[Service]
Type=exec
User=$user
WorkingDirectory=$home
ExecStart=$home/src/buzz-agents/server/vps/buzz-server setup
StandardOutput=append:/var/log/buzz-setup.log
StandardError=inherit
# Each step is safe to run again: a failure (the network during the
# first-boot reboot, a download) retries, backing off to an hour.
Restart=on-failure
RestartSec=30
RestartSteps=6
RestartMaxDelaySec=1h

[Install]
WantedBy=multi-user.target
EOF
# The login message: setup's state and the sign-ins still to do.
cat >/etc/update-motd.d/99-buzz-server <<EOF
#!/bin/sh
[ -x /usr/local/bin/buzz-server ] && runuser -u $user -- /usr/local/bin/buzz-server status 2>/dev/null
exit 0
EOF
chmod 755 /etc/update-motd.d/99-buzz-server
systemctl daemon-reload
systemctl enable buzz-setup.service
# After cloud-final (this run) ends; a reboot for updates only delays it.
systemctl start --no-block buzz-setup.service
log "done; buzz-setup.service continues (/var/log/buzz-setup.log)"
