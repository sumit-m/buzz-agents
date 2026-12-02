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
   systemctl --user enable --now buzz-cleanup.timer buzz-health.timer
   ```
6. As root: cap the journal with [journald-buzz.conf](journald-buzz.conf).
7. The backup repository, once: `server/backup.sh --init`, then copy
   `~/.config/buzz-server/restic-password` into a password manager.

## A new VPS, from GitHub

Every build comes from the latest GitHub release of five repositories
(sumit-m: buzz, buzz-web, buzz-agents, mage-agent, grok-imagine-agent; an
agent's release carries its CLI, built from mage-cli or grok-imagine-cli,
whose release workflow rebuilds the agent through the `RELEASE_TOKEN`
secret: a fine-grained token, Contents read and write on those four
repositories, set in mage-agent, mage-cli and grok-imagine-cli, which also
lets mage-agent read a private mage-cli). An agent's repository that isn't
public is skipped, and that agent stays without it. Keys and secrets are
made on the server. Nothing comes
from a dev machine.

1. Make the owner's key once, on any machine, and keep the nsec in a password
   manager (an existing npub works too):

   ```sh
   sk=$(nak key generate); nak encode nsec "$sk"; nak key public "$sk" | nak encode npub; unset sk
   ```
2. The recipe: `server/vps/cloud-init.sh > recipe.yaml`, then fill the five
   blank values at its top (the comment there says what each is:
   `hostname`, `ADMIN_USER`, `SSH_PUBLIC_KEY`, `BUZZ_DOMAIN`, `OWNER_NPUB`).
   Paste it into the recipe field when ordering. A blank value stops first
   boot with a message in `/var/log/cloud-init-output.log`.
3. Point the domain's DNS (A record) at the new server's IP. Nothing else by
   hand: [vps/first-boot.sh](vps/first-boot.sh) makes your user and key,
   fetches buzz-agents' latest release, runs
   [vps/bootstrap.sh](vps/bootstrap.sh) (SSH by key only, no root; fail2ban;
   `ufw` for 22, 80 and 443; no public IPv6; unattended security updates
   rebooting at 04:30 UTC; Docker; nak; 4 GB of swap; the journald cap; UTC;
   an empty second disk as `/mnt/backup`), then starts `buzz-setup.service`,
   which runs `buzz-server setup` until it's done: the latest releases
   (checked against their SHA256SUMS), the encrypted data volume (below),
   the relay image, a wait for the
   domain to point here, the server `.env` (secrets made here), the stack and
   Let's Encrypt, the agents (opus, sonnet, fable, grok, mage, imagine from
   [vps/agents.toml.in](vps/agents.toml.in), each with a new key, as
   members), the Grok CLI, the repository server, timers (health alerts as
   DMs to the owner, from a status bot made here), and the restic
   repository. Log: `/var/log/buzz-setup.log`.
4. SSH in: the login message (`buzz-server status`) shows the data
   volume's passphrase and the restic password: copy both into a password
   manager, then `buzz-server saved` (it asks for the passphrase back, then
   shreds it from the server). Then it suggests the backup disk (optional,
   now or later): attach a block storage volume in the provider's panel,
   then `buzz-server backup-disk` formats it, moves the backups onto it and
   mounts it at `/mnt/backup` at every boot. It also lists the sign-ins
   left.
   Agents stay down until signed in; `buzz-server sign-in <agent>` signs one
   in and starts it (only that one): the first Claude agent asks for a
   long-lived token from `claude setup-token` (pasted, not echoed) and the
   others reuse it, so you start just the models your plan has
   (`--new-token` replaces it for all); mage takes a refresh token; grok and
   imagine run their own login. Then turn the
   agents on in the web app, Settings → Server agents.
5. Open the site, Welcome → I'm already a member, and paste the owner's nsec.

A step that fails stops setup with the reason in the log and the login
message; fix it and run `buzz-server setup` again. A backup disk that
another server used is refused while it still holds that server's
backups (`buzz-server wipe` on that server deletes them).

**The data volume:** everything Buzz keeps (Docker's data with the stack's
volumes, the agents' homes, keys and sign-ins, Folders, the Dashboard's
state, the repository server's clones, the server `.env` and the restic
password) is on one LUKS2 volume, a sparse file
(`/var/lib/buzz-server/data.img`, sized to the disk's free space less
10 GB; it takes space only as data is written), mounted at
`/srv/buzz-data` and bound at the usual paths. A copy of the disk (a
provider's archive or snapshot) holds nothing readable; the OS, the
releases in `~/src` and the restic repository (encrypted with its own
password) are outside. Swap is encrypted with a new key each boot (`buzz-swap.service`) and
`/tmp` is in memory. Its passphrase is on the server only until `buzz-server
saved`, so **after every boot Buzz stays down** (the site too) until you SSH
in and run `buzz-server unlock`. Unattended upgrades still install
security updates daily but no longer reboot: the login message and the
Dashboard say when a reboot is needed; `buzz-server reboot`, then unlock.
After a disk upgrade, `buzz-server grow` enlarges the volume, live. Losing
the passphrase means a new server restored from the backups.

**Several communities:** the server serves any number, each at its own
domain with its own members, channels, media, repositories and Folders, all
owned by the server's owner. Point the new domain's DNS here, then
`buzz-server community add <domain>` (waits for DNS, gets its certificate,
creates it on the relay with the operator key made at setup); add it in the
app (Add a community; you're already its owner). `buzz-server community
agents <domain> opus sonnet …` copies agents there (same key, sign-in and
shown name); turn them on in that community's Settings → Server agents.
`buzz-server community remove <domain>` deletes one for good (messages,
members, media, repositories, Folders, its agent copies), after you type its
domain; the last one can't go (`wipe`). The first in the list is the relay's
home (`RELAY_URL`); removing it makes the next one home, so no community
depends on the first. `buzz-server community list` shows them and their
agents. Backups and Download cover every community, and a restore puts
back all of them; one taken before a removal still holds the removed one.

**Utilities for the agents:** command-line tools, installed only when you
ask, one copy for every agent, outside the data volume and the backups.
`buzz-server install` lists them; `buzz-server install <utility>` adds one,
`buzz-server uninstall <utility>` removes what its install added (a package
that was here before stays). `update` leaves them as they are.

| Utility | What agents get |
|---|---|
| `media` | `ffmpeg`, ImageMagick (`magick`), `tesseract` (OCR) |
| `python3` | a shared Python 3 environment (`/opt/buzz-agents/python`), first on every agent's `PATH` |
| `doc` | openpyxl, pandas, python-docx, python-pptx, pypdf in that environment (offers to install `python3` first) |
| `sqlite3` | `sqlite3` |
| `gh` | the GitHub CLI (Ubuntu's), signed in nowhere |
| `playwright` | Playwright with Chromium (headless) in `/opt/buzz-agents/playwright`, about 300 MB; agents `require('playwright')` |

`python3` and `playwright` add to `agents.toml`'s `[env]` (`PATH`;
`NODE_PATH`, `PLAYWRIGHT_BROWSERS_PATH`) and restart the agents. What they
run counts against each agent's `memory_max` (a browser about 300–600 MB
per scrape).

**Releases:** each repository's release workflow builds Linux x86_64 on
every push to its default branch (a newer push cancels an older build; the
newest 10 releases stay), and on a `server-*` tag (`server/release.sh
[repo...]` tags the head of each one, to rebuild without a change).
**Updates:** push, then run `buzz-server update` on the server. It waits
while any repository's latest commit is still building (up to 45 minutes,
then it stops with nothing changed and names the build to look at;
`--now` takes what's released), then takes each repository's latest
release and restarts only what changed (the relay when its image changed,
agents whose binaries changed, Caddy when its Caddyfile changed, the
repository server). Keys, sign-ins, the `.env` and `agents.toml` stay as
they are. github.com can serve the previous "latest" for a minute after a
release; run it again if it finds nothing new.

**Deleting a server:** run `buzz-server wipe` first (it lists the
communities and asks you to type the home one). A provider may keep a deleted VM's disk: Euronodes archives one
that lived a day or more. It stops everything, erases the data volume's
key slots (nothing in it can be opened again, from any copy) and deletes
it, shreds what's left outside it, deletes the backups, then checks that
nothing token-like is left.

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
| `health.sh` | Every 15 minutes: each community's relay over HTTPS, containers, agents, disk (warn 75 %, alert 90 %). When the findings change (a problem starts, or clears), the status bot DMs the owner in the home community; nothing while all is well. Sizes are on the Dashboard |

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
--password-file <password> mount <dir>`).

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
