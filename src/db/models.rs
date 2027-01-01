use chrono::{DateTime, Utc};
use surrealdb::types::{RecordId, SurrealValue};

/// Numeric primary keys live in the record field `num`; the SurrealDB record id
/// itself (`clients:7`, `bots:12`, …) mirrors it as its numeric key. The
/// `#[surreal(rename = "num")]` keeps the public struct shape identical to the
/// previous PostgreSQL models, so handlers stay untouched.

#[derive(Debug, Clone, SurrealValue)]
pub struct Client {
    #[surreal(rename = "num")]
    pub id: i32,
    pub tg_user_id: i64,
    pub plan: String,
    pub pro_expires_at: Option<DateTime<Utc>>,
    pub banned: bool,
    pub lang: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, SurrealValue)]
pub struct BotConfig {
    #[surreal(rename = "num")]
    pub id: i32,
    pub client_id: i32,
    pub token: String,
    pub bot_username: String,
    pub channel_id: i64,
    pub lang: String,
    pub active: bool,
    pub setup_complete: bool,
    pub setup_code: Option<String>,
    pub channel_username: Option<String>,
    pub client_tg_id: Option<i64>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct ProposalMessage {
    pub id: u64,
    pub sender_id: i64,
    pub message_text: String,
    pub media_type: String,
    pub media_file_id: String,
    pub media_group_id: Option<String>,
    pub proposal_group_id: String,
    pub parent_message_id: Option<i64>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct IncomingProposal {
    pub chat_id: i64,
    pub telegram_message_id: i32,
    pub sender_id: i64,
    pub message_text: String,
    pub media_type: String,
    pub media_file_id: String,
    pub media_group_id: Option<String>,
    pub proposal_group_id: String,
    pub parent_message_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct Proposal {
    pub group_id: String,
    pub messages: Vec<ProposalMessage>,
}

impl Proposal {
    pub fn first(&self) -> &ProposalMessage {
        &self.messages[0]
    }
}

#[derive(Debug, Clone, SurrealValue)]
pub struct Admin {
    #[surreal(rename = "num")]
    pub id: i32,
    pub bot_id: i32,
    pub user_id: i64,
    pub user_name: String,
    pub frozen: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, SurrealValue)]
pub struct BanRecord {
    pub ban_id: String,
    pub user_hash: String,
    pub reason: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, SurrealValue)]
pub struct Report {
    #[surreal(rename = "num")]
    pub id: i32,
    pub bot_id: i32,
    pub channel_msg_id: i32,
    pub reporter_hash: String,
    pub reason: String,
    pub created_at: DateTime<Utc>,
    pub status: String,
}

#[derive(Debug, Clone, SurrealValue)]
pub struct AuditLog {
    #[surreal(rename = "num")]
    pub id: i32,
    pub bot_id: i32,
    pub admin_id: i64,
    pub admin_name: String,
    pub action: String,
    pub target: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, SurrealValue)]
pub struct BannedUsername {
    #[surreal(rename = "num")]
    pub id: i32,
    pub bot_id: i32,
    pub username: String,
}

#[derive(Debug, Clone, SurrealValue)]
pub struct PromoCode {
    #[surreal(rename = "num")]
    pub id: i32,
    pub code: String,
    pub kind: String,     // 'free_pro' | 'discount'
    pub param: i32,       // days for free_pro, percent for discount
    pub max_uses: i32,    // 0 = unlimited
    pub used_count: i32,
    pub created_by: i64,
    pub created_at: DateTime<Utc>,
    pub active: bool,
}

impl PromoCode {
    pub fn is_free_pro(&self) -> bool {
        self.kind == "free_pro"
    }
}

#[derive(Debug, Clone, SurrealValue)]
pub struct PendingDiscount {
    pub discount_percent: i32,
    pub promo_id: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct RedeemedPromoInfo {
    pub kind: String, // 'free_pro' | 'discount'
    pub param: i32,
    pub new_pro_until: Option<DateTime<Utc>>,
}

// ---------- Internal rows (never leave the db module) ----------

/// A row of the `counters` table backing the numeric ids.
#[derive(Debug, SurrealValue)]
pub struct CounterRow {
    pub value: i64,
}

/// Result of an aliased `count()` aggregate.
#[derive(Debug, SurrealValue)]
pub struct CountRow {
    pub total: i64,
}

/// Row of `notification_settings` — both flags optional, so unset ones fall
/// back to the same defaults the old SQL columns had (TRUE).
#[derive(Debug, SurrealValue)]
pub struct NotificationRow {
    pub proposals_enabled: Option<bool>,
    pub reports_enabled: Option<bool>,
}

/// The record id of a stored row, handy when a query needs `$rid` binds.
pub(crate) fn record_id(table: &str, num: i32) -> RecordId {
    RecordId::new(table, num as i64)
}
