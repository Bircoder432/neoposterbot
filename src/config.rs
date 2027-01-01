use anyhow::{Context, Result};
use std::env;
use url::Url;

#[derive(Clone, Debug)]
pub struct Config {
    pub master_bot_token: String,
    pub owner_id: i64,
    /// Filesystem path of the embedded SurrealDB (SurrealKV) store.
    pub database_path: String,
    /// Capacity of the storage block cache, in bytes (surrealkv_block_cache_capacity).
    pub database_block_cache_bytes: u64,
    /// Maximum size of one memtable, in bytes (surrealkv_max_memtable_size).
    pub database_memtable_bytes: u64,
    pub watermark_username: String,
    pub instruction_url: Url,
}

/// Parses a human-friendly byte size like "32MiB", "1GB", "64MB", "512KiB" or "33554432".
fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim().to_uppercase();
    let (num, mult) = if let Some(v) = s.strip_suffix("KIB") {
        (v, 1024u64)
    } else if let Some(v) = s.strip_suffix("MIB") {
        (v, 1024 * 1024)
    } else if let Some(v) = s.strip_suffix("GIB") {
        (v, 1024 * 1024 * 1024)
    } else if let Some(v) = s.strip_suffix("KB") {
        (v, 1000)
    } else if let Some(v) = s.strip_suffix("MB") {
        (v, 1000 * 1000)
    } else if let Some(v) = s.strip_suffix("GB") {
        (v, 1000 * 1000 * 1000)
    } else {
        (s.as_str(), 1)
    };
    let num = num.trim();
    num.parse::<u64>()
        .map(|n| n * mult)
        .with_context(|| format!("Invalid byte size: {s}"))
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let instruction_url_str =
            env::var("INSTRUCTION_URL").unwrap_or_else(|_| "https://telegra.ph/".to_string());
        let instruction_url =
            Url::parse(&instruction_url_str).context("Invalid INSTRUCTION_URL")?;

        let block_cache = parse_size(
            &env::var("DB_BLOCK_CACHE").unwrap_or_else(|_| "32MiB".to_string()),
        )
        .context("Invalid DB_BLOCK_CACHE")?
        .max(16 * 1024 * 1024); // SurrealKV's floor: anything below is clamped anyway

        let memtable = parse_size(
            &env::var("DB_MEMTABLE").unwrap_or_else(|_| "32MiB".to_string()),
        )
        .context("Invalid DB_MEMTABLE")?
        .max(1 * 1024 * 1024);

        Ok(Self {
            master_bot_token: env::var("MASTER_BOT_TOKEN").context("MASTER_BOT_TOKEN not set")?,
            owner_id: env::var("OWNER_ID")
                .context("OWNER_ID not set")?
                .parse()
                .context("OWNER_ID must be a number")?,
            database_path: env::var("DATABASE_PATH").unwrap_or_else(|_| "data/surreal".to_string()),
            database_block_cache_bytes: block_cache,
            database_memtable_bytes: memtable,
            watermark_username: env::var("WATERMARK_USERNAME")
                .unwrap_or_else(|_| "@superduperbot".into()),
            instruction_url,
        })
    }
}
