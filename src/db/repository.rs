use super::models::*;
use crate::locales::Locale;
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use surrealdb::engine::local::{Db, SurrealKv};
use surrealdb::opt::Config;
use surrealdb::types::{RecordId, SurrealValue, Value};
use surrealdb::Surreal;

/// How many non-frozen (active) moderators a Free-plan bot may have.
/// Extra moderators are added frozen until the owner upgrades to PRO.
pub const FREE_ACTIVE_MODERATORS: i64 = 2;

/// How many active bots a Free-plan client may have.
pub const FREE_ACTIVE_BOTS: i64 = 1;

const NS: &str = "posterbot";
const DB: &str = "posterbot";

/// Internal view of a client used to emulate the old SQL joins.
#[derive(Debug, SurrealValue)]
struct ClientLite {
    num: i32,
    tg_user_id: i64,
}

#[derive(Clone)]

pub struct Database {
    db: Surreal<Db>,
}

/// Fires a write query (the expression ends in `.await`) and swallows its
/// (checked) result. Statement-level errors still propagate, so nothing
/// fails silently.
macro_rules! run_checked {
    ($res:expr) => {{
        let mut response = $res?;
        let _: Vec<Value> = response.take(0)?;
    }};
}

impl Database {
    /// Opens the embedded SurrealDB (SurrealKV) store at `path`.
    ///
    /// `block_cache_bytes` and `memtable_bytes` cap the two big in-RAM buffers
    /// of the storage engine. Their defaults are huge (block cache defaults to
    /// "half of system RAM minus 1 GiB", memtable up to 1 GiB), which is far
    /// too much for a small VPS bot, so they are always set explicitly.
    pub async fn connect(
        path: &str,
        block_cache_bytes: u64,
        memtable_bytes: u64,
    ) -> Result<Self> {
        if let Some(parent) = std::path::Path::new(path).parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create database directory {}", parent.display())
            })?;
        }

        let config = Config::new()
            .datastore_option("surrealkv_block_cache_capacity", block_cache_bytes)
            .datastore_option("surrealkv_max_memtable_size", memtable_bytes);
        let db = Surreal::new::<SurrealKv>((path, config))
            .await
            .context("Failed to open embedded SurrealDB store")?;
        db.use_ns(NS).use_db(DB).await?;

        tracing::info!(
            path = %path,
            block_cache_bytes,
            memtable_bytes,
            "Embedded SurrealDB (SurrealKV) opened; private data stays local, tokens are never persisted in logs"
        );
        Ok(Self { db })
    }

    /// Creates tables and indexes. Idempotent: safe to run on every start.
    /// Replaces the old SQL migrations — an embedded store just needs its
    /// indexes and counters to exist.
    pub async fn migrate(&self) -> Result<()> {
        const SCHEMA: &[&str] = &[
            "DEFINE TABLE IF NOT EXISTS clients SCHEMALESS",
            "DEFINE TABLE IF NOT EXISTS bots SCHEMALESS",
            "DEFINE TABLE IF NOT EXISTS admins SCHEMALESS",
            "DEFINE TABLE IF NOT EXISTS admin_invites SCHEMALESS",
            "DEFINE TABLE IF NOT EXISTS bans SCHEMALESS",
            "DEFINE TABLE IF NOT EXISTS reports SCHEMALESS",
            "DEFINE TABLE IF NOT EXISTS audit_logs SCHEMALESS",
            "DEFINE TABLE IF NOT EXISTS banned_usernames SCHEMALESS",
            "DEFINE TABLE IF NOT EXISTS notification_settings SCHEMALESS",
            "DEFINE TABLE IF NOT EXISTS promo_codes SCHEMALESS",
            "DEFINE TABLE IF NOT EXISTS promo_redemptions SCHEMALESS",
            "DEFINE TABLE IF NOT EXISTS client_discounts SCHEMALESS",
            "DEFINE TABLE IF NOT EXISTS service_settings SCHEMALESS",
            "DEFINE TABLE IF NOT EXISTS counters SCHEMALESS",
            // Uniqueness (mirrors the old UNIQUE constraints)
            "DEFINE INDEX IF NOT EXISTS client_tg_unique ON clients FIELDS tg_user_id UNIQUE",
            "DEFINE INDEX IF NOT EXISTS bot_token_unique ON bots FIELDS token UNIQUE",
            "DEFINE INDEX IF NOT EXISTS admin_bot_user_unique ON admins FIELDS bot_id, user_id UNIQUE",
            "DEFINE INDEX IF NOT EXISTS ban_bot_hash_unique ON bans FIELDS bot_id, user_hash UNIQUE",
            "DEFINE INDEX IF NOT EXISTS banned_username_unique ON banned_usernames FIELDS bot_id, username UNIQUE",
            "DEFINE INDEX IF NOT EXISTS notif_bot_user_unique ON notification_settings FIELDS bot_id, user_id UNIQUE",
            "DEFINE INDEX IF NOT EXISTS promo_code_unique ON promo_codes FIELDS code UNIQUE",
            "DEFINE INDEX IF NOT EXISTS redemption_unique ON promo_redemptions FIELDS promo_id, client_tg_id UNIQUE",
            "DEFINE INDEX IF NOT EXISTS discount_client_unique ON client_discounts FIELDS client_tg_id UNIQUE",
            // Lookup speedups for the common filters
            "DEFINE INDEX IF NOT EXISTS bot_client_idx ON bots FIELDS client_id",
            "DEFINE INDEX IF NOT EXISTS admin_bot_idx ON admins FIELDS bot_id",
            "DEFINE INDEX IF NOT EXISTS invite_bot_idx ON admin_invites FIELDS bot_id",
            "DEFINE INDEX IF NOT EXISTS ban_bot_idx ON bans FIELDS bot_id",
            "DEFINE INDEX IF NOT EXISTS report_bot_status_idx ON reports FIELDS bot_id, status",
            "DEFINE INDEX IF NOT EXISTS audit_bot_created_idx ON audit_logs FIELDS bot_id, created_at",
            "DEFINE INDEX IF NOT EXISTS banned_username_bot_idx ON banned_usernames FIELDS bot_id",
            "DEFINE INDEX IF NOT EXISTS num_idx_clients ON clients FIELDS num",
            "DEFINE INDEX IF NOT EXISTS num_idx_bots ON bots FIELDS num",
            "DEFINE INDEX IF NOT EXISTS num_idx_reports ON reports FIELDS num",
            "DEFINE INDEX IF NOT EXISTS num_idx_promo_codes ON promo_codes FIELDS num",
        ];
        for stmt in SCHEMA {
            run_checked!(self.db.query(*stmt).await);
        }

        // Owner-configurable defaults, seeded once (never overwrites edits).
        for (key, value) in [("pro_days", "30"), ("pro_price_stars", "100")] {
            let rid = RecordId::new("service_settings", key);
            run_checked!(
                self.db
                    .query("INSERT IGNORE INTO service_settings (id, key, value, updated_at) VALUES ($rid, $k, $v, time::now())")
                    .bind(("rid", rid))
                    .bind(("k", key))
                    .bind(("v", value))
                    .await
            );
        }
        tracing::info!("Embedded database schema verified (tables, indexes, default settings)");
        Ok(())
    }

    /// Allocates the next numeric id for a table and returns it together with
    /// the matching record id. The counter row itself is the source of truth:
    /// `IF value IS NONE` keeps a restart from ever rewinding it to 0.
    async fn next_id(&self, table: &str) -> Result<(i32, RecordId)> {
        let sql = format!(
            "UPSERT counters:{table} SET value = (IF value IS NONE THEN 1 ELSE value + 1 END) RETURN AFTER"
        );
        let mut response = self.db.query(&sql).await?;
        let rows: Vec<CounterRow> = response.take(0)?;
        let value = rows.first().map(|r| r.value).unwrap_or(1);
        let num = i32::try_from(value).map_err(|_| {
            anyhow::anyhow!("id counter for '{table}' overflowed i32 (value {value})")
        })?;
        tracing::debug!(target: "db", op = "next_id", table, num, "allocated id");
        Ok((num, RecordId::new(table, value)))
    }

    /// tg_user_id -> client num, used to emulate the old SQL joins.
    async fn client_map(&self) -> Result<std::collections::HashMap<i32, i64>> {
        let mut response = self.db.query("SELECT num, tg_user_id FROM clients").await?;
        let rows: Vec<ClientLite> = response.take(0)?;
        Ok(rows.into_iter().map(|c| (c.num, c.tg_user_id)).collect())
    }

    /// Attaches client_tg_id to bots fetched without a join.
    async fn attach_client_tg_ids(
        &self,
        mut bots: Vec<BotConfig>,
    ) -> Result<Vec<BotConfig>> {
        let map = self.client_map().await?;
        for bot in &mut bots {
            bot.client_tg_id = map.get(&bot.client_id).copied();
        }
        Ok(bots)
    }

    pub fn new_ban_id() -> String {
        format!(
            "BAN-{}",
            &uuid::Uuid::new_v4().simple().to_string().to_uppercase()[..6]
        )
    }

    // ==================== Clients ====================

    pub async fn get_all_clients(&self) -> Result<Vec<Client>> {
        let mut response = self
            .db
            .query("SELECT * FROM clients WHERE banned = false")
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn get_clients_paginated(&self, offset: i64, limit: i64) -> Result<Vec<Client>> {
        let mut response = self
            .db
            .query("SELECT * FROM clients ORDER BY created_at DESC LIMIT $l START $o")
            .bind(("l", limit))
            .bind(("o", offset))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn count_clients(&self) -> Result<i64> {
        self.count_total("SELECT count() AS total FROM clients GROUP ALL").await
    }

    pub async fn get_client_by_tg_id(&self, tg_user_id: i64) -> Result<Option<Client>> {
        let mut response = self
            .db
            .query("SELECT * FROM clients WHERE tg_user_id = $tg LIMIT 1")
            .bind(("tg", tg_user_id))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn get_client_lang(&self, tg_user_id: i64) -> Result<Locale> {
        let mut response = self
            .db
            .query("SELECT VALUE lang FROM clients WHERE tg_user_id = $tg LIMIT 1")
            .bind(("tg", tg_user_id))
            .await?;
        let lang: Option<String> = response.take(0)?;
        Ok(lang.and_then(|v| Locale::parse(&v)).unwrap_or(Locale::En))
    }

    pub async fn set_client_lang(&self, tg_user_id: i64, lang: Locale) -> Result<()> {
        run_checked!(
            self.db
                .query("UPDATE clients SET lang = $l WHERE tg_user_id = $tg")
                .bind(("l", lang.as_str()))
                .bind(("tg", tg_user_id))
                .await
        );
        tracing::debug!(target: "db", op = "set_client_lang", tg_user_id, "client language updated");
        Ok(())
    }

    /// Sets the interface language, creating the client profile if needed.
    /// Unlike `ensure_client`, this never resets the `banned` flag.
    pub async fn set_client_lang_safe(&self, tg_user_id: i64, lang: Locale) -> Result<()> {
        let (num, rid) = self.reserve_client_slot(tg_user_id).await?;
        run_checked!(self.db.query("INSERT IGNORE INTO clients (id, num, tg_user_id, plan, pro_expires_at, banned, lang, created_at) VALUES ($rid, $n, $tg, 'free', NONE, false, 'en', time::now())")
            .bind(("rid", rid))
            .bind(("n", num))
            .bind(("tg", tg_user_id))
            .await);
        run_checked!(
            self.db
                .query("UPDATE clients SET lang = $l WHERE tg_user_id = $tg")
                .bind(("l", lang.as_str()))
                .bind(("tg", tg_user_id))
                .await
        );
        tracing::debug!(target: "db", op = "set_client_lang_safe", tg_user_id, "client language set (profile ensured)");
        Ok(())
    }

    /// Reserves a unique (num, record id) pair so INSERT IGNORE into clients
    /// can race safely against the tg_user_id unique index.
    async fn reserve_client_slot(&self, tg_user_id: i64) -> Result<(i32, RecordId)> {
        let (num, rid) = self.next_id("clients").await?;
        tracing::trace!(target: "db", op = "reserve_client_slot", tg_user_id, num, "client slot reserved");
        Ok((num, rid))
    }

    pub async fn ensure_client(&self, tg_user_id: i64) -> Result<Client> {
        let (num, rid) = self.reserve_client_slot(tg_user_id).await?;
        run_checked!(self.db.query("INSERT IGNORE INTO clients (id, num, tg_user_id, plan, pro_expires_at, banned, lang, created_at) VALUES ($rid, $n, $tg, 'free', NONE, false, 'en', time::now())")
            .bind(("rid", rid))
            .bind(("n", num))
            .bind(("tg", tg_user_id))
            .await);
        run_checked!(
            self.db
                .query("UPDATE clients SET banned = false WHERE tg_user_id = $tg")
                .bind(("tg", tg_user_id))
                .await
        );
        let mut response = self
            .db
            .query("SELECT * FROM clients WHERE tg_user_id = $tg LIMIT 1")
            .bind(("tg", tg_user_id))
            .await?;
        let client: Option<Client> = response.take(0)?;
        tracing::debug!(target: "db", op = "ensure_client", tg_user_id, num = client.as_ref().map(|c| c.id), "client ensured (banned reset to false)");
        client.context("ensure_client: client row missing after upsert")
    }

    /// Grants PRO for `days`, extending an unexpired subscription instead of
    /// resetting it. Returns the new expiry (None if the client row is missing).
    ///
    /// Note: telling "row missing" from "pro_expires_at = NONE" requires the
    /// full record — the SDK collapses a single NONE result of
    /// `SELECT VALUE x LIMIT 1` into "no rows".
    pub async fn grant_pro_days(
        &self,
        tg_user_id: i64,
        days: i32,
    ) -> Result<Option<DateTime<Utc>>> {
        let mut response = self
            .db
            .query("SELECT * FROM clients WHERE tg_user_id = $tg LIMIT 1")
            .bind(("tg", tg_user_id))
            .await?;
        let client: Option<Client> = response.take(0)?;
        let Some(client) = client else {
            return Ok(None);
        };
        let now = Utc::now();
        let base = match client.pro_expires_at {
            Some(d) if d > now => d,
            _ => now,
        };
        let new_expiry = base + Duration::days(days as i64);
        run_checked!(
            self.db
                .query("UPDATE clients SET plan = 'pro', pro_expires_at = $exp WHERE tg_user_id = $tg")
                .bind(("exp", new_expiry))
                .bind(("tg", tg_user_id))
                .await
        );
        tracing::debug!(target: "db", op = "grant_pro_days", tg_user_id, days, "PRO granted");
        Ok(Some(new_expiry))
    }

    /// Upgrade after a successful payment: duration comes from the owner
    /// setting `pro_days` (default 30).
    pub async fn upgrade_to_pro(&self, tg_user_id: i64) -> Result<Option<DateTime<Utc>>> {
        let days = self.get_pro_days().await?;
        self.grant_pro_days(tg_user_id, days).await
    }

    pub async fn get_stats(&self) -> Result<(i64, i64)> {
        let pro = self
            .count_total("SELECT count() AS total FROM clients WHERE banned = false AND pro_expires_at > time::now() GROUP ALL")
            .await?;
        let free = self
            .count_total("SELECT count() AS total FROM clients WHERE banned = false AND (pro_expires_at IS NONE OR pro_expires_at <= time::now()) GROUP ALL")
            .await?;
        Ok((pro, free))
    }

    /// Toggles pro/free. Returns the resulting plan plus the ids of the bots
    /// deactivated by the Free-plan limit (empty when switching to PRO).
    pub async fn toggle_client_plan(&self, tg_user_id: i64) -> Result<(String, Vec<i32>)> {
        let client = self.get_client_by_tg_id(tg_user_id).await?;
        if let Some(client) = client {
            let is_pro = client.pro_expires_at.map_or(false, |d| d > Utc::now());
            if is_pro {
                let stopped = self.set_client_plan(tg_user_id, "free").await?;
                Ok(("free".to_string(), stopped))
            } else {
                let stopped = self.set_client_plan(tg_user_id, "pro").await?;
                Ok(("pro".to_string(), stopped))
            }
        } else {
            anyhow::bail!("Client not found");
        }
    }

    /// Switches the plan. When downgrading to Free, extra bots beyond the
    /// first are deactivated; the ids of the deactivated bots are returned so
    /// the caller can stop their workers.
    pub async fn set_client_plan(&self, tg_user_id: i64, plan: &str) -> Result<Vec<i32>> {
        if plan == "pro" {
            let days = self.get_pro_days().await?;
            self.grant_pro_days(tg_user_id, days).await?;
            Ok(Vec::new())
        } else {
            run_checked!(
                self.db
                    .query("UPDATE clients SET plan = 'free', pro_expires_at = NONE WHERE tg_user_id = $tg")
                    .bind(("tg", tg_user_id))
                    .await
            );
            let bot_ids: Vec<i32> = match self.client_num_opt(tg_user_id).await? {
                Some(client_num) => {
                    let mut response = self
                        .db
                        .query("SELECT VALUE num FROM bots WHERE client_id = $c AND active = true")
                        .bind(("c", client_num))
                        .await?;
                    response.take(0)?
                }
                None => Vec::new(),
            };
            for bot_id in &bot_ids {
                self.enforce_free_plan_limit(*bot_id, tg_user_id).await?;
            }
            let stopped = self.enforce_free_bot_limit(tg_user_id).await?;
            tracing::debug!(target: "db", op = "set_client_plan", tg_user_id, plan = "free", stopped_bots = stopped.len(), "plan switched");
            Ok(stopped)
        }
    }

    pub async fn ban_client(&self, tg_user_id: i64) -> Result<Vec<i32>> {
        run_checked!(
            self.db
                .query("UPDATE clients SET banned = true WHERE tg_user_id = $tg")
                .bind(("tg", tg_user_id))
                .await
        );
        let ids = match self.client_num_opt(tg_user_id).await? {
            Some(client_num) => {
                let mut response = self
                    .db
                    .query("UPDATE bots SET active = false WHERE client_id = $c AND active = true RETURN AFTER")
                    .bind(("c", client_num))
                    .await?;
                let bots: Vec<BotConfig> = response.take(0)?;
                bots.into_iter().map(|b| b.id).collect()
            }
            None => Vec::new(),
        };
        tracing::debug!(target: "db", op = "ban_client", tg_user_id, stopped_bots = ids.len(), "client banned");
        Ok(ids)
    }

    pub async fn unban_client(&self, tg_user_id: i64) -> Result<Vec<BotConfig>> {
        run_checked!(
            self.db
                .query("UPDATE clients SET banned = false WHERE tg_user_id = $tg")
                .bind(("tg", tg_user_id))
                .await
        );
        let mut bots: Vec<BotConfig> = match self.client_num_opt(tg_user_id).await? {
            Some(client_num) => {
                let mut response = self
                    .db
                    .query("UPDATE bots SET active = true WHERE client_id = $c AND setup_complete = true RETURN AFTER")
                    .bind(("c", client_num))
                    .await?;
                response.take(0)?
            }
            None => Vec::new(),
        };
        for bot in &mut bots {
            bot.client_tg_id = Some(tg_user_id);
        }
        tracing::debug!(target: "db", op = "unban_client", tg_user_id, reactivated_bots = bots.len(), "client unbanned");
        Ok(bots)
    }

    pub async fn get_client_plan_by_bot_id(&self, bot_id: i32) -> Result<String> {
        let mut response = self
            .db
            .query("SELECT VALUE client_id FROM bots WHERE num = $b LIMIT 1")
            .bind(("b", bot_id))
            .await?;
        let client_id: Option<i32> = response.take(0)?;
        let Some(client_id) = client_id else {
            return Ok("free".to_string());
        };
        let mut response = self
            .db
            .query("SELECT * FROM clients WHERE num = $c LIMIT 1")
            .bind(("c", client_id))
            .await?;
        let client: Option<Client> = response.take(0)?;
        let is_pro = client
            .and_then(|c| c.pro_expires_at)
            .map_or(false, |d| d > Utc::now());
        Ok(if is_pro { "pro" } else { "free" }.to_string())
    }

    pub async fn get_all_bots(&self) -> Result<Vec<BotConfig>> {
        let mut response = self
            .db
            .query("SELECT * FROM bots WHERE active = true")
            .await?;
        let bots: Vec<BotConfig> = response.take(0)?;
        self.attach_client_tg_ids(bots).await
    }

    pub async fn get_bots_by_client_tg_id(&self, tg_user_id: i64) -> Result<Vec<BotConfig>> {
        let Some(client_num) = self.client_num_opt(tg_user_id).await? else {
            return Ok(Vec::new());
        };
        let mut response = self
            .db
            .query("SELECT * FROM bots WHERE client_id = $c AND active = true")
            .bind(("c", client_num))
            .await?;
        let mut bots: Vec<BotConfig> = response.take(0)?;
        for bot in &mut bots {
            bot.client_tg_id = Some(tg_user_id);
        }
        Ok(bots)
    }

    pub async fn get_all_bots_by_client_tg_id(&self, tg_user_id: i64) -> Result<Vec<BotConfig>> {
        let Some(client_num) = self.client_num_opt(tg_user_id).await? else {
            return Ok(Vec::new());
        };
        let mut response = self
            .db
            .query("SELECT * FROM bots WHERE client_id = $c ORDER BY created_at DESC")
            .bind(("c", client_num))
            .await?;
        let mut bots: Vec<BotConfig> = response.take(0)?;
        for bot in &mut bots {
            bot.client_tg_id = Some(tg_user_id);
        }
        Ok(bots)
    }

    pub async fn find_active_bot_by_username(&self, username: &str) -> Result<Option<BotConfig>> {
        let username = username.trim_start_matches('@').to_lowercase();
        let mut response = self
            .db
            .query("SELECT * FROM bots WHERE string::lowercase(bot_username) = $u AND active = true LIMIT 1")
            .bind(("u", username))
            .await?;
        let bot: Option<BotConfig> = response.take(0)?;
        Ok(self.attach_client_tg_ids(bot.into_iter().collect()).await?.into_iter().next())
    }

    pub async fn get_bot_by_id(&self, bot_id: i32) -> Result<Option<BotConfig>> {
        let mut response = self
            .db
            .query("SELECT * FROM bots WHERE num = $b LIMIT 1")
            .bind(("b", bot_id))
            .await?;
        let bot: Option<BotConfig> = response.take(0)?;
        Ok(self
            .attach_client_tg_ids(bot.into_iter().collect())
            .await?
            .into_iter()
            .next())
    }

    pub async fn deactivate_bot(&self, bot_id: i32) -> Result<()> {
        run_checked!(
            self.db
                .query("UPDATE bots SET active = false WHERE num = $b")
                .bind(("b", bot_id))
                .await
        );
        tracing::debug!(target: "db", op = "deactivate_bot", bot_id, "bot deactivated");
        Ok(())
    }

    pub async fn add_bot(&self, tg_user_id: i64, token: &str, username: &str) -> Result<BotConfig> {
        // Never log `token` — it is a bot credential.
        tracing::debug!(target: "db", op = "add_bot", tg_user_id, "adding bot (token not logged)");
        let mut response = self
            .db
            .query("SELECT * FROM bots WHERE token = $t LIMIT 1")
            .bind(("t", token))
            .await?;
        let existing: Option<BotConfig> = response.take(0)?;
        if let Some(bot) = existing {
            let owner: Option<i64> = self
                .db
                .query("SELECT VALUE tg_user_id FROM clients WHERE num = $c LIMIT 1")
                .bind(("c", bot.client_id))
                .await?
                .take(0)?;
            if owner != Some(tg_user_id) {
                anyhow::bail!("This token is already linked to another account.");
            }
            let rid = record_id("bots", bot.id);
            run_checked!(self.db.query(
                "UPDATE $rid SET active = true, bot_username = $u, setup_complete = false, channel_id = 0, channel_username = NONE, setup_code = NONE"
            )
            .bind(("rid", rid.clone()))
            .bind(("u", username))
            .await);
            let mut response = self
                .db
                .query("SELECT * FROM $rid")
                .bind(("rid", rid))
                .await?;
            let mut updated: Option<BotConfig> = response.take(0)?;
            updated.as_mut().map(|b| b.client_tg_id = Some(tg_user_id));
            tracing::debug!(target: "db", op = "add_bot", bot_id = bot.id, "existing bot re-activated");
            return updated.context("add_bot: reactivated bot row missing");
        }
        let (num, rid) = self.next_id("bots").await?;
        run_checked!(self.db.query(
            "INSERT INTO bots (id, num, client_id, token, bot_username, channel_id, lang, active, setup_complete, setup_code, channel_username, created_at) VALUES ($rid, $n, $c, $t, $u, 0, 'en', true, false, NONE, NONE, time::now())"
        )
        .bind(("rid", rid.clone()))
        .bind(("n", num))
        .bind(("c", self.client_id_by_tg(tg_user_id).await?))
        .bind(("t", token))
        .bind(("u", username))
        .await);
        let mut response = self.db.query("SELECT * FROM $rid").bind(("rid", rid)).await?;
        let bot: Option<BotConfig> = response.take(0)?;
        tracing::debug!(target: "db", op = "add_bot", bot_id = num, "new bot created");
        bot.context("add_bot: bot row missing after insert")
    }

    async fn client_id_by_tg(&self, tg_user_id: i64) -> Result<i32> {
        self.client_num_opt(tg_user_id)
            .await?
            .with_context(|| "Client profile not found")
    }

    /// Numeric client id, or None when the profile row does not exist yet.
    async fn client_num_opt(&self, tg_user_id: i64) -> Result<Option<i32>> {
        let mut response = self
            .db
            .query("SELECT VALUE num FROM clients WHERE tg_user_id = $tg LIMIT 1")
            .bind(("tg", tg_user_id))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn get_language(&self, bot_id: i32) -> Result<Locale> {
        let mut response = self
            .db
            .query("SELECT VALUE lang FROM bots WHERE num = $b LIMIT 1")
            .bind(("b", bot_id))
            .await?;
        let lang: Option<String> = response.take(0)?;
        Ok(lang.and_then(|v| Locale::parse(&v)).unwrap_or(Locale::En))
    }

    pub async fn set_language(&self, bot_id: i32, lang: Locale) -> Result<()> {
        run_checked!(
            self.db
                .query("UPDATE bots SET lang = $l WHERE num = $b")
                .bind(("l", lang.as_str()))
                .bind(("b", bot_id))
                .await
        );
        tracing::debug!(target: "db", op = "set_language", bot_id, "bot language updated");
        Ok(())
    }

    pub async fn is_setup_complete(&self, bot_id: i32) -> Result<bool> {
        let mut response = self
            .db
            .query("SELECT VALUE setup_complete FROM bots WHERE num = $b LIMIT 1")
            .bind(("b", bot_id))
            .await?;
        Ok(response.take::<Option<bool>>(0)?.unwrap_or(false))
    }

    pub async fn set_setup_code(&self, bot_id: i32, code: &str) -> Result<()> {
        run_checked!(
            self.db
                .query("UPDATE bots SET setup_code = $c WHERE num = $b")
                .bind(("c", code))
                .bind(("b", bot_id))
                .await
        );
        tracing::debug!(target: "db", op = "set_setup_code", bot_id, "setup code stored (value not logged)");
        Ok(())
    }

    pub async fn get_setup_code(&self, bot_id: i32) -> Result<Option<String>> {
        let mut response = self
            .db
            .query("SELECT VALUE setup_code FROM bots WHERE num = $b LIMIT 1")
            .bind(("b", bot_id))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn complete_setup(
        &self,
        bot_id: i32,
        channel_id: i64,
        channel_username: Option<&str>,
    ) -> Result<()> {
        run_checked!(self.db.query(
            "UPDATE bots SET channel_id = $c, channel_username = $cu, setup_complete = true, setup_code = NONE WHERE num = $b"
        )
        .bind(("c", channel_id))
        .bind(("cu", channel_username))
        .bind(("b", bot_id))
        .await);
        tracing::debug!(target: "db", op = "complete_setup", bot_id, channel_id, "bot setup completed");
        Ok(())
    }

    // ==================== Bans ====================

    pub async fn ban_user(
        &self,
        bot_id: i32,
        user_hash: &str,
        reason: &str,
        ban_id: &str,
    ) -> Result<()> {
        // Natural record id: one active ban per (bot, hashed user).
        let rid = RecordId::new("bans", format!("{bot_id}_{user_hash}"));
        run_checked!(self.db.query(
            "UPSERT $rid SET bot_id = $b, user_hash = $h, ban_id = $bid, reason = $r, created_at = time::now(), active = true"
        )
        .bind(("rid", rid))
        .bind(("b", bot_id))
        .bind(("h", user_hash))
        .bind(("bid", ban_id))
        .bind(("r", reason))
        .await);
        tracing::debug!(target: "db", op = "ban_user", bot_id, ban_id, "user banned (hash and reason not logged)");
        Ok(())
    }

    pub async fn is_banned(&self, bot_id: i32, user_hash: &str) -> Result<bool> {
        let mut response = self
            .db
            .query("SELECT VALUE id FROM bans WHERE bot_id = $b AND user_hash = $h AND active = true LIMIT 1")
            .bind(("b", bot_id))
            .bind(("h", user_hash))
            .await?;
        let ids: Vec<RecordId> = response.take(0)?;
        Ok(!ids.is_empty())
    }

    pub async fn pardon_by_ban_id(&self, bot_id: i32, ban_id: &str) -> Result<Option<BanRecord>> {
        let mut response = self
            .db
            .query("UPDATE bans SET active = false WHERE bot_id = $b AND ban_id = $bid AND active = true RETURN ban_id, user_hash, reason, created_at")
            .bind(("b", bot_id))
            .bind(("bid", ban_id))
            .await?;
        let records: Vec<BanRecord> = response.take(0)?;
        tracing::debug!(target: "db", op = "pardon_by_ban_id", bot_id, pardoned = records.len(), "ban pardon attempt");
        Ok(records.into_iter().next())
    }

    pub async fn get_active_ban_records(&self, bot_id: i32) -> Result<Vec<BanRecord>> {
        let mut response = self
            .db
            .query("SELECT ban_id, user_hash, reason, created_at FROM bans WHERE bot_id = $b AND active = true ORDER BY created_at DESC")
            .bind(("b", bot_id))
            .await?;
        Ok(response.take(0)?)
    }

    // ==================== Admins ====================

    pub async fn remove_admin(&self, bot_id: i32, user_id: i64) -> Result<()> {
        run_checked!(
            self.db
                .query("DELETE FROM admins WHERE bot_id = $b AND user_id = $u")
                .bind(("b", bot_id))
                .bind(("u", user_id))
                .await
        );
        tracing::debug!(target: "db", op = "remove_admin", bot_id, user_id, "admin removed");
        Ok(())
    }

    pub async fn get_admins(&self, bot_id: i32) -> Result<Vec<Admin>> {
        let mut response = self
            .db
            .query("SELECT * FROM admins WHERE bot_id = $b ORDER BY num ASC")
            .bind(("b", bot_id))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn count_admins(&self, bot_id: i32) -> Result<i64> {
        self.count_total_with_bind(
            "SELECT count() AS total FROM admins WHERE bot_id = $b GROUP ALL",
            ("b", bot_id),
        )
        .await
    }

    pub async fn is_admin(&self, bot_id: i32, user_id: i64) -> Result<bool> {
        let mut response = self
            .db
            .query("SELECT VALUE id FROM admins WHERE bot_id = $b AND user_id = $u LIMIT 1")
            .bind(("b", bot_id))
            .bind(("u", user_id))
            .await?;
        let ids: Vec<RecordId> = response.take(0)?;
        Ok(!ids.is_empty())
    }

    pub async fn add_admin(
        &self,
        bot_id: i32,
        user_id: i64,
        user_name: &str,
        frozen: bool,
    ) -> Result<()> {
        let (num, rid) = self.next_id("admins").await?;
        run_checked!(self.db.query(
            "INSERT IGNORE INTO admins (id, num, bot_id, user_id, user_name, frozen, created_at) VALUES ($rid, $n, $b, $u, $name, $f, time::now())"
        )
        .bind(("rid", rid))
        .bind(("n", num))
        .bind(("b", bot_id))
        .bind(("u", user_id))
        .bind(("name", user_name))
        .bind(("f", frozen))
        .await);
        tracing::debug!(target: "db", op = "add_admin", bot_id, user_id, frozen, "admin added (name not logged)");
        Ok(())
    }

    pub async fn create_admin_invite(&self, bot_id: i32) -> Result<String> {
        let code = uuid::Uuid::new_v4().simple().to_string()[..8].to_uppercase();
        let rid = RecordId::new("admin_invites", code.clone());
        run_checked!(self.db.query(
            "INSERT INTO admin_invites (id, bot_id, code, used, created_at, expires_at) VALUES ($rid, $b, $c, false, time::now(), time::now() + 24h)"
        )
        .bind(("rid", rid))
        .bind(("b", bot_id))
        .bind(("c", code.as_str()))
        .await);
        tracing::debug!(target: "db", op = "create_admin_invite", bot_id, "invite created (code not logged)");
        Ok(code)
    }

    pub async fn use_admin_invite(&self, bot_id: i32, code: &str) -> Result<bool> {
        let mut response = self
            .db
            .query("SELECT VALUE id FROM admin_invites WHERE bot_id = $b AND code = $c AND used = false AND expires_at > time::now() LIMIT 1")
            .bind(("b", bot_id))
            .bind(("c", code))
            .await?;
        let ids: Vec<RecordId> = response.take(0)?;
        if ids.is_empty() {
            return Ok(false);
        }
        run_checked!(
            self.db
                .query("UPDATE $rid SET used = true")
                .bind(("rid", ids[0].clone()))
                .await
        );
        tracing::debug!(target: "db", op = "use_admin_invite", bot_id, "invite redeemed (code not logged)");
        Ok(true)
    }

    pub async fn revoke_admin_invite(&self, bot_id: i32, code: &str) -> Result<()> {
        run_checked!(
            self.db
                .query("DELETE FROM admin_invites WHERE bot_id = $b AND code = $c")
                .bind(("b", bot_id))
                .bind(("c", code))
                .await
        );
        tracing::debug!(target: "db", op = "revoke_admin_invite", bot_id, "invite revoked (code not logged)");
        Ok(())
    }

    pub async fn set_admin_frozen(&self, bot_id: i32, user_id: i64, frozen: bool) -> Result<()> {
        run_checked!(
            self.db
                .query("UPDATE admins SET frozen = $f WHERE bot_id = $b AND user_id = $u")
                .bind(("f", frozen))
                .bind(("b", bot_id))
                .bind(("u", user_id))
                .await
        );
        tracing::debug!(target: "db", op = "set_admin_frozen", bot_id, user_id, frozen, "admin freeze toggled");
        Ok(())
    }

    pub async fn get_admin_status(&self, bot_id: i32, user_id: i64) -> Result<Option<bool>> {
        let mut response = self
            .db
            .query("SELECT VALUE frozen FROM admins WHERE bot_id = $b AND user_id = $u LIMIT 1")
            .bind(("b", bot_id))
            .bind(("u", user_id))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn count_banned_clients(&self) -> Result<i64> {
        self.count_total("SELECT count() AS total FROM clients WHERE banned = true GROUP ALL")
            .await
    }

    pub async fn get_banned_clients_paginated(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<Client>> {
        let mut response = self
            .db
            .query("SELECT * FROM clients WHERE banned = true ORDER BY created_at DESC LIMIT $l START $o")
            .bind(("l", limit))
            .bind(("o", offset))
            .await?;
        Ok(response.take(0)?)
    }

    /// Number of active bots owned by the client (used for the Free-plan limit).
    pub async fn count_active_bots_by_client(&self, tg_user_id: i64) -> Result<i64> {
        let Some(client_num) = self.client_num_opt(tg_user_id).await? else {
            return Ok(0);
        };
        let mut response = self
            .db
            .query("SELECT count() AS total FROM bots WHERE client_id = $c AND active = true GROUP ALL")
            .bind(("c", client_num))
            .await?;
        let rows: Vec<CountRow> = response.take(0)?;
        Ok(rows.first().map(|r| r.total).unwrap_or(0))
    }

    /// Looks up a bot row by token regardless of the active flag.
    pub async fn find_bot_by_token(&self, token: &str) -> Result<Option<BotConfig>> {
        let mut response = self
            .db
            .query("SELECT * FROM bots WHERE token = $t LIMIT 1")
            .bind(("t", token))
            .await?;
        let bot: Option<BotConfig> = response.take(0)?;
        Ok(self
            .attach_client_tg_ids(bot.into_iter().collect())
            .await?
            .into_iter()
            .next())
    }

    /// Free-plan bot limit: a free client may keep only ONE active bot.
    /// Deactivates every active bot beyond the oldest one and returns the
    /// deactivated ids. PRO clients are left untouched.
    pub async fn enforce_free_bot_limit(&self, tg_user_id: i64) -> Result<Vec<i32>> {
        let client = self.get_client_by_tg_id(tg_user_id).await?;
        let is_pro = client
            .map(|c| c.pro_expires_at.map_or(false, |d| d > Utc::now()))
            .unwrap_or(false);
        if is_pro {
            return Ok(Vec::new());
        }
        // Missing profile means no bots can exist for this tg id yet.
        let Some(client_num) = self.client_num_opt(tg_user_id).await? else {
            return Ok(Vec::new());
        };
        let mut response = self
            .db
            .query("SELECT VALUE num FROM bots WHERE client_id = $c AND active = true ORDER BY num ASC")
            .bind(("c", client_num))
            .await?;
        let active: Vec<i32> = response.take(0)?;
        let Some(keep) = active.first().copied() else {
            return Ok(Vec::new());
        };
        let stopped = active[1..].to_vec();
        let stopped_count = stopped.len();
        for bot_id in &stopped {
            run_checked!(
                self.db
                    .query("UPDATE bots SET active = false WHERE num = $b")
                    .bind(("b", *bot_id))
                    .await
            );
        }
        tracing::debug!(target: "db", op = "enforce_free_bot_limit", tg_user_id, kept_bot = keep, stopped_bots = stopped_count, "free-plan bot limit enforced");
        Ok(stopped)
    }

    pub async fn count_active_admins(&self, bot_id: i32, owner_id: i64) -> Result<i64> {
        let mut response = self
            .db
            .query("SELECT count() AS total FROM admins WHERE bot_id = $b AND frozen = false AND user_id != $owner GROUP ALL")
            .bind(("b", bot_id))
            .bind(("owner", owner_id))
            .await?;
        let rows: Vec<CountRow> = response.take(0)?;
        Ok(rows.first().map(|r| r.total).unwrap_or(0))
    }

    pub async fn check_plan_limits(&self, bot_id: i32, owner_id: i64) -> Result<()> {
        let plan = self.get_client_plan_by_bot_id(bot_id).await?;
        if plan == "free" {
            let active_count = self.count_active_admins(bot_id, owner_id).await?;
            if active_count > FREE_ACTIVE_MODERATORS {
                self.enforce_free_plan_limit(bot_id, owner_id).await?;
            }
        }
        Ok(())
    }

    pub async fn enforce_free_plan_limit(&self, bot_id: i32, owner_id: i64) -> Result<()> {
        let mut response = self
            .db
            .query("SELECT VALUE num FROM admins WHERE bot_id = $b AND user_id != $owner ORDER BY num ASC")
            .bind(("b", bot_id))
            .bind(("owner", owner_id))
            .await?;
        let active: Vec<i32> = response.take(0)?;
        let keep = FREE_ACTIVE_MODERATORS;
        let frozen = if active.len() > keep as usize {
            active[keep as usize..].to_vec()
        } else {
            Vec::new()
        };
        for num in &frozen {
            run_checked!(
                self.db
                    .query("UPDATE admins SET frozen = true WHERE num = $n")
                    .bind(("n", *num))
                    .await
            );
        }
        tracing::debug!(target: "db", op = "enforce_free_plan_limit", bot_id, frozen_admins = frozen.len(), "free-plan moderator limit enforced");
        Ok(())
    }

    // ==================== Reports ====================

    pub async fn create_report(
        &self,
        bot_id: i32,
        channel_msg_id: i32,
        reporter_hash: &str,
        reason: &str,
    ) -> Result<()> {
        let (num, rid) = self.next_id("reports").await?;
        run_checked!(self.db.query(
            "INSERT INTO reports (id, num, bot_id, channel_msg_id, reporter_hash, reason, created_at, status) VALUES ($rid, $n, $b, $m, $h, $r, time::now(), 'pending')"
        )
        .bind(("rid", rid))
        .bind(("n", num))
        .bind(("b", bot_id))
        .bind(("m", channel_msg_id))
        .bind(("h", reporter_hash))
        .bind(("r", reason))
        .await);
        tracing::debug!(target: "db", op = "create_report", bot_id, report_id = num, channel_msg_id, "report created (hash and reason not logged)");
        Ok(())
    }

    pub async fn get_pending_reports(&self, bot_id: i32) -> Result<Vec<Report>> {
        let mut response = self
            .db
            .query("SELECT * FROM reports WHERE bot_id = $b AND status = 'pending' ORDER BY created_at ASC")
            .bind(("b", bot_id))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn get_report_by_id(&self, bot_id: i32, report_id: i32) -> Result<Option<Report>> {
        let mut response = self
            .db
            .query("SELECT * FROM reports WHERE num = $r AND bot_id = $b AND status = 'pending' LIMIT 1")
            .bind(("r", report_id))
            .bind(("b", bot_id))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn dismiss_report(&self, bot_id: i32, report_id: i32) -> Result<()> {
        run_checked!(
            self.db
                .query("UPDATE reports SET status = 'dismissed' WHERE num = $r AND bot_id = $b")
                .bind(("r", report_id))
                .bind(("b", bot_id))
                .await
        );
        tracing::debug!(target: "db", op = "dismiss_report", bot_id, report_id, "report dismissed");
        Ok(())
    }

    pub async fn resolve_report(&self, bot_id: i32, report_id: i32) -> Result<()> {
        run_checked!(
            self.db
                .query("UPDATE reports SET status = 'resolved' WHERE num = $r AND bot_id = $b")
                .bind(("r", report_id))
                .bind(("b", bot_id))
                .await
        );
        tracing::debug!(target: "db", op = "resolve_report", bot_id, report_id, "report resolved");
        Ok(())
    }

    pub async fn count_pending_reports(&self, bot_id: i32) -> Result<i64> {
        self.count_total_with_bind(
            "SELECT count() AS total FROM reports WHERE bot_id = $b AND status = 'pending' GROUP ALL",
            ("b", bot_id),
        )
        .await
    }

    // ==================== Audit log ====================

    pub async fn log_action(
        &self,
        bot_id: i32,
        admin_id: i64,
        admin_name: &str,
        action: &str,
        target: &str,
    ) -> Result<()> {
        let (num, rid) = self.next_id("audit_logs").await?;
        run_checked!(self.db.query(
            "INSERT INTO audit_logs (id, num, bot_id, admin_id, admin_name, action, target, created_at) VALUES ($rid, $n, $b, $a, $name, $act, $tgt, time::now())"
        )
        .bind(("rid", rid))
        .bind(("n", num))
        .bind(("b", bot_id))
        .bind(("a", admin_id))
        .bind(("name", admin_name))
        .bind(("act", action))
        .bind(("tgt", target))
        .await);
        tracing::debug!(target: "db", op = "log_action", bot_id, admin_id, "audit action stored (action text not logged)");
        Ok(())
    }

    pub async fn get_audit_logs(&self, bot_id: i32, limit: i64) -> Result<Vec<AuditLog>> {
        let mut response = self
            .db
            .query("SELECT * FROM audit_logs WHERE bot_id = $b ORDER BY created_at DESC LIMIT $l")
            .bind(("b", bot_id))
            .bind(("l", limit))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn get_clients_with_bots(&self) -> Result<Vec<Client>> {
        let mut response = self
            .db
            .query("SELECT VALUE client_id FROM bots WHERE active = true")
            .await?;
        let client_ids: Vec<i32> = response.take(0)?;
        let ids: std::collections::HashSet<i32> = client_ids.into_iter().collect();
        let clients = self.get_all_clients().await?;
        Ok(clients.into_iter().filter(|c| ids.contains(&c.id)).collect())
    }

    pub async fn get_all_bots_with_clients(&self) -> Result<Vec<BotConfig>> {
        let mut response = self.db.query("SELECT * FROM bots").await?;
        let bots: Vec<BotConfig> = response.take(0)?;
        self.attach_client_tg_ids(bots).await
    }

    // ==================== Banned usernames ====================

    pub async fn add_banned_username(&self, bot_id: i32, username: &str) -> Result<()> {
        let lower = username.to_lowercase();
        let (num, rid) = self.next_id("banned_usernames").await?;
        run_checked!(self.db.query(
            "INSERT IGNORE INTO banned_usernames (id, num, bot_id, username) VALUES ($rid, $n, $b, $u)"
        )
        .bind(("rid", rid))
        .bind(("n", num))
        .bind(("b", bot_id))
        .bind(("u", lower.as_str()))
        .await);
        tracing::debug!(target: "db", op = "add_banned_username", bot_id, "username ban rule added (value not logged)");
        Ok(())
    }

    pub async fn remove_banned_username(&self, bot_id: i32, username: &str) -> Result<bool> {
        let lower = username.to_lowercase();
        let mut response = self
            .db
            .query("DELETE FROM banned_usernames WHERE bot_id = $b AND username = $u RETURN num")
            .bind(("b", bot_id))
            .bind(("u", lower.as_str()))
            .await?;
        let removed: Vec<Value> = response.take(0)?;
        let removed_any = !removed.is_empty();
        tracing::debug!(target: "db", op = "remove_banned_username", bot_id, removed_any, "username ban rule removal");
        Ok(removed_any)
    }

    pub async fn get_banned_usernames(&self, bot_id: i32) -> Result<Vec<String>> {
        let mut response = self
            .db
            .query("SELECT VALUE username FROM banned_usernames WHERE bot_id = $b")
            .bind(("b", bot_id))
            .await?;
        Ok(response.take(0)?)
    }

    // ==================== Notification settings ====================

    /// Returns (proposals_enabled, reports_enabled). Defaults to (true, true)
    /// for users who never changed their notification settings.
    pub async fn get_notification_settings(
        &self,
        bot_id: i32,
        user_id: i64,
    ) -> Result<(bool, bool)> {
        let mut response = self
            .db
            .query("SELECT proposals_enabled, reports_enabled FROM notification_settings WHERE bot_id = $b AND user_id = $u LIMIT 1")
            .bind(("b", bot_id))
            .bind(("u", user_id))
            .await?;
        let row: Option<NotificationRow> = response.take(0)?;
        Ok(row.map_or((true, true), |r| {
            (r.proposals_enabled.unwrap_or(true), r.reports_enabled.unwrap_or(true))
        }))
    }

    pub async fn set_proposals_notifications(
        &self,
        bot_id: i32,
        user_id: i64,
        enabled: bool,
    ) -> Result<()> {
        let rid = RecordId::new("notification_settings", format!("{bot_id}_{user_id}"));
        run_checked!(self.db.query(
            "UPSERT $rid SET bot_id = $b, user_id = $u, proposals_enabled = $e"
        )
        .bind(("rid", rid))
        .bind(("b", bot_id))
        .bind(("u", user_id))
        .bind(("e", enabled))
        .await);
        tracing::debug!(target: "db", op = "set_proposals_notifications", bot_id, user_id, enabled, "proposal notifications toggled");
        Ok(())
    }

    pub async fn set_reports_notifications(
        &self,
        bot_id: i32,
        user_id: i64,
        enabled: bool,
    ) -> Result<()> {
        let rid = RecordId::new("notification_settings", format!("{bot_id}_{user_id}"));
        run_checked!(self.db.query(
            "UPSERT $rid SET bot_id = $b, user_id = $u, reports_enabled = $e"
        )
        .bind(("rid", rid))
        .bind(("b", bot_id))
        .bind(("u", user_id))
        .bind(("e", enabled))
        .await);
        tracing::debug!(target: "db", op = "set_reports_notifications", bot_id, user_id, enabled, "report notifications toggled");
        Ok(())
    }

    // ==================== Service settings (owner-configurable) ====================

    pub async fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let rid = RecordId::new("service_settings", key);
        let mut response = self
            .db
            .query("SELECT VALUE value FROM $rid")
            .bind(("rid", rid))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let rid = RecordId::new("service_settings", key);
        run_checked!(self.db.query(
            "UPSERT $rid SET key = $k, value = $v, updated_at = time::now()"
        )
        .bind(("rid", rid))
        .bind(("k", key))
        .bind(("v", value))
        .await);
        tracing::debug!(target: "db", op = "set_setting", setting = key, "service setting updated (value not logged)");
        Ok(())
    }

    /// PRO subscription duration in days (owner setting, default 30).
    pub async fn get_pro_days(&self) -> Result<i32> {
        let v = self.get_setting("pro_days").await?;
        Ok(v
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(30)
            .clamp(1, 365))
    }

    /// PRO price in Telegram Stars (owner setting, default 100).
    pub async fn get_pro_price(&self) -> Result<i64> {
        let v = self.get_setting("pro_price_stars").await?;
        Ok(v
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(100)
            .clamp(1, 250_000))
    }

    // ==================== Promo codes ====================

    pub async fn create_promo_code(
        &self,
        kind: &str,
        param: i32,
        max_uses: i32,
        created_by: i64,
    ) -> Result<PromoCode> {
        let code = loop {
            let candidate = format!(
                "PROMO-{}",
                &uuid::Uuid::new_v4().simple().to_string().to_uppercase()[..8]
            );
            let mut response = self
                .db
                .query("SELECT VALUE id FROM promo_codes WHERE code = $c LIMIT 1")
                .bind(("c", candidate.as_str()))
                .await?;
            let ids: Vec<RecordId> = response.take(0)?;
            if ids.is_empty() {
                break candidate;
            }
        };
        let (num, rid) = self.next_id("promo_codes").await?;
        run_checked!(self.db.query(
            "INSERT INTO promo_codes (id, num, code, kind, param, max_uses, used_count, created_by, created_at, active) VALUES ($rid, $n, $c, $k, $p, $m, 0, $by, time::now(), true)"
        )
        .bind(("rid", rid))
        .bind(("n", num))
        .bind(("c", code.as_str()))
        .bind(("k", kind))
        .bind(("p", param))
        .bind(("m", max_uses))
        .bind(("by", created_by))
        .await);
        let promo = self
            .get_promo_by_id(num)
            .await?
            .context("create_promo_code: promo row missing after insert")?;
        tracing::debug!(target: "db", op = "create_promo_code", promo_id = num, kind, max_uses, "promo code created (code not logged)");
        Ok(promo)
    }

    pub async fn count_promo_codes(&self) -> Result<i64> {
        self.count_total("SELECT count() AS total FROM promo_codes GROUP ALL")
            .await
    }

    pub async fn count_active_promos(&self) -> Result<i64> {
        self.count_total("SELECT count() AS total FROM promo_codes WHERE active = true GROUP ALL")
            .await
    }

    pub async fn get_promo_codes_paginated(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<PromoCode>> {
        let mut response = self
            .db
            .query("SELECT * FROM promo_codes ORDER BY created_at DESC LIMIT $l START $o")
            .bind(("l", limit))
            .bind(("o", offset))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn get_promo_by_id(&self, promo_id: i32) -> Result<Option<PromoCode>> {
        let mut response = self
            .db
            .query("SELECT * FROM promo_codes WHERE num = $p LIMIT 1")
            .bind(("p", promo_id))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn set_promo_active(&self, promo_id: i32, active: bool) -> Result<()> {
        run_checked!(
            self.db
                .query("UPDATE promo_codes SET active = $a WHERE num = $p")
                .bind(("a", active))
                .bind(("p", promo_id))
                .await
        );
        tracing::debug!(target: "db", op = "set_promo_active", promo_id, active, "promo activity toggled");
        Ok(())
    }

    pub async fn delete_promo_code(&self, promo_id: i32) -> Result<()> {
        run_checked!(
            self.db
                .query("DELETE FROM promo_codes WHERE num = $p")
                .bind(("p", promo_id))
                .await
        );
        tracing::debug!(target: "db", op = "delete_promo_code", promo_id, "promo code deleted");
        Ok(())
    }

    /// Validates and applies a promo code for a client, all in one transaction.
    /// For `free_pro` codes grants PRO for `param` days; for `discount` codes
    /// stores a pending discount applied at the next PRO purchase.
    pub async fn redeem_promo_code(
        &self,
        tg_user_id: i64,
        code_str: &str,
    ) -> Result<RedeemedPromoInfo> {
        // Accept both "PROMO-AB12CD34" and the bare "AB12CD34" suffix.
        let raw = code_str.trim().to_uppercase();
        let normalized = if raw.starts_with("PROMO-") {
            raw
        } else {
            format!("PROMO-{}", raw)
        };
        let mut response = self
            .db
            .query("SELECT * FROM promo_codes WHERE code = $c LIMIT 1")
            .bind(("c", normalized.as_str()))
            .await?;
        let promo: Option<PromoCode> = response.take(0)?;
        let promo = promo.ok_or_else(|| anyhow::anyhow!("Promo code not found. Double-check the spelling."))?;
        if !promo.active {
            anyhow::bail!("This promo code has been deactivated.");
        }
        if promo.max_uses > 0 && promo.used_count >= promo.max_uses {
            anyhow::bail!("This promo code has reached its activation limit.");
        }
        let mut response = self
            .db
            .query("SELECT VALUE id FROM promo_redemptions WHERE promo_id = $p AND client_tg_id = $tg LIMIT 1")
            .bind(("p", promo.id))
            .bind(("tg", tg_user_id))
            .await?;
        let already: Vec<RecordId> = response.take(0)?;
        if !already.is_empty() {
            anyhow::bail!("You have already redeemed this promo code.");
        }

        // The transaction auto-rolls back if dropped without commit.
        let tx = self.db.clone().begin().await.context("Failed to start transaction")?;
        let mut response = tx
            .query("UPDATE promo_codes SET used_count += 1 WHERE num = $p AND active = true AND (max_uses = 0 OR used_count < max_uses) RETURN AFTER")
            .bind(("p", promo.id))
            .await?;
        let updated: Vec<PromoCode> = response.take(0)?;
        if updated.is_empty() {
            anyhow::bail!("This promo code is no longer available.");
        }
        let mut response = tx
            .query("INSERT IGNORE INTO promo_redemptions (promo_id, client_tg_id, created_at) VALUES ($p, $tg, time::now())")
            .bind(("p", promo.id))
            .bind(("tg", tg_user_id))
            .await?;
        let inserted: Vec<Value> = response.take(0)?;
        if inserted.is_empty() {
            anyhow::bail!("You have already redeemed this promo code.");
        }

        let mut new_until: Option<DateTime<Utc>> = None;
        if promo.kind == "free_pro" {
            // Full record: tells a missing profile from `pro_expires_at = NONE`.
            let mut response = tx
                .query("SELECT * FROM clients WHERE tg_user_id = $tg LIMIT 1")
                .bind(("tg", tg_user_id))
                .await?;
            let client: Option<Client> = response.take(0)?;
            if client.is_none() {
                anyhow::bail!("Profile not found. Press /start and try again.");
            }
            let now = Utc::now();
            let base = match client.unwrap().pro_expires_at {
                Some(d) if d > now => d,
                _ => now,
            };
            let expiry = base + Duration::days(promo.param as i64);
            // The row is known to exist (checked above), so the update lands
            // and the new expiry is exactly what we computed.
            run_checked!(tx.query(
                "UPDATE clients SET plan = 'pro', pro_expires_at = $exp WHERE tg_user_id = $tg"
            )
            .bind(("exp", expiry))
            .bind(("tg", tg_user_id))
            .await);
            new_until = Some(expiry);
        } else if promo.kind == "discount" {
            let rid = RecordId::new("client_discounts", tg_user_id.to_string());
            run_checked!(tx.query(
                "UPSERT $rid SET client_tg_id = $tg, discount_percent = $p, promo_id = $pid, created_at = time::now()"
            )
            .bind(("rid", rid))
            .bind(("tg", tg_user_id))
            .bind(("p", promo.param))
            .bind(("pid", promo.id))
            .await);
        } else {
            anyhow::bail!("Unknown promo code kind.");
        }
        tx.commit().await?;

        tracing::debug!(target: "db", op = "redeem_promo_code", tg_user_id, promo_id = promo.id, kind = %promo.kind, "promo code redeemed (code not logged)");
        Ok(RedeemedPromoInfo {
            kind: promo.kind.clone(),
            param: promo.param,
            new_pro_until: new_until,
        })
    }

    // ==================== Pending discounts ====================

    pub async fn get_pending_discount(&self, tg_user_id: i64) -> Result<Option<PendingDiscount>> {
        let mut response = self
            .db
            .query("SELECT discount_percent, promo_id FROM client_discounts WHERE client_tg_id = $tg LIMIT 1")
            .bind(("tg", tg_user_id))
            .await?;
        Ok(response.take(0)?)
    }

    pub async fn clear_pending_discount(&self, tg_user_id: i64) -> Result<()> {
        run_checked!(
            self.db
                .query("DELETE FROM client_discounts WHERE client_tg_id = $tg")
                .bind(("tg", tg_user_id))
                .await
        );
        tracing::debug!(target: "db", op = "clear_pending_discount", tg_user_id, "pending discount cleared");
        Ok(())
    }

    // ==================== Migration helpers ====================
    // Restoring records from an external source (e.g. the old PostgreSQL
    // database). Idempotent: re-running updates records instead of duplicating.

    /// Restores a client with its full state. `created_at = None` means "use
    /// the current time".
    pub async fn restore_client(
        &self,
        tg_user_id: i64,
        plan: &str,
        pro_expires_at: Option<DateTime<Utc>>,
        banned: bool,
        lang: &str,
        created_at: Option<DateTime<Utc>>,
    ) -> Result<Client> {
        let (num, rid) = self.reserve_client_slot(tg_user_id).await?;
        let created_at = created_at.unwrap_or_else(Utc::now);
        run_checked!(self.db.query(
            "INSERT IGNORE INTO clients (id, num, tg_user_id, plan, pro_expires_at, banned, lang, created_at) VALUES ($rid, $n, $tg, 'free', NONE, false, $lang, $created)"
        )
        .bind(("rid", rid))
        .bind(("n", num))
        .bind(("tg", tg_user_id))
        .bind(("lang", lang))
        .bind(("created", created_at))
        .await);
        run_checked!(self.db.query(
            "UPDATE clients SET plan = $plan, pro_expires_at = $exp, banned = $banned, lang = $lang, created_at = $created WHERE tg_user_id = $tg"
        )
        .bind(("plan", plan))
        .bind(("exp", pro_expires_at))
        .bind(("banned", banned))
        .bind(("lang", lang))
        .bind(("created", created_at))
        .bind(("tg", tg_user_id))
        .await);
        let mut response = self
            .db
            .query("SELECT * FROM clients WHERE tg_user_id = $tg LIMIT 1")
            .bind(("tg", tg_user_id))
            .await?;
        let client: Option<Client> = response.take(0)?;
        tracing::debug!(target: "db", op = "restore_client", tg_user_id, plan, banned, "client state restored");
        client.context("restore_client: client row missing after upsert")
    }

    /// Restores a worker bot with its settings (the token stays the same).
    /// If a bot with this token already exists, its state is updated.
    #[allow(clippy::too_many_arguments)]
    pub async fn restore_bot(
        &self,
        client_num: i32,
        token: &str,
        bot_username: &str,
        channel_id: i64,
        lang: &str,
        active: bool,
        setup_complete: bool,
        setup_code: Option<&str>,
        channel_username: Option<&str>,
    ) -> Result<BotConfig> {
        let mut response = self
            .db
            .query("SELECT * FROM bots WHERE token = $t LIMIT 1")
            .bind(("t", token))
            .await?;
        let existing: Option<BotConfig> = response.take(0)?;
        let (num, rid) = match existing {
            Some(bot) => (bot.id, record_id("bots", bot.id)),
            None => self.next_id("bots").await?,
        };
        run_checked!(self.db.query(
            "UPSERT $rid SET num = $n, client_id = $c, token = $t, bot_username = $u, channel_id = $ch, lang = $lang, active = $active, setup_complete = $setup, setup_code = $code, channel_username = $cu, created_at = time::now()"
        )
        .bind(("rid", rid.clone()))
        .bind(("n", num))
        .bind(("c", client_num))
        .bind(("t", token))
        .bind(("u", bot_username))
        .bind(("ch", channel_id))
        .bind(("lang", lang))
        .bind(("active", active))
        .bind(("setup", setup_complete))
        .bind(("code", setup_code))
        .bind(("cu", channel_username))
        .await);
        let mut response = self
            .db
            .query("SELECT * FROM $rid")
            .bind(("rid", rid))
            .await?;
        let mut bot: Option<BotConfig> = response.take(0)?;
        bot.as_mut().map(|b| {
            b.client_tg_id = None; // filled in by the regular client-joined selects
        });
        tracing::debug!(target: "db", op = "restore_bot", bot_id = num, active, setup_complete, "bot restored (token not logged)");
        bot.context("restore_bot: bot row missing after upsert")
    }

    /// Restores a ban with its original date and status.
    pub async fn restore_ban(
        &self,
        bot_id: i32,
        user_hash: &str,
        ban_id: &str,
        reason: &str,
        created_at: DateTime<Utc>,
        active: bool,
    ) -> Result<()> {
        let rid = RecordId::new("bans", format!("{bot_id}_{user_hash}"));
        run_checked!(self.db.query(
            "UPSERT $rid SET bot_id = $b, user_hash = $h, ban_id = $bid, reason = $r, created_at = $created, active = $active"
        )
        .bind(("rid", rid))
        .bind(("b", bot_id))
        .bind(("h", user_hash))
        .bind(("bid", ban_id))
        .bind(("r", reason))
        .bind(("created", created_at))
        .bind(("active", active))
        .await);
        tracing::debug!(target: "db", op = "restore_ban", bot_id, ban_id, active, "ban restored (hash and reason not logged)");
        Ok(())
    }

    /// Restores a promo code with its original code and activation counter.
    #[allow(clippy::too_many_arguments)]
    pub async fn restore_promo_code(
        &self,
        code: &str,
        kind: &str,
        param: i32,
        max_uses: i32,
        used_count: i32,
        created_by: i64,
        created_at: DateTime<Utc>,
        active: bool,
    ) -> Result<PromoCode> {
        let mut response = self
            .db
            .query("SELECT * FROM promo_codes WHERE code = $c LIMIT 1")
            .bind(("c", code))
            .await?;
        let existing: Option<PromoCode> = response.take(0)?;
        let (num, rid) = match existing {
            Some(promo) => (promo.id, record_id("promo_codes", promo.id)),
            None => self.next_id("promo_codes").await?,
        };
        run_checked!(self.db.query(
            "UPSERT $rid SET num = $n, code = $c, kind = $k, param = $p, max_uses = $m, used_count = $used, created_by = $by, created_at = $created, active = $active"
        )
        .bind(("rid", rid))
        .bind(("n", num))
        .bind(("c", code))
        .bind(("k", kind))
        .bind(("p", param))
        .bind(("m", max_uses))
        .bind(("used", used_count))
        .bind(("by", created_by))
        .bind(("created", created_at))
        .bind(("active", active))
        .await);
        let promo = self
            .get_promo_by_id(num)
            .await?
            .context("restore_promo_code: promo row missing after upsert")?;
        tracing::debug!(target: "db", op = "restore_promo_code", promo_id = num, kind, used_count, "promo restored (code not logged)");
        Ok(promo)
    }

    /// Restores a promo code redemption fact for a client.
    pub async fn restore_promo_redemption(
        &self,
        promo_num: i32,
        client_tg_id: i64,
        used_at: DateTime<Utc>,
    ) -> Result<()> {
        run_checked!(self.db.query(
            "INSERT IGNORE INTO promo_redemptions (promo_id, client_tg_id, created_at) VALUES ($p, $tg, $used)"
        )
        .bind(("p", promo_num))
        .bind(("tg", client_tg_id))
        .bind(("used", used_at))
        .await);
        tracing::debug!(target: "db", op = "restore_promo_redemption", promo_id = promo_num, tg_user_id = client_tg_id, "redemption restored");
        Ok(())
    }

    /// Restores a client's pending discount.
    pub async fn restore_pending_discount(
        &self,
        client_tg_id: i64,
        discount_percent: i32,
        promo_id: Option<i32>,
    ) -> Result<()> {
        let rid = RecordId::new("client_discounts", client_tg_id.to_string());
        run_checked!(self.db.query(
            "UPSERT $rid SET client_tg_id = $tg, discount_percent = $p, promo_id = $pid, created_at = time::now()"
        )
        .bind(("rid", rid))
        .bind(("tg", client_tg_id))
        .bind(("p", discount_percent))
        .bind(("pid", promo_id))
        .await);
        tracing::debug!(target: "db", op = "restore_pending_discount", tg_user_id = client_tg_id, discount_percent, "pending discount restored");
        Ok(())
    }

    // ==================== Helpers ====================

    /// `SELECT count() AS total … GROUP ALL` -> i64 (0 when nothing matched).
    async fn count_total(&self, sql: &str) -> Result<i64> {
        let mut response = self.db.query(sql).await?;
        let rows: Vec<CountRow> = response.take(0)?;
        Ok(rows.first().map(|r| r.total).unwrap_or(0))
    }

    async fn count_total_with_bind(
        &self,
        sql: &str,
        bind: (&str, impl SurrealValue + Clone),
    ) -> Result<i64> {
        let mut response = self.db.query(sql).bind(bind).await?;
        let rows: Vec<CountRow> = response.take(0)?;
        Ok(rows.first().map(|r| r.total).unwrap_or(0))
    }
}

// The free-plan constant is read by handlers through this module; keep it
// referenced so the compiler never warns even if handlers move around.
#[allow(dead_code)]
const _FREE_ACTIVE_BOTS: i64 = FREE_ACTIVE_BOTS;
