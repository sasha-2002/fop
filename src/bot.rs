use chrono::{NaiveDate, TimeZone, Utc};
use chrono_tz::Europe::Kyiv;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use crate::autofill::{
    extract_ok5_identity, parse_gemini_autofill_json, parse_requisites_from_text,
    parse_vytyah_ep_text, AutofillPayload,
};
use crate::config::Config;
use crate::crypto::TokenCipher;
use crate::db::{
    Db, NewTransaction, UserSettings, DEFAULT_LIMIT_GROUP_1, DEFAULT_LIMIT_GROUP_2,
    DEFAULT_LIMIT_GROUP_3,
};
use crate::dps::{fetch_dps_cabinet, sign_kep_in_ram, DEFAULT_KEP_HELPER_PATH};
use crate::gemini::GeminiClient;
use crate::monobank::{MonobankService, SyncMode};
use crate::nbu::{currency_label, parse_currency_code, NbuClient};
use crate::nbu_qr::{build_nbu_qr_url, is_valid_edrpou, is_valid_ua_iban, normalize_iban, render_qr_png};
use crate::ok5::{extract_pdf_from_zip, extract_pdf_text, format_ok5_report, parse_ok5_text};
use crate::tax::{
    active_reporting_quarter, compute_quarter_summary, date_to_quarter, export_csv,
    format_context_for_ai, format_minor, format_uah, kyiv_now, prev_quarter_start, round2,
    upcoming_deadlines,
};
use crate::telegram::{
    escape_html, main_keyboard, BotCommand, CallbackQuery, Document, Message, TelegramClient,
};
use crate::xml_decl::generate_f0103309_xml;

pub struct EphemeralKep {
    pub key_bytes: Vec<u8>,
    pub created_at: Instant,
}

#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    pub db: Db,
    pub nbu: NbuClient,
    pub mono: MonobankService,
    pub cipher: TokenCipher,
    pub gemini: Option<GeminiClient>,
    pub tg: TelegramClient,
    pub ephemeral_keps: Arc<Mutex<HashMap<i64, EphemeralKep>>>,
}

pub fn bot_commands() -> Vec<BotCommand> {
    vec![
        BotCommand { command: "start".into(), description: "Почати роботу та налаштувати ФОП".into() },
        BotCommand { command: "status".into(), description: "Зведення, податки й ліміт".into() },
        BotCommand { command: "settings".into(), description: "Налаштування (Monobank, група, ЄСВ)".into() },
        BotCommand { command: "sync".into(), description: "Синхронізація Monobank (швидка / повна)".into() },
        BotCommand { command: "sync_year".into(), description: "Завантажити весь рік із Monobank".into() },
        BotCommand { command: "declaration".into(), description: "Цифри для декларації в Дії / ЕКПП".into() },
        BotCommand { command: "pay".into(), description: "НБУ QR-коди для оплати податків".into() },
        BotCommand { command: "xml".into(), description: "XML-декларація F0103309 для ЕКПП".into() },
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

fn is_allowed(config: &Config, user_id: i64) -> bool {
    config.allowed_telegram_ids.is_empty() || config.allowed_telegram_ids.contains(&user_id)
}

pub async fn handle_message(state: Arc<AppState>, msg: Message) {
    let chat_id = msg.chat.id;
    let message_id = msg.message_id;
    let (user_id, username, first_name) = match msg.from.as_ref() {
        Some(u) => (
            u.id,
            u.username.as_deref().unwrap_or(""),
            u.first_name.as_str(),
        ),
        None => (chat_id, "", ""),
    };

    if !is_allowed(&state.config, user_id) {
        warn!("Unauthorized Telegram access attempt from user_id={}", user_id);
        return;
    }

    let (mut user, _is_new) = match state
        .db
        .get_or_create_user(user_id, chat_id, username, first_name)
    {
        Ok(v) => v,
        Err(e) => {
            error!("DB get_or_create_user failed: {:#}", e);
            send_err(&state, chat_id, "Тимчасова помилка бази даних.").await;
            return;
        }
    };

    // Allow bottom keyboard buttons and navigation slash commands to ALWAYS escape any pending input state
    let early_raw_text = msg.text.as_deref().unwrap_or("").trim();
    let mapped_button = match early_raw_text {
        "📊 Статус" => Some("/status"),
        "🔄 Синхр. Mono" => Some("/sync"),
        "📝 Декларація" => Some("/declaration"),
        "📅 Дедлайни" => Some("/deadlines"),
        "📋 Операції" => Some("/txs"),
        "⚙️ Налаштування" => Some("/settings"),
        _ => None,
    };
    let is_nav_slash = early_raw_text.starts_with('/') && {
        let cmd_word = early_raw_text
            .split_whitespace()
            .next()
            .unwrap_or("")
            .split('@')
            .next()
            .unwrap_or("")
            .to_lowercase();
        matches!(
            cmd_word.as_str(),
            "/cancel"
                | "/start"
                | "/help"
                | "/settings"
                | "/status"
                | "/sync"
                | "/sync_year"
                | "/quarter"
                | "/declaration"
                | "/pay"
                | "/xml"
                | "/txs"
                | "/deadlines"
                | "/export"
                | "/clear"
                | "/admin_stats"
        )
    };

    if !user.pending_action.is_empty() && (mapped_button.is_some() || is_nav_slash) {
        let was_kep = user.pending_action == "awaiting_kep_file"
            || user.pending_action == "awaiting_kep_password";
        if was_kep {
            let mut map = state.ephemeral_keps.lock().await;
            if let Some(mut old) = map.remove(&user_id) {
                old.key_bytes.fill(0);
            }
        }
        let _ = state.db.set_pending_action(user_id, "");
        user.pending_action.clear();

        if early_raw_text.eq_ignore_ascii_case("/cancel") {
            let note = if was_kep {
                "Вхід через КЕП скасовано. Ключ стерто з оперативної пам'яті."
            } else {
                "Активну дію скасовано."
            };
            let _ = state
                .tg
                .send_message(chat_id, note, None, Some(main_keyboard()))
                .await;
            return;
        }
    }

    // Handle ephemeral KEP file upload BEFORE normal PDF/ZIP handlers
    if user.pending_action == "awaiting_kep_file" {
        if let Some(doc) = msg.document.clone() {
            state.tg.delete_message(chat_id, message_id).await;
            handle_kep_file_upload(&state, &user, &doc).await;
            return;
        }
        send_err(
            &state,
            chat_id,
            "Надішли файлом свій КЕП (наприклад .jks, Key-6.dat, .pfx, .pk8, .zs2 або .zip з ключем + .cer) або натисни будь-яку кнопку меню.",
        )
        .await;
        return;
    }

    // Handle uploaded PDF or ZIP documents (ОК-5, Витяг ЄП, or requisites PDF/ZIP from Diia/PFU)
    if let Some(doc) = msg.document.clone() {
        let mime_lower = doc.mime_type.as_deref().unwrap_or("").to_lowercase();
        let name_lower = doc.file_name.as_deref().unwrap_or("").to_lowercase();
        let is_pdf = mime_lower == "application/pdf" || name_lower.ends_with(".pdf");
        let is_zip = mime_lower == "application/zip"
            || mime_lower == "application/x-zip-compressed"
            || name_lower.ends_with(".zip");
        if is_pdf || is_zip {
            handle_pdf_document(&state, &user, &doc, is_zip && !is_pdf).await;
            return;
        }
    }

    // Handle uploaded screenshots/photos (tax requisites or certificate screenshot)
    if let Some(photos) = msg.photo.clone() {
        if let Some(best) = photos.iter().max_by_key(|p| p.file_size.unwrap_or(0)) {
            handle_photo_autofill(&state, &user, &best.file_id).await;
            return;
        }
    }

    let raw_text = msg.text.unwrap_or_default().trim().to_string();
    if raw_text.is_empty() {
        return;
    }

    // Handle pending stateful inputs first (e.g. Monobank token or custom limit)
    if user.pending_action == "awaiting_mono_token" {
        // Delete user's token message from chat immediately for security
        state.tg.delete_message(chat_id, message_id).await;

        if raw_text.eq_ignore_ascii_case("/cancel") {
            let _ = state.db.set_pending_action(user_id, "");
            let _ = state
                .tg
                .send_message(
                    chat_id,
                    "Підключення Monobank скасовано.",
                    None,
                    Some(main_keyboard()),
                )
                .await;
            return;
        }
        handle_mono_token_input(&state, &user, &raw_text).await;
        return;
    }

    if user.pending_action == "awaiting_custom_limit" {
        if raw_text.eq_ignore_ascii_case("/cancel") {
            let _ = state.db.set_pending_action(user_id, "");
            let _ = state
                .tg
                .send_message(
                    chat_id,
                    "Зміну ліміту скасовано.",
                    None,
                    Some(main_keyboard()),
                )
                .await;
            return;
        }
        handle_custom_limit_input(&state, &user, &raw_text).await;
        return;
    }

    if user.pending_action == "awaiting_taxpayer_profile" {
        if raw_text.eq_ignore_ascii_case("/cancel") {
            let _ = state.db.set_pending_action(user_id, "");
            let _ = state
                .tg
                .send_message(chat_id, "Заповнення профілю скасовано.", None, Some(main_keyboard()))
                .await;
            return;
        }
        handle_taxpayer_profile_input(&state, &user, &raw_text).await;
        return;
    }

    if user.pending_action == "awaiting_kep_password" {
        // Delete password message from chat immediately
        state.tg.delete_message(chat_id, message_id).await;
        if raw_text.eq_ignore_ascii_case("/cancel") {
            let mut map = state.ephemeral_keps.lock().await;
            if let Some(mut old) = map.remove(&user_id) {
                old.key_bytes.fill(0);
            }
            let _ = state.db.set_pending_action(user_id, "");
            let _ = state
                .tg
                .send_message(
                    chat_id,
                    "Вхід через КЕП скасовано. Ключ стерто з оперативної пам'яті.",
                    None,
                    Some(main_keyboard()),
                )
                .await;
            return;
        }
        handle_kep_password_input(&state, &user, &raw_text).await;
        return;
    }

    if user.pending_action == "awaiting_esv_overpay" {
        if raw_text.eq_ignore_ascii_case("/cancel") {
            let _ = state.db.set_pending_action(user_id, "");
            let _ = state
                .tg
                .send_message(chat_id, "Зміну переплати ЄСВ скасовано.", None, Some(main_keyboard()))
                .await;
            return;
        }
        handle_esv_overpay_input(&state, &user, &raw_text).await;
        return;
    }

    if user.pending_action == "awaiting_req_autofill" {
        if raw_text.eq_ignore_ascii_case("/cancel") {
            let _ = state.db.set_pending_action(user_id, "");
            let _ = state
                .tg
                .send_message(chat_id, "Автозаповнення скасовано.", None, Some(main_keyboard()))
                .await;
            return;
        }
        handle_req_autofill_text(&state, &user, &raw_text).await;
        return;
    }

    if let Some(kind) = user.pending_action.strip_prefix("awaiting_req_") {
        let kind_owned = kind.to_string();
        if raw_text.eq_ignore_ascii_case("/cancel") {
            let _ = state.db.set_pending_action(user_id, "");
            let _ = state
                .tg
                .send_message(chat_id, "Введення реквізитів скасовано.", None, Some(main_keyboard()))
                .await;
            return;
        }
        handle_tax_requisite_input(&state, &user, &kind_owned, &raw_text).await;
        return;
    }

    // Map keyboard buttons to commands
    let text = match raw_text.as_str() {
        "📊 Статус" => "/status".to_string(),
        "🔄 Синхр. Mono" => "/sync".to_string(),
        "📝 Декларація" => "/declaration".to_string(),
        "📅 Дедлайни" => "/deadlines".to_string(),
        "📋 Операції" => "/txs".to_string(),
        "⚙️ Налаштування" => "/settings".to_string(),
        other => other.to_string(),
    };

    if text.starts_with('/') {
        let mut parts = text.split_whitespace();
        let cmd_raw = parts.next().unwrap_or("");
        let cmd = cmd_raw.split('@').next().unwrap_or("").to_lowercase();
        let args: Vec<&str> = parts.collect();

        match cmd.as_str() {
            "/start" => cmd_start(&state, &user).await,
            "/help" => cmd_help(&state, chat_id).await,
            "/settings" => send_settings_message(&state, &user, None).await,
            "/status" => cmd_status(&state, &user).await,
            "/quarter" => cmd_quarter(&state, &user, &args).await,
            "/declaration" => cmd_declaration(&state, &user, &args).await,
            "/pay" => cmd_pay(&state, &user, &args).await,
            "/xml" => cmd_xml(&state, &user, &args).await,
            "/sync" => cmd_sync(state.clone(), user, &args).await,
            "/sync_year" => cmd_sync_year(state.clone(), user, &args).await,
            "/txs" => cmd_txs(&state, &user, &args).await,
            "/toggle" => cmd_toggle(&state, &user, &args).await,
            "/fee" => cmd_fee(&state, &user, &args).await,
            "/add" => cmd_add(&state, &user, &args).await,
            "/export" => cmd_export(&state, &user, &args).await,
            "/deadlines" => cmd_deadlines(&state, &user).await,
            "/clear" => cmd_clear(&state, &user).await,
            "/cancel" => {
                let _ = state.db.set_pending_action(user_id, "");
                let _ = state
                    .tg
                    .send_message(chat_id, "Активну дію скасовано.", None, Some(main_keyboard()))
                    .await;
            }
            "/admin_stats" => cmd_admin_stats(&state, &user).await,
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
        handle_ai_chat(&state, &user, &text).await;
    }
}

pub async fn handle_callback_query(state: Arc<AppState>, cb: CallbackQuery) {
    let user_id = cb.from.id;
    let username = cb.from.username.as_deref().unwrap_or("");
    let first_name = cb.from.first_name.as_str();
    let Some(msg) = cb.message.as_ref() else {
        state.tg.answer_callback_query(&cb.id, None).await;
        return;
    };
    let chat_id = msg.chat.id;
    let message_id = msg.message_id;
    let data = cb.data.unwrap_or_default();

    if !is_allowed(&state.config, user_id) {
        state.tg.answer_callback_query(&cb.id, Some("Доступ обмежено")).await;
        return;
    }

    let (user, _) = match state
        .db
        .get_or_create_user(user_id, chat_id, username, first_name)
    {
        Ok(v) => v,
        Err(e) => {
            error!("DB error in callback: {:#}", e);
            state.tg.answer_callback_query(&cb.id, Some("Помилка БД")).await;
            return;
        }
    };

    state.tg.answer_callback_query(&cb.id, None).await;

    match data.as_str() {
        "cb:settings" => {
            let _ = state.db.set_pending_action(user_id, "");
            if let Ok(Some(fresh)) = state.db.get_user(user_id) {
                send_settings_message(&state, &fresh, Some(message_id)).await;
            }
        }
        "cb:help" => {
            cmd_help(&state, chat_id).await;
        }
        "cb:group_menu" => {
            send_group_menu(&state, &user, message_id).await;
        }
        "cb:set_group:3_5" => {
            let _ = state
                .db
                .set_fop_profile(user_id, 3, false, 5.0, 1.0, DEFAULT_LIMIT_GROUP_3);
            if let Ok(Some(fresh)) = state.db.get_user(user_id) {
                send_settings_message(&state, &fresh, Some(message_id)).await;
            }
        }
        "cb:set_group:3_3" => {
            let _ = state
                .db
                .set_fop_profile(user_id, 3, true, 3.0, 1.0, DEFAULT_LIMIT_GROUP_3);
            if let Ok(Some(fresh)) = state.db.get_user(user_id) {
                send_settings_message(&state, &fresh, Some(message_id)).await;
            }
        }
        "cb:set_group:2" => {
            let _ = state
                .db
                .set_fop_profile(user_id, 2, false, 0.0, 0.0, DEFAULT_LIMIT_GROUP_2);
            if let Ok(Some(fresh)) = state.db.get_user(user_id) {
                send_settings_message(&state, &fresh, Some(message_id)).await;
            }
        }
        "cb:set_group:1" => {
            let _ = state
                .db
                .set_fop_profile(user_id, 1, false, 0.0, 0.0, DEFAULT_LIMIT_GROUP_1);
            if let Ok(Some(fresh)) = state.db.get_user(user_id) {
                send_settings_message(&state, &fresh, Some(message_id)).await;
            }
        }
        "cb:esv_menu" => {
            send_esv_menu(&state, &user, message_id).await;
        }
        "cb:set_esv:0" => {
            let _ = state.db.set_esv_exempt(user_id, false);
            if let Ok(Some(fresh)) = state.db.get_user(user_id) {
                send_settings_message(&state, &fresh, Some(message_id)).await;
            }
        }
        "cb:set_esv:1" => {
            let _ = state.db.set_esv_exempt(user_id, true);
            if let Ok(Some(fresh)) = state.db.get_user(user_id) {
                send_settings_message(&state, &fresh, Some(message_id)).await;
            }
        }
        "cb:req_menu" => {
            send_requisites_menu(&state, &user, Some(message_id)).await;
        }
        "cb:set_req:ep" | "cb:set_req:vz" | "cb:set_req:esv" => {
            let kind = &data["cb:set_req:".len()..];
            let label = tax_kind_label(kind);
            let _ = state.db.set_pending_action(user_id, &format!("awaiting_req_{}", kind));
            let text = format!(
                "<b>💳 Реквізити для {}</b>\n\n\
                Надішли 3 рядки (по одному значенню на рядок):\n\
                <code>IBAN (29 символів, UA...)</code>\n\
                <code>ЄДРПОУ (8 цифр)</code>\n\
                <code>Назва отримувача (ГУК / ДПС)</code>\n\n\
                <i>Актуальні бюджетні рахунки бери в cabinet.tax.gov.ua → Стан розрахунків з бюджетом.</i>",
                label
            );
            let markup = json!({
                "inline_keyboard": [
                    [{ "text": "❌ Скасувати", "callback_data": "cb:req_menu" }]
                ]
            });
            let _ = state
                .tg
                .edit_message_text(chat_id, message_id, &text, Some("HTML"), Some(markup))
                .await;
        }
        "cb:dps_kep_prompt" => {
            let _ = state.db.set_pending_action(user_id, "awaiting_kep_file");
            let text = "<b>🔑 Автопідтяг із кабінету ДПС (одноразовий КЕП у RAM)</b>\n\n\
                Бот сам зайде в <code>cabinet.tax.gov.ua</code> і завантажить:\n\
                • <b>Профіль:</b> ПІБ, ІПН, код ДПІ, КВЕД, групу і ставку\n\
                • <b>Бюджетні IBAN-рахунки</b> для ЄП, ВЗ та ЄСВ\n\
                • <b>Стан розрахунків:</b> переплати й борги (зокрема переплату по ЄСВ!)\n\n\
                🔒 <b>Безпека:</b> файл ключа і пароль <b>НЕ зберігаються на диску</b> — обидва повідомлення миттєво видаляються з чату, ключ використовується лише в оперативній пам'яті (TTL 3 хв) і одразу стирається після запиту.\n\n\
                <b>Крок 1/2:</b> надішли файл свого КЕП (<code>.jks</code>, <code>Key-6.dat</code>, <code>.pfx</code>, <code>.pk8</code>, <code>.zs2</code> або <code>.zip</code> з ключем + <code>.cer</code>).";
            let markup = json!({
                "inline_keyboard": [
                    [{ "text": "❌ Скасувати", "callback_data": "cb:cancel_action" }]
                ]
            });
            let _ = state
                .tg
                .edit_message_text(chat_id, message_id, text, Some("HTML"), Some(markup))
                .await;
        }
        "cb:esv_overpay_prompt" => {
            let _ = state.db.set_pending_action(user_id, "awaiting_esv_overpay");
            let text = format!(
                "<b>💰 Переплата ЄСВ у ДПС</b>\n\n\
                Поточне значення: <b>{}</b>\n\n\
                Надішли суму переплати по ЄСВ у гривнях (наприклад: <code>11414.04</code> або <code>0</code>).\n\
                Вона автоматично відніматиметься при перевірці ОК-5 і в <code>/pay</code>.",
                format_uah(user.esv_overpayment_uah)
            );
            let markup = json!({
                "inline_keyboard": [
                    [{ "text": "❌ Скасувати", "callback_data": "cb:esv_menu" }]
                ]
            });
            let _ = state
                .tg
                .edit_message_text(chat_id, message_id, &text, Some("HTML"), Some(markup))
                .await;
        }
        "cb:profile_menu" => {
            send_profile_menu(&state, &user, Some(message_id)).await;
        }
        "cb:autofill_menu" => {
            let _ = state.db.set_pending_action(user_id, "");
            send_autofill_menu(&state, &user, Some(message_id)).await;
        }
        "cb:upload_ok5_prompt" => {
            let _ = state.db.set_pending_action(user_id, "");
            let text = "<b>🛡 Завантаж довідку ОК-5 (PDF або ZIP)</b>\n\n\
                1. У Дії: <i>Послуги → Довідки та витяги → ОК-5</i> (або на portal.pfu.gov.ua).\n\
                2. Перешли або прикріпи <b>PDF або ZIP-архів</b> прямо сюди в чат (архів із .p7s теж підтримується).\n\n\
                Я автоматично:\n\
                • перевірю сплату ЄСВ за всі 12 місяців;\n\
                • підтягну твої <b>ПІБ</b> та <b>ІПН</b> у профіль для XML.";
            let markup = json!({
                "inline_keyboard": [
                    [{ "text": "⬅️ Назад", "callback_data": "cb:autofill_menu" }]
                ]
            });
            let _ = state
                .tg
                .edit_message_text(chat_id, message_id, text, Some("HTML"), Some(markup))
                .await;
        }
        "cb:upload_vytyah_prompt" => {
            let _ = state.db.set_pending_action(user_id, "");
            let text = "<b>📋 Завантаж Витяг платника ЄП (PDF або ZIP)</b>\n\n\
                1. У Дії або на <i>cabinet.tax.gov.ua</i> завантаж <b>Витяг з реєстру платників єдиного податку</b> (PDF або ZIP).\n\
                2. Перешли або прикріпи файл прямо сюди в чат.\n\n\
                Я автоматично заповню:\n\
                • <b>ПІБ</b>, <b>ІПН</b>, <b>групу ФОП</b>, <b>ставку</b>, <b>КВЕД</b> і (якщо вказано) <b>код ДПІ</b>.";
            let markup = json!({
                "inline_keyboard": [
                    [{ "text": "⬅️ Назад", "callback_data": "cb:autofill_menu" }]
                ]
            });
            let _ = state
                .tg
                .edit_message_text(chat_id, message_id, text, Some("HTML"), Some(markup))
                .await;
        }
        "cb:upload_req_prompt" => {
            let _ = state.db.set_pending_action(user_id, "awaiting_req_autofill");
            let text = "<b>📸 Завантаж скріншот або текст реквізитів</b>\n\n\
                Відкрий <i>cabinet.tax.gov.ua → Стан розрахунків з бюджетом</i> (або реквізити у Дії) та просто надішли сюди:\n\
                • <b>скріншот</b> (фото) з IBAN / ЄДРПОУ, АБО\n\
                • <b>скопійований текст</b> із рахунками ЄП / ВЗ / ЄСВ.\n\n\
                Я сам розберу всі рахунки і збережу їх для генерації НБУ QR-кодів!";
            let markup = json!({
                "inline_keyboard": [
                    [{ "text": "❌ Скасувати", "callback_data": "cb:autofill_menu" }]
                ]
            });
            let _ = state
                .tg
                .edit_message_text(chat_id, message_id, text, Some("HTML"), Some(markup))
                .await;
        }
        "cb:profile_prompt" => {
            let _ = state.db.set_pending_action(user_id, "awaiting_taxpayer_profile");
            let text = "<b>🪪 Профіль платника для XML (F0103309)</b>\n\n\
                Надішли 3–4 рядки:\n\
                <code>ПІБ (повністю, українською)</code>\n\
                <code>ІПН / РНОКПП (10 цифр)</code>\n\
                <code>Код ДПІ (4 цифри, наприклад 2650)</code>\n\
                <code>Основний КВЕД (необов'язково, за замовч. 62.01)</code>\n\n\
                <i>Код ДПІ можна подивитись у шапці Електронного кабінету (C_REG + C_RAJ).</i>";
            let markup = json!({
                "inline_keyboard": [
                    [{ "text": "❌ Скасувати", "callback_data": "cb:profile_menu" }]
                ]
            });
            let _ = state
                .tg
                .edit_message_text(chat_id, message_id, &text, Some("HTML"), Some(markup))
                .await;
        }
        "cb:pay_decl_current" => {
            cmd_pay(&state, &user, &[]).await;
        }
        other if other.starts_with("cb:pay_decl:") => {
            let rest = &other["cb:pay_decl:".len()..];
            let parts: Vec<&str> = rest.split(':').collect();
            cmd_pay(&state, &user, &parts).await;
        }
        other if other.starts_with("cb:xml_decl:") => {
            let rest = &other["cb:xml_decl:".len()..];
            let parts: Vec<&str> = rest.split(':').collect();
            cmd_xml(&state, &user, &parts).await;
        }
        "cb:mono_menu" => {
            send_mono_menu(&state, &user, message_id).await;
        }
        "cb:mono_connect_prompt" => {
            let _ = state.db.set_pending_action(user_id, "awaiting_mono_token");
            let text = "<b>🏦 Підключення Monobank</b>\n\n\
                1. Відкрий https://api.monobank.ua/ та підтвердь вхід у додатку Monobank.\n\
                2. Натисни <b>«Активувати»</b> і скопіюй персональний токен.\n\
                3. Надішли цей токен мені наступним повідомленням.\n\n\
                🔒 <b>Безпека:</b> я <b>одразу видалю твоє повідомлення</b> з чату і збережу токен у базі зашифрованим (AES-256-GCM). Ти можеш відключити його будь-коли в налаштуваннях.";
            let markup = json!({
                "inline_keyboard": [
                    [{ "text": "❌ Скасувати", "callback_data": "cb:cancel_action" }]
                ]
            });
            let _ = state
                .tg
                .edit_message_text(chat_id, message_id, text, Some("HTML"), Some(markup))
                .await;
        }
        "cb:mono_disconnect" => {
            let _ = state.db.clear_monobank_connection(user_id);
            if let Ok(Some(fresh)) = state.db.get_user(user_id) {
                send_mono_menu(&state, &fresh, message_id).await;
            }
        }
        "cb:limit_prompt" => {
            let _ = state.db.set_pending_action(user_id, "awaiting_custom_limit");
            let text = format!(
                "<b>📏 Річний ліміт доходу</b>\n\n\
                Поточне значення: <b>{}</b>\n\n\
                Надішли нове значення у гривнях (наприклад: <code>10091049</code>).",
                format_uah(user.annual_limit_uah)
            );
            let markup = json!({
                "inline_keyboard": [
                    [{ "text": "❌ Скасувати", "callback_data": "cb:cancel_action" }]
                ]
            });
            let _ = state
                .tg
                .edit_message_text(chat_id, message_id, &text, Some("HTML"), Some(markup))
                .await;
        }
        "cb:toggle_autosync" => {
            let _ = state.db.set_auto_sync(user_id, !user.auto_sync_enabled);
            if let Ok(Some(fresh)) = state.db.get_user(user_id) {
                send_settings_message(&state, &fresh, Some(message_id)).await;
            }
        }
        "cb:toggle_reminders" => {
            let _ = state.db.set_reminders(user_id, !user.reminders_enabled);
            if let Ok(Some(fresh)) = state.db.get_user(user_id) {
                send_settings_message(&state, &fresh, Some(message_id)).await;
            }
        }
        "cb:export_csv" => {
            cmd_export(&state, &user, &[]).await;
        }
        "cb:sync_fast" => {
            run_sync(state.clone(), user, SyncMode::Fast).await;
        }
        "cb:sync_full" | "cb:sync_30" => {
            run_sync(state.clone(), user, SyncMode::Full).await;
        }
        "cb:sync_year" => {
            let y_str = kyiv_now().date_naive().format("%Y").to_string();
            cmd_sync_year(state.clone(), user, &[y_str.as_str()]).await;
        }
        other if other.starts_with("cb:sync_year:") => {
            let y_str = &other["cb:sync_year:".len()..];
            cmd_sync_year(state.clone(), user, &[y_str]).await;
        }
        "cb:reset_confirm" => {
            let text = "<b>⚠️ Підтвердження очищення</b>\n\n\
                Ти впевнений, що хочеш видалити всі свої операції, рахунки, токен Monobank та історію AI-чату? Цю дію неможливо скасувати.";
            let markup = json!({
                "inline_keyboard": [
                    [{ "text": "🗑 Так, видалити мої дані", "callback_data": "cb:reset_execute" }],
                    [{ "text": "❌ Скасувати", "callback_data": "cb:settings" }]
                ]
            });
            let _ = state
                .tg
                .edit_message_text(chat_id, message_id, text, Some("HTML"), Some(markup))
                .await;
        }
        "cb:reset_execute" => {
            let _ = state.db.delete_user_financial_data(user_id);
            let text = "✅ Усі твої фінансові дані, підключення Monobank та історію AI-чату видалено.";
            let markup = json!({
                "inline_keyboard": [
                    [{ "text": "⚙️ Відкрити налаштування", "callback_data": "cb:settings" }]
                ]
            });
            let _ = state
                .tg
                .edit_message_text(chat_id, message_id, text, Some("HTML"), Some(markup))
                .await;
        }
        "cb:cancel_action" => {
            let _ = state.db.set_pending_action(user_id, "");
            if let Ok(Some(fresh)) = state.db.get_user(user_id) {
                send_settings_message(&state, &fresh, Some(message_id)).await;
            }
        }
        _ => {}
    }
}

async fn cmd_start(state: &AppState, user: &UserSettings) {
    let welcome = "<b>🤖 Вітаю! Я — твій персональний AI-бухгалтер для ФОП</b>\n\n\
        Підтримую 1, 2 та 3 групу ФОП:\n\
        • Автосинхронізація ФОП-рахунків <b>Monobank</b> (USD / EUR / UAH)\n\
        • Автоматичний курс НБУ на дату зарахування валюти\n\
        • Захист від подвійного обліку продажу валюти\n\
        • Розрахунок ЄП, ВЗ, залишку річного ліміту та даних для декларації\n\
        • Нагадування про дедлайни та перевірку ОК-5\n\
        • AI-чат (Gemini), який знає твої реальні цифри\n\n\
        🔒 Дані кожного користувача ізольовані, а токени Monobank шифруються AES-256.";

    let _ = state
        .tg
        .send_message(user.chat_id, welcome, Some("HTML"), Some(main_keyboard()))
        .await;

    let setup_text = if user.has_monobank() {
        format!(
            "<b>Твій профіль:</b> {}\nMonobank: ✅ підключено\n\nМожеш відкрити налаштування або натиснути <b>📊 Статус</b>.",
            escape_html(&user.profile_label())
        )
    } else {
        "<b>Швидке налаштування (1 хвилина):</b>\n\
        1. Обери свою групу ФОП, ставку і статус ЄСВ.\n\
        2. Підключи Monobank прямо тут у чаті (або додавай доходи вручну через /add)."
            .to_string()
    };

    let markup = json!({
        "inline_keyboard": [
            [{ "text": "🏦 Підключити Monobank", "callback_data": "cb:mono_menu" }],
            [{ "text": "🔑 Кабінет ДПС (КЕП — автопідтяг усього)", "callback_data": "cb:dps_kep_prompt" }],
            [{ "text": "📄 Автозаповнити з довідок / фото", "callback_data": "cb:autofill_menu" }],
            [{ "text": "⚙️ Налаштувати ФОП (група, ставка, ЄСВ)", "callback_data": "cb:settings" }],
            [{ "text": "❓ Як це працює", "callback_data": "cb:help" }]
        ]
    });
    let _ = state
        .tg
        .send_message(user.chat_id, &setup_text, Some("HTML"), Some(markup))
        .await;
}

async fn cmd_help(state: &AppState, chat_id: i64) {
    let text = "<b>📖 Довідка по командах</b>\n\n\
        /settings — налаштування (Monobank, група ФОП, ЄСВ, ліміт, сповіщення)\n\
        /status — поточний період, податки й ліміт\n\
        /quarter [рік] [1-4] — звіт за квартал\n\
        /declaration [рік] [1-4] — цифри для Дії / ЕКПП\n\
        /pay [рік] [1-4] — НБУ QR-коди для оплати ЄП, ВЗ (і ЄСВ)\n\
        /xml [рік] [1-4] — XML-декларація F0103309 для імпорту в ЕКПП\n\
        /sync [fast|full] — синхронізація Monobank (швидка або повна)\n\
        /sync_year [рік] — завантаження всього року з Monobank\n\
        /txs [квартал] — список операцій із #ID\n\
        /toggle &lt;ID&gt; — включити/виключити операцію\n\
        /fee &lt;ID&gt; &lt;сума&gt; — додати SWIFT-комісію у валюті платежу\n\
        /add &lt;YYYY-MM-DD&gt; &lt;сума&gt; &lt;USD|EUR|UAH&gt; [коментар] — ручний дохід\n\
        /deadlines — графік подачі, сплати та ЄСВ / ОК-5\n\
        /export [рік] — завантажити CSV книгу доходів\n\
        /clear — скинути контекст AI-чату\n\n\
        🛡 <b>Автозаповнення з довідок / фото:</b> натисни /settings → <i>Автозаповнення з довідок / фото</i> або просто кинь у чат PDF (<b>ОК-5</b> / <b>Витяг ЄП</b>) чи <b>скріншот реквізитів</b> із Дії / cabinet.tax.gov.ua.\n\
        💬 Будь-яке звичайне повідомлення — запитання до <b>AI-бухгалтера (Gemini)</b>.";

    let _ = state
        .tg
        .send_message(chat_id, text, Some("HTML"), Some(main_keyboard()))
        .await;
}

async fn send_settings_message(
    state: &AppState,
    user: &UserSettings,
    edit_message_id: Option<i64>,
) {
    let accounts = state.db.list_user_accounts(user.user_id).unwrap_or_default();
    let mono_line = if user.has_monobank() {
        let sync_note = if user.last_mono_sync.is_empty() {
            "ще не синхронізовано".to_string()
        } else {
            format!("синхр. {}", user.last_mono_sync)
        };
        format!("✅ підключено ({} рах., {})", accounts.len(), sync_note)
    } else {
        "❌ не підключено".to_string()
    };

    let esv_line = if user.esv_exempt {
        "звільнений (гіг-контракт / робота / пільга)"
    } else {
        "плачу сам (~5 707.02 грн/кв)"
    };

    let req_ready = user.has_tax_requisite("ep") && user.has_tax_requisite("vz");
    let xml_ready = user.has_taxpayer_profile();

    let text = format!(
        "<b>⚙️ Налаштування твого ФОП</b>\n\n\
        • <b>Профіль:</b> {}\n\
        • <b>ЄСВ:</b> {}\n\
        • <b>Річний ліміт:</b> {}\n\
        • <b>Monobank:</b> {}\n\
        • <b>Реквізити для QR-оплати:</b> {}\n\
        • <b>Профіль для XML:</b> {}\n\
        • <b>Авто-синхронізація:</b> {}\n\
        • <b>Нагадування:</b> {}",
        escape_html(&user.profile_label()),
        esv_line,
        format_uah(user.annual_limit_uah),
        escape_html(&mono_line),
        if req_ready { "✅ заповнено" } else { "⚠️ не задано" },
        if xml_ready { "✅ заповнено" } else { "⚠️ не задано" },
        if user.auto_sync_enabled { "✅ увімкнено" } else { "❌ вимкнено" },
        if user.reminders_enabled { "✅ увімкнено" } else { "❌ вимкнено" },
    );

    let markup = json!({
        "inline_keyboard": [
            [{ "text": "🏦 Monobank (підключити / статус)", "callback_data": "cb:mono_menu" }],
            [{ "text": "🔑 Кабінет ДПС (КЕП — автопідтяг усього)", "callback_data": "cb:dps_kep_prompt" }],
            [{ "text": "📄 Автозаповнити з довідок / фото", "callback_data": "cb:autofill_menu" }],
            [
                { "text": "💳 Реквізити податків (IBAN)", "callback_data": "cb:req_menu" },
                { "text": "🪪 Профіль для XML", "callback_data": "cb:profile_menu" }
            ],
            [{ "text": "🏷️ Група та ставка ФОП", "callback_data": "cb:group_menu" }],
            [{ "text": "🛡 ЄСВ (сам / пільга)", "callback_data": "cb:esv_menu" }],
            [{ "text": "📏 Змінити річний ліміт", "callback_data": "cb:limit_prompt" }],
            [
                {
                    "text": format!("🔄 Авто-синхр.: {}", if user.auto_sync_enabled { "✅" } else { "❌" }),
                    "callback_data": "cb:toggle_autosync"
                },
                {
                    "text": format!("🔔 Нагад.: {}", if user.reminders_enabled { "✅" } else { "❌" }),
                    "callback_data": "cb:toggle_reminders"
                }
            ],
            [
                { "text": "📥 Експорт CSV", "callback_data": "cb:export_csv" },
                { "text": "🗑 Очистити дані", "callback_data": "cb:reset_confirm" }
            ]
        ]
    });

    if let Some(mid) = edit_message_id {
        let _ = state
            .tg
            .edit_message_text(user.chat_id, mid, &text, Some("HTML"), Some(markup))
            .await;
    } else {
        let _ = state
            .tg
            .send_message(user.chat_id, &text, Some("HTML"), Some(markup))
            .await;
    }
}

async fn send_group_menu(state: &AppState, user: &UserSettings, message_id: i64) {
    let text = format!(
        "<b>🏷️ Обери групу та ставку ФОП</b>\n\nПоточний вибір: <b>{}</b>\n\n<i>При зміні групи річний ліміт автоматично оновлюється до базового для цієї групи (2026).</i>",
        escape_html(&user.profile_label())
    );
    let markup = json!({
        "inline_keyboard": [
            [{ "text": "3 група — 5% ЄП + 1% ВЗ (без ПДВ)", "callback_data": "cb:set_group:3_5" }],
            [{ "text": "3 група — 3% ЄП + 1% ВЗ (+ ПДВ)", "callback_data": "cb:set_group:3_3" }],
            [{ "text": "2 група (фікс. ЄП + ВЗ)", "callback_data": "cb:set_group:2" }],
            [{ "text": "1 група (фікс. ЄП + ВЗ)", "callback_data": "cb:set_group:1" }],
            [{ "text": "⬅️ Назад", "callback_data": "cb:settings" }]
        ]
    });
    let _ = state
        .tg
        .edit_message_text(user.chat_id, message_id, &text, Some("HTML"), Some(markup))
        .await;
}

async fn send_esv_menu(state: &AppState, user: &UserSettings, message_id: i64) {
    let cur = if user.esv_exempt {
        "Звільнений (гіг-контракт / робота / пільга)"
    } else {
        "Плачу ЄСВ сам"
    };
    let text = format!(
        "<b>🛡 Статус ЄСВ «за себе»</b>\n\n\
        Поточний вибір: <b>{}</b>\n\
        Переплата ЄСВ у ДПС: <b>{}</b>\n\n\
        Якщо за тебе мінімальний ЄСВ платить роботодавець або резидент Дія.City (гіг-контракт), чи ти маєш пільгу (пенсіонер / інвалідність) — обери «Звільнений», і бот замість квартальних оплат нагадуватиме перевірити довідку ОК-5 у січні.",
        cur,
        format_uah(user.esv_overpayment_uah)
    );
    let markup = json!({
        "inline_keyboard": [
            [{ "text": "Плачу ЄСВ сам (5 707.02 грн/кв)", "callback_data": "cb:set_esv:0" }],
            [{ "text": "Звільнений (гіг-контракт / робота / пільга)", "callback_data": "cb:set_esv:1" }],
            [{ "text": "💰 Задати переплату ЄСВ", "callback_data": "cb:esv_overpay_prompt" }],
            [{ "text": "⬅️ Назад", "callback_data": "cb:settings" }]
        ]
    });
    let _ = state
        .tg
        .edit_message_text(user.chat_id, message_id, &text, Some("HTML"), Some(markup))
        .await;
}

async fn send_mono_menu(state: &AppState, user: &UserSettings, message_id: i64) {
    let accounts = state.db.list_user_accounts(user.user_id).unwrap_or_default();
    let mut text = String::from("<b>🏦 Інтеграція Monobank</b>\n\n");

    let markup = if user.has_monobank() {
        text.push_str("Статус: <b>✅ Підключено</b> (токен зашифровано AES-256)\n");
        if !user.last_mono_sync.is_empty() {
            text.push_str(&format!("Остання синхронізація: {}\n", escape_html(&user.last_mono_sync)));
        }
        if !accounts.is_empty() {
            text.push_str("\n<b>Знайдені ФОП-рахунки:</b>\n");
            for a in &accounts {
                text.push_str(&format!(
                    "• {} — баланс {}\n",
                    currency_label(a.currency_code),
                    format_minor(a.balance, a.currency_code)
                ));
            }
        }
        json!({
            "inline_keyboard": [
                [
                    { "text": "⚡ Швидка синхр.", "callback_data": "cb:sync_fast" },
                    { "text": "🔄 Повна (з мин. кв.)", "callback_data": "cb:sync_full" }
                ],
                [{ "text": "📥 Завантажити рік", "callback_data": "cb:sync_year" }],
                [{ "text": "🔗 Оновити токен", "callback_data": "cb:mono_connect_prompt" }],
                [{ "text": "🔌 Відключити Monobank", "callback_data": "cb:mono_disconnect" }],
                [{ "text": "⬅️ Назад", "callback_data": "cb:settings" }]
            ]
        })
    } else {
        text.push_str("Статус: <b>❌ Не підключено</b>\n\nПідключи свій персональний токен Monobank, щоб бот автоматично тягнув надходження ФОП, рахував курс НБУ та податки.");
        json!({
            "inline_keyboard": [
                [{ "text": "🔗 Підключити Monobank", "callback_data": "cb:mono_connect_prompt" }],
                [{ "text": "⬅️ Назад", "callback_data": "cb:settings" }]
            ]
        })
    };

    let _ = state
        .tg
        .edit_message_text(user.chat_id, message_id, &text, Some("HTML"), Some(markup))
        .await;
}

async fn handle_mono_token_input(state: &AppState, user: &UserSettings, raw_token: &str) {
    let token = raw_token.trim();
    if token.len() < 20 || token.contains(' ') {
        send_err(
            state,
            user.chat_id,
            "Це не схоже на токен Monobank. Повідомлення видалено. Надішли коректний токен з api.monobank.ua або напиши /cancel.",
        )
        .await;
        return;
    }

    let _ = state
        .tg
        .send_message(
            user.chat_id,
            "🔐 Повідомлення з токеном видалено з чату. Перевіряю доступ у Monobank...",
            None,
            None,
        )
        .await;

    match state
        .mono
        .validate_and_fetch_fop_accounts(user.user_id, token)
        .await
    {
        Ok(accounts) => {
            let encrypted = match state.cipher.encrypt(token) {
                Ok(enc) => enc,
                Err(e) => {
                    error!("Token encryption failed: {:#}", e);
                    send_err(state, user.chat_id, "Помилка шифрування токена.").await;
                    return;
                }
            };
            if let Err(e) = state.db.set_monobank_token(user.user_id, &encrypted) {
                error!("Saving token failed: {:#}", e);
                send_err(state, user.chat_id, "Не вдалося зберегти токен у БД.").await;
                return;
            }
            for acc in &accounts {
                let _ = state.db.upsert_account(
                    user.user_id,
                    &crate::db::AccountRow {
                        id: acc.id.clone(),
                        iban: acc.iban.clone(),
                        currency_code: acc.currency_code,
                        account_type: acc.account_type.clone(),
                        balance: acc.balance,
                    },
                );
            }
            let _ = state.db.set_pending_action(user.user_id, "");

            let mut msg = format!(
                "<b>✅ Monobank успішно підключено!</b>\n\nЗнайдено ФОП-рахунків: <b>{}</b>",
                accounts.len()
            );
            for acc in &accounts {
                msg.push_str(&format!(
                    "\n• {} — баланс {}",
                    currency_label(acc.currency_code),
                    format_minor(acc.balance, acc.currency_code)
                ));
            }
            if accounts.is_empty() {
                msg.push_str("\n<i>Увага: активних ФОП-рахунків (type=fop) не знайдено.</i>");
            }
            msg.push_str("\n\nНатисни кнопку нижче, щоб завантажити надходження:");

            let markup = json!({
                "inline_keyboard": [
                    [
                        { "text": "⚡ Швидка синхр.", "callback_data": "cb:sync_fast" },
                        { "text": "🔄 Повна (з мин. кв.)", "callback_data": "cb:sync_full" }
                    ],
                    [{ "text": "📥 Завантажити рік", "callback_data": "cb:sync_year" }],
                    [{ "text": "⚙️ Налаштування", "callback_data": "cb:settings" }]
                ]
            });
            let _ = state
                .tg
                .send_message(user.chat_id, &msg, Some("HTML"), Some(markup))
                .await;
        }
        Err(e) => {
            warn!("Monobank token validation failed for user {}: {:#}", user.user_id, e);
            let markup = json!({
                "inline_keyboard": [
                    [{ "text": "❌ Скасувати", "callback_data": "cb:cancel_action" }]
                ]
            });
            let _ = state
                .tg
                .send_message(
                    user.chat_id,
                    &format!(
                        "⚠️ Не вдалося підключити токен: {}\n\nСпробуй надіслати інший токен або натисни «Скасувати».",
                        escape_html(&e.to_string())
                    ),
                    Some("HTML"),
                    Some(markup),
                )
                .await;
        }
    }
}

async fn handle_custom_limit_input(state: &AppState, user: &UserSettings, raw: &str) {
    let cleaned = raw.replace([' ', '\u{00a0}'], "").replace(',', ".");
    let Ok(val) = cleaned.parse::<f64>() else {
        send_err(
            state,
            user.chat_id,
            "Некоректне число. Надішли суму в гривнях (наприклад: 10091049) або /cancel.",
        )
        .await;
        return;
    };
    if !val.is_finite() || val <= 0.0 {
        send_err(state, user.chat_id, "Ліміт має бути більшим за 0.").await;
        return;
    }

    let _ = state.db.set_annual_limit(user.user_id, round2(val));
    let _ = state.db.set_pending_action(user.user_id, "");
    if let Ok(Some(fresh)) = state.db.get_user(user.user_id) {
        let _ = state
            .tg
            .send_message(
                user.chat_id,
                &format!("✅ Новий річний ліміт збережено: <b>{}</b>", format_uah(fresh.annual_limit_uah)),
                Some("HTML"),
                None,
            )
            .await;
        send_settings_message(state, &fresh, None).await;
    }
}

async fn cmd_status(state: &AppState, user: &UserSettings) {
    let today = kyiv_now().date_naive();
    let (year, q, is_reporting) = active_reporting_quarter(today);
    let (cur_year, cur_q) = date_to_quarter(today);
    let txs = match state.db.list_transactions_by_year(user.user_id, year) {
        Ok(v) => v,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Помилка БД: {}", e)).await;
            return;
        }
    };
    let s = compute_quarter_summary(&txs, year, q, user);
    let cur_quarter_note = if (cur_year, cur_q) != (year, q) {
        let cur_txs = if cur_year == year {
            txs.clone()
        } else {
            state
                .db
                .list_transactions_by_year(user.user_id, cur_year)
                .unwrap_or_default()
        };
        let cur_s = compute_quarter_summary(&cur_txs, cur_year, cur_q, user);
        if cur_s.tx_count > 0 {
            if user.fop_group == 3 {
                format!(
                    "\n<b>Поточний Q{} {}:</b> {} (ЄП + ВЗ: {})\n",
                    cur_q,
                    cur_year,
                    format_uah(cur_s.quarter_income_uah),
                    format_uah(cur_s.total_tax_quarter_uah)
                )
            } else {
                format!(
                    "\n<b>Поточний Q{} {}:</b> {}\n",
                    cur_q,
                    cur_year,
                    format_uah(cur_s.quarter_income_uah)
                )
            }
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let last_sync = if user.last_mono_sync.is_empty() {
        "ще не було"
    } else {
        &user.last_mono_sync
    };

    let next_deadline = upcoming_deadlines(today, user)
        .into_iter()
        .next()
        .map(|d| {
            format!(
                "{} — <b>{}</b> (через {} дн.)",
                d.date,
                escape_html(&d.title),
                d.days_left
            )
        })
        .unwrap_or_else(|| "немає".to_string());

    let mono_status = if user.has_monobank() {
        "✅ підключено"
    } else {
        "❌ не підключено (/settings)"
    };
    let ai_status = if state.gemini.is_some() {
        "✅"
    } else {
        "⚠️"
    };

    let tax_block = if user.fop_group == 3 {
        format!(
            "<b>Податки за Q{}:</b>\n\
            • ЄП ({:.0}%): <b>{}</b>\n\
            • ВЗ ({:.0}%): <b>{}</b>\n\
            • Разом до сплати: <b>{}</b>\n\n",
            s.quarter,
            user.ep_percent,
            format_uah(s.ep_quarter_uah),
            user.vz_percent,
            format_uah(s.vz_quarter_uah),
            format_uah(s.total_tax_quarter_uah),
        )
    } else {
        format!(
            "<b>Податки ({} група):</b>\n• Фіксовані щомісячні внески ЄП + ВЗ (до 20 числа).\n\n",
            user.fop_group
        )
    };

    let period_suffix = if is_reporting {
        " (звітний період)"
    } else {
        ""
    };

    let text = format!(
        "<b>📊 {} — Q{} {}{}</b>\n\n\
        <b>Дохід за Q{}:</b> {}\n\
        <b>Операцій враховано:</b> {} (виключено: {})\n\n\
        {}\
        <b>З початку {} року (наростаючим):</b>\n\
        • Дохід: {}\n\
        • Ліміт використано: {:.2}% із {} (залишок {})\n\
        • ЄСВ: {}\n{}\n\
        <b>Найближчий дедлайн:</b>\n{}\n\n\
        <i>Mono: {} | Gemini: {} | Остання синхр.: {}</i>",
        escape_html(&user.profile_label()),
        s.quarter,
        s.year,
        period_suffix,
        s.quarter,
        format_uah(s.quarter_income_uah),
        s.tx_count,
        s.excluded_count,
        tax_block,
        s.year,
        format_uah(s.ytd_income_uah),
        s.limit_used_percent,
        format_uah(s.limit_uah),
        format_uah(s.limit_remaining_uah),
        if user.esv_exempt {
            if user.esv_overpayment_uah > 0.0 {
                format!("звільнений (переплата в ДПС: {})", format_uah(user.esv_overpayment_uah))
            } else {
                "звільнений (перевір ОК-5)".to_string()
            }
        } else if user.esv_overpayment_uah > 0.0 {
            format!("платить сам (переплата в ДПС: {})", format_uah(user.esv_overpayment_uah))
        } else {
            "потрібна сплата щоквартально".to_string()
        },
        cur_quarter_note,
        next_deadline,
        mono_status,
        ai_status,
        escape_html(last_sync)
    );

    let _ = state
        .tg
        .send_message(user.chat_id, &text, Some("HTML"), Some(main_keyboard()))
        .await;
}

async fn cmd_quarter(state: &AppState, user: &UserSettings, args: &[&str]) {
    let (year, q) = match parse_year_quarter(args) {
        Ok(v) => v,
        Err(msg) => {
            send_err(state, user.chat_id, &msg).await;
            return;
        }
    };
    let txs = match state.db.list_transactions_by_year(user.user_id, year) {
        Ok(v) => v,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Помилка БД: {}", e)).await;
            return;
        }
    };
    let s = compute_quarter_summary(&txs, year, q, user);
    let q_txs: Vec<_> = txs.iter().filter(|t| t.quarter == q).collect();

    let mut text = format!(
        "<b>📅 Звіт за Q{} {}</b>\n\
        • Дохід за квартал: <b>{}</b>\n\
        • Наростаючим з поч. року: <b>{}</b>\n",
        q,
        year,
        format_uah(s.quarter_income_uah),
        format_uah(s.ytd_income_uah),
    );
    if user.fop_group == 3 {
        text.push_str(&format!(
            "• ЄП ({:.0}%) за квартал: <b>{}</b> (нарост.: {})\n\
            • ВЗ ({:.0}%) за квартал: <b>{}</b> (нарост.: {})\n\
            • Разом за квартал: <b>{}</b>\n",
            user.ep_percent,
            format_uah(s.ep_quarter_uah),
            format_uah(s.ep_ytd_uah),
            user.vz_percent,
            format_uah(s.vz_quarter_uah),
            format_uah(s.vz_ytd_uah),
            format_uah(s.total_tax_quarter_uah),
        ));
    }
    text.push_str(&format!(
        "• Враховано операцій: {} | Виключено: {}\n",
        s.tx_count, s.excluded_count
    ));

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
            text.push_str(&format!(
                "... та ще {} операцій (/export {} для повного CSV)\n",
                q_txs.len() - 25,
                year
            ));
        }
    }

    let _ = state.tg.send_message(user.chat_id, &text, Some("HTML"), None).await;
}

async fn cmd_declaration(state: &AppState, user: &UserSettings, args: &[&str]) {
    let (year, q) = match parse_year_quarter(args) {
        Ok(v) => v,
        Err(msg) => {
            send_err(state, user.chat_id, &msg).await;
            return;
        }
    };

    let txs = match state.db.list_transactions_by_year(user.user_id, year) {
        Ok(v) => v,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Помилка БД: {}", e)).await;
            return;
        }
    };

    if user.fop_group != 3 {
        let s = compute_quarter_summary(&txs, year, 4, user);
        let esv_note = if user.esv_exempt {
            "Перевір ОК-5: якщо ЄСВ сплачено за всі 12 міс. — Додаток 1 не подавай."
        } else {
            "Подай річний Додаток 1 (ЄСВ) разом із річною декларацією."
        };
        let text = format!(
            "<b>📝 Дані для річної декларації — {} ({} група)</b>\n\n\
            • Загальний дохід за рік: <b>{}</b>\n\
            • Використано ліміту: <b>{:.2}%</b> із {}\n\
            • ЄП та ВЗ сплачуються фіксованими авансами щомісяця до 20 числа.\n\n\
            <b>ЄСВ:</b> {}\n\n\
            <i>Звір актуальні ставки й IBAN-рахунки в cabinet.tax.gov.ua.</i>",
            year,
            user.fop_group,
            format_uah(s.ytd_income_uah),
            s.limit_used_percent,
            format_uah(s.limit_uah),
            esv_note
        );
        let _ = state.tg.send_message(user.chat_id, &text, Some("HTML"), None).await;
        return;
    }

    let s = compute_quarter_summary(&txs, year, q, user);
    let esv_block = if q == 4 {
        if user.esv_exempt {
            "\n<b>Чекліст ЄСВ (Додаток 1):</b>\n\
            1. Замов довідку <b>ОК-5</b> у Дії або на portal.pfu.gov.ua.\n\
            2. Якщо ЄСВ сплачено за всі 12 місяців — <b>Додаток 1 НЕ подавай</b>.\n\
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
        • Дохід наростаючим: <b>{}</b>\n\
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
        user.ep_percent,
        format_uah(s.ep_ytd_uah),
        q,
        format_uah(s.ep_quarter_uah),
        user.vz_percent,
        format_uah(s.vz_ytd_uah),
        q,
        format_uah(s.vz_quarter_uah),
        q,
        format_uah(s.total_tax_quarter_uah),
        esv_block
    );

    let markup = json!({
        "inline_keyboard": [
            [
                { "text": "💳 Оплатити (НБУ QR)", "callback_data": format!("cb:pay_decl:{}:{}", year, q) },
                { "text": "📄 XML (F0103309)", "callback_data": format!("cb:xml_decl:{}:{}", year, q) }
            ]
        ]
    });
    let _ = state
        .tg
        .send_message(user.chat_id, &text, Some("HTML"), Some(markup))
        .await;
}

fn tax_kind_label(kind: &str) -> &'static str {
    match kind {
        "ep" => "ЄП (єдиного податку)",
        "vz" => "ВЗ (військового збору)",
        _ => "ЄСВ",
    }
}

async fn send_requisites_menu(state: &AppState, user: &UserSettings, edit_message_id: Option<i64>) {
    let ep_s = if user.has_tax_requisite("ep") { "✅ задано" } else { "❌ не задано" };
    let vz_s = if user.has_tax_requisite("vz") { "✅ задано" } else { "❌ не задано" };
    let esv_s = if user.has_tax_requisite("esv") { "✅ задано" } else { "❌ не задано" };

    let text = format!(
        "<b>💳 Реквізити податків (для НБУ QR-оплати)</b>\n\n\
        • <b>ЄП:</b> {}\n\
        • <b>ВЗ:</b> {}\n\
        • <b>ЄСВ:</b> {}\n\n\
        <i>Реквізити своєї податкової бери в cabinet.tax.gov.ua → Стан розрахунків з бюджетом.</i>",
        ep_s, vz_s, esv_s
    );
    let markup = json!({
        "inline_keyboard": [
            [{ "text": "📸 Завантажити скріншот / текст реквізитів", "callback_data": "cb:upload_req_prompt" }],
            [{ "text": "ЄП — задати/оновити IBAN", "callback_data": "cb:set_req:ep" }],
            [{ "text": "ВЗ — задати/оновити IBAN", "callback_data": "cb:set_req:vz" }],
            [{ "text": "ЄСВ — задати/оновити IBAN", "callback_data": "cb:set_req:esv" }],
            [{ "text": "⬅️ Назад", "callback_data": "cb:settings" }]
        ]
    });
    if let Some(mid) = edit_message_id {
        let _ = state
            .tg
            .edit_message_text(user.chat_id, mid, &text, Some("HTML"), Some(markup))
            .await;
    } else {
        let _ = state
            .tg
            .send_message(user.chat_id, &text, Some("HTML"), Some(markup))
            .await;
    }
}

async fn send_profile_menu(state: &AppState, user: &UserSettings, edit_message_id: Option<i64>) {
    let text = format!(
        "<b>🪪 Профіль платника для XML (F0103309)</b>\n\n\
        • <b>ПІБ:</b> {}\n\
        • <b>ІПН (РНОКПП):</b> {}\n\
        • <b>Код ДПІ:</b> {}\n\
        • <b>Основний КВЕД:</b> {}",
        if user.full_name.is_empty() { "не задано" } else { &user.full_name },
        if user.tin.is_empty() { "не задано" } else { &user.tin },
        if user.sti_code.is_empty() { "не задано" } else { &user.sti_code },
        escape_html(&user.kved)
    );
    let markup = json!({
        "inline_keyboard": [
            [{ "text": "📄 Автозаповнити з PDF (ОК-5 / Витяг ЄП)", "callback_data": "cb:autofill_menu" }],
            [{ "text": "✏️ Заповнити / оновити профіль вручну", "callback_data": "cb:profile_prompt" }],
            [{ "text": "⬅️ Назад", "callback_data": "cb:settings" }]
        ]
    });
    if let Some(mid) = edit_message_id {
        let _ = state
            .tg
            .edit_message_text(user.chat_id, mid, &text, Some("HTML"), Some(markup))
            .await;
    } else {
        let _ = state
            .tg
            .send_message(user.chat_id, &text, Some("HTML"), Some(markup))
            .await;
    }
}

async fn handle_taxpayer_profile_input(state: &AppState, user: &UserSettings, raw: &str) {
    let lines: Vec<&str> = raw.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    if lines.len() < 3 {
        send_err(
            state,
            user.chat_id,
            "Потрібно щонайменше 3 рядки:\n1) ПІБ\n2) ІПН (10 цифр)\n3) Код ДПІ (4 цифри)\n4) КВЕД (необов'язково)",
        )
        .await;
        return;
    }
    let full_name = lines[0];
    let tin = lines[1];
    let sti = lines[2];
    let kved = lines.get(3).copied().unwrap_or("62.01");

    if tin.len() != 10 || !tin.chars().all(|c| c.is_ascii_digit()) {
        send_err(state, user.chat_id, "ІПН (2-й рядок) має містити рівно 10 цифр.").await;
        return;
    }
    if sti.len() != 4 || !sti.chars().all(|c| c.is_ascii_digit()) {
        send_err(state, user.chat_id, "Код ДПІ (3-й рядок) має містити рівно 4 цифри (наприклад, 2650).").await;
        return;
    }

    if let Err(e) = state
        .db
        .set_taxpayer_profile(user.user_id, full_name, tin, sti, kved)
    {
        send_err(state, user.chat_id, &format!("Помилка БД: {}", e)).await;
        return;
    }
    let _ = state.db.set_pending_action(user.user_id, "");
    if let Ok(Some(fresh)) = state.db.get_user(user.user_id) {
        let _ = state
            .tg
            .send_message(user.chat_id, "✅ Профіль платника для XML збережено!", None, None)
            .await;
        send_profile_menu(state, &fresh, None).await;
    }
}

async fn handle_tax_requisite_input(
    state: &AppState,
    user: &UserSettings,
    kind: &str,
    raw: &str,
) {
    let lines: Vec<&str> = raw.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    if lines.len() < 3 {
        send_err(
            state,
            user.chat_id,
            "Потрібно 3 рядки:\n1) IBAN (29 символів, UA...)\n2) ЄДРПОУ (8 цифр)\n3) Назва отримувача",
        )
        .await;
        return;
    }
    let iban = normalize_iban(lines[0]);
    let edrpou = lines[1].trim();
    let name = lines[2];

    if !is_valid_ua_iban(&iban) {
        send_err(state, user.chat_id, "Некоректний IBAN (має бути UA + 27 символів, разом 29).").await;
        return;
    }
    if !is_valid_edrpou(edrpou) {
        send_err(state, user.chat_id, "Некоректний ЄДРПОУ (8 або 10 цифр).").await;
        return;
    }

    if let Err(e) = state.db.set_tax_requisite(user.user_id, kind, &iban, edrpou, name) {
        send_err(state, user.chat_id, &format!("Помилка БД: {}", e)).await;
        return;
    }
    let _ = state.db.set_pending_action(user.user_id, "");
    if let Ok(Some(fresh)) = state.db.get_user(user.user_id) {
        let _ = state
            .tg
            .send_message(
                user.chat_id,
                &format!("✅ Реквізити {} збережено!", tax_kind_label(kind)),
                None,
                None,
            )
            .await;
        send_requisites_menu(state, &fresh, None).await;
    }
}

async fn cmd_pay(state: &AppState, user: &UserSettings, args: &[&str]) {
    let (year, q) = match parse_year_quarter(args) {
        Ok(v) => v,
        Err(msg) => {
            send_err(state, user.chat_id, &msg).await;
            return;
        }
    };

    let txs = match state.db.list_transactions_by_year(user.user_id, year) {
        Ok(v) => v,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Помилка БД: {}", e)).await;
            return;
        }
    };
    let s = compute_quarter_summary(&txs, year, q, user);
    let mut payments: Vec<(&str, String, f64, String)> = Vec::new();

    if user.fop_group == 3 {
        if s.ep_quarter_uah > 0.0 {
            payments.push((
                "ep",
                format!("Єдиний податок (ЄП {:.0}%) за Q{} {}", user.ep_percent, q, year),
                s.ep_quarter_uah,
                format!("101 Сплата єдиного податку за Q{} {} року", q, year),
            ));
        }
        if s.vz_quarter_uah > 0.0 {
            payments.push((
                "vz",
                format!("Військовий збір (ВЗ {:.0}%) за Q{} {}", user.vz_percent, q, year),
                s.vz_quarter_uah,
                format!("101 Сплата військового збору за Q{} {} року", q, year),
            ));
        }
    }

    if !user.esv_exempt {
        let esv_q = round2(user.esv_monthly_uah * 3.0);
        let esv_due = round2((esv_q - user.esv_overpayment_uah).max(0.0));
        if esv_due > 0.0 {
            payments.push((
                "esv",
                format!("ЄСВ за Q{} {}", q, year),
                esv_due,
                format!("101 Сплата ЄСВ за Q{} {} року", q, year),
            ));
        } else if esv_q > 0.0 {
            let _ = state
                .tg
                .send_message(
                    user.chat_id,
                    &format!(
                        "✅ <b>ЄСВ за Q{} {} ({})</b> повністю перекривається твоєю переплатою в ДПС (<b>{}</b>) — QR на оплату не потрібен.",
                        q,
                        year,
                        format_uah(esv_q),
                        format_uah(user.esv_overpayment_uah)
                    ),
                    Some("HTML"),
                    None,
                )
                .await;
        }
    }

    if payments.is_empty() {
        let _ = state
            .tg
            .send_message(
                user.chat_id,
                &format!("За Q{} {} немає сум до сплати (0.00 грн).", q, year),
                None,
                None,
            )
            .await;
        return;
    }

    let mut missing_kinds = Vec::new();
    for (kind, title, amount, purpose) in payments {
        if !user.has_tax_requisite(kind) {
            missing_kinds.push(tax_kind_label(kind));
            continue;
        }
        let (iban, edrpou, name) = user.tax_requisite(kind);
        match build_nbu_qr_url(name, iban, amount, edrpou, &purpose) {
            Ok(url) => match render_qr_png(&url) {
                Ok(png) => {
                    let caption = format!(
                        "<b>💳 {}</b>\n\
                        Сума: <b>{}</b>\n\
                        IBAN: <code>{}</code>\n\
                        ЄДРПОУ: <code>{}</code>\n\
                        Отримувач: {}\n\
                        Призначення: <code>{}</code>\n\n\
                        Відкрий QR у Monobank / Приват24 або перейди за посиланням:\n{}",
                        escape_html(&title),
                        format_uah(amount),
                        iban,
                        edrpou,
                        escape_html(name),
                        escape_html(&purpose),
                        url
                    );
                    let filename = format!("nbu_qr_{}_q{}_{}.png", kind, q, year);
                    if let Err(e) = state
                        .tg
                        .send_photo(user.chat_id, &filename, png, &caption, Some("HTML"))
                        .await
                    {
                        send_err(state, user.chat_id, &format!("Не вдалося надіслати QR: {}", e))
                            .await;
                    }
                }
                Err(e) => send_err(state, user.chat_id, &format!("Помилка генерації QR: {}", e)).await,
            },
            Err(e) => send_err(state, user.chat_id, &format!("Невірні реквізити {}: {}", kind, e)).await,
        }
    }

    if !missing_kinds.is_empty() {
        let markup = json!({
            "inline_keyboard": [
                [{ "text": "💳 Налаштувати реквізити (IBAN)", "callback_data": "cb:req_menu" }]
            ]
        });
        let text = format!(
            "⚠️ Не задано реквізити для: <b>{}</b>.\nДодай IBAN та ЄДРПОУ в налаштуваннях, і я згенерую НБУ QR-коди для оплати в 1 клік.",
            missing_kinds.join(", ")
        );
        let _ = state
            .tg
            .send_message(user.chat_id, &text, Some("HTML"), Some(markup))
            .await;
    }
}

async fn cmd_xml(state: &AppState, user: &UserSettings, args: &[&str]) {
    let (year, q) = match parse_year_quarter(args) {
        Ok(v) => v,
        Err(msg) => {
            send_err(state, user.chat_id, &msg).await;
            return;
        }
    };

    if user.fop_group != 3 {
        send_err(
            state,
            user.chat_id,
            "Генерація XML (F0103309) зараз підтримується лише для ФОП 3 групи.",
        )
        .await;
        return;
    }

    if !user.has_taxpayer_profile() {
        let markup = json!({
            "inline_keyboard": [
                [{ "text": "🪪 Заповнити профіль для XML", "callback_data": "cb:profile_menu" }]
            ]
        });
        let _ = state
            .tg
            .send_message(
                user.chat_id,
                "⚠️ Щоб сформувати XML-декларацію <code>F0103309</code>, заповни ПІБ, ІПН (10 цифр) та код ДПІ (4 цифри).",
                Some("HTML"),
                Some(markup),
            )
            .await;
        return;
    }

    let txs = match state.db.list_transactions_by_year(user.user_id, year) {
        Ok(v) => v,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Помилка БД: {}", e)).await;
            return;
        }
    };
    let today = kyiv_now().date_naive();

    match generate_f0103309_xml(user, year, q, &txs, today) {
        Ok((filename, bytes)) => {
            let caption = format!(
                "Декларація F0103309 за Q{} {} (windows-1251).\n\n\
                Як подати:\n\
                1. Відкрий cabinet.tax.gov.ua → Введення звітності → Імпорт.\n\
                2. Завантаж цей XML-файл, перевір рядки (та за потреби додай Додаток 1 ЄСВ).\n\
                3. Підпиши КЕП / Дія.Підписом і натисни «Відправити».",
                q, year
            );
            if let Err(e) = state
                .tg
                .send_document(
                    user.chat_id,
                    &filename,
                    bytes,
                    &caption,
                    "application/xml",
                )
                .await
            {
                send_err(state, user.chat_id, &format!("Не вдалося надіслати XML: {}", e)).await;
            }
        }
        Err(e) => send_err(state, user.chat_id, &e.to_string()).await,
    }
}

async fn send_autofill_menu(state: &AppState, user: &UserSettings, edit_message_id: Option<i64>) {
    let text = "<b>📄 Автозаповнення з довідок / скріншоту</b>\n\n\
        Обери, що хочеш завантажити прямо в чат — я сам розпізнаю і збережу дані:\n\n\
        • <b>ОК-5 (PDF або ZIP)</b> — перевірка ЄСВ за 12 міс. + ПІБ і ІПН\n\
        • <b>Витяг ЄП (PDF або ZIP)</b> — ПІБ, ІПН, група, ставка, КВЕД\n\
        • <b>Скріншот / текст реквізитів</b> — IBAN і ЄДРПОУ для ЄП, ВЗ, ЄСВ";

    let markup = json!({
        "inline_keyboard": [
            [{ "text": "🔑 Кабінет ДПС (КЕП — усе автоматично)", "callback_data": "cb:dps_kep_prompt" }],
            [{ "text": "🛡 Завантажити ОК-5 (PDF / ZIP)", "callback_data": "cb:upload_ok5_prompt" }],
            [{ "text": "📋 Завантажити Витяг ЄП (PDF / ZIP)", "callback_data": "cb:upload_vytyah_prompt" }],
            [{ "text": "📸 Скріншот / текст реквізитів (IBAN)", "callback_data": "cb:upload_req_prompt" }],
            [{ "text": "⬅️ Назад до налаштувань", "callback_data": "cb:settings" }]
        ]
    });

    if let Some(mid) = edit_message_id {
        let _ = state
            .tg
            .edit_message_text(user.chat_id, mid, text, Some("HTML"), Some(markup))
            .await;
    } else {
        let _ = state
            .tg
            .send_message(user.chat_id, text, Some("HTML"), Some(markup))
            .await;
    }
}

async fn apply_autofill_payload(
    state: &AppState,
    user: &UserSettings,
    payload: &AutofillPayload,
) -> Vec<String> {
    let mut updated = Vec::new();

    // Merge profile (only overwrite empty fields or replace with newly extracted non-empty values)
    let new_name = if !payload.profile.full_name.is_empty() {
        payload.profile.full_name.clone()
    } else {
        user.full_name.clone()
    };
    let new_tin = if !payload.profile.tin.is_empty() {
        payload.profile.tin.clone()
    } else {
        user.tin.clone()
    };
    let new_sti = if !payload.profile.sti_code.is_empty() {
        payload.profile.sti_code.clone()
    } else {
        user.sti_code.clone()
    };
    let new_kved = if !payload.profile.kved.is_empty() {
        payload.profile.kved.clone()
    } else {
        user.kved.clone()
    };

    if new_name != user.full_name
        || new_tin != user.tin
        || new_sti != user.sti_code
        || new_kved != user.kved
    {
        if state
            .db
            .set_taxpayer_profile(user.user_id, &new_name, &new_tin, &new_sti, &new_kved)
            .is_ok()
        {
            if !payload.profile.full_name.is_empty() && payload.profile.full_name != user.full_name {
                updated.push(format!("ПІБ: {}", escape_html(&payload.profile.full_name)));
            }
            if !payload.profile.tin.is_empty() && payload.profile.tin != user.tin {
                updated.push(format!("ІПН: <code>{}</code>", payload.profile.tin));
            }
            if !payload.profile.sti_code.is_empty() && payload.profile.sti_code != user.sti_code {
                updated.push(format!("Код ДПІ: <code>{}</code>", payload.profile.sti_code));
            }
            if !payload.profile.kved.is_empty() && payload.profile.kved != user.kved {
                updated.push(format!("КВЕД: <code>{}</code>", payload.profile.kved));
            }
        }
    }

    for req in &payload.requisites {
        if state
            .db
            .set_tax_requisite(user.user_id, &req.kind, &req.iban, &req.edrpou, &req.name)
            .is_ok()
        {
            updated.push(format!(
                "Реквізити <b>{}</b>: <code>{}</code> (ЄДРПОУ {})",
                tax_kind_label(&req.kind),
                req.iban,
                req.edrpou
            ));
        }
    }

    updated
}

async fn handle_photo_autofill(state: &AppState, user: &UserSettings, file_id: &str) {
    let Some(gemini) = state.gemini.as_ref() else {
        send_err(
            state,
            user.chat_id,
            "Розпізнавання скріншотів потребує GEMINI_API_KEY. Надішли реквізити текстом.",
        )
        .await;
        return;
    };

    let _ = state
        .tg
        .send_message(user.chat_id, "🔍 Аналізую скріншот...", None, None)
        .await;

    let file_path = match state.tg.get_file(file_id).await {
        Ok(p) => p,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Не вдалося отримати фото: {}", e)).await;
            return;
        }
    };
    let bytes = match state.tg.download_file(&file_path).await {
        Ok(b) => b,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Не вдалося завантажити фото: {}", e)).await;
            return;
        }
    };

    let mime = if file_path.to_lowercase().ends_with(".png") {
        "image/png"
    } else {
        "image/jpeg"
    };

    let raw_json = match gemini.extract_autofill_json(None, Some((&bytes, mime))).await {
        Ok(j) => j,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Не вдалося розпізнати зображення: {}", e))
                .await;
            return;
        }
    };

    let payload = match parse_gemini_autofill_json(&raw_json) {
        Ok(p) => p,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Помилка розбору даних зі скріншоту: {}", e))
                .await;
            return;
        }
    };

    let updated = apply_autofill_payload(state, user, &payload).await;
    let _ = state.db.set_pending_action(user.user_id, "");

    if updated.is_empty() {
        send_err(
            state,
            user.chat_id,
            "Не вдалося знайти валідні реквізити (IBAN/ЄДРПОУ) або дані профілю на цьому зображенні.",
        )
        .await;
        return;
    }

    let text = format!(
        "<b>✅ Автоматично розпізнано та збережено:</b>\n\n• {}",
        updated.join("\n• ")
    );
    let markup = json!({
        "inline_keyboard": [
            [
                { "text": "💳 Оплатити (НБУ QR)", "callback_data": "cb:pay_decl_current" },
                { "text": "⚙️ Налаштування", "callback_data": "cb:settings" }
            ]
        ]
    });
    let _ = state
        .tg
        .send_message(user.chat_id, &text, Some("HTML"), Some(markup))
        .await;
}

async fn handle_req_autofill_text(state: &AppState, user: &UserSettings, raw_text: &str) {
    let mut reqs = parse_requisites_from_text(raw_text);
    let mut payload = AutofillPayload {
        profile: Default::default(),
        requisites: std::mem::take(&mut reqs),
    };

    if payload.requisites.is_empty() {
        if let Some(gemini) = state.gemini.as_ref() {
            if let Ok(raw_json) = gemini.extract_autofill_json(Some(raw_text), None).await {
                if let Ok(ai_payload) = parse_gemini_autofill_json(&raw_json) {
                    payload = ai_payload;
                }
            }
        }
    }

    let updated = apply_autofill_payload(state, user, &payload).await;
    let _ = state.db.set_pending_action(user.user_id, "");

    if updated.is_empty() {
        send_err(
            state,
            user.chat_id,
            "Не знайшов валідних IBAN/ЄДРПОУ у цьому тексті. Спробуй скопіювати повний блок реквізитів або надіслати скріншот.",
        )
        .await;
        return;
    }

    let text = format!(
        "<b>✅ Автоматично збережено:</b>\n\n• {}",
        updated.join("\n• ")
    );
    let markup = json!({
        "inline_keyboard": [
            [{ "text": "⚙️ Налаштування", "callback_data": "cb:settings" }]
        ]
    });
    let _ = state
        .tg
        .send_message(user.chat_id, &text, Some("HTML"), Some(markup))
        .await;
}

async fn handle_pdf_document(state: &AppState, user: &UserSettings, doc: &Document, is_zip: bool) {
    let status_text = if is_zip {
        "📦 Отримав ZIP-архів. Розпаковую та аналізую PDF..."
    } else {
        "📄 Отримав PDF. Аналізую документ..."
    };
    let _ = state
        .tg
        .send_message(user.chat_id, status_text, None, None)
        .await;

    if doc.file_size.unwrap_or(0) > 10 * 1024 * 1024 {
        send_err(state, user.chat_id, "Файл завеликий (максимум 10 МБ).").await;
        return;
    }

    let file_path = match state.tg.get_file(&doc.file_id).await {
        Ok(p) => p,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Не вдалося отримати файл: {}", e)).await;
            return;
        }
    };
    let raw_bytes = match state.tg.download_file(&file_path).await {
        Ok(b) => b,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Не вдалося завантажити файл: {}", e)).await;
            return;
        }
    };
    let pdf_bytes = if is_zip {
        match extract_pdf_from_zip(&raw_bytes) {
            Ok((_name, bytes)) => bytes,
            Err(e) => {
                send_err(state, user.chat_id, &e.to_string()).await;
                return;
            }
        }
    } else {
        raw_bytes
    };
    let text = match extract_pdf_text(&pdf_bytes).await {
        Ok(t) => t,
        Err(e) => {
            send_err(state, user.chat_id, &e.to_string()).await;
            return;
        }
    };

    // 1. Check if this PDF is Витяг з реєстру платників ЄП
    if let Ok(vytyah) = parse_vytyah_ep_text(&text) {
        let mut updates = Vec::new();
        let new_name = vytyah.full_name.clone().unwrap_or_else(|| user.full_name.clone());
        let new_tin = vytyah.tin.clone().unwrap_or_else(|| user.tin.clone());
        let new_sti = vytyah.sti_code.clone().unwrap_or_else(|| user.sti_code.clone());
        let new_kved = vytyah.kved.clone().unwrap_or_else(|| user.kved.clone());

        if state
            .db
            .set_taxpayer_profile(user.user_id, &new_name, &new_tin, &new_sti, &new_kved)
            .is_ok()
        {
            if let Some(n) = &vytyah.full_name {
                updates.push(format!("ПІБ: <b>{}</b>", escape_html(n)));
            }
            if let Some(t) = &vytyah.tin {
                updates.push(format!("ІПН: <code>{}</code>", t));
            }
            if let Some(s) = &vytyah.sti_code {
                updates.push(format!("Код ДПІ: <code>{}</code>", s));
            }
            if let Some(k) = &vytyah.kved {
                updates.push(format!("КВЕД: <code>{}</code>", k));
            }
        }

        if let Some(grp) = vytyah.fop_group {
            let (vat, ep, vz, limit) = match grp {
                1 => (false, 0.0, 0.0, DEFAULT_LIMIT_GROUP_1),
                2 => (false, 0.0, 0.0, DEFAULT_LIMIT_GROUP_2),
                _ => {
                    let ep = vytyah.ep_percent.unwrap_or(5.0);
                    let vat = vytyah.vat_payer.unwrap_or(ep == 3.0);
                    (vat, ep, 1.0, DEFAULT_LIMIT_GROUP_3)
                }
            };
            if state
                .db
                .set_fop_profile(user.user_id, grp, vat, ep, vz, limit)
                .is_ok()
            {
                updates.push(format!(
                    "Група/ставка: <b>{} гр. ({:.0}% ЄП{})</b>",
                    grp,
                    ep,
                    if vat { " + ПДВ" } else { ", без ПДВ" }
                ));
            }
        }

        let msg = if updates.is_empty() {
            "📋 Розпізнав Витяг платника ЄП, але нових полів для заповнення не знайдено.".to_string()
        } else {
            format!(
                "<b>✅ Витяг платника ЄП оброблено!</b>\n\nАвтоматично заповнено:\n• {}",
                updates.join("\n• ")
            )
        };
        let markup = json!({
            "inline_keyboard": [
                [{ "text": "⚙️ Налаштування", "callback_data": "cb:settings" }]
            ]
        });
        let _ = state
            .tg
            .send_message(user.chat_id, &msg, Some("HTML"), Some(markup))
            .await;
        return;
    }

    // 2. Check if this PDF is ОК-5 (ESV check + auto-fill ПІБ & ІПН)
    let (rep_year, _, _) = active_reporting_quarter(kyiv_now().date_naive());
    if let Ok(report) = parse_ok5_text(&text, Some(rep_year)) {
        let mut msg = format_ok5_report(&report, user.esv_monthly_uah, user.esv_overpayment_uah);
        let (found_name, found_tin) = extract_ok5_identity(&text);
        let mut auto_fields = Vec::new();
        let new_name = if user.full_name.is_empty() {
            if let Some(n) = &found_name {
                auto_fields.push(format!("ПІБ: {}", escape_html(n)));
                n.clone()
            } else {
                user.full_name.clone()
            }
        } else {
            user.full_name.clone()
        };
        let new_tin = if user.tin.is_empty() {
            if let Some(t) = &found_tin {
                auto_fields.push(format!("ІПН: <code>{}</code>", t));
                t.clone()
            } else {
                user.tin.clone()
            }
        } else {
            user.tin.clone()
        };
        if !auto_fields.is_empty() {
            if state
                .db
                .set_taxpayer_profile(user.user_id, &new_name, &new_tin, &user.sti_code, &user.kved)
                .is_ok()
            {
                msg.push_str(&format!(
                    "\n\n<b>✅ Автоматично підтягнуто у профіль:</b> {}",
                    auto_fields.join(", ")
                ));
            }
        }
        let markup = if report.missing_months.is_empty() && !user.esv_exempt {
            Some(json!({
                "inline_keyboard": [
                    [{ "text": "🛡 Увімкнути звільнення від ЄСВ", "callback_data": "cb:set_esv:1" }]
                ]
            }))
        } else {
            None
        };
        let _ = state
            .tg
            .send_message(user.chat_id, &msg, Some("HTML"), markup)
            .await;
        return;
    }

    // 3. Fallback: try parsing IBAN requisites from PDF
    let reqs = parse_requisites_from_text(&text);
    if !reqs.is_empty() {
        let payload = AutofillPayload {
            profile: Default::default(),
            requisites: reqs,
        };
        let updated = apply_autofill_payload(state, user, &payload).await;
        if !updated.is_empty() {
            let msg = format!(
                "<b>✅ Реквізити з PDF збережено:</b>\n\n• {}",
                updated.join("\n• ")
            );
            let _ = state
                .tg
                .send_message(user.chat_id, &msg, Some("HTML"), None)
                .await;
            return;
        }
    }

    send_err(
        state,
        user.chat_id,
        "Не вдалося розпізнати тип PDF (очікується довідка ОК-5, Витяг ЄП або файл із реквізитами IBAN).",
    )
    .await;
}

async fn cmd_sync(state: Arc<AppState>, user: UserSettings, args: &[&str]) {
    if !user.has_monobank() {
        let markup = json!({
            "inline_keyboard": [
                [{ "text": "🏦 Підключити Monobank", "callback_data": "cb:mono_menu" }]
            ]
        });
        let _ = state
            .tg
            .send_message(
                user.chat_id,
                "Monobank ще не підключено. Натисни кнопку нижче або /settings.",
                None,
                Some(markup),
            )
            .await;
        return;
    }

    match args.first().map(|s| s.to_lowercase()).as_deref() {
        Some("fast") | Some("швидка") => run_sync(state, user, SyncMode::Fast).await,
        Some("full") | Some("повна") => run_sync(state, user, SyncMode::Full).await,
        _ => send_sync_menu(&state, &user).await,
    }
}

async fn send_sync_menu(state: &AppState, user: &UserSettings) {
    let today = kyiv_now().date_naive();
    let (rep_year, _rep_q, _is_rep) = active_reporting_quarter(today);
    let (cur_year, _cur_q) = date_to_quarter(today);
    let start_date = prev_quarter_start(today);

    let last_sync = if user.last_mono_sync.is_empty() {
        "ще не виконувалась"
    } else {
        &user.last_mono_sync
    };

    let mut rows = vec![
        json!([{ "text": "⚡ Швидка (лише нові з останньої синхр.)", "callback_data": "cb:sync_fast" }]),
        json!([{
            "text": format!("🔄 Повна (з {})", start_date),
            "callback_data": "cb:sync_full"
        }]),
        json!([{
            "text": format!("📥 Завантажити весь {} рік", rep_year),
            "callback_data": format!("cb:sync_year:{}", rep_year)
        }]),
    ];
    if rep_year != cur_year {
        rows.push(json!([{
            "text": format!("📥 Завантажити весь {} рік", cur_year),
            "callback_data": format!("cb:sync_year:{}", cur_year)
        }]));
    }

    let text = format!(
        "<b>🔄 Обери режим синхронізації Monobank</b>\n\n\
        • <b>⚡ Швидка:</b> пропускає вже завантажені місяці та кешує список рахунків — лише нові операції.\n\
        • <b>🔄 Повна:</b> перевіряє всі періоди від 1-го числа попереднього кварталу (<code>{}</code>).\n\n\
        <i>Остання синхронізація: {}</i>",
        start_date,
        escape_html(last_sync)
    );

    let markup = json!({ "inline_keyboard": rows });
    let _ = state
        .tg
        .send_message(user.chat_id, &text, Some("HTML"), Some(markup))
        .await;
}

async fn run_sync(state: Arc<AppState>, user: UserSettings, mode: SyncMode) {
    if !user.has_monobank() {
        let markup = json!({
            "inline_keyboard": [
                [{ "text": "🏦 Підключити Monobank", "callback_data": "cb:mono_menu" }]
            ]
        });
        let _ = state
            .tg
            .send_message(
                user.chat_id,
                "Monobank ще не підключено. Натисни кнопку нижче або /settings.",
                None,
                Some(markup),
            )
            .await;
        return;
    }

    let token = match state.cipher.decrypt(&user.monobank_token_enc) {
        Ok(t) => t,
        Err(e) => {
            error!("Decrypt token failed for user {}: {:#}", user.user_id, e);
            send_err(
                &state,
                user.chat_id,
                "Не вдалося розшифрувати токен Monobank. Підключи його заново у /settings.",
            )
            .await;
            return;
        }
    };

    let user_lock = state.mono.get_user_sync_lock(user.user_id).await;
    let Ok(_guard) = user_lock.try_lock() else {
        let _ = state
            .tg
            .send_message(
                user.chat_id,
                "⏳ Твоя синхронізація Monobank вже виконується. Зачекай трохи.",
                None,
                None,
            )
            .await;
        return;
    };

    let today = kyiv_now().date_naive();
    let start_date = prev_quarter_start(today);
    let start_naive = start_date.and_hms_opt(0, 0, 0).unwrap();
    let from_unix = Kyiv
        .from_local_datetime(&start_naive)
        .earliest()
        .map(|dt| dt.timestamp())
        .unwrap_or_else(|| Utc::now().timestamp() - 150 * 24 * 60 * 60);
    let to_unix = Utc::now().timestamp();

    let header_text = match mode {
        SyncMode::Fast => {
            "⚡ Запускаю <b>швидку синхронізацію</b> Monobank (лише нові операції з останнього разу)...\n<i>Ліміт API: 1 запит/хв. Прогрес оновлюватиметься в цьому повідомленні.</i>".to_string()
        }
        SyncMode::Full => {
            format!(
                "🔄 Синхронізую твої ФОП-рахунки Monobank з <b>{}</b> (від 1-го числа попереднього кварталу)...\n<i>Ліміт API: 1 запит/хв. Прогрес оновлюватиметься в цьому повідомленні.</i>",
                start_date
            )
        }
    };

    let status_msg_id = state
        .tg
        .send_message_returning_id(user.chat_id, &header_text, Some("HTML"), None)
        .await
        .ok()
        .flatten();

    let (prog_tx, mut prog_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let tg_prog = state.tg.clone();
    let chat_id = user.chat_id;
    let prog_task = tokio::spawn(async move {
        while let Some(text) = prog_rx.recv().await {
            if let Some(mid) = status_msg_id {
                let _ = tg_prog
                    .edit_message_text(chat_id, mid, &text, Some("HTML"), None)
                    .await;
            }
        }
    });

    let res = state
        .mono
        .sync_with_mode(
            user.user_id,
            &token,
            &state.db,
            &state.nbu,
            from_unix,
            to_unix,
            mode,
            |p| {
                info!("sync user={} progress: {}", user.user_id, p.replace('\n', " "));
                let _ = prog_tx.send(p);
            },
        )
        .await;
    drop(prog_tx);
    let _ = prog_task.await;

    if let Some(mid) = status_msg_id {
        let done_text = match (&res, mode) {
            (Ok(_), SyncMode::Fast) => "⚡ Швидка синхронізація завершена!".to_string(),
            (Ok(_), SyncMode::Full) => format!("✅ Повна синхронізація з <b>{}</b> завершена!", start_date),
            (Err(_), _) => "⚠️ Синхронізація завершилась із помилкою.".to_string(),
        };
        let _ = state
            .tg
            .edit_message_text(user.chat_id, mid, &done_text, Some("HTML"), None)
            .await;
    }

    match res {
        Ok(summary) => {
            let title = match mode {
                SyncMode::Fast => "⚡ Швидка синхронізація завершена",
                SyncMode::Full => "✅ Повна синхронізація завершена",
            };
            let mut msg = format!(
                "<b>{}</b>\n\n\
                • Знайдено ФОП-рахунків: {}\n\
                • Періодів оброблено: {}\n\
                • Отримано надходжень: {}\n\
                • Нових операцій: <b>{}</b>\n\
                • Вже були в базі: {}",
                title,
                summary.accounts_found,
                summary.chunks_processed,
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

            let _ = state
                .tg
                .send_message(user.chat_id, &msg, Some("HTML"), None)
                .await;
        }
        Err(e) => {
            error!("Monobank sync failed for user {}: {:#}", user.user_id, e);
            send_err(
                &state,
                user.chat_id,
                &format!("Помилка синхронізації Monobank: {}", e),
            )
            .await;
        }
    }
}

async fn cmd_sync_year(state: Arc<AppState>, user: UserSettings, args: &[&str]) {
    if !user.has_monobank() {
        let markup = json!({
            "inline_keyboard": [
                [{ "text": "🏦 Підключити Monobank", "callback_data": "cb:mono_menu" }]
            ]
        });
        let _ = state
            .tg
            .send_message(
                user.chat_id,
                "Monobank ще не підключено. Натисни кнопку нижче або /settings.",
                None,
                Some(markup),
            )
            .await;
        return;
    }

    let token = match state.cipher.decrypt(&user.monobank_token_enc) {
        Ok(t) => t,
        Err(e) => {
            error!("Decrypt token failed for user {}: {:#}", user.user_id, e);
            send_err(
                &state,
                user.chat_id,
                "Не вдалося розшифрувати токен Monobank. Підключи його заново у /settings.",
            )
            .await;
            return;
        }
    };

    let current_year = kyiv_now()
        .date_naive()
        .format("%Y")
        .to_string()
        .parse::<i32>()
        .unwrap_or(2026);
    let year = match args.first() {
        Some(s) => match s.parse::<i32>() {
            Ok(y) if (2020..=2035).contains(&y) => y,
            _ => {
                send_err(&state, user.chat_id, "Некоректний рік. Приклад: /sync_year 2026").await;
                return;
            }
        },
        None => current_year,
    };

    let user_lock = state.mono.get_user_sync_lock(user.user_id).await;
    if user_lock.try_lock().is_err() {
        let _ = state
            .tg
            .send_message(
                user.chat_id,
                "⏳ Інша твоя синхронізація Monobank вже виконується.",
                None,
                None,
            )
            .await;
        return;
    }

    let status_msg_id = state
        .tg
        .send_message_returning_id(
            user.chat_id,
            &format!(
                "⏳ Запускаю фонове завантаження <b>{}</b> року з Monobank.\n<i>Ліміт API: 1 запит/хв. Прогрес оновлюватиметься в цьому повідомленні.</i>",
                year
            ),
            Some("HTML"),
            None,
        )
        .await
        .ok()
        .flatten();

    tokio::spawn(async move {
        let _guard = user_lock.lock().await;
        let start_naive = NaiveDate::from_ymd_opt(year, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let from_unix = Kyiv
            .from_local_datetime(&start_naive)
            .earliest()
            .map(|dt| dt.timestamp())
            .unwrap_or_else(|| Utc::now().timestamp() - 365 * 86400);

        let now_unix = Utc::now().timestamp();
        let end_of_year_naive = NaiveDate::from_ymd_opt(year, 12, 31)
            .unwrap()
            .and_hms_opt(23, 59, 59)
            .unwrap();
        let year_end_ts = Kyiv
            .from_local_datetime(&end_of_year_naive)
            .latest()
            .map(|dt| dt.timestamp())
            .unwrap_or(now_unix);
        let to_unix = year_end_ts.min(now_unix);

        let (prog_tx, mut prog_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let tg_prog = state.tg.clone();
        let chat_id = user.chat_id;
        let prog_task = tokio::spawn(async move {
            while let Some(text) = prog_rx.recv().await {
                if let Some(mid) = status_msg_id {
                    let _ = tg_prog
                        .edit_message_text(chat_id, mid, &text, Some("HTML"), None)
                        .await;
                }
            }
        });

        let res = state
            .mono
            .sync_with_mode(
                user.user_id,
                &token,
                &state.db,
                &state.nbu,
                from_unix,
                to_unix,
                SyncMode::Full,
                |p| {
                    info!("sync_year user={} progress: {}", user.user_id, p.replace('\n', " "));
                    let _ = prog_tx.send(p);
                },
            )
            .await;
        drop(prog_tx);
        let _ = prog_task.await;

        if let Some(mid) = status_msg_id {
            let done_text = if res.is_ok() {
                format!("✅ Завантаження <b>{}</b> року завершено!", year)
            } else {
                "⚠️ Завантаження завершилось із помилкою.".to_string()
            };
            let _ = state
                .tg
                .edit_message_text(user.chat_id, mid, &done_text, Some("HTML"), None)
                .await;
        }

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
                let _ = state
                    .tg
                    .send_message(user.chat_id, &text, Some("HTML"), None)
                    .await;
            }
            Err(e) => {
                error!("sync_year failed for user {}: {:#}", user.user_id, e);
                send_err(
                    &state,
                    user.chat_id,
                    &format!("Помилка /sync_year {}: {}", year, e),
                )
                .await;
            }
        }
    });
}

async fn cmd_txs(state: &AppState, user: &UserSettings, args: &[&str]) {
    let today = kyiv_now().date_naive();
    let (year, default_q) = date_to_quarter(today);

    let txs = match args.first() {
        Some(q_str) => match q_str.trim().trim_start_matches(['Q', 'q']).parse::<u32>() {
            Ok(q) if (1..=4).contains(&q) => {
                state.db.list_transactions_by_quarter(user.user_id, year, q)
            }
            _ => {
                send_err(state, user.chat_id, "Приклад: /txs або /txs 4").await;
                return;
            }
        },
        None => state.db.list_recent_transactions(user.user_id, 20),
    };

    let txs = match txs {
        Ok(v) => v,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Помилка БД: {}", e)).await;
            return;
        }
    };

    if txs.is_empty() {
        let _ = state
            .tg
            .send_message(
                user.chat_id,
                &format!(
                    "Операцій поки немає (Q{} {}). Підключи Monobank у /settings або додай вручну через /add.",
                    default_q, year
                ),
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

    let _ = state
        .tg
        .send_message(user.chat_id, &text, Some("HTML"), None)
        .await;
}

async fn cmd_toggle(state: &AppState, user: &UserSettings, args: &[&str]) {
    let Some(id_str) = args.first() else {
        send_err(state, user.chat_id, "Використання: /toggle <ID>").await;
        return;
    };
    let Ok(row_id) = id_str.trim().trim_start_matches('#').parse::<i64>() else {
        send_err(state, user.chat_id, "Некоректний ID операції.").await;
        return;
    };

    match state.db.toggle_transaction_included(user.user_id, row_id) {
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
            let _ = state
                .tg
                .send_message(user.chat_id, &text, Some("HTML"), None)
                .await;
        }
        Ok(None) => send_err(state, user.chat_id, &format!("Операцію #{} не знайдено.", row_id)).await,
        Err(e) => send_err(state, user.chat_id, &format!("Помилка БД: {}", e)).await,
    }
}

async fn cmd_fee(state: &AppState, user: &UserSettings, args: &[&str]) {
    if args.len() < 2 {
        send_err(
            state,
            user.chat_id,
            "Використання: /fee <ID> <комісія_у_валюті_платежу>\nПриклад: /fee 12 25",
        )
        .await;
        return;
    }
    let Ok(row_id) = args[0].trim().trim_start_matches('#').parse::<i64>() else {
        send_err(state, user.chat_id, "Некоректний ID операції.").await;
        return;
    };
    let fee_norm = args[1].trim().replace(',', ".");
    let Ok(fee_val) = fee_norm.parse::<f64>() else {
        send_err(state, user.chat_id, "Некоректна сума комісії.").await;
        return;
    };
    if fee_val < 0.0 || !fee_val.is_finite() {
        send_err(state, user.chat_id, "Комісія не може бути від'ємною.").await;
        return;
    }
    let fee_minor = (fee_val * 100.0).round() as i64;

    match state
        .db
        .set_transaction_swift_fee(user.user_id, row_id, fee_minor)
    {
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
            let _ = state
                .tg
                .send_message(user.chat_id, &text, Some("HTML"), None)
                .await;
        }
        Ok(None) => send_err(state, user.chat_id, &format!("Операцію #{} не знайдено.", row_id)).await,
        Err(e) => send_err(state, user.chat_id, &format!("Помилка БД: {}", e)).await,
    }
}

async fn cmd_add(state: &AppState, user: &UserSettings, args: &[&str]) {
    if args.len() < 3 {
        send_err(
            state,
            user.chat_id,
            "Використання: /add <YYYY-MM-DD> <сума> <USD|EUR|UAH> [коментар]\nПриклад: /add 2026-12-15 3000 USD Invoice #14",
        )
        .await;
        return;
    }

    let Ok(date) = NaiveDate::parse_from_str(args[0], "%Y-%m-%d") else {
        send_err(state, user.chat_id, "Некоректна дата. Формат: YYYY-MM-DD").await;
        return;
    };
    let amount_norm = args[1].trim().replace(',', ".");
    let Ok(amount_val) = amount_norm.parse::<f64>() else {
        send_err(state, user.chat_id, "Некоректна сума.").await;
        return;
    };
    if amount_val <= 0.0 || !amount_val.is_finite() {
        send_err(state, user.chat_id, "Сума має бути більшою за 0.").await;
        return;
    }
    let Some(currency_code) = parse_currency_code(args[2]) else {
        send_err(state, user.chat_id, "Підтримуються валюти: USD, EUR, UAH.").await;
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
            send_err(
                state,
                user.chat_id,
                &format!("Не вдалося отримати курс НБУ на {}: {}", date, e),
            )
            .await;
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
    let ext_id = format!(
        "manual:{}:{}",
        Utc::now().timestamp_nanos_opt().unwrap_or(tx_time),
        amount_minor
    );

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

    match state.db.insert_transaction_if_new(user.user_id, &new_tx) {
        Ok(Some(tx)) => {
            let tax_note = if user.fop_group == 3 {
                let ep = round2(uah_income * user.ep_percent / 100.0);
                let vz = round2(uah_income * user.vz_percent / 100.0);
                format!(
                    "\n• Відкласти на податки: ЄП {} + ВЗ {} = <b>{}</b>",
                    format_uah(ep),
                    format_uah(vz),
                    format_uah(ep + vz)
                )
            } else {
                String::new()
            };
            let text = format!(
                "<b>✅ Додано дохід #{}</b>\n\
                • Дата: {} (Q{} {})\n\
                • Сума: {} {}\n\
                • Курс НБУ: {:.4}\n\
                • Дохід у грн: <b>{}</b>{}",
                tx.row_id,
                tx.kyiv_date,
                quarter,
                year,
                format!("{:.2}", amount_minor as f64 / 100.0),
                currency_label(currency_code),
                nbu_rate,
                format_uah(uah_income),
                tax_note
            );
            let _ = state
                .tg
                .send_message(user.chat_id, &text, Some("HTML"), None)
                .await;
        }
        Ok(None) => send_err(state, user.chat_id, "Операція вже існує.").await,
        Err(e) => send_err(state, user.chat_id, &format!("Помилка БД: {}", e)).await,
    }
}

async fn cmd_export(state: &AppState, user: &UserSettings, args: &[&str]) {
    let default_year = kyiv_now()
        .date_naive()
        .format("%Y")
        .to_string()
        .parse::<i32>()
        .unwrap_or(2026);
    let year = match args.first() {
        Some(s) => match s.parse::<i32>() {
            Ok(y) if (2020..=2035).contains(&y) => y,
            _ => {
                send_err(state, user.chat_id, "Приклад: /export або /export 2026").await;
                return;
            }
        },
        None => default_year,
    };

    let txs = match state.db.list_transactions_by_year(user.user_id, year) {
        Ok(v) => v,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Помилка БД: {}", e)).await;
            return;
        }
    };

    let bytes = export_csv(&txs);
    let filename = format!("fop_income_{}.csv", year);
    let caption = format!(
        "Книга обліку доходів за {} рік ({} записів, UTF-8 CSV)",
        year,
        txs.len()
    );
    if let Err(e) = state
        .tg
        .send_document(
            user.chat_id,
            &filename,
            bytes,
            &caption,
            "text/csv; charset=utf-8",
        )
        .await
    {
        send_err(
            state,
            user.chat_id,
            &format!("Не вдалося надіслати файл: {}", e),
        )
        .await;
    }
}

async fn cmd_deadlines(state: &AppState, user: &UserSettings) {
    let today = kyiv_now().date_naive();
    let items = upcoming_deadlines(today, user);

    let mut text = format!(
        "<b>📅 Найближчі дедлайни ({}, станом на {})</b>\n\n",
        escape_html(&user.profile_label()),
        today
    );
    for item in items.iter().take(8) {
        text.push_str(&format!(
            "• <b>{}</b> — {} <i>(через {} дн.)</i>\n  {}\n\n",
            item.date,
            escape_html(&item.title),
            item.days_left,
            escape_html(&item.note)
        ));
    }

    if user.esv_exempt {
        text.push_str("<i>🛡 Щоб перевірити ЄСВ за всі 12 місяців — просто перешли мені PDF довідки ОК-5 із Дії або portal.pfu.gov.ua.</i>");
    }

    let _ = state
        .tg
        .send_message(user.chat_id, &text, Some("HTML"), None)
        .await;
}

async fn cmd_clear(state: &AppState, user: &UserSettings) {
    match state.db.clear_chat_history(user.user_id) {
        Ok(_) => {
            let _ = state
                .tg
                .send_message(
                    user.chat_id,
                    "🧹 Історію діалогу з AI-бухгалтером очищено.",
                    None,
                    None,
                )
                .await;
        }
        Err(e) => send_err(state, user.chat_id, &format!("Помилка БД: {}", e)).await,
    }
}

async fn cmd_admin_stats(state: &AppState, user: &UserSettings) {
    if !state.config.admin_telegram_ids.contains(&user.user_id) {
        return;
    }
    match state.db.count_users_stats() {
        Ok((total, mono, txs)) => {
            let text = format!(
                "<b>📈 Статистика бота</b>\n\n\
                • Всього користувачів: <b>{}</b>\n\
                • Підключено Monobank: <b>{}</b>\n\
                • Всього операцій у БД: <b>{}</b>",
                total, mono, txs
            );
            let _ = state
                .tg
                .send_message(user.chat_id, &text, Some("HTML"), None)
                .await;
        }
        Err(e) => send_err(state, user.chat_id, &format!("Помилка БД: {}", e)).await,
    }
}

async fn handle_ai_chat(state: &AppState, user: &UserSettings, question: &str) {
    let Some(gemini) = state.gemini.as_ref() else {
        send_err(
            state,
            user.chat_id,
            "AI-бухгалтер (GEMINI_API_KEY) тимчасово не налаштований адміністратором бота.",
        )
        .await;
        return;
    };

    let today_str = kyiv_now().date_naive().format("%Y-%m-%d").to_string();
    match state.db.check_and_increment_ai_quota(
        user.user_id,
        &today_str,
        state.config.gemini_daily_limit_per_user,
    ) {
        Ok(true) => {}
        Ok(false) => {
            send_err(
                state,
                user.chat_id,
                &format!(
                    "Денний ліміт AI-запитів ({} / день) вичерпано. Спробуй завтра — облік і команди працюють без обмежень.",
                    state.config.gemini_daily_limit_per_user
                ),
            )
            .await;
            return;
        }
        Err(e) => {
            error!("Quota check failed: {:#}", e);
        }
    }

    state.tg.send_chat_action(user.chat_id, "typing").await;

    let ctx = format_context_for_ai(&state.db, user);
    let history = state.db.get_chat_history(user.user_id, 12).unwrap_or_default();

    match gemini.ask(user, &ctx, &history, question).await {
        Ok(answer) => {
            let _ = state.db.append_chat(user.user_id, "user", question);
            let _ = state.db.append_chat(user.user_id, "model", &answer);
            let _ = state.tg.send_message(user.chat_id, &answer, None, None).await;
        }
        Err(e) => {
            error!("Gemini API error for user {}: {:#}", user.user_id, e);
            send_err(
                state,
                user.chat_id,
                &format!("Помилка AI-бухгалтера (Gemini): {}", e),
            )
            .await;
        }
    }
}

fn parse_year_quarter(args: &[&str]) -> Result<(i32, u32), String> {
    let today = kyiv_now().date_naive();
    let (cur_year, _cur_q) = date_to_quarter(today);
    let (rep_year, rep_q, _is_reporting) = active_reporting_quarter(today);

    match args.len() {
        0 => Ok((rep_year, rep_q)),
        1 => {
            let v = args[0].trim().trim_start_matches(['Q', 'q']);
            let num = v
                .parse::<i32>()
                .map_err(|_| "Приклад: /declaration 2026 4 або /declaration 4".to_string())?;
            if (1..=4).contains(&num) {
                Ok((cur_year, num as u32))
            } else if (2020..=2035).contains(&num) {
                Ok((num, 4))
            } else {
                Err("Вкажи квартал 1-4 або рік 2020-2035.".to_string())
            }
        }
        _ => {
            let year = args[0]
                .parse::<i32>()
                .map_err(|_| "Некоректний рік.".to_string())?;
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
    let _ = state
        .tg
        .send_message(chat_id, &formatted, Some("HTML"), None)
        .await;
}

async fn handle_kep_file_upload(state: &AppState, user: &UserSettings, doc: &Document) {
    if doc.file_size.unwrap_or(0) > 2 * 1024 * 1024 {
        let _ = state.db.set_pending_action(user.user_id, "");
        send_err(state, user.chat_id, "Файл КЕП завеликий (максимум 2 МБ).").await;
        return;
    }

    let file_path = match state.tg.get_file(&doc.file_id).await {
        Ok(p) => p,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Не вдалося отримати файл КЕП: {}", e)).await;
            return;
        }
    };
    let bytes = match state.tg.download_file(&file_path).await {
        Ok(b) => b,
        Err(e) => {
            send_err(state, user.chat_id, &format!("Не вдалося завантажити файл КЕП: {}", e)).await;
            return;
        }
    };

    {
        let mut map = state.ephemeral_keps.lock().await;
        map.insert(
            user.user_id,
            EphemeralKep {
                key_bytes: bytes,
                created_at: Instant::now(),
            },
        );
    }
    let _ = state.db.set_pending_action(user.user_id, "awaiting_kep_password");

    let _ = state
        .tg
        .send_message(
            user.chat_id,
            "🔐 <b>Файл КЕП видалено з чату та завантажено лише в оперативну пам'ять (RAM).</b>\n\n\
            <b>Крок 2/2:</b> надішли пароль від ключа (я миттєво видалю повідомлення, звернусь у <code>cabinet.tax.gov.ua</code> та одразу зітру ключ і пароль).\n\
            <i>Для скасування: /cancel</i>",
            Some("HTML"),
            None,
        )
        .await;
}

async fn handle_kep_password_input(state: &AppState, user: &UserSettings, password: &str) {
    let _ = state.db.set_pending_action(user.user_id, "");

    let kep_opt = {
        let mut map = state.ephemeral_keps.lock().await;
        map.remove(&user.user_id)
    };
    let Some(mut kep) = kep_opt else {
        send_err(
            state,
            user.chat_id,
            "Файл КЕП не знайдено в RAM (можливо, минув таймаут або бот перезапускався). Почни заново через /settings → Кабінет ДПС.",
        )
        .await;
        return;
    };

    if kep.created_at.elapsed() > Duration::from_secs(180) {
        kep.key_bytes.fill(0);
        send_err(
            state,
            user.chat_id,
            "Час очікування пароля (3 хв) вичерпано — ключ стерто з RAM. Спробуй ще раз.",
        )
        .await;
        return;
    }

    let _ = state
        .tg
        .send_message(
            user.chat_id,
            "🔐 Пароль видалено з чату. Підписую запит і тягну дані з <code>cabinet.tax.gov.ua</code>...",
            Some("HTML"),
            None,
        )
        .await;

    let signed_res = sign_kep_in_ram(DEFAULT_KEP_HELPER_PATH, &kep.key_bytes, password, &user.tin).await;
    // Zero and drop raw key bytes immediately after signing attempt
    kep.key_bytes.fill(0);
    drop(kep);

    let signed = match signed_res {
        Ok(s) => s,
        Err(e) => {
            send_err(
                state,
                user.chat_id,
                &format!("{}\n🔒 Ключ і пароль стерто з RAM.", e),
            )
            .await;
            return;
        }
    };

    let (rep_year, _, _) = active_reporting_quarter(kyiv_now().date_naive());
    let snap = match fetch_dps_cabinet(&signed.auth_header, rep_year).await {
        Ok(s) => s,
        Err(e) => {
            send_err(
                state,
                user.chat_id,
                &format!("{}\n🔒 Ключ і пароль стерто з RAM.", e),
            )
            .await;
            return;
        }
    };

    let mut summary_lines = Vec::new();
    let new_name = if !snap.profile.full_name.is_empty() {
        snap.profile.full_name.clone()
    } else if !signed.full_name.is_empty() {
        signed.full_name.clone()
    } else {
        user.full_name.clone()
    };
    let new_tin = if !snap.profile.tin.is_empty() {
        snap.profile.tin.clone()
    } else if !signed.tin.is_empty() {
        signed.tin.clone()
    } else {
        user.tin.clone()
    };
    let new_sti = if !snap.profile.sti_code.is_empty() {
        snap.profile.sti_code.clone()
    } else {
        user.sti_code.clone()
    };
    let new_kved = if !snap.profile.kved.is_empty() {
        snap.profile.kved.clone()
    } else {
        user.kved.clone()
    };

    let _ = state
        .db
        .set_taxpayer_profile(user.user_id, &new_name, &new_tin, &new_sti, &new_kved);
    if !new_name.is_empty() {
        summary_lines.push(format!("ПІБ: <b>{}</b>", escape_html(&new_name)));
    }
    if !new_tin.is_empty() {
        summary_lines.push(format!("ІПН: <code>{}</code>", new_tin));
    }
    if !new_sti.is_empty() {
        summary_lines.push(format!("Код ДПІ: <code>{}</code>", new_sti));
    }
    if !snap.profile.kved.is_empty() {
        summary_lines.push(format!("КВЕД: <code>{}</code>", snap.profile.kved));
    }

    if let Some(grp) = snap.profile.fop_group {
        let (vat, ep, vz, limit) = match grp {
            1 => (false, 0.0, 0.0, DEFAULT_LIMIT_GROUP_1),
            2 => (false, 0.0, 0.0, DEFAULT_LIMIT_GROUP_2),
            _ => {
                let ep = snap.profile.ep_percent.unwrap_or(user.ep_percent);
                let vat = snap.profile.vat_payer.unwrap_or(ep == 3.0);
                (vat, ep, 1.0, DEFAULT_LIMIT_GROUP_3)
            }
        };
        let _ = state.db.set_fop_profile(user.user_id, grp, vat, ep, vz, limit);
        summary_lines.push(format!("Група: <b>{} гр.</b>", grp));
    }

    for req in &snap.requisites {
        if state
            .db
            .set_tax_requisite(user.user_id, &req.kind, &req.iban, &req.edrpou, &req.name)
            .is_ok()
        {
            summary_lines.push(format!(
                "IBAN <b>{}</b>: <code>{}</code> (ЄДРПОУ {})",
                tax_kind_label(&req.kind),
                req.iban,
                req.edrpou
            ));
        }
    }

    if snap.esv_overpayment_uah > 0.0 {
        let _ = state
            .db
            .set_esv_overpayment(user.user_id, snap.esv_overpayment_uah);
        summary_lines.push(format!(
            "Переплата ЄСВ у ДПС: <b>{}</b>",
            format_uah(snap.esv_overpayment_uah)
        ));
    }

    for b in &snap.balances {
        if b.debt_uah > 0.0 {
            summary_lines.push(format!(
                "⚠️ Борг {}: <b>{}</b>",
                tax_kind_label(&b.kind),
                format_uah(b.debt_uah)
            ));
        } else if b.kind != "esv" && b.overpayment_uah > 0.0 {
            summary_lines.push(format!(
                "Переплата {}: <b>{}</b>",
                tax_kind_label(&b.kind),
                format_uah(b.overpayment_uah)
            ));
        }
    }

    let now_str = kyiv_now().format("%Y-%m-%d %H:%M").to_string();
    let _ = state.db.set_dps_last_sync(user.user_id, &now_str);

    let body = if summary_lines.is_empty() {
        "Авторизація у ДПС пройшла успішно, але нові реквізити чи баланси не розпарсились (можливо, змінився формат відповіді ДПС).".to_string()
    } else {
        format!("• {}", summary_lines.join("\n• "))
    };
    let text = format!(
        "<b>✅ Синхронізація з кабінетом ДПС завершена!</b>\n\n{}\n\n🔒 <i>Ключ і пароль повністю стерто з оперативної пам'яті.</i>",
        body
    );
    let markup = json!({
        "inline_keyboard": [
            [
                { "text": "💳 Оплатити (НБУ QR)", "callback_data": "cb:pay_decl_current" },
                { "text": "⚙️ Налаштування", "callback_data": "cb:settings" }
            ]
        ]
    });
    let _ = state
        .tg
        .send_message(user.chat_id, &text, Some("HTML"), Some(markup))
        .await;
}

async fn handle_esv_overpay_input(state: &AppState, user: &UserSettings, raw: &str) {
    let cleaned = raw.replace([' ', '\u{00a0}'], "").replace(',', ".");
    let Ok(val) = cleaned.parse::<f64>() else {
        send_err(
            state,
            user.chat_id,
            "Некоректна сума. Надішли число в гривнях (наприклад: 11414.04 або 0) або /cancel.",
        )
        .await;
        return;
    };
    if !val.is_finite() || val < 0.0 {
        send_err(state, user.chat_id, "Сума не може бути від'ємною.").await;
        return;
    }

    let _ = state.db.set_esv_overpayment(user.user_id, round2(val));
    let _ = state.db.set_pending_action(user.user_id, "");
    let _ = state
        .tg
        .send_message(
            user.chat_id,
            &format!(
                "✅ Переплату ЄСВ збережено: <b>{}</b>\nТепер вона автоматично враховується при перевірці ОК-5 і в <code>/pay</code>.",
                format_uah(round2(val))
            ),
            Some("HTML"),
            Some(main_keyboard()),
        )
        .await;
}
