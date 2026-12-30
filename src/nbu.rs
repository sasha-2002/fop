use anyhow::{anyhow, Context, Result};
use chrono::NaiveDate;
use serde::Deserialize;
use std::time::Duration;

use crate::db::Db;

#[derive(Clone)]
pub struct NbuClient {
    http: reqwest::Client,
}

#[derive(Debug, Deserialize)]
struct NbuRateItem {
    rate: f64,
}

impl NbuClient {
    pub fn new() -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("fop-bot/0.1")
            .build()?;
        Ok(Self { http })
    }

    pub async fn get_rate(&self, db: &Db, currency_code: i32, date: NaiveDate) -> Result<f64> {
        if currency_code == 980 {
            return Ok(1.0);
        }

        let date_str = date.format("%Y-%m-%d").to_string();
        if let Some(cached) = db.get_nbu_rate(currency_code, &date_str)? {
            return Ok(cached);
        }

        let valcode = currency_code_to_str(currency_code)
            .ok_or_else(|| anyhow!("Unsupported currency code: {}", currency_code))?;

        let nbu_date = date.format("%Y%m%d").to_string();
        let url = format!(
            "https://bank.gov.ua/NBUStatService/v1/statdirectory/exchange?valcode={}&date={}&json",
            valcode, nbu_date
        );

        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .with_context(|| format!("Failed to reach NBU API for {} on {}", valcode, date_str))?;

        if !resp.status().is_success() {
            return Err(anyhow!(
                "NBU API returned HTTP {} for {} on {}",
                resp.status(),
                valcode,
                date_str
            ));
        }

        let items: Vec<NbuRateItem> = resp
            .json()
            .await
            .with_context(|| format!("Failed to parse NBU API JSON for {} on {}", valcode, date_str))?;

        let rate = items
            .first()
            .map(|i| i.rate)
            .ok_or_else(|| anyhow!("NBU API returned empty rate list for {} on {}", valcode, date_str))?;

        if !rate.is_finite() || rate <= 0.0 {
            return Err(anyhow!("Invalid NBU rate {} for {} on {}", rate, valcode, date_str));
        }

        db.set_nbu_rate(currency_code, &date_str, rate)?;
        Ok(rate)
    }
}

pub fn currency_code_to_str(code: i32) -> Option<&'static str> {
    match code {
        840 => Some("USD"),
        978 => Some("EUR"),
        980 => Some("UAH"),
        _ => None,
    }
}

pub fn parse_currency_code(s: &str) -> Option<i32> {
    match s.trim().to_uppercase().as_str() {
        "USD" | "$" => Some(840),
        "EUR" | "€" => Some(978),
        "UAH" | "₴" | "ГРН" => Some(980),
        _ => None,
    }
}

pub fn currency_label(code: i32) -> String {
    currency_code_to_str(code)
        .map(|s| s.to_string())
        .unwrap_or_else(|| code.to_string())
}
