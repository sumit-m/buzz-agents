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

1. Make `~/.config/buzz-server/.env` from [env.example](env.example).
2. Build the web client: `node web/build.mjs` in buzz-web.
3. `server/update-relay.sh`: the latest relay release's image, then starts the
   stack (`--build` for a build of the fork checkout).
4. Install the agents ([../README.md](../README.md)) and the timers:

   ```sh
   cd systemd/user
   install -m 644 buzz-*.service buzz-*.timer ~/.config/systemd/user/
   systemctl --user daemon-reload
   systemctl --user enable --now buzz-cleanup.timer buzz-health.timer
   ```
5. As root: cap the journal with [journald-buzz.conf](journald-buzz.conf).
6. The backup repository, once: `server/backup.sh --init`, then copy
   `~/.config/buzz-server/restic-password` into a password manager.

## A new VPS, from GitHub

Every build comes from the latest GitHub release of its repositories
(sumit-m: buzz, buzz-web, buzz-agents; mage-agent and grok-imagine-agent only
once their harness is installed; an agent's release carries its CLI, built from mage-cli or grok-imagine-cli,
whose release workflow rebuilds the agent through the `RELEASE_TOKEN`
secret: a fine-grained token, Contents read and write on those four
repositories, set in mage-agent, mage-cli and grok-imagine-cli, which also
lets mage-agent read a private mage-cli). Keys and secrets are made on the
server. Nothing comes
from a dev machine.

1. Make the owner's key once, on any machine, and keep the nsec in a password
   manager (an existing npub works too):

   ```sh
   sk=$(nak key generate); nak encode nsec "$sk"; nak key public "$sk" | nak encode npub; unset sk
   ```
2. The recipe: copy [vps/recipe.yaml](vps/recipe.yaml), then fill the five
   blank values at its top (the comment there says what each is:
   `hostname`, `ADMIN_USER`, `SSH_PUBLIC_KEY`, `BUZZ_DOMAIN`, `OWNER_NPUB`).
   Without a domain, put `ip` in `BUZZ_DOMAIN`: the first community is then at
   the server's own IP address (`ip:8443`: on that port).
   Paste it into the recipe field when ordering. It stays the same across
   releases: first boot fetches `first-boot.sh` from the latest release, so
   setup changes reach new servers without a new recipe. A fork changes the
   owner in its download link. A blank value stops first
   boot with a message in `/var/log/cloud-init-output.log`.
3. If you use a domain, point its DNS (A record) at the new server's IP.
   Nothing else by hand: [vps/first-boot.sh](vps/first-boot.sh) makes your user and key,
   fetches buzz-agents' latest release, runs
   [vps/bootstrap.sh](vps/bootstrap.sh) (SSH by key only, no root; fail2ban;
   `ufw` for 22, 80 and 443; no public IPv6; unattended security updates
   rebooting at 04:30 UTC; Docker; nak; 4 GB of swap; the journald cap; UTC;
   an empty second disk as `/mnt/backup`), then starts `buzz-setup.service`,
   which runs `buzz-server setup` until it's done: host settings (a serial
   console login that can't open its port turned off, the data volume added
   to the weekly fstrim; every update keeps them current), the latest
   releases (checked against their SHA256SUMS), the encrypted data volume
   (below),
   the relay image, a wait for the
   domain to point here, the server `.env` (secrets made here), the stack and
   Let's Encrypt, buzz-agents with no agents and no harnesses
   ([vps/agents.toml.in](vps/agents.toml.in)), the web app's file server and Terminal,
   timers (health alerts as DMs to the owner, from a status bot made here),
   and the restic repository. Log: `/var/log/buzz-setup.log`.
   Some providers give the server only a private address. Setup then waits,
   and the login message asks for the public one: `buzz-server ip <address>`.
4. SSH in: the login message (`buzz-server status`) shows the data
   volume's passphrase and the restic password: copy both into a password
   manager, then `buzz-server saved` (it asks for the passphrase back, then
   shreds it from the server). Then it suggests the backup disk (optional,
   now or later): attach a block storage volume in the provider's panel,
   then `buzz-server backup-disk` formats it, moves the backups onto it and
   mounts it at `/mnt/backup` at every boot. It also lists each harness
   and its state.
   **Moving from a lost server:** attach its backup volume instead and run
   `buzz-server backup-disk`: it asks for that volume's backup password,
   copies this server's snapshots onto it and uses its password from then
   on (the only time the backup password changes). Every old snapshot then
   shows in the dashboard, restorable with Restore…. A downloaded backup
   (the dashboard's Download) restores with Restore from file…. Either
   brings the old server's data and the settings it needs; this server
   keeps its own backup password and data volume passphrase.
5. Install and sign in the harnesses you want, once each:
   `buzz-server sign-in claude` (asks for a long-lived token from `claude
   setup-token`, pasted, not echoed), `grok`, `opencode` and `imagine` run
   their own login, `mage` takes a refresh token. Every model of a signed-in
   harness can then be picked for new agents. Again when a login expires:
   every agent of that harness gets the new one. `buzz-server install
   <harness>` installs one without signing in; `buzz-server uninstall
   <harness>` removes it with its login, once no agent uses it.
6. Open the site, Welcome → I'm already a member, and paste the owner's nsec,
   then create agents: Agents → New agent → Server agent.

A step that fails stops setup with the reason in the log and the login
message; fix it and run `buzz-server setup` again. A backup disk that
another server used is refused while it still holds that server's
backups (`buzz-server wipe` on that server deletes them).

**The data volume:** everything Buzz keeps (Docker's data with the stack's
volumes, the agents' homes, keys and harness logins, Folders, the
Dashboard's state, the file server's clones, the server `.env` and the restic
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
app (Add a community; you're already its owner), then create its agents
there (Agents → New agent). `buzz-server community remove <domain>` deletes
one for good (messages, members, media, repositories, Folders, its agents),
after you type its domain. The relay keeps the deleted community's row,
renamed `deleted-<id>.invalid`, so the domain is free again for a new, empty
community (`community add`). Each step is retried, and the
domain stays listed until the last one, so if it stops part-way, running it
again carries on. The last one can't go (`wipe`). The first in the list is the relay's
home (`RELAY_URL`); removing it makes the next one home, so no community
depends on the first. `buzz-server community list` shows them and their
agents. Backups and Download cover every community, and a restore puts
back all of them; one taken before a removal still holds the removed one.

**Communities at the IP address:** a community can also be at the server's IP
address, and more of them on ports: `buzz-server community add ip`, then
`buzz-server community add ip:8444`. They work beside communities on domains.
Open each port in the provider's firewall too, and keep 80 and 443 open, which
renew the certificates. The IP address has one certificate for all its ports,
valid for six days and renewed by itself. A community at an IP address can't
move to a server with another one, so choose a domain for one meant to last.

**The Terminal:** members can run `buzz` commands as themselves in the web
app. It is on after setup, for every community here: `buzz-server terminal
off` hides it from everyone, also after updates, and `terminal on` brings it
back. Each person can also turn it off for themselves, in Settings → Plugins.
Its service (buzz-web, `deploy/terminal`) has no key and sees none of the
agents' or the Folders' files.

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
| `archives` | `bsdtar` (libarchive), which reads rar, 7z, iso, xz and more; the file server restarts with it so Files can open those archives |
| `playwright` | Playwright with Chromium (headless) in `/opt/buzz-agents/playwright`, about 300 MB; agents `require('playwright')` |

`python3` and `playwright` add to `agents.toml`'s `[env]` (`PATH`;
`NODE_PATH`, `PLAYWRIGHT_BROWSERS_PATH`) and restart the agents. What they
run counts against each agent's `memory_max` (a browser about 300–600 MB
per scrape).

**Releases:** each repository's release workflow builds Linux x86_64 on
every push to its default branch (a newer push cancels an older build; the
newest 10 releases stay), and on a tag with its prefix (`relay-*` for buzz,
`web-*`, `agents-*`, `mage-*`, `imagine-*`, `gpt-image-*`, `<harness>-cli-*`;
`server/release.sh [repo...]` tags the head of each one, to rebuild without
a change). Releases are checked against their SHA256SUMS, which catches a
broken download but not a changed release: they aren't signed, so whoever
can write a repository's releases decides what every server installs.
**Updates:** push, then run `buzz-server update` on the server. It waits
while any repository's latest commit is still building (up to 45 minutes,
then it stops with nothing changed and names the build to look at;
`--now` takes what's released), then takes each repository's latest
release and restarts only what changed (the relay when its image changed,
agents whose binaries changed, Caddy when its Caddyfile changed, the file
server), and updates the installed harnesses only. Keys, logins, the `.env`
and `agents.toml` stay as they are. github.com can serve the previous "latest" for a minute after a
release; run it again if it finds nothing new.

**Deleting a server:** run `buzz-server wipe` first (it lists the
communities and asks you to type the home one). A provider may keep a deleted VM's disk: Euronodes archives one
that lived a day or more. It stops everything, erases the data volume's
key slots (nothing in it can be opened again, from any copy) and deletes
it, shreds what's left outside it, deletes the backups, then checks that
nothing token-like is left.

Set the same inbound rules in the Euronodes panel firewall (TCP 22, 80,
443; UDP 443) and add the port of each community at the IP address: ports
Docker publishes skip `ufw`.

## Scripts

| Script | What it does |
|---|---|
| `up.sh <compose args>` | `docker compose` with the relay stack, the web client's Caddy and [compose.server.yml](compose.server.yml) (fork image, media GC on, container logs capped at 5 × 10 MB) |
| `build-relay-image.sh` | Builds `buzz-relay-fork:<commit>` from the fork checkout |
| `update-relay.sh [--build]` | Pulls the latest relay release's image (as `buzz-server update` does), or with `--build` builds one from the checkout; switches `BUZZ_IMAGE` and the stack to it, removes the image it replaced, then prunes dangling images and week-old build cache (never volumes) |
| `backup.sh [--init] [--before-restore <id>]` | A restic snapshot of the Postgres dump, MinIO, git data, Caddy's certificates, the server config, the agents (`/etc/buzz-agents`: config, keys, attestations, settings, instructions, disabled marks) with each harness's login (not the harness, not agent homes), and Folders with their list (their SQLite databases copied with `.backup`). Keeps 7 daily, 8 weekly, 12 monthly and 3 yearly snapshots; prunes on Sundays, checks the repository on the 1st. Daily at 03:30 (`buzz-backup.timer`, a system timer `buzz-agents install` writes, as the admin user; the owner's Dashboard can switch it off). `--init` makes the repository and its password, once; `--before-restore` is the snapshot a restore takes first (the newest 5 kept). One backup or restore at a time |
| `restore.sh <snapshot>\|--file <backup.tar> --yes` | Replaces the stack's data and Folders with a snapshot (`latest`, an ID or a date) or a downloaded backup (`--file`, from any server), starts the stack again, and puts the agents back as the snapshot had them (`sudo buzz-agents restore-agents`: current agents deleted, the snapshot's restored with their keys, a missing harness they use installed, none uninstalled, a harness that stays keeping its newer login; one whose login no longer works shows as needing sign-in). Owners are set by name: Folders `buzz-files:buzz-folders`; their ACLs (user numbers) are never restored, `buzz-agents folder-access` grants them again from the restored channel members. Another server's backup (its relay key differs) brings the settings its data needs into `~/.config/buzz-server/.env` (relay key, database, Redis and storage passwords, domains, owner and operator keys) and its operator key, keeping this machine's own (`BACKUP_DIR`, `BUZZ_IMAGE`, ports, web paths); the restic password and the data volume's passphrase are never in a backup and never change (on a new machine: point DNS at it, and stop the old server's agents first; communities at the old server's IP address can't open there, and a backup with no others isn't restored) |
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
mounts run in the `buzz-backup:2` image ([backup.Dockerfile](backup.Dockerfile)),
built on first use; restic there may read every file, so the stack's volumes
and Folders are read without sudo, and the repository stays the admin
user's. `restic mount` needs the host's restic (`restic -r <repository>
--password-file <password> mount <dir>`).

`BACKUP_DIR` is made mode 700, and wherever it points must be private. Redis is not backed up (presence, rate limits,
caches), nor are agent homes (temporary: workspaces are clones).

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
