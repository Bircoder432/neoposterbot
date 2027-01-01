use std::sync::Arc;

use anyhow::Context;
use posterbot_constructor::{
    bot::{manager::BotManager, master::MasterState},
    config::Config,
    db::Database,
};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let config = Config::from_env().context("Failed to load configuration")?;
    let config = std::sync::Arc::new(config);

    // Privacy-safe debug logging: secrets (tokens, codes, message texts) never
    // reach the output — only identifiers and buffer sizes are logged.
    tracing::info!(
        owner_id = config.owner_id,
        database_path = %config.database_path,
        db_block_cache = %human_size(config.database_block_cache_bytes),
        db_memtable = %human_size(config.database_memtable_bytes),
        "Configuration loaded (MASTER_BOT_TOKEN value is never logged)"
    );

    let db = Database::connect(
        &config.database_path,
        config.database_block_cache_bytes,
        config.database_memtable_bytes,
    )
    .await
    .context("Failed to open database")?;
    db.migrate().await.context("Failed to run migrations")?;

    let manager = BotManager::new(db.clone(), config.clone());
    manager.start_all().await?;

    let state = Arc::new(MasterState {
        db,
        manager,
        config: config.clone(),
        flow_states: dashmap::DashMap::new(),
    });

    tracing::info!("Starting master bot");
    posterbot_constructor::bot::master::run_master_bot(state).await
}

/// Formats a byte count for the startup log (32MiB, 1GiB, 512KiB, …).
fn human_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.1}GiB", bytes as f64 / GIB)
    } else if bytes as f64 >= MIB {
        format!("{:.1}MiB", bytes as f64 / MIB)
    } else if bytes as f64 >= KIB {
        format!("{:.1}KiB", bytes as f64 / KIB)
    } else {
        format!("{bytes}B")
    }
}
