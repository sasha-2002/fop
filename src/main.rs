mod autofill;
mod bot;
mod config;
mod crypto;
mod db;
mod dps;
mod gemini;
mod monobank;
mod nbu;
mod nbu_qr;
mod ok5;
mod scheduler;
mod tax;
mod telegram;
mod xml_decl;

use anyhow::Result;
use chrono::NaiveDate;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

use crate::bot::{bot_commands, handle_callback_query, handle_message, AppState};
use crate::config::Config;
use crate::crypto::TokenCipher;
use crate::db::Db;
use crate::gemini::GeminiClient;
use crate::monobank::MonobankService;
use crate::nbu::NbuClient;
use crate::tax::round2;
use crate::telegram::TelegramClient;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("fop-bot {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let config = Config::from_env();

    if args.iter().any(|a| a == "--self-test") {
        return run_self_test(&config).await;
    }

    if !config.has_telegram_token() {
        eprintln!(
            "ERROR: TELEGRAM_BOT_TOKEN is missing or still a placeholder.\n\
             Edit .env (e.g. /var/www/fop-bot/.env) and set TELEGRAM_BOT_TOKEN, GEMINI_API_KEY, ENCRYPTION_KEY."
        );
        std::process::exit(1);
    }

    if !config.has_encryption_key() {
        warn!(
            "ENCRYPTION_KEY is not set; falling back to TELEGRAM_BOT_TOKEN for encrypting user Monobank tokens. Set a dedicated 64-hex ENCRYPTION_KEY in .env!"
        );
    }

    let db = Db::open(&config.database_path)?;
    let nbu = NbuClient::new()?;
    let mono = MonobankService::new()?;
    let cipher = TokenCipher::new(&config.encryption_secret());
    let gemini = if config.has_gemini_key() {
        Some(GeminiClient::new(
            config.gemini_api_key.clone(),
            config.gemini_model.clone(),
        )?)
    } else {
        warn!("GEMINI_API_KEY not configured; AI chat will be disabled until set.");
        None
    };
    let tg = TelegramClient::new(config.telegram_bot_token.clone())?;

    if let Err(e) = tg.set_my_commands(&bot_commands()).await {
        warn!("Failed to register Telegram bot commands: {}", e);
    }

    let state = Arc::new(AppState {
        config,
        db,
        nbu,
        mono,
        cipher,
        gemini,
        tg,
        ephemeral_keps: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
    });

    scheduler::spawn_background_tasks(state.clone());

    info!(
        "fop-bot {} started (mode={}, gemini={}, ai_daily_limit={})",
        env!("CARGO_PKG_VERSION"),
        if state.config.allowed_telegram_ids.is_empty() {
            "public"
        } else {
            "restricted"
        },
        state.gemini.is_some(),
        state.config.gemini_daily_limit_per_user
    );

    let mut offset: i64 = 0;
    loop {
        tokio::select! {
            _ = shutdown_signal() => {
                info!("Shutdown signal received, exiting cleanly.");
                break;
            }
            res = state.tg.get_updates(offset, 30) => {
                match res {
                    Ok(updates) => {
                        for upd in updates {
                            offset = upd.update_id + 1;
                            if let Some(msg) = upd.message {
                                let st = state.clone();
                                tokio::spawn(async move {
                                    handle_message(st, msg).await;
                                });
                            } else if let Some(cb) = upd.callback_query {
                                let st = state.clone();
                                tokio::spawn(async move {
                                    handle_callback_query(st, cb).await;
                                });
                            }
                        }
                    }
                    Err(e) => {
                        error!("Telegram polling error: {:#}", e);
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        }
    }

    Ok(())
}

async fn run_self_test(config: &Config) -> Result<()> {
    let db = Db::open(&config.database_path)?;
    let cipher = TokenCipher::new(&config.encryption_secret());
    let sample_token = "self_test_token_12345";
    let enc = cipher.encrypt(sample_token)?;
    let dec = cipher.decrypt(&enc)?;
    if dec != sample_token {
        anyhow::bail!("TokenCipher roundtrip mismatch");
    }

    let nbu = NbuClient::new()?;
    let test_date = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
    let rate = nbu.get_rate(&db, 840, test_date).await?;
    let uah = round2(1000.0 * rate);
    let ep = round2(uah * 0.05);
    let vz = round2(uah * 0.01);
    println!(
        "SELF_TEST_OK schema=v2 crypto=aes256gcm db={} usd_nbu_{}={:.4} sample_1000usd={:.2}uah ep={:.2} vz={:.2}",
        config.database_path, test_date, rate, uah, ep, vz
    );
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = term.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
