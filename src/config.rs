use std::env;

#[derive(Clone, Debug)]
pub struct Config {
    pub telegram_bot_token: String,
    pub allowed_telegram_ids: Vec<i64>,
    pub monobank_token: String,
    pub gemini_api_key: String,
    pub gemini_model: String,
    pub fop_tax_ep_percent: f64,
    pub fop_tax_vz_percent: f64,
    pub fop_annual_limit_uah: f64,
    pub gig_contract_esv_exempt: bool,
    pub sync_interval_minutes: u64,
    pub database_path: String,
}

impl Config {
    pub fn from_env() -> Self {
        let _ = dotenvy::dotenv();

        let telegram_bot_token = env::var("TELEGRAM_BOT_TOKEN").unwrap_or_default().trim().to_string();
        let allowed_telegram_ids = parse_allowed_ids(&env::var("ALLOWED_TELEGRAM_IDS").unwrap_or_default());
        let monobank_token = env::var("MONOBANK_TOKEN").unwrap_or_default().trim().to_string();
        let gemini_api_key = env::var("GEMINI_API_KEY").unwrap_or_default().trim().to_string();
        let gemini_model = env::var("GEMINI_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "gemini-2.5-flash".to_string());

        let fop_tax_ep_percent = env::var("FOP_TAX_EP_PERCENT")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| *v >= 0.0 && *v <= 100.0)
            .unwrap_or(5.0);

        let fop_tax_vz_percent = env::var("FOP_TAX_VZ_PERCENT")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| *v >= 0.0 && *v <= 100.0)
            .unwrap_or(1.0);

        let fop_annual_limit_uah = env::var("FOP_ANNUAL_LIMIT_UAH")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| *v > 0.0)
            .unwrap_or(10_091_049.0);

        let gig_contract_esv_exempt = env::var("GIG_CONTRACT_ESV_EXEMPT")
            .ok()
            .map(|v| {
                let l = v.trim().to_lowercase();
                matches!(l.as_str(), "true" | "1" | "yes" | "y" | "on")
            })
            .unwrap_or(true);

        let sync_interval_minutes = env::var("SYNC_INTERVAL_MINUTES")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(180)
            .max(5);

        let database_path = env::var("DATABASE_PATH")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "./data/fop.db".to_string());

        Self {
            telegram_bot_token,
            allowed_telegram_ids,
            monobank_token,
            gemini_api_key,
            gemini_model,
            fop_tax_ep_percent,
            fop_tax_vz_percent,
            fop_annual_limit_uah,
            gig_contract_esv_exempt,
            sync_interval_minutes,
            database_path,
        }
    }

    pub fn has_telegram_token(&self) -> bool {
        !is_placeholder(&self.telegram_bot_token)
    }

    pub fn has_monobank_token(&self) -> bool {
        !is_placeholder(&self.monobank_token)
    }

    pub fn has_gemini_key(&self) -> bool {
        !is_placeholder(&self.gemini_api_key)
    }
}

pub fn is_placeholder(val: &str) -> bool {
    let trimmed = val.trim();
    trimmed.is_empty() || trimmed.starts_with("REPLACE_WITH_")
}

pub fn parse_allowed_ids(raw: &str) -> Vec<i64> {
    raw.split(',')
        .filter_map(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<i64>().ok()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_placeholder() {
        assert!(is_placeholder(""));
        assert!(is_placeholder("   "));
        assert!(is_placeholder("REPLACE_WITH_BOTFATHER_TOKEN"));
        assert!(!is_placeholder("123456:ABC-DEF"));
    }

    #[test]
    fn test_parse_allowed_ids() {
        assert_eq!(parse_allowed_ids(""), Vec::<i64>::new());
        assert_eq!(parse_allowed_ids("123, 456,invalid, ,789"), vec![123, 456, 789]);
    }
}
