#!/usr/bin/env bash
# Prints the recipe for a new Buzz server: a #cloud-config with five blank
# values at its top to fill per server. On first boot it runs first-boot.sh
# (embedded), which takes everything else from GitHub and sets the server up
# unattended; it waits for the domain to point at the server.
#
#   server/vps/cloud-init.sh > recipe.yaml
#
# The output holds no secrets. On the server: /var/log/buzz-setup.log, and
# the login message.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"

cat <<EOF
#cloud-config
# A Buzz server (buzz-agents server/vps/cloud-init.sh). Fill the five blank
# values below, paste this into the provider's recipe field and order the
# server; then point the domain's DNS (A record) at its IP and wait: setup
# finishes unattended. SSH in as ADMIN_USER for the agents' sign-ins; the
# login message lists them.
#   hostname        the machine's name, e.g. buzz (a space after the colon)
#   ADMIN_USER      your user on the server, e.g. upn
#   SSH_PUBLIC_KEY  the whole line of that user's .pub file, in quotes,
#                   e.g. "ssh-ed25519 AAAA... comment"
#   BUZZ_DOMAIN     the first community's domain, e.g. buzz.example.org (more
#                   later: buzz-server community add)
#   OWNER_NPUB      the owner's public key, npub1... (nak key generate)
# Plain ASCII only: some providers' recipe checks refuse anything else.
hostname:
write_files:
  - path: /etc/buzz-server/setup.env
    permissions: "0644"
    content: |
      ADMIN_USER=
      SSH_PUBLIC_KEY=""
      BUZZ_DOMAIN=
      OWNER_NPUB=
  - path: /root/buzz-first-boot.sh
    permissions: "0700"
    encoding: b64
    content: $(base64 -w0 "$here/first-boot.sh")
ssh_pwauth: false
disable_root: true
users: []
runcmd:
  - [bash, /root/buzz-first-boot.sh]
power_state:
  mode: reboot
  message: Rebooting for updates installed on first boot
  condition: test -f /var/run/reboot-required
EOF
