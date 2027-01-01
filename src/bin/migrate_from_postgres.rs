//! One-off migration tool: PostgreSQL (v2.0) → embedded SurrealDB (v2.1).
//!
//! Build (the main binary stays sqlx-free):
//! ```bash
//! cargo build --release --features migrate-postgres
//! ```
//!
//! Run (the bots must be STOPPED):
//! ```bash
//! DATABASE_URL='postgres://botuser:botpass@localhost:5432/posterbot' \
//! DATABASE_PATH=data/surreal \
//! ./target/release/migrate-from-postgres
//! ```
//!
//! Migrates: clients (with PRO and bans), worker bots (with tokens and
//! channels), moderators, bans (hashes), the username blacklist, promo codes
//! and their redemptions, pending discounts, PRO settings, notification
//! settings.
//! NOT migrated (history / one-off data): reports, audit_logs, admin_invites.
//! The tool is idempotent: re-running updates records instead of duplicating.

use std::collections::HashMap;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use sqlx::Row;

const BLOCK_CACHE: u64 = 32 * 1024 * 1024;
const MEMTABLE: u64 = 32 * 1024 * 1024;

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let pg_url = std::env::var("DATABASE_URL")
        .context("DATABASE_URL is not set — the connection string to the OLD PostgreSQL database")?;
    let new_path = std::env::var("DATABASE_PATH").unwrap_or_else(|_| "data/surreal".to_string());

    println!("== posterbot data migration: v2.0 (PostgreSQL) -> v2.1 (SurrealDB) ==");
    println!("Old database: {pg_url}");
    println!("New store: {new_path}");
    println!("Make sure the bots are stopped (docker compose down) and the old database is dumped!");
    println!();

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect(&pg_url)
        .await
        .context("Failed to connect to the old PostgreSQL database")?;

    let db = posterbot_constructor::db::Database::connect(&new_path, BLOCK_CACHE, MEMTABLE)
        .await
        .context("Failed to open the new SurrealDB store")?;
    db.migrate().await?;

    // ---------- 1. Clients ----------
    let old_clients = sqlx::query(
        "SELECT id, tg_user_id, plan, pro_expires_at, banned, lang, created_at FROM clients ORDER BY id ASC",
    )
    .fetch_all(&pool)
    .await
    .context("Reading clients")?;

    // old client id -> new num
    let mut client_map: HashMap<i32, i32> = HashMap::new();
    for row in &old_clients {
        let old_id: i32 = row.try_get("id")?;
        let tg: i64 = row.try_get("tg_user_id")?;
        let plan: String = row.try_get("plan")?;
        let pro_expires_at: Option<DateTime<Utc>> = row.try_get("pro_expires_at")?;
        let banned: bool = row.try_get("banned")?;
        let lang: Option<String> = row.try_get("lang")?;
        let created_at: Option<DateTime<Utc>> = row.try_get("created_at")?;

        let client = db
            .restore_client(
                tg,
                &plan,
                pro_expires_at,
                banned,
                lang.as_deref().unwrap_or("en"),
                created_at,
            )
            .await
            .with_context(|| format!("restore_client tg={tg}"))?;
        client_map.insert(old_id, client.id);
    }
    println!("clients: {} migrated", old_clients.len());

    // ---------- 2. Worker bots ----------
    let old_bots = sqlx::query(
        "SELECT b.id, b.client_id, b.token, b.bot_username, b.channel_id, b.lang, b.active, \
         b.setup_complete, b.setup_code, b.channel_username \
         FROM bots b ORDER BY b.id ASC",
    )
    .fetch_all(&pool)
    .await
    .context("Reading bots")?;

    // old bot id -> new num
    let mut bot_map: HashMap<i32, i32> = HashMap::new();
    for row in &old_bots {
        let old_id: i32 = row.try_get("id")?;
        let old_client_id: i32 = row.try_get("client_id")?;
        let token: String = row.try_get("token")?;
        let bot_username: String = row.try_get("bot_username")?;
        let channel_id: i64 = row.try_get("channel_id")?;
        let lang: Option<String> = row.try_get("lang")?;
        let active: bool = row.try_get("active")?;
        let setup_complete: bool = row.try_get("setup_complete")?;
        let setup_code: Option<String> = row.try_get("setup_code")?;
        let channel_username: Option<String> = row.try_get("channel_username")?;

        // A broken client reference is possible only in corrupted data —
        // skip such a bot with a warning.
        let Some(client_num) = client_map.get(&old_client_id) else {
            eprintln!("!! bot #{old_id}: client #{old_client_id} not found in the old database, bot skipped");
            continue;
        };
        let bot = db
            .restore_bot(
                *client_num,
                &token,
                &bot_username,
                channel_id,
                lang.as_deref().unwrap_or("en"),
                active,
                setup_complete,
                setup_code.as_deref(),
                channel_username.as_deref(),
            )
            .await
            .with_context(|| format!("restore_bot old={old_id}"))?;
        bot_map.insert(old_id, bot.id);
    }
    println!("bots: {} migrated", bot_map.len());

    // ---------- 3. Moderators (the order matters for the free-plan limit) ----------
    let old_admins = sqlx::query(
        "SELECT bot_id, user_id, user_name, frozen FROM admins ORDER BY id ASC",
    )
    .fetch_all(&pool)
    .await
    .context("Reading admins")?;
    let mut admins_done = 0usize;
    for row in &old_admins {
        let bot_id: i32 = row.try_get("bot_id")?;
        let user_id: i64 = row.try_get("user_id")?;
        let user_name: String = row.try_get("user_name")?;
        let frozen: bool = row.try_get("frozen")?;
        let Some(new_bot) = bot_map.get(&bot_id) else { continue };
        db.add_admin(*new_bot, user_id, &user_name, frozen).await?;
        admins_done += 1;
    }
    println!("admins: {admins_done} migrated");

    // ---------- 4. Bans (hashes) ----------
    let old_bans = sqlx::query(
        "SELECT bot_id, ban_id, user_hash, reason, created_at, active FROM bans",
    )
    .fetch_all(&pool)
    .await
    .context("Reading bans")?;
    let mut bans_done = 0usize;
    for row in &old_bans {
        let bot_id: i32 = row.try_get("bot_id")?;
        let ban_id: String = row.try_get("ban_id")?;
        let user_hash: String = row.try_get("user_hash")?;
        let reason: String = row.try_get("reason")?;
        let created_at: DateTime<Utc> = row.try_get("created_at")?;
        let active: bool = row.try_get("active")?;
        let Some(new_bot) = bot_map.get(&bot_id) else { continue };
        db.restore_ban(*new_bot, &user_hash, &ban_id, &reason, created_at, active)
            .await?;
        bans_done += 1;
    }
    println!("bans: {bans_done} migrated");

    // ---------- 5. Username blacklist ----------
    let old_usernames = sqlx::query("SELECT bot_id, username FROM banned_usernames")
        .fetch_all(&pool)
        .await
        .context("Reading banned_usernames")?;
    let mut usernames_done = 0usize;
    for row in &old_usernames {
        let bot_id: i32 = row.try_get("bot_id")?;
        let username: String = row.try_get("username")?;
        let Some(new_bot) = bot_map.get(&bot_id) else { continue };
        db.add_banned_username(*new_bot, &username).await?;
        usernames_done += 1;
    }
    println!("banned_usernames: {usernames_done} migrated");

    // ---------- 6. Promo codes ----------
    let old_promos = sqlx::query(
        "SELECT id, code, kind, param, max_uses, used_count, created_by, created_at, active \
         FROM promo_codes ORDER BY id ASC",
    )
    .fetch_all(&pool)
    .await
    .context("Reading promo_codes")?;
    let mut promo_map: HashMap<i32, i32> = HashMap::new();
    for row in &old_promos {
        let old_id: i32 = row.try_get("id")?;
        let code: String = row.try_get("code")?;
        let kind: String = row.try_get("kind")?;
        let param: i32 = row.try_get("param")?;
        let max_uses: i32 = row.try_get("max_uses")?;
        let used_count: i32 = row.try_get("used_count")?;
        let created_by: i64 = row.try_get("created_by")?;
        let created_at: DateTime<Utc> = row.try_get("created_at")?;
        let active: bool = row.try_get("active")?;

        let promo = db
            .restore_promo_code(&code, &kind, param, max_uses, used_count, created_by, created_at, active)
            .await
            .with_context(|| format!("restore_promo_code {code}"))?;
        promo_map.insert(old_id, promo.id);
    }
    println!("promo_codes: {} migrated", promo_map.len());

    // ---------- 7. Promo redemptions ----------
    let old_redemptions = sqlx::query(
        "SELECT promo_id, client_tg_id, used_at FROM promo_redemptions",
    )
    .fetch_all(&pool)
    .await
    .context("Reading promo_redemptions")?;
    let mut redemptions_done = 0usize;
    for row in &old_redemptions {
        let promo_id: i32 = row.try_get("promo_id")?;
        let client_tg_id: i64 = row.try_get("client_tg_id")?;
        let used_at: DateTime<Utc> = row.try_get("used_at")?;
        let Some(new_promo) = promo_map.get(&promo_id) else { continue };
        db.restore_promo_redemption(*new_promo, client_tg_id, used_at).await?;
        redemptions_done += 1;
    }
    println!("promo_redemptions: {redemptions_done} migrated");

    // ---------- 8. Pending discounts ----------
    let old_discounts = sqlx::query(
        "SELECT client_tg_id, discount_percent, promo_id FROM client_discounts",
    )
    .fetch_all(&pool)
    .await
    .context("Reading client_discounts")?;
    let mut discounts_done = 0usize;
    for row in &old_discounts {
        let client_tg_id: i64 = row.try_get("client_tg_id")?;
        let discount_percent: i32 = row.try_get("discount_percent")?;
        let promo_id: Option<i32> = row.try_get("promo_id")?;
        db.restore_pending_discount(client_tg_id, discount_percent, promo_id.map(|p| promo_map.get(&p).copied()).flatten())
            .await?;
        discounts_done += 1;
    }
    println!("client_discounts: {discounts_done} migrated");

    // ---------- 9. PRO settings ----------
    let old_settings = sqlx::query("SELECT key, value FROM service_settings")
        .fetch_all(&pool)
        .await
        .context("Reading service_settings")?;
    let mut settings_done = 0usize;
    for row in &old_settings {
        let key: String = row.try_get("key")?;
        let value: String = row.try_get("value")?;
        db.set_setting(&key, &value).await?;
        settings_done += 1;
    }
    println!("service_settings: {settings_done} migrated");

    // ---------- 10. Notification settings ----------
    let old_notifs = sqlx::query(
        "SELECT bot_id, user_id, proposals_enabled, reports_enabled FROM notification_settings",
    )
    .fetch_all(&pool)
    .await
    .context("Reading notification_settings")?;
    let mut notifs_done = 0usize;
    for row in &old_notifs {
        let bot_id: i32 = row.try_get("bot_id")?;
        let user_id: i64 = row.try_get("user_id")?;
        let proposals: bool = row.try_get("proposals_enabled")?;
        let reports: bool = row.try_get("reports_enabled")?;
        let Some(new_bot) = bot_map.get(&bot_id) else { continue };
        db.set_proposals_notifications(*new_bot, user_id, proposals).await?;
        db.set_reports_notifications(*new_bot, user_id, reports).await?;
        notifs_done += 1;
    }
    println!("notification_settings: {notifs_done} migrated");

    // ---------- Verification ----------
    println!();
    println!("== Verification ==");
    println!("clients: old {} / new {}", old_clients.len(), db.count_clients().await?);
    let new_bots = db.get_all_bots_with_clients().await?;
    println!(
        "bots: old {} / new {} total ({} active)",
        old_bots.len(),
        new_bots.len(),
        db.get_all_bots().await?.len()
    );
    println!("promo_codes: old {} / new {}", old_promos.len(), db.count_promo_codes().await?);

    println!();
    println!("NOT migrated (history / one-off data): reports, audit_logs, admin_invites.");
    println!("Keep the old dump as an archive: pg_dump … > backup-v2.sql");
    println!("Done. Start the bots: docker compose up -d --build");

    Ok(())
}
