use chrono::{NaiveDate, TimeZone, Utc};
use chrono_tz::Europe::Kyiv;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use crate::config::Config;
use crate::db::{Db, NewTransaction};
use crate::gemini::GeminiClient;
use crate::monobank::MonobankClient;
use crate::nbu::{currency_label, parse_currency_code, NbuClient};
use crate::tax::{
    compute_quarter_summary, date_to_quarter, export_csv, format_context_for_ai, format_minor,
    format_uah, kyiv_now, round2, upcoming_deadlines,
};
use crate::telegram::{escape_html, main_keyboard, BotCommand, Message, TelegramClient};

#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    pub db: Db,
    pub nbu: NbuClient,
    pub mono: Option<MonobankClient>,
    pub gemini: Option<GeminiClient>,
    pub tg: TelegramClient,
    pub sync_lock: Arc<Mutex<()>>,
}

pub fn bot_commands() -> Vec<BotCommand> {
    vec![
        BotCommand { command: "status".into(), description: "Зведення за квартал, податки й ліміт".into() },
        BotCommand { command: "sync".into(), description: "Синхронізувати останні 30 днів із Monobank".into() },
        BotCommand { command: "sync_year".into(), description: "Завантажити весь рік із Monobank".into() },
        BotCommand { command: "declaration".into(), description: "Цифри для декларації в Дії / ЕКПП".into() },
        BotCommand { command: "quarter".into(), description: "Деталі за квартал: /quarter [рік] [1-4]".into() },
        BotCommand { command: "txs".into(), description: "Операції: /txs [квартал]".into() },
        BotCommand { command: "toggle".into(), description: "Включити/виключити операцію: /toggle <ID>".into() },
        BotCommand { command: "fee".into(), description: "SWIFT-комісія: /fee <ID> <сума>".into() },
        BotCommand { command: "add".into(), description: "Додати дохід вручну".into() },
        BotCommand { command: "deadlines".into(), description: "Найближчі дедлайни та ОК-5".into() },
        BotCommand { command: "export".into(), description: "Експорт книги доходів у CSV".into() },
        BotCommand { command: "clear".into(), description: "Очистити історію AI-чату".into() },
        BotCommand { command: "help".into(), description: "Довідка по командах".into() },
    ]
}

pub async fn handle_message(state: Arc<AppState>, msg: Message) {
    let chat_id = msg.chat.id;
    let user_id = msg.from.as_ref().map(|u| u.id).unwrap_or(chat_id);
    let raw_text = msg.text.unwrap_or_default().trim().to_string();
    if raw_text.is_empty() {
        return;
    }

    // Access control
    if state.config.allowed_telegram_ids.is_empty() {
        let text = format!(
            "🔐 <b>Доступ ще не налаштовано</b>\n\n\
            Твій числовий Telegram ID: <code>{}</code>\n\n\
            Додай його в <code>/var/www/fop-bot/.env</code>:\n\
            <code>ALLOWED_TELEGRAM_IDS={}</code>\n\
            і перезапусти сервіс: <code>sudo systemctl restart fop-bot</code>",
            user_id, user_id
        );
        let _ = state.tg.send_message(chat_id, &text, Some("HTML"), None).await;
        return;
    }

    if !state.config.allowed_telegram_ids.contains(&user_id) {
        warn!("Unauthorized Telegram access attempt from user_id={}", user_id);
        return;
    }

    // Map keyboard buttons to commands
    let text = match raw_text.as_str() {
        "📊 Статус" => "/status".to_string(),
        "🔄 Синхр. Mono" => "/sync".to_string(),
        "📝 Декларація" => "/declaration".to_string(),
        "📅 Дедлайни" => "/deadlines".to_string(),
        "📋 Операції" => "/txs".to_string(),
        "📥 CSV" => "/export".to_string(),
        other => other.to_string(),
    };

    if text.starts_with('/') {
        let mut parts = text.split_whitespace();
        let cmd_raw = parts.next().unwrap_or("");
        let cmd = cmd_raw.split('@').next().unwrap_or("").to_lowercase();
        let args: Vec<&str> = parts.collect();

        match cmd.as_str() {
            "/start" | "/help" => cmd_help(&state, chat_id).await,
            "/status" => cmd_status(&state, chat_id).await,
            "/quarter" => cmd_quarter(&state, chat_id, &args).await,
            "/declaration" => cmd_declaration(&state, chat_id, &args).await,
            "/sync" => cmd_sync(&state, chat_id).await,
            "/sync_year" => cmd_sync_year(state.clone(), chat_id, &args).await,
            "/txs" => cmd_txs(&state, chat_id, &args).await,
            "/toggle" => cmd_toggle(&state, chat_id, &args).await,
            "/fee" => cmd_fee(&state, chat_id, &args).await,
            "/add" => cmd_add(&state, chat_id, &args).await,
            "/export" => cmd_export(&state, chat_id, &args).await,
            "/deadlines" => cmd_deadlines(&state, chat_id).await,
            "/clear" => cmd_clear(&state, chat_id).await,
            _ => {
                let _ = state
                    .tg
                    .send_message(
                        chat_id,
                        "Невідома команда. Натисни /help або просто напиши запитання для AI-бухгалтера.",
                        None,
                        Some(main_keyboard()),
                    )
                    .await;
            }
        }
    } else {
        handle_ai_chat(&state, chat_id, &text).await;
    }
}

async fn cmd_help(state: &AppState, chat_id: i64) {
    let text = "<b>🤖 AI-бухгалтер ФОП 3 групи</b>\n\n\
        <b>Основні команди:</b>\n\
        /status — поточний квартал, податки й ліміт\n\
        /quarter [рік] [1-4] — звіт за квартал\n\
        /declaration [рік] [1-4] — цифри для Дії / ЕКПП\n\
        /sync — синхронізація Monobank за 30 днів\n\
        /sync_year [рік] — завантаження всього року з Monobank\n\
        /txs [квартал] — список операцій із #ID\n\
        /toggle &lt;ID&gt; — включити/виключити операцію\n\
        /fee &lt;ID&gt; &lt;сума&gt; — додати SWIFT-комісію у валюті платежу\n\
        /add &lt;YYYY-MM-DD&gt; &lt;сума&gt; &lt;USD|EUR|UAH&gt; [коментар] — ручний дохід\n\
        /deadlines — графік подачі, сплати та ОК-5\n\
        /export [рік] — завантажити CSV книгу доходів\n\
        /clear — скинути контекст AI-чату\n\n\
        💬 Будь-яке звичайне повідомлення — запитання до <b>AI-бухгалтера (Gemini)</b>, який бачить твої актуальні цифри з бази.";

    let _ = state
        .tg
        .send_message(chat_id, text, Some("HTML"), Some(main_keyboard()))
        .await;
}

async fn cmd_status(state: &AppState, chat_id: i64) {
    let today = kyiv_now().date_naive();
    let (year, q) = date_to_quarter(today);
    let txs = match state.db.list_transactions_by_year(year) {
        Ok(v) => v,
        Err(e) => {
            send_err(state, chat_id, &format!("Помилка БД: {}", e)).await;
            return;
        }
    };
    let s = compute_quarter_summary(&txs, year, q, &state.config);
    let last_sync = state
        .db
        .get_meta("last_mono_sync")
        .ok()
        .flatten()
        .unwrap_or_else(|| "ще не було".to_string());

    let next_deadline = upcoming_deadlines(today, state.config.gig_contract_esv_exempt)
        .into_iter()
        .next()
        .map(|d| format!("{} — <b>{}</b> (через {} дн.)", d.date, escape_html(&d.title), d.days_left))
        .unwrap_or_else(|| "немає".to_string());

    let mono_status = if state.mono.is_some() { "✅ підключено" } else { "⚠️ не задано токен" };
    let ai_status = if state.gemini.is_some() { "✅ підключено" } else { "⚠️ не задано ключ" };

    let text = format!(
        "<b>📊 ФОП 3 групи — Q{} {}</b>\n\n\
        <b>Дохід за Q{}:</b> {}\n\
        <b>Операцій враховано:</b> {} (виключено: {})\n\n\
        <b>Податки за Q{}:</b>\n\
        • ЄП ({:.0}%): <b>{}</b>\n\
        • ВЗ ({:.0}%): <b>{}</b>\n\
        • Разом до сплати: <b>{}</b>\n\n\
        <b>З початку {} року (наростаючим):</b>\n\
        • Дохід: {}\n\
        • Ліміт використано: {:.2}% із {} (залишок {})\n\
        • ЄСВ: {}\n\n\
        <b>Найближчий дедлайн:</b>\n{}\n\n\
        <i>Mono: {} | Gemini: {} | Остання синхр.: {}</i>",
        s.quarter,
        s.year,
        s.quarter,
        format_uah(s.quarter_income_uah),
        s.tx_count,
        s.excluded_count,
        s.quarter,
        state.config.fop_tax_ep_percent,
        format_uah(s.ep_quarter_uah),
        state.config.fop_tax_vz_percent,
        format_uah(s.vz_quarter_uah),
        format_uah(s.total_tax_quarter_uah),
        s.year,
        format_uah(s.ytd_income_uah),
        s.limit_used_percent,
        format_uah(s.limit_uah),
        format_uah(s.limit_remaining_uah),
        if state.config.gig_contract_esv_exempt {
            "звільнений (гіг-контракт Дія.City — перевір ОК-5)"
        } else {
            "потрібна сплата щоквартально"
        },
        next_deadline,
        mono_status,
        ai_status,
        escape_html(&last_sync)
    );

    let _ = state
        .tg
        .send_message(chat_id, &text, Some("HTML"), Some(main_keyboard()))
        .await;
}

async fn cmd_quarter(state: &AppState, chat_id: i64, args: &[&str]) {
    let (year, q) = match parse_year_quarter(args) {
        Ok(v) => v,
        Err(msg) => {
            send_err(state, chat_id, &msg).await;
            return;
        }
    };
    let txs = match state.db.list_transactions_by_year(year) {
        Ok(v) => v,
        Err(e) => {
            send_err(state, chat_id, &format!("Помилка БД: {}", e)).await;
            return;
        }
    };
    let s = compute_quarter_summary(&txs, year, q, &state.config);
    let q_txs: Vec<_> = txs.iter().filter(|t| t.quarter == q).collect();

    let mut text = format!(
        "<b>📅 Звіт за Q{} {}</b>\n\n\
        • Дохід за квартал: <b>{}</b>\n\
        • Наростаючим з поч. року: <b>{}</b>\n\
        • ЄП ({:.0}%) за квартал: <b>{}</b> (нарост.: {})\n\
        • ВЗ ({:.0}%) за квартал: <b>{}</b> (нарост.: {})\n\
        • Разом за квартал: <b>{}</b>\n\
        • Враховано операцій: {} | Виключено: {}\n",
        q,
        year,
        format_uah(s.quarter_income_uah),
        format_uah(s.ytd_income_uah),
        state.config.fop_tax_ep_percent,
        format_uah(s.ep_quarter_uah),
        format_uah(s.ep_ytd_uah),
        state.config.fop_tax_vz_percent,
        format_uah(s.vz_quarter_uah),
        format_uah(s.vz_ytd_uah),
        format_uah(s.total_tax_quarter_uah),
        s.tx_count,
        s.excluded_count,
    );

    if !q_txs.is_empty() {
        text.push_str("\n<b>Надходження кварталу:</b>\n");
        for tx in q_txs.iter().take(25) {
            let icon = if tx.included_in_income { "✅" } else { "🚫" };
            let fee_note = if tx.swift_fee_minor > 0 {
                format!(" (+{} fee)", format_minor(tx.swift_fee_minor, tx.currency_code))
            } else {
                String::new()
            };
            text.push_str(&format!(
                "{} <code>#{}</code> {} | {}{} × {:.4} = <b>{}</b>\n",
                icon,
                tx.row_id,
                tx.kyiv_date,
                format_minor(tx.amount_minor, tx.currency_code),
                fee_note,
                tx.nbu_rate,
                format_uah(tx.uah_income)
            ));
        }
        if q_txs.len() > 25 {
            text.push_str(&format!("... та ще {} операцій (/export {} для повного CSV)\n", q_txs.len() - 25, year));
        }
    }

    let _ = state.tg.send_message(chat_id, &text, Some("HTML"), None).await;
}

async fn cmd_declaration(state: &AppState, chat_id: i64, args: &[&str]) {
    let (year, q) = match parse_year_quarter(args) {
        Ok(v) => v,
        Err(msg) => {
            send_err(state, chat_id, &msg).await;
            return;
        }
    };

    let txs = match state.db.list_transactions_by_year(year) {
        Ok(v) => v,
        Err(e) => {
            send_err(state, chat_id, &format!("Помилка БД: {}", e)).await;
            return;
        }
    };
    let s = compute_quarter_summary(&txs, year, q, &state.config);

    let esv_block = if q == 4 {
        if state.config.gig_contract_esv_exempt {
            "\n<b>Чекліст ЄСВ (Додаток 1):</b>\n\
            1. Замов довідку <b>ОК-5</b> у Дії або на portal.pfu.gov.ua.\n\
            2. Якщо компанія (Дія.City) сплатила ЄСВ за всі 12 місяців — <b>Додаток 1 НЕ подавай</b>.\n\
            3. Якщо якісь місяці «випали» — сплати ЄСВ за ті місяці та подай Додаток 1."
        } else {
            "\n<b>Чекліст ЄСВ:</b>\nПодай річний Додаток 1 (ЄСВ) разом із декларацією за IV квартал."
        }
    } else {
        "\n<i>Додаток 1 (ЄСВ) подається лише разом із річною декларацією (за Q4).</i>"
    };

    let text = format!(
        "<b>📝 Дані для декларації — Q{} {}</b>\n\n\
        <b>Що вводити в Дії / ЕКПП (наростаючим з поч. року):</b>\n\
        • Дохід (ряд. 06 / в Дії за квартал або рік): <b>{}</b>\n\
        • Дохід саме за Q{}: <b>{}</b>\n\
        • ЄП ({:.0}%) наростаючим: <b>{}</b>\n\
        • До сплати ЄП за Q{}: <b>{}</b>\n\
        • ВЗ ({:.0}%) наростаючим: <b>{}</b>\n\
        • До сплати ВЗ за Q{}: <b>{}</b>\n\
        • <b>Разом сплатити за Q{}: {}</b>\n{}\n\n\
        <i>Перед оплатою обов'язково звір актуальні IBAN-рахунки в cabinet.tax.gov.ua → Стан розрахунків з бюджетом.</i>",
        q,
        year,
        format_uah(s.ytd_income_uah),
        q,
        format_uah(s.quarter_income_uah),
        state.config.fop_tax_ep_percent,
        format_uah(s.ep_ytd_uah),
        q,
        format_uah(s.ep_quarter_uah),
        state.config.fop_tax_vz_percent,
        format_uah(s.vz_ytd_uah),
        q,
        format_uah(s.vz_quarter_uah),
        q,
        format_uah(s.total_tax_quarter_uah),
        esv_block
    );

    let _ = state.tg.send_message(chat_id, &text, Some("HTML"), None).await;
}

async fn cmd_sync(state: &AppState, chat_id: i64) {
    let Some(mono) = state.mono.clone() else {
        send_err(
            state,
            chat_id,
            "MONOBANK_TOKEN не налаштовано у .env. Отримай токен на api.monobank.ua і додай у /var/www/fop-bot/.env.",
        )
        .await;
        return;
    };

    let Ok(_guard) = state.sync_lock.try_lock() else {
        let _ = state
            .tg
            .send_message(chat_id, "⏳ Синхронізація Monobank вже виконується. Зачекай трохи.", None, None)
            .await;
        return;
    };

    let _ = state
        .tg
        .send_message(chat_id, "🔄 Синхронізую ФОП-рахунки Monobank за останні 30 днів (ліміт API — 1 запит/хв)...", None, None)
        .await;

    let to_unix = Utc::now().timestamp();
    let from_unix = to_unix - 30 * 24 * 60 * 60;

    match mono
        .sync_range(&state.db, &state.nbu, from_unix, to_unix, |_| {})
        .await
    {
        Ok(summary) => {
            let mut msg = format!(
                "<b>✅ Синхронізація завершена</b>\n\n\
                • Знайдено ФОП-рахунків: {}\n\
                • Отримано надходжень: {}\n\
                • Нових операцій: <b>{}</b>\n\
                • Вже були в базі: {}",
                summary.accounts_found,
                summary.fetched_inflows,
                summary.new_transactions.len(),
                summary.skipped_existing
            );

            for tx in summary.new_transactions.iter().take(10) {
                let icon = if tx.included_in_income { "✅" } else { "🚫" };
                msg.push_str(&format!(
                    "\n{} <code>#{}</code> {} | {} × {:.4} = <b>{}</b>",
                    icon,
                    tx.row_id,
                    tx.kyiv_date,
                    format_minor(tx.amount_minor, tx.currency_code),
                    tx.nbu_rate,
                    format_uah(tx.uah_income)
                ));
                if !tx.included_in_income && !tx.exclude_reason.is_empty() {
                    msg.push_str(&format!(" ({})", escape_html(&tx.exclude_reason)));
                }
            }

            let _ = state.tg.send_message(chat_id, &msg, Some("HTML"), None).await;
        }
        Err(e) => {
            error!("Monobank sync failed: {:#}", e);
            send_err(state, chat_id, &format!("Помилка синхронізації Monobank: {}", e)).await;
        }
    }
}

async fn cmd_sync_year(state: Arc<AppState>, chat_id: i64, args: &[&str]) {
    let Some(mono) = state.mono.clone() else {
        send_err(&state, chat_id, "MONOBANK_TOKEN не налаштовано у .env.").await;
        return;
    };

    let current_year = kyiv_now().date_naive().format("%Y").to_string().parse::<i32>().unwrap_or(2026);
    let year = match args.first() {
        Some(s) => match s.parse::<i32>() {
            Ok(y) if (2020..=2035).contains(&y) => y,
            _ => {
                send_err(&state, chat_id, "Некоректний рік. Приклад: /sync_year 2026").await;
                return;
            }
        },
        None => current_year,
    };

    if state.sync_lock.try_lock().is_err() {
        let _ = state
            .tg
            .send_message(chat_id, "⏳ Інша синхронізація Monobank вже виконується.", None, None)
            .await;
        return;
    }

    let _ = state
        .tg
        .send_message(
            chat_id,
            &format!(
                "⏳ Запускаю фонове завантаження {} року з Monobank.\nЧерез ліміт API (1 запит/хв) це займе кілька хвилин — я повідомлю, коли закінчу.",
                year
            ),
            None,
            None,
        )
        .await;

    tokio::spawn(async move {
        let _guard = state.sync_lock.lock().await;
        let start_naive = NaiveDate::from_ymd_opt(year, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap();
        let from_unix = Kyiv
            .from_local_datetime(&start_naive)
            .earliest()
            .map(|dt| dt.timestamp())
            .unwrap_or_else(|| Utc::now().timestamp() - 365 * 86400);

        let now_unix = Utc::now().timestamp();
        let end_of_year_unix = NaiveDate::from_ymd_opt(year, 12, 31)
            .unwrap()
            .and_hms_opt(23, 59, 59)
            .unwrap();
        let year_end_ts = Kyiv
            .from_local_datetime(&end_of_year_unix)
            .latest()
            .map(|dt| dt.timestamp())
            .unwrap_or(now_unix);
        let to_unix = year_end_ts.min(now_unix);

        let mut progress_msgs = Vec::new();
        let res = mono
            .sync_range(&state.db, &state.nbu, from_unix, to_unix, |p| {
                info!("sync_year progress: {}", p);
                progress_msgs.push(p);
            })
            .await;

        match res {
            Ok(summary) => {
                let text = format!(
                    "<b>✅ Завантаження {} року завершено</b>\n\n\
                    • ФОП-рахунків: {}\n\
                    • Періодів оброблено: {}\n\
                    • Отримано надходжень: {}\n\
                    • Додано нових: <b>{}</b>\n\
                    • Вже були в базі: {}\n\n\
                    Використай /declaration {} 4 або /status для перевірки цифр.",
                    year,
                    summary.accounts_found,
                    summary.chunks_processed,
                    summary.fetched_inflows,
                    summary.new_transactions.len(),
                    summary.skipped_existing,
                    year
                );
                let _ = state.tg.send_message(chat_id, &text, Some("HTML"), None).await;
            }
            Err(e) => {
                error!("sync_year failed: {:#}", e);
                send_err(&state, chat_id, &format!("Помилка /sync_year {}: {}", year, e)).await;
            }
        }
    });
}

async fn cmd_txs(state: &AppState, chat_id: i64, args: &[&str]) {
    let today = kyiv_now().date_naive();
    let (year, default_q) = date_to_quarter(today);

    let txs = match args.first() {
        Some(q_str) => match q_str.trim().trim_start_matches(['Q', 'q']).parse::<u32>() {
            Ok(q) if (1..=4).contains(&q) => state.db.list_transactions_by_quarter(year, q),
            _ => {
                send_err(state, chat_id, "Приклад: /txs або /txs 4").await;
                return;
            }
        },
        None => state.db.list_recent_transactions(20),
    };

    let txs = match txs {
        Ok(v) => v,
        Err(e) => {
            send_err(state, chat_id, &format!("Помилка БД: {}", e)).await;
            return;
        }
    };

    if txs.is_empty() {
        let _ = state
            .tg
            .send_message(
                chat_id,
                &format!("Операцій поки немає (Q{} {}). Натисни /sync або додай вручну через /add.", default_q, year),
                None,
                None,
            )
            .await;
        return;
    }

    let mut text = String::from("<b>📋 Операції ФОП</b>\n");
    text.push_str("<i>Команди: /toggle &lt;ID&gt; | /fee &lt;ID&gt; &lt;сума&gt;</i>\n\n");

    for tx in &txs {
        let icon = if tx.included_in_income { "✅" } else { "🚫" };
        let fee_str = if tx.swift_fee_minor > 0 {
            format!(" + fee {}", format_minor(tx.swift_fee_minor, tx.currency_code))
        } else {
            String::new()
        };
        let desc: String = tx.description.chars().take(60).collect();
        text.push_str(&format!(
            "{} <code>#{}</code> <b>{}</b> (Q{})\n  {}{} × {:.4} = <b>{}</b>\n  <i>{}</i>\n",
            icon,
            tx.row_id,
            tx.kyiv_date,
            tx.quarter,
            format_minor(tx.amount_minor, tx.currency_code),
            fee_str,
            tx.nbu_rate,
            format_uah(tx.uah_income),
            escape_html(&desc)
        ));
        if !tx.included_in_income && !tx.exclude_reason.is_empty() {
            text.push_str(&format!("  <i>↳ {}</i>\n", escape_html(&tx.exclude_reason)));
        }
    }

    let _ = state.tg.send_message(chat_id, &text, Some("HTML"), None).await;
}

async fn cmd_toggle(state: &AppState, chat_id: i64, args: &[&str]) {
    let Some(id_str) = args.first() else {
        send_err(state, chat_id, "Використання: /toggle <ID>").await;
        return;
    };
    let Ok(row_id) = id_str.trim().trim_start_matches('#').parse::<i64>() else {
        send_err(state, chat_id, "Некоректний ID операції.").await;
        return;
    };

    match state.db.toggle_transaction_included(row_id) {
        Ok(Some(tx)) => {
            let status = if tx.included_in_income {
                "✅ ВКЛЮЧЕНО в дохід"
            } else {
                "🚫 ВИКЛЮЧЕНО з доходу"
            };
            let text = format!(
                "Операція <code>#{}</code> ({}, {}): <b>{}</b>",
                tx.row_id,
                tx.kyiv_date,
                format_uah(tx.uah_income),
                status
            );
            let _ = state.tg.send_message(chat_id, &text, Some("HTML"), None).await;
        }
        Ok(None) => send_err(state, chat_id, &format!("Операцію #{} не знайдено.", row_id)).await,
        Err(e) => send_err(state, chat_id, &format!("Помилка БД: {}", e)).await,
    }
}

async fn cmd_fee(state: &AppState, chat_id: i64, args: &[&str]) {
    if args.len() < 2 {
        send_err(state, chat_id, "Використання: /fee <ID> <комісія_у_валюті_платежу>\nПриклад: /fee 12 25").await;
        return;
    }
    let Ok(row_id) = args[0].trim().trim_start_matches('#').parse::<i64>() else {
        send_err(state, chat_id, "Некоректний ID операції.").await;
        return;
    };
    let fee_norm = args[1].trim().replace(',', ".");
    let Ok(fee_val) = fee_norm.parse::<f64>() else {
        send_err(state, chat_id, "Некоректна сума комісії.").await;
        return;
    };
    if fee_val < 0.0 || !fee_val.is_finite() {
        send_err(state, chat_id, "Комісія не може бути від'ємною.").await;
        return;
    }
    let fee_minor = (fee_val * 100.0).round() as i64;

    match state.db.set_transaction_swift_fee(row_id, fee_minor) {
        Ok(Some(tx)) => {
            let text = format!(
                "<b>✅ Оновлено SWIFT-комісію для #{}</b>\n\
                • Надійшло на рахунок: {}\n\
                • SWIFT-комісія: {}\n\
                • Курс НБУ ({}): {:.4}\n\
                • Нова база доходу: <b>{}</b>",
                tx.row_id,
                format_minor(tx.amount_minor, tx.currency_code),
                format_minor(tx.swift_fee_minor, tx.currency_code),
                tx.kyiv_date,
                tx.nbu_rate,
                format_uah(tx.uah_income)
            );
            let _ = state.tg.send_message(chat_id, &text, Some("HTML"), None).await;
        }
        Ok(None) => send_err(state, chat_id, &format!("Операцію #{} не знайдено.", row_id)).await,
        Err(e) => send_err(state, chat_id, &format!("Помилка БД: {}", e)).await,
    }
}

async fn cmd_add(state: &AppState, chat_id: i64, args: &[&str]) {
    if args.len() < 3 {
        send_err(
            state,
            chat_id,
            "Використання: /add <YYYY-MM-DD> <сума> <USD|EUR|UAH> [коментар]\nПриклад: /add 2026-12-15 3000 USD Invoice #14",
        )
        .await;
        return;
    }

    let Ok(date) = NaiveDate::parse_from_str(args[0], "%Y-%m-%d") else {
        send_err(state, chat_id, "Некоректна дата. Формат: YYYY-MM-DD").await;
        return;
    };
    let amount_norm = args[1].trim().replace(',', ".");
    let Ok(amount_val) = amount_norm.parse::<f64>() else {
        send_err(state, chat_id, "Некоректна сума.").await;
        return;
    };
    if amount_val <= 0.0 || !amount_val.is_finite() {
        send_err(state, chat_id, "Сума має бути більшою за 0.").await;
        return;
    }
    let Some(currency_code) = parse_currency_code(args[2]) else {
        send_err(state, chat_id, "Підтримуються валюти: USD, EUR, UAH.").await;
        return;
    };
    let comment = if args.len() > 3 {
        args[3..].join(" ")
    } else {
        "Додано вручну".to_string()
    };

    let nbu_rate = match state.nbu.get_rate(&state.db, currency_code, date).await {
        Ok(r) => r,
        Err(e) => {
            send_err(state, chat_id, &format!("Не вдалося отримати курс НБУ на {}: {}", date, e)).await;
            return;
        }
    };

    let amount_minor = (amount_val * 100.0).round() as i64;
    let uah_income = round2((amount_minor as f64 / 100.0) * nbu_rate);
    let (year, quarter) = date_to_quarter(date);
    let naive_dt = date.and_hms_opt(12, 0, 0).unwrap();
    let tx_time = Kyiv
        .from_local_datetime(&naive_dt)
        .earliest()
        .map(|dt| dt.timestamp())
        .unwrap_or_else(|| Utc::now().timestamp());
    let ext_id = format!("manual:{}:{}", Utc::now().timestamp_nanos_opt().unwrap_or(tx_time), amount_minor);

    let new_tx = NewTransaction {
        ext_id,
        account_id: "manual".to_string(),
        tx_time,
        kyiv_date: date.format("%Y-%m-%d").to_string(),
        year,
        quarter,
        currency_code,
        amount_minor,
        swift_fee_minor: 0,
        nbu_rate,
        uah_income,
        description: comment,
        counter_name: "Manual".to_string(),
        included_in_income: true,
        exclude_reason: String::new(),
        source: "manual".to_string(),
    };

    match state.db.insert_transaction_if_new(&new_tx) {
        Ok(Some(tx)) => {
            let ep = round2(uah_income * state.config.fop_tax_ep_percent / 100.0);
            let vz = round2(uah_income * state.config.fop_tax_vz_percent / 100.0);
            let text = format!(
                "<b>✅ Додано дохід #{}</b>\n\
                • Дата: {} (Q{} {})\n\
                • Сума: {} {}\n\
                • Курс НБУ: {:.4}\n\
                • Дохід у грн: <b>{}</b>\n\
                • Відкласти на податки: ЄП {} + ВЗ {} = <b>{}</b>",
                tx.row_id,
                tx.kyiv_date,
                quarter,
                year,
                format!("{:.2}", amount_minor as f64 / 100.0),
                currency_label(currency_code),
                nbu_rate,
                format_uah(uah_income),
                format_uah(ep),
                format_uah(vz),
                format_uah(ep + vz)
            );
            let _ = state.tg.send_message(chat_id, &text, Some("HTML"), None).await;
        }
        Ok(None) => send_err(state, chat_id, "Операція вже існує.").await,
        Err(e) => send_err(state, chat_id, &format!("Помилка БД: {}", e)).await,
    }
}

async fn cmd_export(state: &AppState, chat_id: i64, args: &[&str]) {
    let default_year = kyiv_now().date_naive().format("%Y").to_string().parse::<i32>().unwrap_or(2026);
    let year = match args.first() {
        Some(s) => match s.parse::<i32>() {
            Ok(y) if (2020..=2035).contains(&y) => y,
            _ => {
                send_err(state, chat_id, "Приклад: /export або /export 2026").await;
                return;
            }
        },
        None => default_year,
    };

    let txs = match state.db.list_transactions_by_year(year) {
        Ok(v) => v,
        Err(e) => {
            send_err(state, chat_id, &format!("Помилка БД: {}", e)).await;
            return;
        }
    };

    let bytes = export_csv(&txs);
    let filename = format!("fop_income_{}.csv", year);
    let caption = format!("Книга обліку доходів за {} рік ({} записів, UTF-8 CSV)", year, txs.len());
    if let Err(e) = state.tg.send_document(chat_id, &filename, bytes, &caption).await {
        send_err(state, chat_id, &format!("Не вдалося надіслати файл: {}", e)).await;
    }
}

async fn cmd_deadlines(state: &AppState, chat_id: i64) {
    let today = kyiv_now().date_naive();
    let items = upcoming_deadlines(today, state.config.gig_contract_esv_exempt);

    let mut text = format!("<b>📅 Найближчі дедлайни (станом на {})</b>\n\n", today);
    for item in items.iter().take(8) {
        text.push_str(&format!(
            "• <b>{}</b> — {} <i>(через {} дн.)</i>\n  {}\n\n",
            item.date,
            escape_html(&item.title),
            item.days_left,
            escape_html(&item.note)
        ));
    }

    let _ = state.tg.send_message(chat_id, &text, Some("HTML"), None).await;
}

async fn cmd_clear(state: &AppState, chat_id: i64) {
    match state.db.clear_chat_history(chat_id) {
        Ok(_) => {
            let _ = state
                .tg
                .send_message(chat_id, "🧹 Історію діалогу з AI-бухгалтером очищено.", None, None)
                .await;
        }
        Err(e) => send_err(state, chat_id, &format!("Помилка БД: {}", e)).await,
    }
}

async fn handle_ai_chat(state: &AppState, chat_id: i64, question: &str) {
    let Some(gemini) = state.gemini.as_ref() else {
        send_err(
            state,
            chat_id,
            "GEMINI_API_KEY не налаштовано у .env. Додай ключ із Google AI Studio у /var/www/fop-bot/.env.",
        )
        .await;
        return;
    };

    state.tg.send_chat_action(chat_id, "typing").await;

    let ctx = format_context_for_ai(&state.db, &state.config);
    let history = state.db.get_chat_history(chat_id, 12).unwrap_or_default();

    match gemini.ask(&ctx, &history, question).await {
        Ok(answer) => {
            let _ = state.db.append_chat(chat_id, "user", question);
            let _ = state.db.append_chat(chat_id, "model", &answer);
            let _ = state.tg.send_message(chat_id, &answer, None, None).await;
        }
        Err(e) => {
            error!("Gemini API error: {:#}", e);
            send_err(state, chat_id, &format!("Помилка AI-бухгалтера (Gemini): {}", e)).await;
        }
    }
}

fn parse_year_quarter(args: &[&str]) -> Result<(i32, u32), String> {
    let today = kyiv_now().date_naive();
    let (cur_year, cur_q) = date_to_quarter(today);

    match args.len() {
        0 => Ok((cur_year, cur_q)),
        1 => {
            let v = args[0].trim().trim_start_matches(['Q', 'q']);
            let num = v.parse::<i32>().map_err(|_| "Приклад: /declaration 2026 4 або /declaration 4".to_string())?;
            if (1..=4).contains(&num) {
                Ok((cur_year, num as u32))
            } else if (2020..=2035).contains(&num) {
                Ok((num, 4))
            } else {
                Err("Вкажи квартал 1-4 або рік 2020-2035.".to_string())
            }
        }
        _ => {
            let year = args[0].parse::<i32>().map_err(|_| "Некоректний рік.".to_string())?;
            let q = args[1]
                .trim()
                .trim_start_matches(['Q', 'q'])
                .parse::<u32>()
                .map_err(|_| "Некоректний квартал (1-4).".to_string())?;
            if !(2020..=2035).contains(&year) || !(1..=4).contains(&q) {
                return Err("Приклад: /declaration 2026 4".to_string());
            }
            Ok((year, q))
        }
    }
}

async fn send_err(state: &AppState, chat_id: i64, msg: &str) {
    let formatted = format!("⚠️ {}", escape_html(msg));
    let _ = state.tg.send_message(chat_id, &formatted, Some("HTML"), None).await;
}
