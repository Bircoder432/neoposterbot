//! Integration tests for the database layer against a live embedded
//! SurrealDB (SurrealKV). Every test opens its own store in a temp folder.

use anyhow::Result;
use posterbot_constructor::db::repository::Database;

const BLOCK_CACHE: u64 = 32 * 1024 * 1024;
const MEMTABLE: u64 = 32 * 1024 * 1024;

async fn open_db(tag: &str) -> Result<Database> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join(format!("{tag}.skv"));
    let db = Database::connect(path.to_str().unwrap(), BLOCK_CACHE, MEMTABLE).await?;
    db.migrate().await?;
    // Keep the directory alive for the whole test.
    std::mem::forget(dir);
    Ok(db)
}

#[tokio::test]
async fn client_profile_lifecycle() -> Result<()> {
    let db = open_db("client").await?;

    let client = db.ensure_client(1001).await?;
    assert_eq!(client.tg_user_id, 1001);
    assert_eq!(client.plan, "free");
    assert!(!client.banned);

    // A second /start creates no duplicate and resets the ban.
    db.ensure_client(1001).await?;
    db.ban_client(1001).await?;
    let banned = db.get_client_by_tg_id(1001).await?.unwrap();
    assert!(banned.banned);
    let client = db.ensure_client(1001).await?;
    assert!(!client.banned);

    // Language.
    db.set_client_lang_safe(1002, posterbot_constructor::locales::Locale::En).await?;
    assert_eq!(
        db.get_client_lang(1002).await?,
        posterbot_constructor::locales::Locale::En
    );
    // The profile was created but the ban was not reset: ban again and change
    // the language once more.
    db.ban_client(1002).await?;
    db.set_client_lang_safe(1002, posterbot_constructor::locales::Locale::En).await?;
    let c2 = db.get_client_by_tg_id(1002).await?.unwrap();
    assert!(c2.banned, "set_client_lang_safe must not unban");

    // Pagination and counters.
    assert_eq!(db.count_clients().await?, 2);
    let page = db.get_clients_paginated(0, 1).await?;
    assert_eq!(page.len(), 1);

    // Pro/free statistics.
    db.grant_pro_days(1001, 30).await?;
    let (pro, free) = db.get_stats().await?;
    // 1002 is banned and therefore not counted (same as the original: WHERE banned = FALSE).
    assert_eq!((pro, free), (1, 0));

    Ok(())
}

#[tokio::test]
async fn bot_binding_and_free_plan_limit() -> Result<()> {
    let db = open_db("bots").await?;
    let owner = 2001;
    db.ensure_client(owner).await?;

    let bot = db.add_bot(owner, "100:AAA", "first_bot").await?;
    // The original SQL returned `NULL as client_tg_id` for a newly added bot —
    // the behavior is preserved; tg_id is filled in by client-joined selects.
    assert_eq!(bot.client_tg_id, None);
    assert!(bot.active);

    // Same token, same owner — reactivation.
    let again = db.add_bot(owner, "100:AAA", "first_bot").await?;
    assert_eq!(again.id, bot.id);

    // Someone else's token — refused.
    db.ensure_client(2002).await?;
    assert!(db.add_bot(2002, "100:AAA", "first_bot").await.is_err());

    // A second bot for a free client.
    let bot2 = db.add_bot(owner, "100:BBB", "second_bot").await?;
    assert!(bot2.active);

    let stopped = db.enforce_free_bot_limit(owner).await?;
    assert_eq!(stopped, vec![bot2.id], "free plan keeps only one active bot");

    let bots = db.get_bots_by_client_tg_id(owner).await?;
    assert_eq!(bots.len(), 1);
    assert_eq!(bots[0].id, bot.id);

    let by_username = db.find_active_bot_by_username("@FIRST_BOT").await?;
    assert!(by_username.is_some(), "username lookup is case-insensitive");

    let by_token = db.find_bot_by_token("100:BBB").await?;
    assert_eq!(by_token.unwrap().id, bot2.id);

    // Bot configuration.
    db.set_language(bot.id, posterbot_constructor::locales::Locale::En).await?;
    assert_eq!(db.get_language(bot.id).await?, posterbot_constructor::locales::Locale::En);
    db.set_setup_code(bot.id, "XYZ").await?;
    assert_eq!(db.get_setup_code(bot.id).await?.as_deref(), Some("XYZ"));
    db.complete_setup(bot.id, -100123, Some("@chan")).await?;
    assert!(db.is_setup_complete(bot.id).await?);
    assert_eq!(db.get_setup_code(bot.id).await?, None);

    db.deactivate_bot(bot.id).await?;
    assert!(db.get_all_bots().await?.is_empty());

    Ok(())
}

#[tokio::test]
async fn bans_are_hash_scoped_and_pardonable() -> Result<()> {
    let db = open_db("bans").await?;
    let bot = db.ensure_client(3001).await?;
    db.add_bot(3001, "300:TKN", "@b_bot").await?;

    db.ban_user(bot.id, "deadbeef", "spam", "BAN-AAA111").await?;
    db.ban_user(bot.id, "deadbeef", "spam again", "BAN-BBB222").await?; // upsert
    assert!(db.is_banned(bot.id, "deadbeef").await?);
    assert!(!db.is_banned(999, "deadbeef").await?, "a ban of another bot is not visible");

    let records = db.get_active_ban_records(bot.id).await?;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].ban_id, "BAN-BBB222");

    let pardon = db.pardon_by_ban_id(bot.id, "BAN-BBB222").await?;
    assert!(pardon.is_some());
    assert!(!db.is_banned(bot.id, "deadbeef").await?);
    assert!(db.pardon_by_ban_id(bot.id, "BAN-AAA111").await?.is_none());

    Ok(())
}

#[tokio::test]
async fn promo_code_free_pro_redemption() -> Result<()> {
    let db = open_db("promo").await?;
    let tg = 4001;
    db.ensure_client(tg).await?;

    let promo = db.create_promo_code("free_pro", 14, 1, 0).await?;
    assert!(promo.active);

    let info = db.redeem_promo_code(tg, &promo.code).await?;
    assert_eq!(info.kind, "free_pro");
    assert!(info.new_pro_until.is_some());

    // Second redemption — refused, the limit and deduplication work.
    assert!(db.redeem_promo_code(tg, &promo.code).await.is_err());
    let refreshed = db.get_promo_by_id(promo.id).await?.unwrap();
    assert_eq!(refreshed.used_count, 1);

    // Discount promo code.
    let disc = db.create_promo_code("discount", 25, 0, 0).await?;
    let info = db.redeem_promo_code(tg, disc.code.trim_start_matches("PROMO-")).await?;
    assert_eq!(info.kind, "discount");
    let pending = db.get_pending_discount(tg).await?;
    assert_eq!(pending.unwrap().discount_percent, 25);
    db.clear_pending_discount(tg).await?;
    assert!(db.get_pending_discount(tg).await?.is_none());

    // List management.
    assert!(db.set_promo_active(promo.id, false).await.is_ok());
    assert!(db.get_promo_by_id(promo.id).await?.unwrap().code.starts_with("PROMO-"));
    db.delete_promo_code(disc.id).await?;
    assert!(db.get_promo_by_id(disc.id).await?.is_none());

    Ok(())
}

#[tokio::test]
async fn notifications_reports_audit() -> Result<()> {
    let db = open_db("misc").await?;
    let owner = 5001;
    db.ensure_client(owner).await?;
    let bot = db.add_bot(owner, "500:TKN", "@misc_bot").await?;

    // Notifications: default (true, true), then one flag at a time.
    assert_eq!(db.get_notification_settings(bot.id, owner).await?, (true, true));
    db.set_proposals_notifications(bot.id, owner, false).await?;
    assert_eq!(db.get_notification_settings(bot.id, owner).await?, (false, true));
    db.set_reports_notifications(bot.id, owner, false).await?;
    assert_eq!(db.get_notification_settings(bot.id, owner).await?, (false, false));

    // Reports.
    db.create_report(bot.id, 777, "hash123", "spam report").await?;
    let reports = db.get_pending_reports(bot.id).await?;
    assert_eq!(reports.len(), 1);
    let report = db.get_report_by_id(bot.id, reports[0].id).await?.unwrap();
    assert_eq!(report.channel_msg_id, 777);
    assert_eq!(db.count_pending_reports(bot.id).await?, 1);
    db.resolve_report(bot.id, report.id).await?;
    assert_eq!(db.count_pending_reports(bot.id).await?, 0);
    assert!(db.get_report_by_id(bot.id, report.id).await?.is_none());

    // Audit log.
    db.log_action(bot.id, owner, "owner", "ban", "BAN-1").await?;
    let logs = db.get_audit_logs(bot.id, 10).await?;
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].action, "ban");

    // Service settings.
    assert_eq!(db.get_pro_days().await?, 30);
    assert_eq!(db.get_pro_price().await?, 100);
    db.set_setting("pro_days", "45").await?;
    assert_eq!(db.get_pro_days().await?, 45);

    // Username blacklist.
    db.add_banned_username(bot.id, "Spammer").await?;
    db.add_banned_username(bot.id, "spammer").await?; // lowercased dedup
    let names = db.get_banned_usernames(bot.id).await?;
    assert_eq!(names, vec!["spammer".to_string()]);
    assert!(db.remove_banned_username(bot.id, "SPAMMER").await?);
    assert!(db.get_banned_usernames(bot.id).await?.is_empty());

    // Moderators and the free-plan limit (2 active).
    db.add_admin(bot.id, 11, "a", false).await?;
    db.add_admin(bot.id, 12, "b", false).await?;
    db.add_admin(bot.id, 13, "c", false).await?;
    assert_eq!(db.count_admins(bot.id).await?, 3);
    db.enforce_free_plan_limit(bot.id, owner).await?;
    assert_eq!(db.count_active_admins(bot.id, owner).await?, 2);
    assert!(db.is_admin(bot.id, 11).await?);
    assert_eq!(db.get_admin_status(bot.id, 11).await?, Some(false));
    db.set_admin_frozen(bot.id, 11, true).await?;
    assert_eq!(db.get_admin_status(bot.id, 11).await?, Some(true));
    db.remove_admin(bot.id, 11).await?;
    assert_eq!(db.count_admins(bot.id).await?, 2);

    // Moderator invites.
    let invite = db.create_admin_invite(bot.id).await?;
    assert_eq!(invite.len(), 8);
    assert!(db.use_admin_invite(bot.id, &invite).await?);
    assert!(!db.use_admin_invite(bot.id, &invite).await?, "cannot be reused");
    let invite2 = db.create_admin_invite(bot.id).await?;
    db.revoke_admin_invite(bot.id, &invite2).await?;
    assert!(!db.use_admin_invite(bot.id, &invite2).await?);

    // Service clients.
    assert_eq!(db.count_active_bots_by_client(owner).await?, 1);
    assert_eq!(db.get_clients_with_bots().await?.len(), 1);
    assert_eq!(db.get_all_bots_with_clients().await?.len(), 1);
    assert_eq!(db.count_banned_clients().await?, 0);

    Ok(())
}

#[tokio::test]
async fn ids_survive_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("restart.skv");
    let path_str = path.to_str().unwrap().to_string();

    let db = Database::connect(&path_str, BLOCK_CACHE, MEMTABLE).await?;
    db.migrate().await?;
    let client = db.ensure_client(6001).await?;
    let first_id = client.id;
    drop(db);

    // "Restart": the same store, a new connection. The embedded engine
    // releases the file lock asynchronously, so retry for a while.
    let mut db = None;
    for _ in 0..50 {
        match Database::connect(&path_str, BLOCK_CACHE, MEMTABLE).await {
            Ok(handle) => {
                db = Some(handle);
                break;
            }
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
        }
    }
    let db = db.expect("store did not unlock in time");
    db.migrate().await?;
    let client = db.ensure_client(6002).await?;
    assert_eq!(client.id, first_id + 1, "the id counter must not rewind");
    let old = db.get_client_by_tg_id(6001).await?;
    assert!(old.is_some(), "data survives a restart");

    Ok(())
}

#[tokio::test]
async fn restore_methods_support_migration() -> Result<()> {
    let db = open_db("restore").await?;

    // A client with PRO and a ban — as in the old database.
    let expiry = chrono::Utc::now() + chrono::Duration::days(17);
    let client = db
        .restore_client(7001, "pro", Some(expiry), false, "en", None)
        .await?;
    assert_eq!(client.plan, "pro");
    assert_eq!(client.pro_expires_at, Some(expiry));
    assert_eq!(
        db.get_client_lang(7001).await?,
        posterbot_constructor::locales::Locale::En
    );

    let banned_client = db.restore_client(7002, "free", None, true, "ru", None).await?;
    assert!(banned_client.banned);

    // Re-running updates instead of duplicating.
    let again = db
        .restore_client(7001, "pro", Some(expiry), false, "en", None)
        .await?;
    assert_eq!(again.id, client.id);
    assert_eq!(db.count_clients().await?, 2);

    // A bot with its token, channel and setup status preserved.
    let bot = db
        .restore_bot(client.id, "700:TKN", "old_bot", -100444, "ru", true, true, None, Some("@chan"))
        .await?;
    assert!(bot.active);
    assert!(bot.setup_complete);
    assert_eq!(bot.channel_id, -100444);
    // Same token: state updated, no duplicate.
    let again = db
        .restore_bot(client.id, "700:TKN", "old_bot", -100444, "ru", true, true, None, Some("@chan"))
        .await?;
    assert_eq!(again.id, bot.id);
    let bots = db.get_bots_by_client_tg_id(7001).await?;
    assert_eq!(bots.len(), 1);
    assert_eq!(bots[0].channel_username.as_deref(), Some("@chan"));

    // Moderators: the restore order decides who counts as "the first two".
    db.add_admin(bot.id, 21, "first", false).await?;
    db.add_admin(bot.id, 22, "second", false).await?;
    db.add_admin(bot.id, 23, "third", false).await?;
    db.enforce_free_plan_limit(bot.id, 999).await?;
    assert_eq!(db.count_active_admins(bot.id, 999).await?, 2);

    // A ban with its original date and status.
    let ban_time = chrono::Utc::now() - chrono::Duration::days(5);
    db.restore_ban(bot.id, "cafe123", "BAN-OLD1", "old spam", ban_time, true)
        .await?;
    assert!(db.is_banned(bot.id, "cafe123").await?);
    let records = db.get_active_ban_records(bot.id).await?;
    assert_eq!(records[0].ban_id, "BAN-OLD1");

    // Promo code: code and activation counter preserved, no duplicate.
    let promo = db
        .restore_promo_code("PROMO-OLDCODE", "free_pro", 10, 5, 2, 0, ban_time, true)
        .await?;
    assert_eq!(promo.code, "PROMO-OLDCODE");
    assert_eq!(promo.used_count, 2);
    let again_promo = db
        .restore_promo_code("PROMO-OLDCODE", "free_pro", 10, 5, 2, 0, ban_time, true)
        .await?;
    assert_eq!(again_promo.id, promo.id);

    // Redemption restored: this client has already used the old code.
    db.restore_promo_redemption(promo.id, 7001, ban_time).await?;
    assert!(db.redeem_promo_code(7001, "PROMO-OLDCODE").await.is_err());

    // Pending discount.
    db.restore_pending_discount(7001, 30, Some(promo.id)).await?;
    let pending = db.get_pending_discount(7001).await?.unwrap();
    assert_eq!(pending.discount_percent, 30);
    assert_eq!(pending.promo_id, Some(promo.id));

    Ok(())
}
