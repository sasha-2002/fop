use chrono::{Timelike, Utc};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info};

use crate::bot::AppState;
use crate::db::UserSettings;
use crate::monobank::SyncMode;
use crate::tax::{format_minor, format_uah, kyiv_now, round2, upcoming_deadlines};
use crate::telegram::escape_html;

pub fn spawn_background_tasks(state: Arc<AppState>) {
    // Periodic multi-user Monobank sync
    let s = state.clone();
    tokio::spawn(async move {
        let interval_secs = s.config.sync_interval_minutes * 60;
        tokio::time::sleep(Duration::from_secs(30)).await;

        loop {
            run_periodic_sync_all_users(&s).await;
            tokio::time::sleep(Duration::from_secs(interval_secs)).await;
        }
    });

    // Daily deadline reminders (checked hourly, sent at/after 10:00 Europe/Kyiv)
    let s = state;
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        loop {
            check_deadline_reminders_all_users(&s).await;
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
}

async fn run_periodic_sync_all_users(state: &AppState) {
    let users = match state.db.list_users_for_auto_sync() {
        Ok(u) => u,
        Err(e) => {
            error!("Failed to list users for auto-sync: {:#}", e);
            return;
        }
    };

    for user in users {
        sync_single_user(state, &user).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn sync_single_user(state: &AppState, user: &UserSettings) {
    let token = match state.cipher.decrypt(&user.monobank_token_enc) {
        Ok(t) if !t.is_empty() => t,
        Ok(_) => return,
        Err(e) => {
            error!("Decrypt token failed during auto-sync for user {}: {:#}", user.user_id, e);
            return;
        }
    };

    let user_lock = state.mono.get_user_sync_lock(user.user_id).await;
    let Ok(_guard) = user_lock.try_lock() else {
        return;
    };

    let to_unix = Utc::now().timestamp();
    let from_unix = to_unix - 14 * 24 * 60 * 60;

    match state
        .mono
        .sync_with_mode(
            user.user_id,
            &token,
            &state.db,
            &state.nbu,
            from_unix,
            to_unix,
            SyncMode::Fast,
            |_| {},
        )
        .await
    {
        Ok(summary) => {
            info!(
                "Auto-sync user={} OK: fetched={}, new={}",
                user.user_id,
                summary.fetched_inflows,
                summary.new_transactions.len()
            );

            for tx in summary.new_transactions {
                let text = if tx.included_in_income {
                    let tax_line = if user.fop_group == 3 {
                        let ep = round2(tx.uah_income * user.ep_percent / 100.0);
                        let vz = round2(tx.uah_income * user.vz_percent / 100.0);
                        format!(
                            "\n• Відкласти на податки: ЄП {} + ВЗ {} = <b>{}</b>",
                            format_uah(ep),
                            format_uah(vz),
                            format_uah(ep + vz)
                        )
                    } else {
                        String::new()
                    };
                    format!(
                        "💰 <b>Нове надходження ФОП #{id}</b>\n\
                        • Дата: {date} (Q{q} {y})\n\
                        • Сума: <b>{orig}</b>\n\
                        • Курс НБУ: {rate:.4}\n\
                        • Дохід у грн: <b>{uah}</b>{tax_line}\n\
                        • <i>{desc}</i>\n\n\
                        Якщо була SWIFT-комісія: <code>/fee {id} &lt;сума&gt;</code>",
                        id = tx.row_id,
                        date = tx.kyiv_date,
                        q = tx.quarter,
                        y = tx.year,
                        orig = format_minor(tx.amount_minor, tx.currency_code),
                        rate = tx.nbu_rate,
                        uah = format_uah(tx.uah_income),
                        tax_line = tax_line,
                        desc = escape_html(&tx.description),
                    )
                } else {
                    format!(
                        "🚫 <b>Авто-виключено надходження #{id}</b>\n\
                        • Дата: {date} | Сума: {orig}\n\
                        • Причина: {reason}\n\
                        • <i>{desc}</i>\n\n\
                        Якщо це все ж дохід: <code>/toggle {id}</code>",
                        id = tx.row_id,
                        date = tx.kyiv_date,
                        orig = format_minor(tx.amount_minor, tx.currency_code),
                        reason = escape_html(&tx.exclude_reason),
                        desc = escape_html(&tx.description),
                    )
                };

                let _ = state
                    .tg
                    .send_message(user.chat_id, &text, Some("HTML"), None)
                    .await;
            }
        }
        Err(e) => {
            error!("Auto-sync failed for user {}: {:#}", user.user_id, e);
        }
    }
}

async fn check_deadline_reminders_all_users(state: &AppState) {
    let now = kyiv_now();
    if now.hour() < 10 {
        return;
    }

    let users = match state.db.list_users_for_reminders() {
        Ok(u) => u,
        Err(e) => {
            error!("Failed to list users for reminders: {:#}", e);
            return;
        }
    };

    let today = now.date_naive();
    for user in users {
        let items = upcoming_deadlines(today, &user);
        for item in items {
            if !matches!(item.days_left, 14 | 7 | 3 | 1 | 0) {
                continue;
            }
            let meta_key = format!("reminded_{}_d{}", item.key, item.days_left);
            if state
                .db
                .get_user_meta(user.user_id, &meta_key)
                .ok()
                .flatten()
                .is_some()
            {
                continue;
            }

            let when_label = match item.days_left {
                0 => "СЬОГОДНІ!".to_string(),
                1 => "ЗАВТРА".to_string(),
                d => format!("через {} дн.", d),
            };

            let text = format!(
                "<b>⏰ Нагадування ({})</b>\n\n\
                <b>{}</b>\n\
                Дедлайн: <b>{}</b>\n\
                {}\n\n\
                Команди: /declaration | /deadlines",
                when_label,
                escape_html(&item.title),
                item.date,
                escape_html(&item.note)
            );

            if state
                .tg
                .send_message(user.chat_id, &text, Some("HTML"), None)
                .await
                .is_ok()
            {
                let _ = state.db.set_user_meta(user.user_id, &meta_key, "1");
            }
        }
    }
}
