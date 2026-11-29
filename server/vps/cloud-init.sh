#!/usr/bin/env bash
# Prints the Euronodes recipe: a #cloud-config that creates your user with
# your SSH key, then runs bootstrap.sh (embedded) on first boot and reboots
# if an update asks for it. Paste the output into the recipe field.
#
#   server/vps/cloud-init.sh [user] [public key file] > /tmp/buzz-recipe.yaml
#
# Defaults: your WSL user name and ~/.ssh/id_ed25519.pub. The output holds
# no secrets; progress is in /var/log/cloud-init-output.log on the VPS.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
user="${1:-$(id -un)}"
key_file="${2:-$HOME/.ssh/id_ed25519.pub}"
key="$(awk 'NF {print $1, $2; exit}' "$key_file")"
[[ -n "$key" ]] || { echo "cloud-init: no key in $key_file" >&2; exit 1; }

cat <<EOF
#cloud-config
# Buzz VPS base (buzz-agents server/vps/cloud-init.sh, from bootstrap.sh).
hostname: buzz
ssh_pwauth: false
disable_root: true
users:
  - name: $user
    groups: [sudo]
    shell: /bin/bash
    sudo: "ALL=(ALL) NOPASSWD:ALL"
    lock_passwd: true
    ssh_authorized_keys:
      - "$key"
write_files:
  - path: /root/buzz-bootstrap.sh
    permissions: "0700"
    encoding: b64
    content: $(base64 -w0 "$here/bootstrap.sh")
runcmd:
  - [bash, /root/buzz-bootstrap.sh, "$user", "$key"]
power_state:
  mode: reboot
  message: Rebooting for updates installed on first boot
  condition: test -f /var/run/reboot-required
EOF
