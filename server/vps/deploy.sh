#!/usr/bin/env bash
# Single-quoted commands run on the VPS and expand there.
# shellcheck disable=SC2016
# Deploys the Buzz server to a VPS that bootstrap.sh set up, from WSL over
# SSH. Safe to run again; each step skips what is already in place. A fresh
# community: nothing from the dev stack's data is copied, only the agents'
# keys (their identities) and the sign-ins named below.
#
#   server/vps/deploy.sh <user@host> <domain> [step...]
#
# Steps (default: all, in this order):
#   check     SSH, DNS pointing at the host, local builds present
#   sync      checkouts to ~/src on the VPS: buzz-agents (and its binary),
#             buzz's deploy/compose and agent binaries, buzz-web's deploy/
#             and built web/dist, mage and imagine binaries and their .ini
#   image     the relay image (docker save | docker load), when missing
#   env       ~/.config/buzz-server/.env with secrets made on the VPS,
#             only when missing
#   stack     server/up.sh up -d --wait, then waits for HTTPS on <domain>
#   agents    buzz-agents install with an agents.toml for <domain>, the
#             agents' keys, scripts/install.sh, the Claude tokens and mage's
#             config.ini, membership in the community, then the agents start
#   repofiles the repository server (deploy/repo-files), prebuilt here
#   timers    the cleanup timer for the admin user, with linger (the
#             nightly backup is a system timer `agents` installs)
#   backups   the restic repository for backup.sh and its password
#             (BACKUP_DIR/restic, restic-password beside the server .env);
#             once, then copy the password into a password manager
#   update    (not in the default) a running server to this machine's builds:
#             sync, the relay image when it changed, agents whose binaries
#             changed, the repository server
#   dashboard (not in the default; once, after `update`, on a server deployed
#             before the owner's dashboard) buzz-agents install (the
#             dashboard's collector and job units, the nightly backup as a
#             system timer in place of the admin user's), Caddy's new route,
#             and a first collection. A first deploy gets this from `agents`.
#   folders   (not in the default; once, after `update`, on a server deployed
#             before Folders) the Folders setup: buzz-agents install (group
#             buzz-folders, the agents' unit), the repository server's
#             system install (its user, /srv/buzz-folders, the Folders list),
#             the relay's membership check, then every agent restarts. A
#             first deploy gets this from `agents` and `repofiles`.
#
# Grok and imagine sign in by hand on the VPS afterwards (README: Grok; and
# `imagine login --no-browser`); copies of their refreshing sign-ins would
# invalidate the dev stack's.
#
#   OWNER_PUBKEY  the community owner's npub or hex key (default: the VPS's
#                 RELAY_OWNER_PUBKEY; a new server needs it). A new owner
#                 makes their key on the VPS (bootstrap installs nak; nothing
#                 is saved, and the secret never reaches a command line):
#                   sk=$(nak key generate); nak encode nsec "$sk"; nak key public "$sk" | nak encode npub; unset sk
#                 keeps the nsec, and gives the npub. To change owner
#                 later: buzz-web deploy/community.mjs transfer, then set it in
#                 the VPS .env and agents.toml (RELAY_OWNER_PUBKEY,
#                 RELAY_OPERATOR_PUBKEYS, owner) and restart.
#   IMAGE         the relay image (default: buzz-relay-fork:<fork HEAD>)
set -euo pipefail

target="${1:?usage: deploy.sh <user@host> <domain> [step...]}"
domain="${2:?usage: deploy.sh <user@host> <domain> [step...]}"
shift 2
steps=("$@")
((${#steps[@]})) || steps=(check sync image env stack agents repofiles timers backups)

src="${SRC:-$HOME/src}"
dev_agents=/etc/buzz-agents
homes=/var/lib/buzz-agents
image="${IMAGE:-buzz-relay-fork:$(git -C "$src/buzz" rev-parse --short=10 HEAD)}"

log() { echo "deploy: $*"; }
remote() { ssh -o BatchMode=yes "$target" "$@"; }

# The owner: OWNER_PUBKEY, else the VPS's own. Never the dev stack's: its
# owner is a test key, and a new community would be its.
owner="${OWNER_PUBKEY:-$(remote "grep -m1 '^RELAY_OWNER_PUBKEY=' ~/.config/buzz-server/.env 2>/dev/null | cut -d= -f2" || true)}"
# An npub (what the app shows) becomes hex (what the relay and agents.toml keep).
if [[ "$owner" == npub1* ]]; then
  owner="$(cd "$src/buzz-web" && bin/node -e '
    const { nip19 } = require("nostr-tools");
    const decoded = nip19.decode(process.argv[1]);
    if (decoded.type !== "npub") process.exit(1);
    console.log(decoded.data);' "$owner" 2> /dev/null)" || owner=""
fi
[[ "$owner" =~ ^[0-9a-f]{64}$ ]] || {
  echo "deploy: set OWNER_PUBKEY to the owner's npub or hex key (a new server has none)" >&2
  exit 1
}
if [[ -n "${OWNER_PUBKEY:-}" ]]; then
  # Compared as hex, whichever way it was given.
  running="$(remote "grep -m1 '^RELAY_OWNER_PUBKEY=' ~/.config/buzz-server/.env 2>/dev/null | cut -d= -f2" || true)"
  [[ -z "$running" || "$running" == "$owner" ]] || {
    echo "deploy: OWNER_PUBKEY differs from the server's owner (${running:0:8}…); change it with a transfer: see OWNER_PUBKEY at the top of deploy.sh" >&2
    exit 1
  }
fi
# Agents: every [[agent]] in the dev config without a relay of its own.
agent_names() {
  python3 - "$dev_agents/agents.toml" <<'EOF'
import sys, tomllib
c = tomllib.load(open(sys.argv[1], "rb"))
print(" ".join(a["name"] for a in c.get("agent", []) if "relay" not in a))
EOF
}

step_check() {
  log "check"
  remote true || { echo "deploy: can't SSH to $target (ssh-add?)" >&2; exit 1; }
  local ip resolved
  ip="$(remote "ip -4 route get 1.1.1.1 | grep -oP 'src \K\S+'")"
  resolved="$(python3 -c "import socket,sys; print(socket.gethostbyname(sys.argv[1]))" "$domain" 2>/dev/null || true)"
  [[ "$resolved" == "$ip" ]] || { echo "deploy: $domain resolves to '${resolved:-nothing}', the VPS is $ip" >&2; exit 1; }
  [[ -f "$src/buzz-web/web/dist/index.html" ]] || { echo "deploy: build the web client first (buzz-web deploy/update.sh --no-pull)" >&2; exit 1; }
  docker image inspect "$image" >/dev/null 2>&1 || { echo "deploy: no image $image (server/build-relay-image.sh)" >&2; exit 1; }
  log "$domain -> $ip, image $image, owner ${owner:0:8}…"
}

# rsync <repo> <paths...>: those paths of ~/src/<repo>, same places remotely.
put() {
  local repo="$1"
  shift
  (cd "$src/$repo" && rsync -a --relative --delete-missing-args "$@" "$target:src/$repo/")
}

step_sync() {
  log "sync"
  remote 'mkdir -p src/buzz-agents src/buzz src/buzz-web src/mage-agent src/mage-cli src/grok-imagine-agent src/grok-imagine-cli'
  (cd "$src/buzz-agents" && git ls-files -z | rsync -a --from0 --files-from=- ./ "$target:src/buzz-agents/")
  put buzz-agents target/release/buzz-agents
  (cd "$src/buzz" && git ls-files -z deploy/compose | rsync -a --from0 --files-from=- ./ "$target:src/buzz/")
  put buzz target/release/buzz-acp target/release/buzz target/release/git-credential-nostr
  (cd "$src/buzz-web" && git ls-files -z deploy | rsync -a --from0 --files-from=- ./ "$target:src/buzz-web/")
  remote "mkdir -p src/buzz-web/web/dist"
  rsync -a --delete "$src/buzz-web/web/dist/" "$target:src/buzz-web/web/dist/"
  put mage-agent target/release/mage-agent
  put mage-cli target/release/mage models.ini presets.ini
  put grok-imagine-agent target/release/imagine-agent
  put grok-imagine-cli target/release/imagine models.ini presets.ini
}

step_image() {
  if remote "docker image inspect '$image' >/dev/null 2>&1"; then
    log "image $image already there"
    return
  fi
  log "image $image (upload)"
  docker save "$image" | gzip -1 | remote 'gunzip | docker load'
}

step_env() {
  if remote 'test -f ~/.config/buzz-server/.env'; then
    log "env already there (not changed)"
    return
  fi
  log "env (secrets made on the VPS)"
  local home
  home="$(remote 'printf %s "$HOME"')"
  # @hexN@ becomes N random bytes in hex, made on the VPS, so the secrets
  # never pass through this machine.
  remote 'umask 077; mkdir -p ~/.config/buzz-server
    while IFS= read -r line; do
      while [[ $line =~ @hex([0-9]+)@ ]]; do
        line="${line/@hex${BASH_REMATCH[1]}@/$(openssl rand -hex "${BASH_REMATCH[1]}")}"
      done
      printf "%s\n" "$line"
    done > ~/.config/buzz-server/.env' <<EOF
# The Buzz server's relay stack settings (server/env.example). Made by
# server/vps/deploy.sh; the secrets were generated on this server.
BUZZ_IMAGE=$image
BUZZ_MEDIA_GC=on
BUZZ_DOMAIN=$domain
RELAY_URL=wss://$domain
BUZZ_MEDIA_BASE_URL=https://$domain/media
BUZZ_MEDIA_SERVER_DOMAIN=$domain
BUZZ_CORS_ORIGINS=https://$domain
BUZZ_TLS=acme
CADDY_BIND=0.0.0.0
CADDY_HTTP_PORT=80
CADDY_HTTPS_PORT=443
BUZZ_REQUIRE_AUTH_TOKEN=true
BUZZ_REQUIRE_RELAY_MEMBERSHIP=true
BUZZ_ALLOW_NIP_OA_AUTH=true
BUZZ_AUTO_MIGRATE=true
BUZZ_GIT_CONFORMANCE_PROBE=true
BUZZ_PUSH_ENABLED=false
BUZZ_PUSH_GATEWAY_DELIVERY_URL=https://push.buzz.xyz/v1/deliveries/apns
RUST_LOG=buzz_relay=info,buzz_db=info,buzz_auth=info,buzz_pubsub=info,tower_http=info
RELAY_OWNER_PUBKEY=$owner
RELAY_OPERATOR_PUBKEYS=$owner
RELAY_OPERATOR_API_ORIGIN=https://$domain
BUZZ_RELAY_PRIVATE_KEY=@hex32@
BUZZ_GIT_HOOK_HMAC_SECRET=@hex32@
POSTGRES_DB=buzz
POSTGRES_USER=buzz
POSTGRES_PASSWORD=@hex24@
REDIS_PASSWORD=@hex24@
BUZZ_S3_ACCESS_KEY=@hex12@
BUZZ_S3_SECRET_KEY=@hex24@
BUZZ_S3_BUCKET=buzz-media
BUZZ_GIT_S3_BUCKET=
BUZZ_S3_ADDRESSING_STYLE=path
BUZZ_HTTP_PORT=3000
BUZZ_WEB_CADDYFILE=$home/src/buzz-web/deploy/Caddyfile
BUZZ_WEB_DIST=$home/src/buzz-web/web/dist
BACKUP_DIR=/mnt/backup/buzz
EOF
  remote '! grep -q "@hex" ~/.config/buzz-server/.env && stat -c "%a" ~/.config/buzz-server/.env'
}

step_stack() {
  log "stack"
  remote 'cd ~/src/buzz-agents && server/up.sh up -d --wait' | tail -5
  log "waiting for https://$domain (Let's Encrypt)"
  for _ in $(seq 1 30); do
    if curl -fsS -o /dev/null --max-time 10 "https://$domain/"; then
      log "https://$domain answers with a trusted certificate"
      return
    fi
    sleep 10
  done
  echo "deploy: https://$domain didn't come up; see: server/up.sh logs caddy" >&2
  exit 1
}

# put_secret <local file> <remote path> <owner:group> <mode>, through sudo,
# never echoed.
put_secret() {
  remote "sudo sh -c 'umask 077; cat > \"$2.new\" && chown $3 \"$2.new\" && chmod $4 \"$2.new\" && mv \"$2.new\" \"$2\"'" <"$1"
}

step_agents() {
  log "agents"
  local names toml
  names="$(agent_names)"
  # The dev config, for <domain>: its relay, no local-CA lines, no agents
  # that serve another relay.
  toml="$(python3 - "$dev_agents/agents.toml" "$domain" "$owner" <<'EOF'
import re, sys, tomllib
path, domain, owner = sys.argv[1], sys.argv[2], sys.argv[3]
text = open(path).read()
skip = {a["name"] for a in tomllib.loads(text).get("agent", []) if "relay" in a}
head, agents, block = [], [], None
for line in text.splitlines():
    if line.strip() == "[[agent]]":
        block = [line]
        agents.append(block)
        continue
    if re.match(r"\s*(SSL_CERT_FILE|NODE_EXTRA_CA_CERTS|GIT_SSL_CAINFO)\s*=", line):
        continue
    if re.match(r"\s*#.*(local authority|git reads neither)", line):
        continue
    if block is None:
        if re.match(r"\s*relay\s*=", line):
            line = f'relay = "wss://{domain}"'
        if re.match(r"\s*owner\s*=", line):
            line = f'owner = "{owner}"'
        if line.startswith("#"):
            continue
        head.append(line)
    else:
        block.append(line)
def name(b):
    return next((m.group(1) for l in b if (m := re.match(r'\s*name\s*=\s*"([^"]+)"', l))), None)
kept = [b for b in agents if name(b) not in skip]
for b in kept:
    while b and (b[-1].strip() == "" or b[-1].lstrip().startswith("#")):
        b.pop()
print(f"# buzz-agents on {domain} (made by server/vps/deploy.sh from the dev config).")
print("\n".join(head).strip("\n"))
for b in kept:
    print()
    print("\n".join(b))
EOF
)"
  printf '%s\n' "$toml" | remote 'cat > ~/src/buzz-agents/agents.toml'

  # install reads every key, so they go in first, into the folder and group
  # install would make (it keeps both as they are).
  remote 'sudo groupadd -f buzz-agents-admin && sudo install -d -o root -g buzz-agents-admin -m 2770 /etc/buzz-agents/secrets'
  local name key
  for name in $names; do
    key="$(python3 -c "import sys,tomllib; c=tomllib.load(open(sys.argv[1],'rb')); a=next(a for a in c['agent'] if a['name']==sys.argv[2]); print(a.get('key', a['name']+'.key'))" "$dev_agents/agents.toml" "$name")"
    if ! remote "sudo test -f /etc/buzz-agents/secrets/$key"; then
      put_secret "$dev_agents/secrets/$key" "/etc/buzz-agents/secrets/$key" root:buzz-agents-admin 640
      log "key $key"
    fi
  done

  remote 'sudo ~/src/buzz-agents/target/release/buzz-agents --config ~/src/buzz-agents/agents.toml install' | tail -3
  # A later run keeps /etc/buzz-agents/agents.toml as it is; say if it differs.
  remote 'cmp -s ~/src/buzz-agents/agents.toml /etc/buzz-agents/agents.toml || echo "deploy: /etc/buzz-agents/agents.toml differs from the generated one; not replaced"'
  # New SSH session: the admin group from install applies.
  remote 'cd ~/src/buzz-agents && scripts/install.sh --no-build --no-restart' | grep -vE '^(updated|seeded) ' || true

  for name in $names; do
    if [[ -f "$homes/buzz-$name/claude-token" ]] && ! remote "sudo test -f $homes/buzz-$name/claude-token"; then
      put_secret "$homes/buzz-$name/claude-token" "$homes/buzz-$name/claude-token" "buzz-$name:buzz-agents-admin" 640
      log "claude-token for $name"
    fi
  done
  if [[ -f "$homes/buzz-mage/mage/config.ini" ]] && ! remote "sudo test -f $homes/buzz-mage/mage/config.ini"; then
    put_secret "$homes/buzz-mage/mage/config.ini" "$homes/buzz-mage/mage/config.ini" buzz-mage:buzz-agents-admin 640
    log "mage config.ini"
  fi

  log "members"
  local pub
  for name in $names; do
    key="$(python3 -c "import sys,tomllib; c=tomllib.load(open(sys.argv[1],'rb')); a=next(a for a in c['agent'] if a['name']==sys.argv[2]); print(a.get('key', a['name']+'.key'))" "$dev_agents/agents.toml" "$name")"
    pub="$(cat "$dev_agents/auth/${key%.key}.pub" 2>/dev/null || true)"
    [[ "$pub" =~ ^(npub1[0-9a-z]+|[0-9a-f]{64})$ ]] || { log "no public key for $name; add it as a member by hand"; continue; }
    if remote "cd ~/src/buzz-agents && server/up.sh exec -T relay buzz-admin add-member --pubkey $pub" >/dev/null 2>&1; then
      log "member $name"
    else
      log "member $name: buzz-admin refused (already a member?)"
    fi
  done
  remote 'sudo systemctl enable --now buzz-agents.target buzz-agents-api.socket 2>&1 | tail -2; /opt/buzz-agents/bin/buzz-agents status' || true
}

step_repofiles() {
  log "repository server"
  local built
  built="$(mktemp -d)"
  (cd "$src/buzz-web" && bin/node server/repo-files/build.mjs "$built" >/dev/null)
  rsync -a "$built/repo-files.mjs" "$target:/tmp/repo-files.mjs"
  rm -rf -- "$built"
  remote "cd ~/src/buzz-web && sudo BUZZ_RELAY_URLS=https://$domain REPO_FILES_BUILT=/tmp/repo-files.mjs deploy/repo-files/install.sh --system" | tail -2
}

# update: bring a running server up to date with this machine's builds.
# Web client: copied (live on the next page load). Relay: when the image
# differs from the running one, uploads it, switches BUZZ_IMAGE and
# restarts the stack. Agents: install.sh restarts only the agents whose
# binaries changed. Repository server: rebuilt and replaced (idle-started,
# so the next request runs it). Keys, sign-ins, .env secrets and
# agents.toml stay as they are.
# Caddy mounts the Caddyfile as one file: sync replaces it, so the container
# keeps the old one, and a reload reads that. Recreate Caddy when they differ.
caddy_current() {
  remote 'cd ~/src/buzz-agents
    if ! server/up.sh exec -T caddy cat /etc/caddy/Caddyfile | cmp -s - ~/src/buzz-web/deploy/Caddyfile; then
      echo "deploy: Caddy (its Caddyfile changed)"
      server/up.sh up -d --force-recreate --wait caddy 2>&1 | tail -1
    fi'
}

step_update() {
  step_check
  step_sync
  caddy_current
  local running
  running="$(remote "grep -m1 '^BUZZ_IMAGE=' ~/.config/buzz-server/.env | cut -d= -f2")"
  if [[ "$running" == "$image" ]]; then
    log "relay: $image already running"
  else
    step_image
    log "relay: $running -> $image"
    remote "sed -i 's|^BUZZ_IMAGE=.*|BUZZ_IMAGE=$image|' ~/.config/buzz-server/.env &&
      cd ~/src/buzz-agents && server/up.sh up -d --wait 2>&1 | tail -3"
  fi
  log "agents"
  remote 'cd ~/src/buzz-agents && scripts/install.sh --no-build' | grep -E '^(updated|restart|everything)|restarted' || true
  log "repository server"
  local built
  built="$(mktemp -d)"
  (cd "$src/buzz-web" && bin/node server/repo-files/build.mjs "$built" >/dev/null)
  rsync -a "$built/repo-files.mjs" "$target:/tmp/repo-files.mjs"
  rm -rf -- "$built"
  remote 'cd ~/src/buzz-web && REPO_FILES_BUILT=/tmp/repo-files.mjs deploy/repo-files/install.sh' | tail -1
  remote '/opt/buzz-agents/bin/buzz-agents status'
}

step_folders() {
  log "folders: buzz-agents install"
  remote 'sudo ~/src/buzz-agents/target/release/buzz-agents --config /etc/buzz-agents/agents.toml install' | tail -3
  # After install: the repository server's Folders setup needs the group.
  step_repofiles
  log "folders: relay (membership check, compose.server.yml)"
  remote 'cd ~/src/buzz-agents && server/up.sh up -d --wait 2>&1 | tail -3'
  log "folders: agents restart"
  remote '/opt/buzz-agents/bin/buzz-agents restart --all 2>&1 | tail -3; /opt/buzz-agents/bin/buzz-agents status'
}

step_timers() {
  log "timers"
  remote 'sudo loginctl enable-linger "$USER"
    install -d ~/.config/systemd/user
    install -m 644 ~/src/buzz-agents/systemd/user/buzz-*.service ~/src/buzz-agents/systemd/user/buzz-*.timer ~/.config/systemd/user/
    systemctl --user daemon-reload
    systemctl --user enable --now buzz-cleanup.timer
    systemctl --user list-timers "buzz-*" --no-pager | head -5'
  log "health timers need HEALTH_CHANNEL in the server .env first (server/README)"
}

step_dashboard() {
  log "dashboard: buzz-agents install"
  remote 'sudo ~/src/buzz-agents/target/release/buzz-agents --config /etc/buzz-agents/agents.toml install' | tail -3
  log "dashboard: the nightly backup moves to its system timer"
  remote 'systemctl --user disable --now buzz-backup.timer 2>/dev/null || true
    rm -f ~/.config/systemd/user/buzz-backup.service ~/.config/systemd/user/buzz-backup.timer
    systemctl --user daemon-reload
    systemctl list-timers buzz-backup.timer buzz-admin-collect.timer --no-pager | head -3'
  log "dashboard: Caddy (/server-admin/)"
  caddy_current
  log "dashboard: first collection"
  remote 'sudo systemctl start buzz-admin-collect.service && sudo test -s /run/buzz-admin/stats.json && echo "stats written"'
}

step_backups() {
  log "backups"
  remote '~/src/buzz-agents/server/backup.sh --init'
}

for step in "${steps[@]}"; do
  case "$step" in
    check | sync | image | env | stack | agents | repofiles | timers | backups | update | folders | dashboard) "step_$step" ;;
    *) echo "deploy: unknown step $step" >&2; exit 1 ;;
  esac
done
log "done: ${steps[*]}"
