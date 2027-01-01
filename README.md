# PosterBot Constructor

A multi-tenant constructor of anonymous Telegram suggestion bots: one **master
bot** lets any client link their own bot, set up a channel and manage
moderation. Subscribers write to the bot anonymously; the client's moderators
approve or reject content with buttons — almost no commands needed, everything
is duplicated by inline buttons.

## How it works

Two kinds of bots live in the project:

- **Master bot** (runs on `MASTER_BOT_TOKEN`) — the service owner's panel and
  the client cabinet: linking bots by token, paying for PRO via Telegram
  Stars, promo codes, banning/unbanning clients, statistics and broadcasts.
- **Worker bots** (client tokens) — each has its own channel, its own
  moderators. Workers start automatically on boot and as new bots are linked.

| Plan | Bots | Active moderators | Watermark | Price |
|---|---|---|---|---|
| **Free** | 1 | 2 (extra ones join "frozen") | yes | 0 |
| **PRO** | unlimited | unlimited | off | configured by the owner (duration and price in the "⚙️ PRO settings" panel, default 30 days for 100 ⭐) |

The owner can change the PRO duration and price at any time from the menu;
promo codes grant free PRO for N days or a discount on a purchase (applied
automatically at payment time).

## Features

### Master bot (service owner)
- 👑 Button panel: clients, bots, statistics, broadcast, promo codes, PRO
  settings, own cabinet.
- 🚫 **Banned** — a dedicated menu of banned clients: one-tap unban without
  digging through lists.
- 🎁 Promo codes: kind (free PRO / discount %), duration, activation limit,
  enable/disable, delete.
- ⚙️ PRO settings: subscription duration and price in Stars (buttons or
  manual input).
- Commands: `/menu`, `/stats`, `/clients`, `/bots`, `/broadcast`,
  `/setplan <id> <free|pro>`, `/banclient <id>`, `/check @bot`.

### Master bot (client)
- ➕ Linking a bot by a token from @BotFather with validation, "My bots" with
  unlinking, checking someone else's bot by username.
- ⭐ Buying PRO via Telegram Stars; 🎁 redeeming promo codes; 📚 instruction
  link.
- 🌐 Interface language — English by default, switchable to Russian (`/lang`
  or the cabinet menu).
- On Free — one active bot (re-linking the same bot does not count against
  the limit); the limit is lifted on PRO.

### Worker bot (the bot's owner and moderators)
- Button panels: proposals, reports, moderators (invite links valid 24
  hours), username blacklist, action log, replies to posts, notifications.
- 🚫 **Banned** — a single ban menu: list of active bans with an unban button
  for each (`/pardon <BAN-ID>` still works for targeted unbans).
- 🔔 Notifications about new proposals and reports arrive with moderation
  buttons and can be toggled per user.
- 🌐 The bot's language is chosen at first setup and can be changed later
  (`/lang en|ru` or the menu).
- Frozen moderators (over the Free limit) cannot moderate; the owner unfreezes
  them from the panel after upgrading to PRO.

## Stack

Rust 1.94 · teloxide 0.17 · **embedded SurrealDB 4 (SurrealKV)** · Docker.

## Environment variables

| Variable | Description |
|---|---|
| `MASTER_BOT_TOKEN` | Master bot token from @BotFather |
| `OWNER_ID` | Telegram ID of the service owner |
| `DATABASE_PATH` | Path of the embedded SurrealDB store (default `data/surreal`) |
| `DB_BLOCK_CACHE` | Storage block cache size in RAM (`32MiB` default; the SurrealKV default — "half of RAM minus 1 GiB" — is excessive for a bot) |
| `DB_MEMTABLE` | Storage memtable size in RAM (`32MiB` default) |
| `WATERMARK_USERNAME` | Username for the Free-plan watermark (e.g. `@superduperbot`) |
| `INSTRUCTION_URL` | Link for the "Instruction" button |
| `RUST_LOG` | Log level (`posterbot_constructor=info,teloxide=info`) |

Template: `.env.example`.

## Deployment

### From source

```bash
cp .env.example .env   # fill it in
docker compose up -d --build
```

No PostgreSQL needed: the bot keeps its data in the embedded SurrealDB inside
the `botdata` volume (`/app/data`). "Migrations" are idempotent table and
index creation on every start.

### Ready image from ghcr.io

```yaml
# compose.yml (fragment)
constructor_bot:
  image: ghcr.io/bircoder432/neoposterbot:latest
  restart: unless-stopped
  env_file: .env
  volumes:
    - botdata:/app/data
```

```bash
docker compose pull
docker compose up -d
```

### Migrating from v2.0 (PostgreSQL)

Data is not migrated automatically, but the `migrate-from-postgres` tool
moves everything important in a single command (including worker-bot tokens,
PRO dates, bans and promo codes). Full instructions: [MIGRATION.md](MIGRATION.md).

## Logging and privacy

- `RUST_LOG=posterbot_constructor=debug` enables verbose repository logs:
  operation, `bot_id`, `tg_user_id`, counts, buffer sizes.
- **Proposals are logged anonymously**: only the proposal number and the
  worker bot it arrived in — never the sender, the text or the file id.
- **Moderator and administrator actions are logged**: approvals, rejections,
  bans and pardons, moderator management, promo and PRO-setting changes —
  with the acting user's numeric id and the affected entity id.
- Never logged: bot tokens, promo codes, invite/setup codes, usernames,
  message texts and captions, media file ids, user hashes, ban reasons.

## Data storage notes

- **Embedded SurrealDB (SurrealKV)** — a file store at `DATABASE_PATH`; the
  whole database is a single directory. Numeric ids (clients, bots, reports,
  promo codes, audit) come from a `counters` table and mirror the record id
  (`bots:7` ↔ `num = 7`).
- **RAM buffers are capped**: 32 MiB block cache and 32 MiB memtable instead
  of the gigabyte-scale defaults. Configurable via `DB_BLOCK_CACHE` /
  `DB_MEMTABLE` (`32MiB`, `1GB`, `512KiB`, plain bytes).
- **Proposals** live only in memory and never reach the database — they are
  dropped after publication/rejection/ban. The queue is lost on restart.
- **Bans** are stored as `SHA-256` hashes of Telegram ids; the raw id is never
  written to the database.
- **User states** live in memory (`DashMap`), not in the database.
- **Languages** — each worker bot has its own (`bots.lang`), each master-bot
  client has their own (`clients.lang`). English is the default; Russian is
  selectable per client/bot.

## Project layout

```
src/
├── bot/
│   ├── master/      # master bot: menus, promo codes, PRO, client bans
│   ├── worker/      # worker bots: proposals, reports, bans, moderators
│   ├── manager.rs   # worker start/stop
│   └── media.rs     # publishing posts and the watermark
├── bin/             # migrate-from-postgres (feature-gated)
├── db/              # SurrealDB repository and models
├── locales.toml     # all texts (English)
└── config.rs        # environment variables
```

## Development

```bash
cargo build        # build
cargo test         # tests, including embedded-database integration tests
```

## License

[AGPL-3.0](LICENSE) — see [LICENSE](LICENSE).
