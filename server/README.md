# Buzz server stack

The relay stack, the web client and the agents on one Linux machine. The same
files run on a dev machine (WSL, `tls internal`) and on the server.

| Piece | From | Runs as |
|---|---|---|
| Relay, Postgres, Redis, MinIO, Caddy | sumit-m/buzz `deploy/compose/` | Docker compose project `buzz-prod` |
| Web client (static files, Caddyfile) | buzz-web `deploy/`, `web/dist` | Caddy, same origin as the relay |
| Agents | this repo | systemd (`../systemd`) |
| Backups, cleanup, health | this folder | systemd timers |

## Set up

1. Build the relay image from the fork: `server/build-relay-image.sh`.
2. Make `~/.config/buzz-server/.env` from [env.example](env.example).
3. Build the web client: `node web/build.mjs` in buzz-web.
4. `server/up.sh up -d --wait`.
5. Install the agents ([../README.md](../README.md)) and the timers:

   ```sh
   cd systemd/user
   install -m 644 buzz-*.service buzz-*.timer ~/.config/systemd/user/
   systemctl --user daemon-reload
   systemctl --user enable --now buzz-backup.timer buzz-cleanup.timer \
     buzz-health.timer buzz-health-report.timer
   ```
6. As root: cap the journal with [journald-buzz.conf](journald-buzz.conf).

## Scripts

| Script | What it does |
|---|---|
| `up.sh <compose args>` | `docker compose` with the relay stack, the web client's Caddy and [compose.server.yml](compose.server.yml) (fork image, media GC on, container logs capped at 5 × 10 MB) |
| `build-relay-image.sh` | Builds `buzz-relay-fork:<commit>` from the fork checkout |
| `update-relay.sh` | Builds the image, switches `BUZZ_IMAGE` and the stack to it, then prunes dangling images and week-old build cache (never volumes) |
| `backup.sh` | Postgres dump, MinIO, git data, Caddy's certificates, the server config, and the agents' config and keys (`/etc/buzz-agents`; harness sign-ins are redone) into `BACKUP_DIR/<time>/`, checksummed. Keeps 7 daily and 4 weekly sets. Daily at 03:30 |
| `restore.sh <set> --yes [--config]` | Replaces the stack's data with a backup set and starts it again |
| `cleanup.sh [--dry-run]` | Weekly, in each agent's home: build output in idle workspaces, Claude Code and Codex session logs over 30 days, cargo downloads unused for 30 days |
| `health.sh [--report]` | Every 15 minutes: relay over HTTPS, containers, agents, disk (warn 75 %, alert 90 %). Posts to `HEALTH_CHANNEL` as the status bot when the findings change. `--report`: weekly sizes, Mondays |

Backups hold keys and tokens: `BACKUP_DIR` is made mode 700, and wherever it
points must be private. Redis is not backed up (presence, rate limits,
caches), nor are agent workspaces (clones).

Alerts go through the relay itself, so a problem that takes the relay or
Caddy down shows up as a failed `buzz-health` unit
(`systemctl --user status buzz-health`) but can't be posted. An outside
notifier is phase 9 work.

## Trusting `tls internal` on Windows

With `BUZZ_TLS=internal` Caddy runs its own authority. Trust it once so
`https://localhost:8443` loads without a warning and the service worker
registers:

1. [Ubuntu] `server/up.sh cp caddy:/data/caddy/pki/authorities/local/root.crt /mnt/c/Users/<you>/caddy-local-root.crt`
2. [PowerShell] `Import-Certificate -FilePath "$env:USERPROFILE\caddy-local-root.crt" -CertStoreLocation Cert:\CurrentUser\Root`
3. Restart the browser. Firefox keeps its own store: Settings → Certificates →
   View Certificates → Authorities → Import.

The authority lives in the `buzz-caddy-data` volume, which `backup.sh` keeps,
so a restore keeps it too.
