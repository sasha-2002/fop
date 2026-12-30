use std::env;

#[derive(Clone, Debug)]
pub struct Config {
    pub telegram_bot_token: String,
    pub allowed_telegram_ids: Vec<i64>,
    pub admin_telegram_ids: Vec<i64>,
    pub gemini_api_key: String,
    pub gemini_model: String,
    pub gemini_daily_limit_per_user: u32,
    pub encryption_key: String,
    pub sync_interval_minutes: u64,
    pub database_path: String,
}

impl Config {
    pub fn from_env() -> Self {
        let _ = dotenvy::dotenv();

        let telegram_bot_token = env::var("TELEGRAM_BOT_TOKEN")
            .unwrap_or_default()
            .trim()
            .to_string();
        let allowed_telegram_ids =
            parse_ids(&env::var("ALLOWED_TELEGRAM_IDS").unwrap_or_default());
        let admin_telegram_ids = parse_ids(&env::var("ADMIN_TELEGRAM_IDS").unwrap_or_default());
        let gemini_api_key = env::var("GEMINI_API_KEY")
            .unwrap_or_default()
            .trim()
            .to_string();
        let gemini_model = env::var("GEMINI_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "gemini-2.5-flash".to_string());

        let gemini_daily_limit_per_user = env::var("GEMINI_DAILY_LIMIT_PER_USER")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(30);

        let encryption_key = env::var("ENCRYPTION_KEY")
            .unwrap_or_default()
            .trim()
            .to_string();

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
            admin_telegram_ids,
            gemini_api_key,
            gemini_model,
            gemini_daily_limit_per_user,
            encryption_key,
            sync_interval_minutes,
            database_path,
        }
    }

    pub fn has_telegram_token(&self) -> bool {
        !is_placeholder(&self.telegram_bot_token)
    }

    pub fn has_gemini_key(&self) -> bool {
        !is_placeholder(&self.gemini_api_key)
    }

    pub fn has_encryption_key(&self) -> bool {
        !is_placeholder(&self.encryption_key)
    }

    /// Returns the encryption secret: prefers ENCRYPTION_KEY, falls back to TELEGRAM_BOT_TOKEN.
    pub fn encryption_secret(&self) -> String {
        if self.has_encryption_key() {
            self.encryption_key.clone()
        } else {
            self.telegram_bot_token.clone()
        }
    }
}

pub fn is_placeholder(val: &str) -> bool {
    let trimmed = val.trim();
    trimmed.is_empty() || trimmed.starts_with("REPLACE_WITH_")
}

pub fn parse_ids(raw: &str) -> Vec<i64> {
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
    fn test_parse_ids() {
        assert_eq!(parse_ids(""), Vec::<i64>::new());
        assert_eq!(parse_ids("123, 456,invalid, ,789"), vec![123, 456, 789]);
    }
}
