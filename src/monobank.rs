use anyhow::{anyhow, Context, Result};
use chrono::{NaiveDate, TimeZone, Utc};
use chrono_tz::Europe::Kyiv;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::db::{AccountRow, Db, NewTransaction, TransactionRow};
use crate::nbu::NbuClient;
use crate::tax::{date_to_quarter, round2};

const MONO_MIN_INTERVAL: Duration = Duration::from_secs(61);
const CHUNK_SECONDS: i64 = 31 * 24 * 60 * 60;
const FAST_SYNC_OVERLAP_SECONDS: i64 = 3 * 24 * 60 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncMode {
    Fast,
    Full,
}

/// Computes the starting unix timestamp for syncing an account.
/// In `Fast` mode, starts 3 days before the last synced watermark (clamped to `default_from_unix`).
/// Returns `None` when the account is already synced up to `to_unix`.
pub fn compute_account_from_unix(
    mode: SyncMode,
    watermark: Option<i64>,
    default_from_unix: i64,
    to_unix: i64,
) -> Option<i64> {
    let from = match (mode, watermark) {
        (SyncMode::Fast, Some(prev_to)) => (prev_to - FAST_SYNC_OVERLAP_SECONDS).max(default_from_unix),
        _ => default_from_unix,
    };
    if from >= to_unix {
        None
    } else {
        Some(from)
    }
}

#[derive(Clone)]
pub struct MonobankService {
    http: reqwest::Client,
    per_user_last_call: Arc<Mutex<HashMap<i64, Instant>>>,
    per_user_sync_lock: Arc<Mutex<HashMap<i64, Arc<Mutex<()>>>>>,
}

#[derive(Debug, Deserialize)]
struct ClientInfoResponse {
    #[serde(default)]
    accounts: Vec<MonoAccount>,
}

#[derive(Debug, Deserialize, Clone)]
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

impl MonobankService {
    pub fn new() -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent("fop-bot/0.2")
            .build()?;
        Ok(Self {
            http,
            per_user_last_call: Arc::new(Mutex::new(HashMap::new())),
            per_user_sync_lock: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub async fn get_user_sync_lock(&self, user_id: i64) -> Arc<Mutex<()>> {
        let mut map = self.per_user_sync_lock.lock().await;
        map.entry(user_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn wait_rate_limit(&self, user_id: i64) {
        let sleep_dur = {
            let mut map = self.per_user_last_call.lock().await;
            let now = Instant::now();
            if let Some(prev) = map.get(&user_id).copied() {
                let elapsed = prev.elapsed();
                if elapsed < MONO_MIN_INTERVAL {
                    let wait = MONO_MIN_INTERVAL - elapsed;
                    map.insert(user_id, now + wait);
                    Some(wait)
                } else {
                    map.insert(user_id, now);
                    None
                }
            } else {
                map.insert(user_id, now);
                None
            }
        };

        if let Some(d) = sleep_dur {
            info!(
                "Monobank rate limit (user_id={}): waiting {:.1}s",
                user_id,
                d.as_secs_f64()
            );
            tokio::time::sleep(d).await;
        }
    }

    async fn get_json_with_retry(&self, user_id: i64, token: &str, url: &str) -> Result<String> {
        for attempt in 0..2 {
            self.wait_rate_limit(user_id).await;
            let resp = self
                .http
                .get(url)
                .header("X-Token", token)
                .send()
                .await
                .with_context(|| format!("Monobank request failed: {}", url))?;

            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();

            if status.is_success() {
                return Ok(body);
            }

            if status.as_u16() == 429 && attempt == 0 {
                warn!(
                    "Monobank 429 for user_id={}; waiting 62s before retry",
                    user_id
                );
                tokio::time::sleep(Duration::from_secs(62)).await;
                continue;
            }

            return Err(anyhow!("Monobank API HTTP {}: {}", status, body));
        }

        Err(anyhow!("Monobank API failed after retry"))
    }

    /// Validates a Monobank token by querying `/personal/client-info` without waiting
    /// on the previous statement rate-limit window (still updates timestamp).
    pub async fn validate_and_fetch_fop_accounts(
        &self,
        user_id: i64,
        token: &str,
    ) -> Result<Vec<MonoAccount>> {
        let resp = self
            .http
            .get("https://api.monobank.ua/personal/client-info")
            .header("X-Token", token)
            .send()
            .await
            .context("Не вдалося звернутися до api.monobank.ua")?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow!("Monobank відхилив токен (HTTP {}): {}", status, body));
        }

        {
            let mut map = self.per_user_last_call.lock().await;
            map.insert(user_id, Instant::now());
        }

        let info: ClientInfoResponse =
            serde_json::from_str(&body).context("Failed to parse Monobank client-info JSON")?;
        let fop_accounts: Vec<MonoAccount> = info
            .accounts
            .into_iter()
            .filter(|a| a.account_type.eq_ignore_ascii_case("fop"))
            .collect();
        Ok(fop_accounts)
    }

    pub async fn fetch_fop_accounts(&self, user_id: i64, token: &str) -> Result<Vec<MonoAccount>> {
        let body = self
            .get_json_with_retry(user_id, token, "https://api.monobank.ua/personal/client-info")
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
        user_id: i64,
        token: &str,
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
            let body = self.get_json_with_retry(user_id, token, &url).await?;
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

    pub async fn sync_with_mode<F>(
        &self,
        user_id: i64,
        token: &str,
        db: &Db,
        nbu: &NbuClient,
        default_from_unix: i64,
        to_unix: i64,
        mode: SyncMode,
        mut on_progress: F,
    ) -> Result<SyncSummary>
    where
        F: FnMut(String),
    {
        let accounts: Vec<MonoAccount> = if mode == SyncMode::Fast {
            let cached = db.list_user_accounts(user_id)?;
            if !cached.is_empty() {
                cached
                    .into_iter()
                    .map(|a| MonoAccount {
                        id: a.id,
                        iban: a.iban,
                        currency_code: a.currency_code,
                        account_type: a.account_type,
                        balance: a.balance,
                    })
                    .collect()
            } else {
                let fetched = self.fetch_fop_accounts(user_id, token).await?;
                for acc in &fetched {
                    db.upsert_account(
                        user_id,
                        &AccountRow {
                            id: acc.id.clone(),
                            iban: acc.iban.clone(),
                            currency_code: acc.currency_code,
                            account_type: acc.account_type.clone(),
                            balance: acc.balance,
                        },
                    )?;
                }
                fetched
            }
        } else {
            let fetched = self.fetch_fop_accounts(user_id, token).await?;
            for acc in &fetched {
                db.upsert_account(
                    user_id,
                    &AccountRow {
                        id: acc.id.clone(),
                        iban: acc.iban.clone(),
                        currency_code: acc.currency_code,
                        account_type: acc.account_type.clone(),
                        balance: acc.balance,
                    },
                )?;
            }
            fetched
        };

        let mut summary = SyncSummary {
            accounts_found: accounts.len(),
            ..Default::default()
        };

        if accounts.is_empty() {
            on_progress("ФОП-рахунків у Monobank не знайдено.".to_string());
            return Ok(summary);
        }

        // Build per-account chunk plan so total_steps is exact across all accounts.
        let mut plan: Vec<(&MonoAccount, Option<i64>, Vec<(i64, i64)>)> = Vec::new();
        let mut total_steps = 0usize;

        for acc in &accounts {
            let meta_key = format!("mono_synced_to:{}", acc.id);
            let watermark = db
                .get_user_meta(user_id, &meta_key)?
                .and_then(|v| v.parse::<i64>().ok());

            let Some(acc_from) = compute_account_from_unix(mode, watermark, default_from_unix, to_unix)
            else {
                continue;
            };

            let mut chunks = Vec::new();
            let mut start = acc_from;
            while start < to_unix {
                let end = (start + CHUNK_SECONDS).min(to_unix);
                chunks.push((start, end));
                start = end + 1;
            }
            // Fetch newest periods first so recent quarter data appears in the first minutes.
            chunks.reverse();
            total_steps += chunks.len();
            plan.push((acc, watermark, chunks));
        }

        let mut step = 0usize;
        let mode_label = match mode {
            SyncMode::Fast => "Швидка синхронізація",
            SyncMode::Full => "Повна синхронізація",
        };

        for (acc, prev_watermark, chunks) in plan {
            for &(chunk_from, chunk_to) in &chunks {
                step += 1;
                let from_d = unix_to_kyiv_date(chunk_from);
                let to_d = unix_to_kyiv_date(chunk_to);
                let remaining_calls = total_steps.saturating_sub(step) + 1;
                on_progress(format!(
                    "⏳ <b>{} {}/{}</b> (~{} хв залишилось)\n\
                    Рахунок: <b>{}</b> ({} .. {})\n\
                    <i>Нових знайдено: {} | Вже в базі: {}</i>",
                    mode_label,
                    step,
                    total_steps,
                    remaining_calls,
                    crate::nbu::currency_label(acc.currency_code),
                    from_d,
                    to_d,
                    summary.new_transactions.len(),
                    summary.skipped_existing
                ));

                let items = self
                    .fetch_statement(user_id, token, &acc.id, chunk_from, chunk_to)
                    .await?;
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

                    if let Some(inserted) = db.insert_transaction_if_new(user_id, &new_tx)? {
                        summary.new_transactions.push(inserted);
                    } else {
                        summary.skipped_existing += 1;
                    }
                }
            }

            let new_watermark = prev_watermark.unwrap_or(0).max(to_unix);
            let meta_key = format!("mono_synced_to:{}", acc.id);
            db.set_user_meta(user_id, &meta_key, &new_watermark.to_string())?;
        }

        let now_str = Utc::now()
            .with_timezone(&Kyiv)
            .format("%Y-%m-%d %H:%M")
            .to_string();
        db.set_last_mono_sync(user_id, &now_str)?;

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
        ("з доларового рахунку", "Авто: переказ/продаж з USD рахунку ФОП (щоб не подвоїти дохід)"),
        ("з єврового рахунку", "Авто: переказ/продаж з EUR рахунку ФОП (щоб не подвоїти дохід)"),
        ("з валютного рахунку", "Авто: переказ/продаж з валютного рахунку ФОП (щоб не подвоїти дохід)"),
        ("з рахунку фоп для переказу", "Авто: внутрішній переказ з рахунку ФОП"),
        ("фоп для переказу на картку", "Авто: внутрішній переказ на картку"),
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
    fn test_compute_account_from_unix() {
        let default_from = 1_000_000;
        let to_unix = 2_000_000;
        let watermark = 1_800_000;

        // Full mode always starts from default_from
        assert_eq!(
            compute_account_from_unix(SyncMode::Full, Some(watermark), default_from, to_unix),
            Some(default_from)
        );
        // Fast mode without watermark falls back to default_from
        assert_eq!(
            compute_account_from_unix(SyncMode::Fast, None, default_from, to_unix),
            Some(default_from)
        );
        // Fast mode with watermark uses watermark - 3 days overlap
        assert_eq!(
            compute_account_from_unix(SyncMode::Fast, Some(watermark), default_from, to_unix),
            Some(watermark - FAST_SYNC_OVERLAP_SECONDS)
        );
        // Fast mode clamps to default_from when watermark - 3d is earlier
        assert_eq!(
            compute_account_from_unix(SyncMode::Fast, Some(default_from + 1000), default_from, to_unix),
            Some(default_from)
        );
        // Already caught up (edge case where watermark - 3d >= to_unix)
        assert_eq!(
            compute_account_from_unix(SyncMode::Fast, Some(to_unix + 500_000), default_from, to_unix),
            None
        );
    }

    #[test]
    fn test_should_auto_exclude_mono_usd_to_card_uah() {
        let r = should_auto_exclude(
            980,
            "З доларового рахунку ФОП для переказу на картку",
            "",
        );
        assert!(r.is_some());
        let r_eur = should_auto_exclude(
            980,
            "З єврового рахунку ФОП для переказу на картку",
            "",
        );
        assert!(r_eur.is_some());
    }

    #[test]
    fn test_should_auto_exclude_fx_sale_uah() {
        let r = should_auto_exclude(
            980,
            "Гривнєвий еквівалент від продажу валюти USD",
            "АТ Універсал Банк",
        );
        assert!(r.is_some());
    }

    #[test]
    fn test_should_auto_exclude_own_funds_uah() {
        let r = should_auto_exclude(980, "Переказ власних коштів", "");
        assert!(r.is_some());
    }

    #[test]
    fn test_should_include_client_payment_uah() {
        let r = should_auto_exclude(
            980,
            "Оплата за послуги розробки ПЗ згідно інвойсу №12",
            "ТОВ Клієнт",
        );
        assert!(r.is_none());
    }

    #[test]
    fn test_should_include_usd_wire() {
        let r = should_auto_exclude(840, "Software development services, invoice #42", "Acme LLC");
        assert!(r.is_none());
    }

    #[test]
    fn test_unix_to_kyiv_date_boundary() {
        let ts = Utc
            .with_ymd_and_hms(2026, 3, 31, 22, 30, 0)
            .unwrap()
            .timestamp();
        let d = unix_to_kyiv_date(ts);
        assert_eq!(d, NaiveDate::from_ymd_opt(2026, 4, 1).unwrap());
        assert_eq!(date_to_quarter(d), (2026, 2));
    }
}
