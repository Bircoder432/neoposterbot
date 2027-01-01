# Migrating from v2.0 (PostgreSQL) to v2.1 (embedded SurrealDB)

Since v2.1 the database is no longer a separate service: the bot keeps
everything in an embedded SurrealDB (SurrealKV) in a single directory. This
means:

- PostgreSQL and its container are no longer needed;
- data from the old database is **not migrated automatically** — but
  everything important is moved by the migration tool in a single command
  (see below);
- backups got simpler: the whole database is one directory to copy.

Takes 10–20 minutes. Decommission the old database only after verification
(step 5).

> Русская версия: [MIGRATION.ru.md](MIGRATION.ru.md).

---

## 0. What is migrated and what is not

| Old table | What it holds | Migrated |
|---|---|---|
| `bots` | **worker-bot tokens**, channel bindings, languages | ✅ required |
| `clients` | clients, PRO subscriptions (exact dates), bans, languages | ✅ required |
| `admins` | moderators of each bot (and their frozen status) | ✅ required |
| `bans` | subscriber bans (SHA-256 hashes, reasons, dates) | ✅ required |
| `banned_usernames` | username blacklist | ✅ |
| `promo_codes` | promo codes (code, limits, activation counter) | ✅ required |
| `promo_redemptions` | who redeemed which promo code | ✅ required |
| `client_discounts` | pending discounts | ✅ |
| `service_settings` | PRO duration and price (`pro_days`, `pro_price_stars`) | ✅ |
| `notification_settings` | per-user notification toggles | ✅ |
| `reports` | reports (processed and queued) | ❌ history |
| `audit_logs` | moderator action log | ❌ history |
| `admin_invites` | one-off invite links (24 h lifetime) | ❌ expire on their own |

The non-migrated data is history only. If it matters, keep the old database
dump as an archive (step 1) — it stays readable forever.

Important: **worker-bot tokens live in the `bots` table**. Without a migration
clients would have to re-link their bots via @BotFather themselves — the tool
preserves them without any client involvement.

---

## 1. Preparation (on the old server / in the old project folder)

### 1.1. Stop the bots, keep the database alive

```bash
cd /path/to/old-project
docker compose stop constructor_bot
```

The database (`db`) keeps running — the dump and the migration tool need it.

### 1.2. Take reference numbers

```bash
docker compose exec db psql -U botuser posterbot -c "
SELECT
  (SELECT count(*) FROM clients)          AS clients,
  (SELECT count(*) FROM clients WHERE pro_expires_at > NOW()) AS pro_now,
  (SELECT count(*) FROM bots WHERE active) AS bots_active,
  (SELECT count(*) FROM admins)           AS admins,
  (SELECT count(*) FROM bans WHERE active) AS bans_active,
  (SELECT count(*) FROM promo_codes)      AS promos;"
```

Write the output down — after the migration the numbers must match.

### 1.3. Make a dump (backup, mandatory)

```bash
docker compose exec db pg_dump -U botuser posterbot > backup-v2.sql
ls -la backup-v2.sql   # the file must not be empty
```

### 1.4. Expose the database port for the migration tool

The old `compose.yml` does not publish port 5432. Add a temporary localhost
port mapping to the `db` service:

```yaml
  db:
    image: postgres:16-alpine
    ports:
      - "127.0.0.1:5432:5432"   # ← add these two lines
    environment:
      ...
```

and apply it:

```bash
docker compose up -d db
```

> If you plan to run the tool from your workstation instead of the server,
> an SSH tunnel is more convenient: `ssh -L 5432:127.0.0.1:5432 user@server`
> (the database address is then `127.0.0.1:5432`).

---

## 2. Option A — automatic migration with the tool (recommended)

v2.1 ships the `migrate-from-postgres` tool. It reads the old database and
fills the new store through the same code the bot itself uses (the `restore_*`
repository methods), so id numbers, bot→client references, moderator order and
dates are preserved correctly.

### 2.1. Get the tool

The tool builds with the project but only when the `migrate-postgres` feature
is enabled — the production bot image stays lean.

**Way 1 — Rust on the server:**

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
source "$HOME/.cargo/env"
cd /path/to/new-project
cargo build --release --features migrate-postgres
```

**Way 2 — no Rust installation (one-off docker container):**

```bash
cd /path/to/new-project
docker run --rm -u "$(id -u):$(id -g)" -v "$PWD":/app -w /app \
  rust:1.94.1-bookworm sh -c "cargo build --release --features migrate-postgres"
```

The binary lands in `target/release/migrate-from-postgres` (build takes
~5–10 minutes).

### 2.2. Run the migration

The new project's bots are still stopped! Then:

```bash
DATABASE_URL='postgres://botuser:botpass@127.0.0.1:5432/posterbot' \
DATABASE_PATH=data/surreal \
./target/release/migrate-from-postgres
```

The tool prints progress per table and a "Verification" block at the end
(old/new counts). Compare it with the numbers from step 1.2.

The tool is idempotent: if something was interrupted, just run it again —
records are updated, not duplicated (tokens, promo codes, redemptions and
settings are matched by their own keys).

> The database password is the one in the old `.env` (`POSTGRES_PASSWORD`).

### 2.3. Put the data into the Docker volume

The new `compose.yml` keeps the database in the named volume `botdata`
(exact name: `<folder-name>_botdata`, check with `docker volume ls | grep
botdata`).

First create the volume and containers without starting anything:

```bash
cd /path/to/new-project
docker compose create        # creates the botdata volume and containers
docker compose stop          # in case `create` started something
```

Then copy the migrated data into the volume:

```bash
docker run --rm \
  -v <volume-name>:/dst \
  -v "$PWD/data":/src:ro \
  alpine sh -c "cp -a /src/surreal/. /dst/surreal/"
```

> Alternative, if you do not want a named volume: replace `botdata:/app/data`
> with `./data:/app/data` in `compose.yml` (bind mount) — the `data/` folder
> next to the project then IS the database, nothing needs copying, and
> backups reduce to `tar czf backup.tar.gz data/`.

### 2.4. Start the new version

```bash
cp .env.example .env   # if not yet; tokens can be taken from the old .env
docker compose up -d --build
docker compose logs -f constructor_bot
```

The startup log should show:

```
Configuration loaded (MASTER_BOT_TOKEN value is never logged)
Embedded SurrealDB (SurrealKV) opened; ...
Embedded database schema verified (tables, indexes, default settings)
Starting N worker bot(s)
```

---

## 3. Option B — manual (tiny installations, 1–3 own bots)

If there are few bots and all clients are reachable, you can skip the tool:

1. Write out the bot tokens:
   ```bash
   docker compose exec db psql -U botuser posterbot -c "
   SELECT b.token, c.tg_user_id
   FROM bots b JOIN clients c ON b.client_id = c.id
   WHERE b.active = TRUE;"
   ```
2. Deploy the new project (step 2.4 without the migration).
3. Each client opens the master bot and links their bot again (the token from
   the list) → sets up the channel with the Setup button.
4. Restore PRO per client with promo codes for the right number of days
   (create them in the panel), or manually from the owner panel.

Downsides: exact PRO expiry dates shift, moderators and bans must be recreated
by hand, and inactive clients lose their bots. For any installation with
real clients use Option A.

---

## 4. Post-migration checklist

- [ ] `/stats` in the master bot matches the old numbers (clients, PRO).
- [ ] Bot list: every bot is present with its channel (step 1.2 ↔ panel).
- [ ] A test proposal in any bot → moderation → post appears in the channel.
- [ ] A promo code from the old database redeems exactly once; a second
      redemption by the same client is refused.
- [ ] A banned user gets the "banned" message; unban by BAN-ID works.
- [ ] A PRO client has no watermark; a Free client has one.
- [ ] Free-plan moderators: the third and later ones are "frozen" (limit 2).
- [ ] Logs are clean: `docker compose logs constructor_bot | grep -i error`.
- [ ] Backup of the new store: `tar czf backup-v2.1.tar.gz <volume or data/>`.

## 5. Rollback

The new store is a separate directory/volume; the old database is untouched:

```bash
cd /path/to/new-project && docker compose down
cd /path/to/old-project
docker compose start constructor_bot   # the old bot keeps working
```

The old `compose.yml` was not changed, except the temporary `ports:` on `db` —
remove those two lines when the migration is over.

## 6. Nuances and FAQ

**Internal client/bot ids changed.** The `id` numbers in the new store are
fresh (1, 2, 3…). Telegram ids are unaffected: clients and bots are
recognized by those. All internal references (bot→owner, ban→bot) are rebuilt
by the tool itself.

**PRO dates are exact.** `pro_expires_at` is migrated as-is — subscriptions
are not shifted to the migration date.

**Bans stay bans.** Hashes are computed with the same algorithm (SHA-256 of
the Telegram id), so all old bans keep working without recomputation.

**Where did the reports and the audit log go.** `reports` and `audit_logs`
are work history and are not migrated. If needed, restore the dump
(`docker run postgres:16-alpine` + `psql < backup-v2.sql`) and read the old
history there.

**Footprint of the new store.** One directory; in RAM by default — 32 MiB
block cache + 32 MiB memtable (see `DB_BLOCK_CACHE` / `DB_MEMTABLE` in
`.env`). Backups are a `tar` of the directory (stopping the bot is advised
for consistency, but not strictly required: the engine writes through a WAL).

**The tool says "client #N not found…"** — the old database had a broken
bot→client reference (impossible in normal operation). That bot is skipped,
everything else is migrated; let this bot's owner re-link it manually.

**Interface language.** v2.1 defaults to English; users switch to Russian via
`/lang` or the menus (per master-bot client and per worker bot). Old `lang`
values are migrated as-is and keep working.

**Database host/password.** `DATABASE_URL` points to the OLD database — the
string from the old `.env` (`POSTGRES_USER`/`POSTGRES_PASSWORD`, database
name `posterbot`). The new `.env` no longer has this variable — do not mix
the configs up.
