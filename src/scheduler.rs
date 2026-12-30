use chrono::{Timelike, Utc};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info};

use crate::bot::AppState;
use crate::tax::{format_minor, format_uah, kyiv_now, round2, upcoming_deadlines};
use crate::telegram::escape_html;

pub fn spawn_background_tasks(state: Arc<AppState>) {
    // Periodic Monobank sync
    if state.mono.is_some() {
        let s = state.clone();
        tokio::spawn(async move {
            let interval_secs = s.config.sync_interval_minutes * 60;
            // Small initial delay so Telegram polling starts cleanly first.
            tokio::time::sleep(Duration::from_secs(30)).await;

            loop {
                run_periodic_sync(&s).await;
                tokio::time::sleep(Duration::from_secs(interval_secs)).await;
            }
        });
    } else {
        info!("Monobank token not set; periodic sync disabled.");
    }

    // Daily deadline reminders (checked hourly, sent at/after 10:00 Europe/Kyiv)
    let s = state;
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        loop {
            check_deadline_reminders(&s).await;
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
}

async fn run_periodic_sync(state: &AppState) {
    let Some(mono) = state.mono.clone() else {
        return;
    };
    if state.config.allowed_telegram_ids.is_empty() {
        return;
    }

    let Ok(_guard) = state.sync_lock.try_lock() else {
        info!("Periodic sync skipped: another sync is already running.");
        return;
    };

    let to_unix = Utc::now().timestamp();
    let from_unix = to_unix - 14 * 24 * 60 * 60;

    match mono
        .sync_range(&state.db, &state.nbu, from_unix, to_unix, |_| {})
        .await
    {
        Ok(summary) => {
            info!(
                "Periodic Mono sync OK: fetched={}, new={}",
                summary.fetched_inflows,
                summary.new_transactions.len()
            );

            for tx in summary.new_transactions {
                let icon = if tx.included_in_income { "💰" } else { "🚫" };
                let ep = round2(tx.uah_income * state.config.fop_tax_ep_percent / 100.0);
                let vz = round2(tx.uah_income * state.config.fop_tax_vz_percent / 100.0);

                let text = if tx.included_in_income {
                    format!(
                        "{} <b>Нове надходження ФОП #{id}</b>\n\
                        • Дата: {date} (Q{q} {y})\n\
                        • Сума: <b>{orig}</b>\n\
                        • Курс НБУ: {rate:.4}\n\
                        • Дохід у грн: <b>{uah}</b>\n\
                        • Відкласти на податки: ЄП {ep} + ВЗ {vz} = <b>{tot}</b>\n\
                        • <i>{desc}</i>\n\n\
                        Якщо була SWIFT-комісія: <code>/fee {id} &lt;сума&gt;</code>",
                        icon,
                        id = tx.row_id,
                        date = tx.kyiv_date,
                        q = tx.quarter,
                        y = tx.year,
                        orig = format_minor(tx.amount_minor, tx.currency_code),
                        rate = tx.nbu_rate,
                        uah = format_uah(tx.uah_income),
                        ep = format_uah(ep),
                        vz = format_uah(vz),
                        tot = format_uah(ep + vz),
                        desc = escape_html(&tx.description),
                    )
                } else {
                    format!(
                        "{} <b>Авто-виключено надходження #{id}</b>\n\
                        • Дата: {date} | Сума: {orig}\n\
                        • Причина: {reason}\n\
                        • <i>{desc}</i>\n\n\
                        Якщо це все ж дохід: <code>/toggle {id}</code>",
                        icon,
                        id = tx.row_id,
                        date = tx.kyiv_date,
                        orig = format_minor(tx.amount_minor, tx.currency_code),
                        reason = escape_html(&tx.exclude_reason),
                        desc = escape_html(&tx.description),
                    )
                };

                for &chat_id in &state.config.allowed_telegram_ids {
                    let _ = state.tg.send_message(chat_id, &text, Some("HTML"), None).await;
                }
            }
        }
        Err(e) => {
            error!("Periodic Monobank sync failed: {:#}", e);
        }
    }
}

async fn check_deadline_reminders(state: &AppState) {
    if state.config.allowed_telegram_ids.is_empty() {
        return;
    }

    let now = kyiv_now();
    if now.hour() < 10 {
        return;
    }

    let today = now.date_naive();
    let items = upcoming_deadlines(today, state.config.gig_contract_esv_exempt);

    for item in items {
        if !matches!(item.days_left, 14 | 7 | 3 | 1 | 0) {
            continue;
        }
        let meta_key = format!("reminded_{}_d{}", item.key, item.days_left);
        if state.db.get_meta(&meta_key).ok().flatten().is_some() {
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

        let mut delivered = false;
        for &chat_id in &state.config.allowed_telegram_ids {
            if state.tg.send_message(chat_id, &text, Some("HTML"), None).await.is_ok() {
                delivered = true;
            }
        }
        if delivered {
            let _ = state.db.set_meta(&meta_key, "1");
        }
    }
}
