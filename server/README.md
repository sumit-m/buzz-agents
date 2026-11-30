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
   systemctl --user enable --now buzz-cleanup.timer \
     buzz-health.timer buzz-health-report.timer
   ```
6. As root: cap the journal with [journald-buzz.conf](journald-buzz.conf).
7. The backup repository, once: `server/backup.sh --init`, then copy
   `~/.config/buzz-server/restic-password` into a password manager.

## A new VPS

[vps/bootstrap.sh](vps/bootstrap.sh) sets up the base a fresh Ubuntu 26.04
VPS needs before the steps above: your user (sudo, docker, SSH key); SSH by
key only, no root; fail2ban; `ufw` for 22, 80 and 443; unattended security
updates rebooting at 04:30 UTC (after the 03:30 backup); Docker with Compose
and Buildx from Ubuntu's archive; git, curl, jq, rsync, restic and build
tools; nak (pinned; a new owner makes their key with it, see below); 4 GB of swap; the journald cap; UTC; and an empty second disk as
`/mnt/backup` (the `BACKUP_DIR` in [env.example](env.example)). No secrets,
domain or code: those come from WSL afterwards. Safe to run again.

- **As the Euronodes recipe:** `server/vps/cloud-init.sh [user] [key.pub] >
  recipe.yaml` (defaults: your user and `~/.ssh/id_ed25519.pub`), then paste
  the file into the recipe field when ordering. It creates the user and key
  first, runs the script on first boot, and reboots if an update asks.
  Progress: `/var/log/cloud-init-output.log`.
- **On a bare VPS:** copy the script over, then as root
  `bash bootstrap.sh <user> "<ssh public key>"`.
- **Block storage added later** (Euronodes attaches it only after ordering):
  `sudo bash /root/buzz-bootstrap.sh --backup-disk <user>` runs the disk step
  alone. It formats only an empty disk (or remounts ours), moves any backups
  already in `/mnt/backup` onto it, and mounts it there.

Then, from WSL with the key unlocked (`ssh-add`), deploy a fresh community
owned by your key (`OWNER_PUBKEY`, npub or hex):

```sh
OWNER_PUBKEY=npub1… server/vps/deploy.sh upn@<ip> <domain> [step...]
```

A new owner makes their key on the VPS first, with nothing saved and the
secret never on a command line; keep the nsec in a password manager and
give the npub to the deploy:

```sh
sk=$(nak key generate); nak encode nsec "$sk"; nak key public "$sk" | nak encode npub; unset sk
```

After the deploy, open the site, Welcome → I already have a key, and paste
the nsec.

Steps, safe to rerun: `check` (SSH, DNS, builds), `sync` (checkouts and
binaries to `~/src` there), `image` (the relay image, `docker save | load`),
`env` (the server `.env`, secrets made on the VPS, only if missing),
`stack` (`up.sh`, then waits for Let's Encrypt), `agents` (keys, install,
Claude tokens and mage's config.ini, members, start), `repofiles`, `timers`
(cleanup, with linger), `backups` (the restic repository and its
password; copy the password into a password manager). Grok and imagine sign in by hand after.

To ship changes to a running server, build them here first (the web client
with buzz-web `deploy/update.sh --no-pull`, the relay with
`build-relay-image.sh`, agents with `cargo build --release`), then:

```sh
server/vps/deploy.sh upn@<ip> <domain> update
```

It copies the web client (live on the next page load), switches the relay
image and restarts the stack only when the image changed, restarts only the
agents whose binaries changed, and replaces the repository server. Keys,
sign-ins, the server `.env` secrets and `agents.toml` stay as they are.

Set the same inbound rules in the Euronodes panel firewall (TCP 22, 80,
443; UDP 443): ports Docker publishes skip `ufw`.

## Scripts

| Script | What it does |
|---|---|
| `up.sh <compose args>` | `docker compose` with the relay stack, the web client's Caddy and [compose.server.yml](compose.server.yml) (fork image, media GC on, container logs capped at 5 × 10 MB) |
| `build-relay-image.sh` | Builds `buzz-relay-fork:<commit>` from the fork checkout |
| `update-relay.sh` | Builds the image, switches `BUZZ_IMAGE` and the stack to it, then prunes dangling images and week-old build cache (never volumes) |
| `backup.sh [--init] [--before-restore <id>]` | A restic snapshot of the Postgres dump, MinIO, git data, Caddy's certificates, the server config, the agents' config and keys (`/etc/buzz-agents`; harness sign-ins are redone), and Folders with their list (their SQLite databases copied with `.backup`). Keeps 7 daily, 8 weekly, 12 monthly and 3 yearly snapshots; prunes on Sundays, checks the repository on the 1st. Daily at 03:30 (`buzz-backup.timer`, a system timer `buzz-agents install` writes, as the admin user; the owner's Dashboard can switch it off). `--init` makes the repository and its password, once; `--before-restore` is the snapshot a restore takes first (the newest 5 kept). One backup or restore at a time |
| `restore.sh <snapshot> --yes [--config]` | Replaces the stack's data and Folders with a snapshot (`latest`, an ID or a date) and starts the stack again |
| `restic.sh <restic args>` | restic on the backup repository: `snapshots`, `ls latest <path>`, `restore latest --include <path> --target out` for single files (into the current folder) |
| `cleanup.sh [--dry-run]` | Weekly, in each agent's home: build output in idle workspaces, Claude Code and Codex session logs over 30 days, cargo downloads unused for 30 days |
| `health.sh [--report]` | Every 15 minutes: relay over HTTPS, containers, agents, disk (warn 75 %, alert 90 %). Posts to `HEALTH_CHANNEL` as the status bot when the findings change. `--report`: weekly sizes, Mondays |

Backups are one [restic](https://restic.net) repository, `BACKUP_DIR/restic`,
encrypted with the password in `~/.config/buzz-server/restic-password`.
Without that password no backup can be read, and the copy inside the
backups can't help: keep one in a password manager. restic stores each chunk
once, so a night costs only what changed. A deleted file or message stays
restorable until the last snapshot holding it is dropped (about a year;
3 more years for what was there on 31 December). restic, sqlite3 and their
mounts run in the `buzz-backup:1` image ([backup.Dockerfile](backup.Dockerfile)),
built on first use; restic there may read every file, so the stack's volumes
and Folders are read without sudo, and the repository stays the admin
user's. `restic mount` needs the host's restic (`restic -r <repository>
--password-file <password> mount <dir>`). Older `BACKUP_DIR/<time>/` sets
from before restic restore with `restore.sh` from git history (`4ffd036`).

`BACKUP_DIR` is made mode 700, and wherever it points must be private. Redis is not backed up (presence, rate limits,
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
