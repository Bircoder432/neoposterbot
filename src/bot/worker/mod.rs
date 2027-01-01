use anyhow::Result;
use dashmap::DashMap;
use std::sync::Arc;
use teloxide::prelude::*;
use tokio::sync::RwLock;

use crate::bot::memory::ProposalStore;
use crate::config::Config;
use crate::db::repository::Database;

mod admins;
mod callbacks;
mod commands;
mod menu;
mod proposals;
mod reports;
mod setup;
mod utils;

type R = Result<()>;
type ResponseResult = std::result::Result<(), teloxide::RequestError>;

#[derive(Clone)]
pub struct UserStateEntry {
    pub state: String,
    pub temp_target_id: i64,
    pub proposal_id: u64,
}

#[derive(Clone)]
pub struct WorkerState {
    pub bot_id: i32,
    pub client_tg_id: i64,
    pub config: Arc<RwLock<crate::db::models::BotConfig>>,
    pub db: Database,
    pub master_config: Arc<Config>,
    pub proposals: Arc<ProposalStore>,
    pub user_states: Arc<DashMap<i64, UserStateEntry>>,
}

pub async fn run_worker_bot(
    bot: Bot,
    bot_config: crate::db::models::BotConfig,
    db: Database,
    master_config: Arc<Config>,
) -> R {
    let bot_id = bot_config.id;
    let client_tg_id = bot_config.client_tg_id.unwrap_or(0);
    let state = WorkerState {
        bot_id,
        client_tg_id,
        config: Arc::new(RwLock::new(bot_config)),
        db,
        master_config,
        proposals: Arc::new(ProposalStore::new()),
        user_states: Arc::new(DashMap::new()),
    };

    let handler = dptree::entry()
        .branch(Update::filter_message().endpoint(handle_message))
        .branch(Update::filter_channel_post().endpoint(handle_channel_post))
        .branch(Update::filter_callback_query().endpoint(handle_callback));

    let mut dispatcher = Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![state])
        .build();
    dispatcher.dispatch().await;
    Ok(())
}

async fn handle_message(bot: Bot, msg: Message, state: WorkerState) -> ResponseResult {
    // Debug log: identifiers and media kind only — never the text.
    tracing::debug!(
        target: "worker",
        bot_id = state.bot_id,
        user_id = msg.from.as_ref().map(|u| u.id.0 as i64),
        chat_id = msg.chat.id.0,
        has_text = msg.text().is_some(),
        media_type = msg.photo().is_some().then_some("photo")
            .or_else(|| msg.video().is_some().then_some("video"))
            .or_else(|| msg.document().is_some().then_some("document"))
            .unwrap_or("other"),
        "worker message received"
    );
    if let Err(e) = dispatch_message(&bot, &msg, &state).await {
        tracing::error!(error = %e, "Worker bot message handler error");
    }
    Ok(())
}

async fn handle_callback(bot: Bot, q: CallbackQuery, state: WorkerState) -> ResponseResult {
    let _ = state
        .db
        .check_plan_limits(state.bot_id, state.client_tg_id)
        .await;
    if let Err(e) = callbacks::handle_callback_query(&bot, &q, &state).await {
        tracing::error!(error = %e, "Worker bot callback handler error");
    }
    Ok(())
}

async fn handle_channel_post(bot: Bot, post: Message, state: WorkerState) -> ResponseResult {
    if let Err(e) = setup::process_channel_post(&bot, &post, &state).await {
        tracing::error!(error = %e, "Channel post handler error");
    }
    Ok(())
}

async fn dispatch_message(bot: &Bot, msg: &Message, state: &WorkerState) -> R {
    let Some(from) = &msg.from else {
        return Ok(());
    };
    let user_id = from.id.0 as i64;
    let bot_id = state.bot_id;

    let _ = state.db.check_plan_limits(bot_id, state.client_tg_id).await;

    let setup_complete = state.db.is_setup_complete(bot_id).await?;
    if !setup_complete {
        if user_id != state.client_tg_id {
            return Ok(());
        }
        tracing::debug!(target: "worker", bot_id, user_id, "setup mode message");
        return setup::handle_setup(bot, msg, state).await;
    }

    if msg.text().is_some_and(|t| t.starts_with('/')) {
        tracing::debug!(target: "worker", bot_id, user_id, "command dispatched");
        return commands::dispatch_command(bot, msg, state).await;
    }

    if let Some(entry) = state.user_states.get(&user_id).map(|e| e.clone()) {
        tracing::debug!(target: "worker", bot_id, user_id, state = %entry.state, "active user state");
        match entry.state.as_str() {
            "reply_mode" => {
                return proposals::handle_reply_content(bot, msg, state, entry.temp_target_id)
                    .await;
            }
            "report_mode" => {
                return reports::handle_report_content(bot, msg, state, entry.temp_target_id).await;
            }
            "reason" => {
                return proposals::handle_send_reason(bot, msg, state, &entry).await;
            }
            "ban_reason" => {
                return proposals::handle_send_ban_reason(bot, msg, state, &entry).await;
            }
            "await_reply_id" => {
                return menu::handle_reply_id_input(bot, msg, state).await;
            }
            "await_addreplies" => {
                return menu::handle_addreplies_input(bot, msg, state).await;
            }
            _ => {
                state.user_states.remove(&user_id);
            }
        }
    }

    tracing::debug!(target: "worker", bot_id, user_id, "treating message as proposal");
    proposals::handle_proposal(bot, msg, state).await
}
