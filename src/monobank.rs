use anyhow::{anyhow, Context, Result};
use chrono::{NaiveDate, TimeZone, Utc};
use chrono_tz::Europe::Kyiv;
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::db::{AccountRow, Db, NewTransaction, TransactionRow};
use crate::nbu::NbuClient;
use crate::tax::{date_to_quarter, round2};

const MONO_MIN_INTERVAL: Duration = Duration::from_secs(61);
const CHUNK_SECONDS: i64 = 30 * 24 * 60 * 60;

#[derive(Clone)]
pub struct MonobankClient {
    http: reqwest::Client,
    token: String,
    last_call: Arc<Mutex<Option<Instant>>>,
}

#[derive(Debug, Deserialize)]
struct ClientInfoResponse {
    #[serde(default)]
    accounts: Vec<MonoAccount>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonoAccount {
    pub id: String,
    #[serde(default)]
    pub iban: String,
    pub currency_code: i32,
    #[serde(rename = "type", default)]
    pub account_type: String,
    #[serde(default)]
    pub balance: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonoStatementItem {
    pub id: String,
    pub time: i64,
    #[serde(default)]
    pub description: String,
    pub amount: i64,
    #[serde(default)]
    pub counter_name: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SyncSummary {
    pub accounts_found: usize,
    pub fetched_inflows: usize,
    pub new_transactions: Vec<TransactionRow>,
    pub skipped_existing: usize,
    pub chunks_processed: usize,
}

impl MonobankClient {
    pub fn new(token: String) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent("fop-bot/0.1")
            .build()?;
        Ok(Self {
            http,
            token,
            last_call: Arc::new(Mutex::new(None)),
        })
    }

    async fn wait_rate_limit(&self) {
        let mut last = self.last_call.lock().await;
        if let Some(prev) = *last {
            let elapsed = prev.elapsed();
            if elapsed < MONO_MIN_INTERVAL {
                let sleep_for = MONO_MIN_INTERVAL - elapsed;
                info!("Monobank rate limit: waiting {:.1}s", sleep_for.as_secs_f64());
                tokio::time::sleep(sleep_for).await;
            }
        }
        *last = Some(Instant::now());
    }

    async fn get_json_with_retry(&self, url: &str) -> Result<String> {
        for attempt in 0..2 {
            self.wait_rate_limit().await;
            let resp = self
                .http
                .get(url)
                .header("X-Token", &self.token)
                .send()
                .await
                .with_context(|| format!("Monobank request failed: {}", url))?;

            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();

            if status.is_success() {
                return Ok(body);
            }

            if status.as_u16() == 429 && attempt == 0 {
                warn!("Monobank returned 429 Too Many Requests; waiting 62s before retry");
                tokio::time::sleep(Duration::from_secs(62)).await;
                continue;
            }

            return Err(anyhow!("Monobank API HTTP {}: {}", status, body));
        }

        Err(anyhow!("Monobank API failed after retry"))
    }

    pub async fn fetch_fop_accounts(&self) -> Result<Vec<MonoAccount>> {
        let body = self
            .get_json_with_retry("https://api.monobank.ua/personal/client-info")
            .await?;
        let info: ClientInfoResponse =
            serde_json::from_str(&body).context("Failed to parse Monobank client-info JSON")?;
        let fop_accounts: Vec<MonoAccount> = info
            .accounts
            .into_iter()
            .filter(|a| a.account_type.eq_ignore_ascii_case("fop"))
            .collect();
        Ok(fop_accounts)
    }

    pub async fn fetch_statement(
        &self,
        account_id: &str,
        from_unix: i64,
        to_unix: i64,
    ) -> Result<Vec<MonoStatementItem>> {
        let mut all = Vec::new();
        let mut current_to = to_unix;

        loop {
            let url = format!(
                "https://api.monobank.ua/personal/statement/{}/{}/{}",
                account_id, from_unix, current_to
            );
            let body = self.get_json_with_retry(&url).await?;
            let batch: Vec<MonoStatementItem> =
                serde_json::from_str(&body).context("Failed to parse Monobank statement JSON")?;
            let batch_len = batch.len();

            if batch.is_empty() {
                break;
            }

            let oldest_time = batch.iter().map(|i| i.time).min().unwrap_or(from_unix);
            all.extend(batch);

            if batch_len < 500 || oldest_time <= from_unix || oldest_time >= current_to {
                break;
            }
            current_to = oldest_time - 1;
        }

        Ok(all)
    }

    pub async fn sync_range<F>(
        &self,
        db: &Db,
        nbu: &NbuClient,
        from_unix: i64,
        to_unix: i64,
        mut on_progress: F,
    ) -> Result<SyncSummary>
    where
        F: FnMut(String),
    {
        let accounts = self.fetch_fop_accounts().await?;
        let mut summary = SyncSummary {
            accounts_found: accounts.len(),
            ..Default::default()
        };

        for acc in &accounts {
            db.upsert_account(&AccountRow {
                id: acc.id.clone(),
                iban: acc.iban.clone(),
                currency_code: acc.currency_code,
                account_type: acc.account_type.clone(),
                balance: acc.balance,
            })?;
        }

        if accounts.is_empty() {
            on_progress("ФОП-рахунків у Monobank не знайдено.".to_string());
            return Ok(summary);
        }

        // Build chunks of max 30 days
        let mut chunks = Vec::new();
        let mut start = from_unix;
        while start < to_unix {
            let end = (start + CHUNK_SECONDS).min(to_unix);
            chunks.push((start, end));
            start = end + 1;
        }

        let total_steps = accounts.len() * chunks.len();
        let mut step = 0usize;

        for acc in &accounts {
            for &(chunk_from, chunk_to) in &chunks {
                step += 1;
                if total_steps > 2 {
                    let from_d = unix_to_kyiv_date(chunk_from);
                    let to_d = unix_to_kyiv_date(chunk_to);
                    on_progress(format!(
                        "Синхронізація {}/{}: {} ({}..{})",
                        step,
                        total_steps,
                        crate::nbu::currency_label(acc.currency_code),
                        from_d,
                        to_d
                    ));
                }

                let items = self.fetch_statement(&acc.id, chunk_from, chunk_to).await?;
                summary.chunks_processed += 1;

                for item in items {
                    if item.amount <= 0 {
                        continue;
                    }
                    summary.fetched_inflows += 1;

                    let kyiv_date = unix_to_kyiv_date(item.time);
                    let (year, quarter) = date_to_quarter(kyiv_date);
                    let counter_name = item.counter_name.unwrap_or_default();
                    let exclude_reason =
                        should_auto_exclude(acc.currency_code, &item.description, &counter_name);
                    let included = exclude_reason.is_none();

                    let nbu_rate = nbu.get_rate(db, acc.currency_code, kyiv_date).await?;
                    let uah_income = round2((item.amount as f64 / 100.0) * nbu_rate);

                    let new_tx = NewTransaction {
                        ext_id: format!("mono:{}", item.id),
                        account_id: acc.id.clone(),
                        tx_time: item.time,
                        kyiv_date: kyiv_date.format("%Y-%m-%d").to_string(),
                        year,
                        quarter,
                        currency_code: acc.currency_code,
                        amount_minor: item.amount,
                        swift_fee_minor: 0,
                        nbu_rate,
                        uah_income,
                        description: item.description,
                        counter_name,
                        included_in_income: included,
                        exclude_reason: exclude_reason.unwrap_or("").to_string(),
                        source: "monobank".to_string(),
                    };

                    if let Some(inserted) = db.insert_transaction_if_new(&new_tx)? {
                        summary.new_transactions.push(inserted);
                    } else {
                        summary.skipped_existing += 1;
                    }
                }
            }
        }

        let now_str = Utc::now().with_timezone(&Kyiv).format("%Y-%m-%d %H:%M").to_string();
        db.set_meta("last_mono_sync", &now_str)?;

        Ok(summary)
    }
}

pub fn unix_to_kyiv_date(ts: i64) -> NaiveDate {
    Utc.timestamp_opt(ts, 0)
        .single()
        .unwrap_or_else(Utc::now)
        .with_timezone(&Kyiv)
        .date_naive()
}

/// Auto-excludes UAH inflows that look like FX sales, internal transfers, or refunds
/// to prevent double-counting USD->UAH conversions on Monobank FOP accounts.
pub fn should_auto_exclude(
    currency_code: i32,
    description: &str,
    counter_name: &str,
) -> Option<&'static str> {
    if currency_code != 980 {
        return None;
    }

    let combined = format!("{} {}", description, counter_name).to_lowercase();
    const KEYWORDS: &[(&str, &str)] = &[
        ("від продажу валют", "Авто: продаж валюти (щоб не подвоїти дохід)"),
        ("продаж валют", "Авто: продаж валюти (щоб не подвоїти дохід)"),
        ("купівл", "Авто: валютна операція"),
        ("валютн", "Авто: валютна операція"),
        ("конвертац", "Авто: конвертація валюти"),
        ("переказ власних", "Авто: переказ власних коштів"),
        ("власних коштів", "Авто: переказ власних коштів"),
        ("повернення", "Авто: повернення коштів"),
    ];

    for (kw, reason) in KEYWORDS {
        if combined.contains(kw) {
            return Some(reason);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_auto_exclude_fx_sale_uah() {
        let r = should_auto_exclude(980, "Гривнєвий еквівалент від продажу валюти USD", "АТ Універсал Банк");
        assert!(r.is_some());
    }

    #[test]
    fn test_should_auto_exclude_own_funds_uah() {
        let r = should_auto_exclude(980, "Переказ власних коштів", "");
        assert!(r.is_some());
    }

    #[test]
    fn test_should_include_client_payment_uah() {
        let r = should_auto_exclude(980, "Оплата за послуги розробки ПЗ згідно інвойсу №12", "ТОВ Клієнт");
        assert!(r.is_none());
    }

    #[test]
    fn test_should_include_usd_wire() {
        let r = should_auto_exclude(840, "Software development services, invoice #42", "Acme LLC");
        assert!(r.is_none());
    }

    #[test]
    fn test_unix_to_kyiv_date_boundary() {
        // 2026-03-31T22:30:00Z == 2026-04-01T01:30:00+03:00 (EEST in Kyiv, Q2!)
        let ts = Utc.with_ymd_and_hms(2026, 3, 31, 22, 30, 0).unwrap().timestamp();
        let d = unix_to_kyiv_date(ts);
        assert_eq!(d, NaiveDate::from_ymd_opt(2026, 4, 1).unwrap());
        assert_eq!(date_to_quarter(d), (2026, 2));
    }
}
