use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::{Arc, Mutex};

pub const DEFAULT_LIMIT_GROUP_1: f64 = 1_444_049.0;
pub const DEFAULT_LIMIT_GROUP_2: f64 = 7_211_598.0;
pub const DEFAULT_LIMIT_GROUP_3: f64 = 10_091_049.0;
pub const DEFAULT_ESV_MONTHLY_UAH: f64 = 1_902.34;

#[derive(Clone, Debug)]
pub struct UserSettings {
    pub user_id: i64,
    pub chat_id: i64,
    #[allow(dead_code)]
    pub username: String,
    #[allow(dead_code)]
    pub first_name: String,
    pub fop_group: u8,
    pub vat_payer: bool,
    pub ep_percent: f64,
    pub vz_percent: f64,
    pub annual_limit_uah: f64,
    pub esv_exempt: bool,
    pub esv_monthly_uah: f64,
    pub monobank_token_enc: String,
    pub auto_sync_enabled: bool,
    pub reminders_enabled: bool,
    pub pending_action: String,
    pub last_mono_sync: String,
    pub full_name: String,
    pub tin: String,
    pub sti_code: String,
    pub kved: String,
    pub tax_ep_iban: String,
    pub tax_ep_edrpou: String,
    pub tax_ep_name: String,
    pub tax_vz_iban: String,
    pub tax_vz_edrpou: String,
    pub tax_vz_name: String,
    pub tax_esv_iban: String,
    pub tax_esv_edrpou: String,
    pub tax_esv_name: String,
    pub esv_overpayment_uah: f64,
    #[allow(dead_code)]
    pub dps_last_sync: String,
}

impl UserSettings {
    pub fn has_monobank(&self) -> bool {
        !self.monobank_token_enc.is_empty()
    }

    pub fn has_taxpayer_profile(&self) -> bool {
        !self.full_name.trim().is_empty()
            && self.tin.trim().len() == 10
            && self.sti_code.trim().len() == 4
    }

    pub fn tax_requisite(&self, kind: &str) -> (&str, &str, &str) {
        match kind {
            "ep" => (&self.tax_ep_iban, &self.tax_ep_edrpou, &self.tax_ep_name),
            "vz" => (&self.tax_vz_iban, &self.tax_vz_edrpou, &self.tax_vz_name),
            _ => (&self.tax_esv_iban, &self.tax_esv_edrpou, &self.tax_esv_name),
        }
    }

    pub fn has_tax_requisite(&self, kind: &str) -> bool {
        let (iban, edrpou, name) = self.tax_requisite(kind);
        !iban.trim().is_empty() && !edrpou.trim().is_empty() && !name.trim().is_empty()
    }

    pub fn profile_label(&self) -> String {
        match self.fop_group {
            1 => "1 група (фіксований ЄП + ВЗ)".to_string(),
            2 => "2 група (фіксований ЄП + ВЗ)".to_string(),
            _ => {
                if self.vat_payer {
                    format!(
                        "3 група — {:.0}% ЄП + {:.0}% ВЗ (+ ПДВ)",
                        self.ep_percent, self.vz_percent
                    )
                } else {
                    format!(
                        "3 група — {:.0}% ЄП + {:.0}% ВЗ (без ПДВ)",
                        self.ep_percent, self.vz_percent
                    )
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct AccountRow {
    pub id: String,
    pub iban: String,
    pub currency_code: i32,
    pub account_type: String,
    pub balance: i64,
}

#[derive(Clone, Debug)]
pub struct TransactionRow {
    pub row_id: i64,
    pub ext_id: String,
    #[allow(dead_code)]
    pub account_id: String,
    #[allow(dead_code)]
    pub tx_time: i64,
    pub kyiv_date: String,
    pub year: i32,
    pub quarter: u32,
    pub currency_code: i32,
    pub amount_minor: i64,
    pub swift_fee_minor: i64,
    pub nbu_rate: f64,
    pub uah_income: f64,
    pub description: String,
    pub counter_name: String,
    pub included_in_income: bool,
    pub exclude_reason: String,
    pub source: String,
}

#[derive(Clone, Debug)]
pub struct NewTransaction {
    pub ext_id: String,
    pub account_id: String,
    pub tx_time: i64,
    pub kyiv_date: String,
    pub year: i32,
    pub quarter: u32,
    pub currency_code: i32,
    pub amount_minor: i64,
    pub swift_fee_minor: i64,
    pub nbu_rate: f64,
    pub uah_income: f64,
    pub description: String,
    pub counter_name: String,
    pub included_in_income: bool,
    pub exclude_reason: String,
    pub source: String,
}

#[derive(Clone, Debug)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    pub fn open(path: &str) -> Result<Self> {
        if path != ":memory:" {
            if let Some(parent) = Path::new(path).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent).with_context(|| {
                        format!("Failed to create database directory {:?}", parent)
                    })?;
                }
            }
        }

        let conn = Connection::open(path)
            .with_context(|| format!("Failed to open SQLite database at {}", path))?;

        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;

        let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if user_version < 2 {
            conn.execute_batch(
                "
                BEGIN;
                DROP TABLE IF EXISTS accounts;
                DROP TABLE IF EXISTS transactions;
                DROP TABLE IF EXISTS meta;
                DROP TABLE IF EXISTS chat_history;

                CREATE TABLE IF NOT EXISTS users (
                    user_id INTEGER PRIMARY KEY,
                    chat_id INTEGER NOT NULL,
                    username TEXT NOT NULL DEFAULT '',
                    first_name TEXT NOT NULL DEFAULT '',
                    fop_group INTEGER NOT NULL DEFAULT 3,
                    vat_payer INTEGER NOT NULL DEFAULT 0,
                    ep_percent REAL NOT NULL DEFAULT 5.0,
                    vz_percent REAL NOT NULL DEFAULT 1.0,
                    annual_limit_uah REAL NOT NULL DEFAULT 10091049.0,
                    esv_exempt INTEGER NOT NULL DEFAULT 0,
                    esv_monthly_uah REAL NOT NULL DEFAULT 1902.34,
                    monobank_token_enc TEXT NOT NULL DEFAULT '',
                    auto_sync_enabled INTEGER NOT NULL DEFAULT 1,
                    reminders_enabled INTEGER NOT NULL DEFAULT 1,
                    pending_action TEXT NOT NULL DEFAULT '',
                    last_mono_sync TEXT NOT NULL DEFAULT '',
                    ai_requests_date TEXT NOT NULL DEFAULT '',
                    ai_requests_count INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    full_name TEXT NOT NULL DEFAULT '',
                    tin TEXT NOT NULL DEFAULT '',
                    sti_code TEXT NOT NULL DEFAULT '',
                    kved TEXT NOT NULL DEFAULT '62.01',
                    tax_ep_iban TEXT NOT NULL DEFAULT '',
                    tax_ep_edrpou TEXT NOT NULL DEFAULT '',
                    tax_ep_name TEXT NOT NULL DEFAULT '',
                    tax_vz_iban TEXT NOT NULL DEFAULT '',
                    tax_vz_edrpou TEXT NOT NULL DEFAULT '',
                    tax_vz_name TEXT NOT NULL DEFAULT '',
                    tax_esv_iban TEXT NOT NULL DEFAULT '',
                    tax_esv_edrpou TEXT NOT NULL DEFAULT '',
                    tax_esv_name TEXT NOT NULL DEFAULT '',
                    esv_overpayment_uah REAL NOT NULL DEFAULT 0.0,
                    dps_last_sync TEXT NOT NULL DEFAULT ''
                );

                CREATE TABLE IF NOT EXISTS accounts (
                    user_id INTEGER NOT NULL,
                    id TEXT NOT NULL,
                    iban TEXT NOT NULL DEFAULT '',
                    currency_code INTEGER NOT NULL,
                    account_type TEXT NOT NULL,
                    balance INTEGER NOT NULL,
                    updated_at TEXT NOT NULL,
                    PRIMARY KEY (user_id, id)
                );

                CREATE TABLE IF NOT EXISTS transactions (
                    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
                    user_id INTEGER NOT NULL,
                    ext_id TEXT NOT NULL,
                    account_id TEXT NOT NULL,
                    tx_time INTEGER NOT NULL,
                    kyiv_date TEXT NOT NULL,
                    year INTEGER NOT NULL,
                    quarter INTEGER NOT NULL,
                    currency_code INTEGER NOT NULL,
                    amount_minor INTEGER NOT NULL,
                    swift_fee_minor INTEGER NOT NULL DEFAULT 0,
                    nbu_rate REAL NOT NULL,
                    uah_income REAL NOT NULL,
                    description TEXT NOT NULL,
                    counter_name TEXT NOT NULL,
                    included_in_income INTEGER NOT NULL DEFAULT 1,
                    exclude_reason TEXT NOT NULL DEFAULT '',
                    source TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    UNIQUE (user_id, ext_id)
                );

                CREATE INDEX IF NOT EXISTS idx_tx_user_year_q
                    ON transactions (user_id, year, quarter, tx_time);

                CREATE TABLE IF NOT EXISTS nbu_rates (
                    currency_code INTEGER NOT NULL,
                    rate_date TEXT NOT NULL,
                    rate REAL NOT NULL,
                    PRIMARY KEY (currency_code, rate_date)
                );

                CREATE TABLE IF NOT EXISTS user_meta (
                    user_id INTEGER NOT NULL,
                    key TEXT NOT NULL,
                    value TEXT NOT NULL,
                    PRIMARY KEY (user_id, key)
                );

                CREATE TABLE IF NOT EXISTS chat_history (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    user_id INTEGER NOT NULL,
                    role TEXT NOT NULL,
                    content TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );

                CREATE INDEX IF NOT EXISTS idx_chat_history_user
                    ON chat_history (user_id, id);

                PRAGMA user_version = 4;
                COMMIT;
                ",
            )
            .context("Failed to migrate SQLite schema to v4")?;
        } else if user_version == 2 {
            conn.execute_batch(
                "
                BEGIN;
                ALTER TABLE users ADD COLUMN full_name TEXT NOT NULL DEFAULT '';
                ALTER TABLE users ADD COLUMN tin TEXT NOT NULL DEFAULT '';
                ALTER TABLE users ADD COLUMN sti_code TEXT NOT NULL DEFAULT '';
                ALTER TABLE users ADD COLUMN kved TEXT NOT NULL DEFAULT '62.01';
                ALTER TABLE users ADD COLUMN tax_ep_iban TEXT NOT NULL DEFAULT '';
                ALTER TABLE users ADD COLUMN tax_ep_edrpou TEXT NOT NULL DEFAULT '';
                ALTER TABLE users ADD COLUMN tax_ep_name TEXT NOT NULL DEFAULT '';
                ALTER TABLE users ADD COLUMN tax_vz_iban TEXT NOT NULL DEFAULT '';
                ALTER TABLE users ADD COLUMN tax_vz_edrpou TEXT NOT NULL DEFAULT '';
                ALTER TABLE users ADD COLUMN tax_vz_name TEXT NOT NULL DEFAULT '';
                ALTER TABLE users ADD COLUMN tax_esv_iban TEXT NOT NULL DEFAULT '';
                ALTER TABLE users ADD COLUMN tax_esv_edrpou TEXT NOT NULL DEFAULT '';
                ALTER TABLE users ADD COLUMN tax_esv_name TEXT NOT NULL DEFAULT '';
                ALTER TABLE users ADD COLUMN esv_overpayment_uah REAL NOT NULL DEFAULT 0.0;
                ALTER TABLE users ADD COLUMN dps_last_sync TEXT NOT NULL DEFAULT '';
                PRAGMA user_version = 4;
                COMMIT;
                ",
            )
            .context("Failed to migrate SQLite schema from v2 to v4")?;
        } else if user_version == 3 {
            conn.execute_batch(
                "
                BEGIN;
                ALTER TABLE users ADD COLUMN esv_overpayment_uah REAL NOT NULL DEFAULT 0.0;
                ALTER TABLE users ADD COLUMN dps_last_sync TEXT NOT NULL DEFAULT '';
                PRAGMA user_version = 4;
                COMMIT;
                ",
            )
            .context("Failed to migrate SQLite schema from v3 to v4")?;
        }

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn get_or_create_user(
        &self,
        user_id: i64,
        chat_id: i64,
        username: &str,
        first_name: &str,
    ) -> Result<(UserSettings, bool)> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        let existing = query_user(&conn, user_id)?;
        if let Some(u) = existing {
            if u.chat_id != chat_id || u.username != username || u.first_name != first_name {
                conn.execute(
                    "UPDATE users SET chat_id = ?1, username = ?2, first_name = ?3, updated_at = ?4 WHERE user_id = ?5",
                    params![chat_id, username, first_name, now, user_id],
                )?;
                let updated = query_user(&conn, user_id)?
                    .expect("user must exist after update");
                return Ok((updated, false));
            }
            return Ok((u, false));
        }

        conn.execute(
            "INSERT INTO users (
                user_id, chat_id, username, first_name,
                fop_group, vat_payer, ep_percent, vz_percent, annual_limit_uah,
                esv_exempt, esv_monthly_uah, monobank_token_enc,
                auto_sync_enabled, reminders_enabled, pending_action, last_mono_sync,
                ai_requests_date, ai_requests_count, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, 3, 0, 5.0, 1.0, ?5, 0, ?6, '', 1, 1, '', '', '', 0, ?7, ?7)",
            params![
                user_id,
                chat_id,
                username,
                first_name,
                DEFAULT_LIMIT_GROUP_3,
                DEFAULT_ESV_MONTHLY_UAH,
                now
            ],
        )?;

        let created = query_user(&conn, user_id)?.expect("user must exist after insert");
        Ok((created, true))
    }

    pub fn get_user(&self, user_id: i64) -> Result<Option<UserSettings>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        query_user(&conn, user_id)
    }

    pub fn list_users_for_auto_sync(&self) -> Result<Vec<UserSettings>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT user_id, chat_id, username, first_name,
                    fop_group, vat_payer, ep_percent, vz_percent, annual_limit_uah,
                    esv_exempt, esv_monthly_uah, monobank_token_enc,
                    auto_sync_enabled, reminders_enabled, pending_action, last_mono_sync,
                    full_name, tin, sti_code, kved,
                    tax_ep_iban, tax_ep_edrpou, tax_ep_name,
                    tax_vz_iban, tax_vz_edrpou, tax_vz_name,
                    tax_esv_iban, tax_esv_edrpou, tax_esv_name,
                    esv_overpayment_uah, dps_last_sync
             FROM users
             WHERE auto_sync_enabled = 1 AND monobank_token_enc != ''",
        )?;
        let rows = stmt
            .query_map([], map_user_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_users_for_reminders(&self) -> Result<Vec<UserSettings>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT user_id, chat_id, username, first_name,
                    fop_group, vat_payer, ep_percent, vz_percent, annual_limit_uah,
                    esv_exempt, esv_monthly_uah, monobank_token_enc,
                    auto_sync_enabled, reminders_enabled, pending_action, last_mono_sync,
                    full_name, tin, sti_code, kved,
                    tax_ep_iban, tax_ep_edrpou, tax_ep_name,
                    tax_vz_iban, tax_vz_edrpou, tax_vz_name,
                    tax_esv_iban, tax_esv_edrpou, tax_esv_name,
                    esv_overpayment_uah, dps_last_sync
             FROM users
             WHERE reminders_enabled = 1",
        )?;
        let rows = stmt
            .query_map([], map_user_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn count_users_stats(&self) -> Result<(i64, i64, i64)> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let total_users: i64 = conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?;
        let mono_users: i64 = conn.query_row(
            "SELECT COUNT(*) FROM users WHERE monobank_token_enc != ''",
            [],
            |r| r.get(0),
        )?;
        let total_txs: i64 = conn.query_row("SELECT COUNT(*) FROM transactions", [], |r| r.get(0))?;
        Ok((total_users, mono_users, total_txs))
    }

    pub fn set_fop_profile(
        &self,
        user_id: i64,
        fop_group: u8,
        vat_payer: bool,
        ep_percent: f64,
        vz_percent: f64,
        annual_limit_uah: f64,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE users
             SET fop_group = ?1, vat_payer = ?2, ep_percent = ?3, vz_percent = ?4,
                 annual_limit_uah = ?5, updated_at = ?6
             WHERE user_id = ?7",
            params![
                fop_group as i64,
                if vat_payer { 1 } else { 0 },
                ep_percent,
                vz_percent,
                annual_limit_uah,
                now,
                user_id
            ],
        )?;
        Ok(())
    }

    pub fn set_esv_exempt(&self, user_id: i64, exempt: bool) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE users SET esv_exempt = ?1, updated_at = ?2 WHERE user_id = ?3",
            params![if exempt { 1 } else { 0 }, now, user_id],
        )?;
        Ok(())
    }

    pub fn set_esv_overpayment(&self, user_id: i64, amount_uah: f64) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE users SET esv_overpayment_uah = ?1, updated_at = ?2 WHERE user_id = ?3",
            params![amount_uah.max(0.0), now, user_id],
        )?;
        Ok(())
    }

    pub fn set_dps_last_sync(&self, user_id: i64, ts: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE users SET dps_last_sync = ?1, updated_at = ?2 WHERE user_id = ?3",
            params![ts, now, user_id],
        )?;
        Ok(())
    }

    pub fn set_annual_limit(&self, user_id: i64, limit_uah: f64) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE users SET annual_limit_uah = ?1, updated_at = ?2 WHERE user_id = ?3",
            params![limit_uah, now, user_id],
        )?;
        Ok(())
    }

    pub fn set_taxpayer_profile(
        &self,
        user_id: i64,
        full_name: &str,
        tin: &str,
        sti_code: &str,
        kved: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE users SET full_name = ?1, tin = ?2, sti_code = ?3, kved = ?4, updated_at = ?5 WHERE user_id = ?6",
            params![full_name, tin, sti_code, kved, now, user_id],
        )?;
        Ok(())
    }

    pub fn set_tax_requisite(
        &self,
        user_id: i64,
        kind: &str,
        iban: &str,
        edrpou: &str,
        name: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        let sql = match kind {
            "ep" => "UPDATE users SET tax_ep_iban = ?1, tax_ep_edrpou = ?2, tax_ep_name = ?3, updated_at = ?4 WHERE user_id = ?5",
            "vz" => "UPDATE users SET tax_vz_iban = ?1, tax_vz_edrpou = ?2, tax_vz_name = ?3, updated_at = ?4 WHERE user_id = ?5",
            "esv" => "UPDATE users SET tax_esv_iban = ?1, tax_esv_edrpou = ?2, tax_esv_name = ?3, updated_at = ?4 WHERE user_id = ?5",
            _ => anyhow::bail!("Unknown tax requisite kind: {}", kind),
        };
        conn.execute(sql, params![iban, edrpou, name, now, user_id])?;
        Ok(())
    }

    pub fn set_monobank_token(&self, user_id: i64, token_enc: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE users SET monobank_token_enc = ?1, updated_at = ?2 WHERE user_id = ?3",
            params![token_enc, now, user_id],
        )?;
        Ok(())
    }

    pub fn clear_monobank_connection(&self, user_id: i64) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE users SET monobank_token_enc = '', last_mono_sync = '', updated_at = ?1 WHERE user_id = ?2",
            params![now, user_id],
        )?;
        conn.execute("DELETE FROM accounts WHERE user_id = ?1", params![user_id])?;
        Ok(())
    }

    pub fn set_auto_sync(&self, user_id: i64, enabled: bool) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE users SET auto_sync_enabled = ?1, updated_at = ?2 WHERE user_id = ?3",
            params![if enabled { 1 } else { 0 }, now, user_id],
        )?;
        Ok(())
    }

    pub fn set_reminders(&self, user_id: i64, enabled: bool) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE users SET reminders_enabled = ?1, updated_at = ?2 WHERE user_id = ?3",
            params![if enabled { 1 } else { 0 }, now, user_id],
        )?;
        Ok(())
    }

    pub fn set_pending_action(&self, user_id: i64, action: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE users SET pending_action = ?1, updated_at = ?2 WHERE user_id = ?3",
            params![action, now, user_id],
        )?;
        Ok(())
    }

    pub fn set_last_mono_sync(&self, user_id: i64, ts: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE users SET last_mono_sync = ?1, updated_at = ?2 WHERE user_id = ?3",
            params![ts, now, user_id],
        )?;
        Ok(())
    }

    /// Checks per-user daily AI quota. If `limit == 0`, unlimited.
    /// Returns `Ok(true)` if allowed (and increments counter), `Ok(false)` if quota exceeded.
    pub fn check_and_increment_ai_quota(
        &self,
        user_id: i64,
        today_str: &str,
        limit: u32,
    ) -> Result<bool> {
        if limit == 0 {
            return Ok(true);
        }
        let conn = self.conn.lock().expect("db mutex poisoned");
        let row: Option<(String, i64)> = conn
            .query_row(
                "SELECT ai_requests_date, ai_requests_count FROM users WHERE user_id = ?1",
                params![user_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((last_date, count)) = row else {
            return Ok(false);
        };
        let current = if last_date == today_str { count } else { 0 };
        if current >= limit as i64 {
            return Ok(false);
        }
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE users SET ai_requests_date = ?1, ai_requests_count = ?2, updated_at = ?3 WHERE user_id = ?4",
            params![today_str, current + 1, now, user_id],
        )?;
        Ok(true)
    }

    pub fn delete_user_financial_data(&self, user_id: i64) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute("DELETE FROM transactions WHERE user_id = ?1", params![user_id])?;
        conn.execute("DELETE FROM accounts WHERE user_id = ?1", params![user_id])?;
        conn.execute("DELETE FROM chat_history WHERE user_id = ?1", params![user_id])?;
        conn.execute("DELETE FROM user_meta WHERE user_id = ?1", params![user_id])?;
        conn.execute(
            "UPDATE users
             SET monobank_token_enc = '', last_mono_sync = '', pending_action = '', updated_at = ?1
             WHERE user_id = ?2",
            params![now, user_id],
        )?;
        Ok(())
    }

    pub fn upsert_account(&self, user_id: i64, acc: &AccountRow) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO accounts (user_id, id, iban, currency_code, account_type, balance, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(user_id, id) DO UPDATE SET
                 iban = excluded.iban,
                 currency_code = excluded.currency_code,
                 account_type = excluded.account_type,
                 balance = excluded.balance,
                 updated_at = excluded.updated_at",
            params![
                user_id,
                acc.id,
                acc.iban,
                acc.currency_code,
                acc.account_type,
                acc.balance,
                now
            ],
        )?;
        Ok(())
    }

    pub fn list_user_accounts(&self, user_id: i64) -> Result<Vec<AccountRow>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, iban, currency_code, account_type, balance
             FROM accounts
             WHERE user_id = ?1
             ORDER BY currency_code ASC",
        )?;
        let rows = stmt
            .query_map(params![user_id], |r| {
                Ok(AccountRow {
                    id: r.get(0)?,
                    iban: r.get(1)?,
                    currency_code: r.get(2)?,
                    account_type: r.get(3)?,
                    balance: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn insert_transaction_if_new(
        &self,
        user_id: i64,
        tx: &NewTransaction,
    ) -> Result<Option<TransactionRow>> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        let changed = conn.execute(
            "INSERT OR IGNORE INTO transactions (
                user_id, ext_id, account_id, tx_time, kyiv_date, year, quarter,
                currency_code, amount_minor, swift_fee_minor, nbu_rate, uah_income,
                description, counter_name, included_in_income, exclude_reason, source, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                user_id,
                tx.ext_id,
                tx.account_id,
                tx.tx_time,
                tx.kyiv_date,
                tx.year,
                tx.quarter,
                tx.currency_code,
                tx.amount_minor,
                tx.swift_fee_minor,
                tx.nbu_rate,
                tx.uah_income,
                tx.description,
                tx.counter_name,
                if tx.included_in_income { 1 } else { 0 },
                tx.exclude_reason,
                tx.source,
                now
            ],
        )?;

        if changed == 0 {
            return Ok(None);
        }

        let row_id = conn.last_insert_rowid();
        Ok(Some(TransactionRow {
            row_id,
            ext_id: tx.ext_id.clone(),
            account_id: tx.account_id.clone(),
            tx_time: tx.tx_time,
            kyiv_date: tx.kyiv_date.clone(),
            year: tx.year,
            quarter: tx.quarter,
            currency_code: tx.currency_code,
            amount_minor: tx.amount_minor,
            swift_fee_minor: tx.swift_fee_minor,
            nbu_rate: tx.nbu_rate,
            uah_income: tx.uah_income,
            description: tx.description.clone(),
            counter_name: tx.counter_name.clone(),
            included_in_income: tx.included_in_income,
            exclude_reason: tx.exclude_reason.clone(),
            source: tx.source.clone(),
        }))
    }

    pub fn list_transactions_by_year(
        &self,
        user_id: i64,
        year: i32,
    ) -> Result<Vec<TransactionRow>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT row_id, ext_id, account_id, tx_time, kyiv_date, year, quarter,
                    currency_code, amount_minor, swift_fee_minor, nbu_rate, uah_income,
                    description, counter_name, included_in_income, exclude_reason, source
             FROM transactions
             WHERE user_id = ?1 AND year = ?2
             ORDER BY tx_time ASC, row_id ASC",
        )?;
        let rows = stmt
            .query_map(params![user_id, year], map_tx_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_transactions_by_quarter(
        &self,
        user_id: i64,
        year: i32,
        quarter: u32,
    ) -> Result<Vec<TransactionRow>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT row_id, ext_id, account_id, tx_time, kyiv_date, year, quarter,
                    currency_code, amount_minor, swift_fee_minor, nbu_rate, uah_income,
                    description, counter_name, included_in_income, exclude_reason, source
             FROM transactions
             WHERE user_id = ?1 AND year = ?2 AND quarter = ?3
             ORDER BY tx_time ASC, row_id ASC",
        )?;
        let rows = stmt
            .query_map(params![user_id, year, quarter], map_tx_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_recent_transactions(
        &self,
        user_id: i64,
        limit: usize,
    ) -> Result<Vec<TransactionRow>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT row_id, ext_id, account_id, tx_time, kyiv_date, year, quarter,
                    currency_code, amount_minor, swift_fee_minor, nbu_rate, uah_income,
                    description, counter_name, included_in_income, exclude_reason, source
             FROM transactions
             WHERE user_id = ?1
             ORDER BY tx_time DESC, row_id DESC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![user_id, limit as i64], map_tx_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn toggle_transaction_included(
        &self,
        user_id: i64,
        row_id: i64,
    ) -> Result<Option<TransactionRow>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let current: Option<i64> = conn
            .query_row(
                "SELECT included_in_income FROM transactions WHERE row_id = ?1 AND user_id = ?2",
                params![row_id, user_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(val) = current else {
            return Ok(None);
        };
        let new_val = if val == 0 { 1 } else { 0 };
        let new_reason = if new_val == 0 {
            "Виключено вручну"
        } else {
            ""
        };
        conn.execute(
            "UPDATE transactions SET included_in_income = ?1, exclude_reason = ?2 WHERE row_id = ?3 AND user_id = ?4",
            params![new_val, new_reason, row_id, user_id],
        )?;
        let row = conn.query_row(
            "SELECT row_id, ext_id, account_id, tx_time, kyiv_date, year, quarter,
                    currency_code, amount_minor, swift_fee_minor, nbu_rate, uah_income,
                    description, counter_name, included_in_income, exclude_reason, source
             FROM transactions
             WHERE row_id = ?1 AND user_id = ?2",
            params![row_id, user_id],
            map_tx_row,
        )?;
        Ok(Some(row))
    }

    pub fn set_transaction_swift_fee(
        &self,
        user_id: i64,
        row_id: i64,
        fee_minor: i64,
    ) -> Result<Option<TransactionRow>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let found: Option<(i64, f64)> = conn
            .query_row(
                "SELECT amount_minor, nbu_rate FROM transactions WHERE row_id = ?1 AND user_id = ?2",
                params![row_id, user_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((amount_minor, nbu_rate)) = found else {
            return Ok(None);
        };
        let total_minor = amount_minor + fee_minor;
        let uah_income = ((total_minor as f64 / 100.0) * nbu_rate * 100.0).round() / 100.0;
        conn.execute(
            "UPDATE transactions SET swift_fee_minor = ?1, uah_income = ?2 WHERE row_id = ?3 AND user_id = ?4",
            params![fee_minor, uah_income, row_id, user_id],
        )?;
        let row = conn.query_row(
            "SELECT row_id, ext_id, account_id, tx_time, kyiv_date, year, quarter,
                    currency_code, amount_minor, swift_fee_minor, nbu_rate, uah_income,
                    description, counter_name, included_in_income, exclude_reason, source
             FROM transactions
             WHERE row_id = ?1 AND user_id = ?2",
            params![row_id, user_id],
            map_tx_row,
        )?;
        Ok(Some(row))
    }

    pub fn get_nbu_rate(&self, currency_code: i32, rate_date: &str) -> Result<Option<f64>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let rate = conn
            .query_row(
                "SELECT rate FROM nbu_rates WHERE currency_code = ?1 AND rate_date = ?2",
                params![currency_code, rate_date],
                |r| r.get(0),
            )
            .optional()?;
        Ok(rate)
    }

    pub fn set_nbu_rate(&self, currency_code: i32, rate_date: &str, rate: f64) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO nbu_rates (currency_code, rate_date, rate)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(currency_code, rate_date) DO UPDATE SET rate = excluded.rate",
            params![currency_code, rate_date, rate],
        )?;
        Ok(())
    }

    pub fn get_user_meta(&self, user_id: i64, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let val = conn
            .query_row(
                "SELECT value FROM user_meta WHERE user_id = ?1 AND key = ?2",
                params![user_id, key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(val)
    }

    pub fn set_user_meta(&self, user_id: i64, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO user_meta (user_id, key, value)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(user_id, key) DO UPDATE SET value = excluded.value",
            params![user_id, key, value],
        )?;
        Ok(())
    }

    pub fn append_chat(&self, user_id: i64, role: &str, content: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO chat_history (user_id, role, content, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![user_id, role, content, now],
        )?;
        conn.execute(
            "DELETE FROM chat_history
             WHERE user_id = ?1 AND id NOT IN (
                 SELECT id FROM chat_history WHERE user_id = ?1 ORDER BY id DESC LIMIT 24
             )",
            params![user_id],
        )?;
        Ok(())
    }

    pub fn get_chat_history(&self, user_id: i64, limit: usize) -> Result<Vec<ChatMessage>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT role, content FROM (
                 SELECT id, role, content FROM chat_history
                 WHERE user_id = ?1
                 ORDER BY id DESC
                 LIMIT ?2
             ) ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![user_id, limit as i64], |r| {
                Ok(ChatMessage {
                    role: r.get(0)?,
                    content: r.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn clear_chat_history(&self, user_id: i64) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute("DELETE FROM chat_history WHERE user_id = ?1", params![user_id])?;
        Ok(())
    }
}

fn query_user(conn: &Connection, user_id: i64) -> Result<Option<UserSettings>> {
    let mut stmt = conn.prepare(
        "SELECT user_id, chat_id, username, first_name,
                fop_group, vat_payer, ep_percent, vz_percent, annual_limit_uah,
                esv_exempt, esv_monthly_uah, monobank_token_enc,
                auto_sync_enabled, reminders_enabled, pending_action, last_mono_sync,
                full_name, tin, sti_code, kved,
                tax_ep_iban, tax_ep_edrpou, tax_ep_name,
                tax_vz_iban, tax_vz_edrpou, tax_vz_name,
                tax_esv_iban, tax_esv_edrpou, tax_esv_name,
                esv_overpayment_uah, dps_last_sync
         FROM users
         WHERE user_id = ?1",
    )?;
    let row = stmt.query_row(params![user_id], map_user_row).optional()?;
    Ok(row)
}

fn map_user_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<UserSettings> {
    Ok(UserSettings {
        user_id: row.get(0)?,
        chat_id: row.get(1)?,
        username: row.get(2)?,
        first_name: row.get(3)?,
        fop_group: row.get::<_, i64>(4)? as u8,
        vat_payer: row.get::<_, i64>(5)? != 0,
        ep_percent: row.get(6)?,
        vz_percent: row.get(7)?,
        annual_limit_uah: row.get(8)?,
        esv_exempt: row.get::<_, i64>(9)? != 0,
        esv_monthly_uah: row.get(10)?,
        monobank_token_enc: row.get(11)?,
        auto_sync_enabled: row.get::<_, i64>(12)? != 0,
        reminders_enabled: row.get::<_, i64>(13)? != 0,
        pending_action: row.get(14)?,
        last_mono_sync: row.get(15)?,
        full_name: row.get(16)?,
        tin: row.get(17)?,
        sti_code: row.get(18)?,
        kved: row.get(19)?,
        tax_ep_iban: row.get(20)?,
        tax_ep_edrpou: row.get(21)?,
        tax_ep_name: row.get(22)?,
        tax_vz_iban: row.get(23)?,
        tax_vz_edrpou: row.get(24)?,
        tax_vz_name: row.get(25)?,
        tax_esv_iban: row.get(26)?,
        tax_esv_edrpou: row.get(27)?,
        tax_esv_name: row.get(28)?,
        esv_overpayment_uah: row.get(29)?,
        dps_last_sync: row.get(30)?,
    })
}

fn map_tx_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TransactionRow> {
    Ok(TransactionRow {
        row_id: row.get(0)?,
        ext_id: row.get(1)?,
        account_id: row.get(2)?,
        tx_time: row.get(3)?,
        kyiv_date: row.get(4)?,
        year: row.get(5)?,
        quarter: row.get(6)?,
        currency_code: row.get(7)?,
        amount_minor: row.get(8)?,
        swift_fee_minor: row.get(9)?,
        nbu_rate: row.get(10)?,
        uah_income: row.get(11)?,
        description: row.get(12)?,
        counter_name: row.get(13)?,
        included_in_income: row.get::<_, i64>(14)? != 0,
        exclude_reason: row.get(15)?,
        source: row.get(16)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_multi_tenant_isolation() {
        let db = Db::open(":memory:").unwrap();
        let (u1, is_new1) = db.get_or_create_user(1001, 1001, "alice", "Alice").unwrap();
        let (u2, is_new2) = db.get_or_create_user(2002, 2002, "bob", "Bob").unwrap();
        assert!(is_new1 && is_new2);
        assert!(!u1.esv_exempt);
        assert!(!u2.esv_exempt);

        let tx_a = NewTransaction {
            ext_id: "mono:same_id".to_string(),
            account_id: "acc1".to_string(),
            tx_time: 100,
            kyiv_date: "2026-12-10".to_string(),
            year: 2026,
            quarter: 4,
            currency_code: 840,
            amount_minor: 100_000,
            swift_fee_minor: 0,
            nbu_rate: 45.0,
            uah_income: 45_000.0,
            description: "Alice invoice".to_string(),
            counter_name: "Acme".to_string(),
            included_in_income: true,
            exclude_reason: String::new(),
            source: "monobank".to_string(),
        };

        let inserted_a = db.insert_transaction_if_new(u1.user_id, &tx_a).unwrap().unwrap();
        // Same ext_id for User B is allowed because UNIQUE is (user_id, ext_id)
        let inserted_b = db.insert_transaction_if_new(u2.user_id, &tx_a).unwrap().unwrap();
        assert_ne!(inserted_a.row_id, inserted_b.row_id);

        // User B CANNOT toggle or modify User A's transaction
        assert!(db.toggle_transaction_included(u2.user_id, inserted_a.row_id).unwrap().is_none());
        assert!(db.set_transaction_swift_fee(u2.user_id, inserted_a.row_id, 2500).unwrap().is_none());

        // User A CAN toggle their own transaction
        let toggled = db.toggle_transaction_included(u1.user_id, inserted_a.row_id).unwrap().unwrap();
        assert!(!toggled.included_in_income);

        // User B's transaction remains unaffected
        let b_txs = db.list_transactions_by_year(u2.user_id, 2026).unwrap();
        assert_eq!(b_txs.len(), 1);
        assert!(b_txs[0].included_in_income);
    }

    #[test]
    fn test_v2_to_v3_migration_preserves_data() {
        let tmp_path = std::env::temp_dir().join(format!(
            "fop_bot_mig_test_{}.db",
            Utc::now().timestamp_nanos_opt().unwrap_or(1)
        ));
        let path_str = tmp_path.to_str().unwrap();

        // Create a v2 schema database with 1 user and 1 transaction
        {
            let conn = Connection::open(path_str).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE users (
                    user_id INTEGER PRIMARY KEY,
                    chat_id INTEGER NOT NULL,
                    username TEXT NOT NULL DEFAULT '',
                    first_name TEXT NOT NULL DEFAULT '',
                    fop_group INTEGER NOT NULL DEFAULT 3,
                    vat_payer INTEGER NOT NULL DEFAULT 0,
                    ep_percent REAL NOT NULL DEFAULT 5.0,
                    vz_percent REAL NOT NULL DEFAULT 1.0,
                    annual_limit_uah REAL NOT NULL DEFAULT 10091049.0,
                    esv_exempt INTEGER NOT NULL DEFAULT 0,
                    esv_monthly_uah REAL NOT NULL DEFAULT 1902.34,
                    monobank_token_enc TEXT NOT NULL DEFAULT '',
                    auto_sync_enabled INTEGER NOT NULL DEFAULT 1,
                    reminders_enabled INTEGER NOT NULL DEFAULT 1,
                    pending_action TEXT NOT NULL DEFAULT '',
                    last_mono_sync TEXT NOT NULL DEFAULT '',
                    ai_requests_date TEXT NOT NULL DEFAULT '',
                    ai_requests_count INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                CREATE TABLE transactions (
                    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
                    user_id INTEGER NOT NULL,
                    ext_id TEXT NOT NULL,
                    account_id TEXT NOT NULL,
                    tx_time INTEGER NOT NULL,
                    kyiv_date TEXT NOT NULL,
                    year INTEGER NOT NULL,
                    quarter INTEGER NOT NULL,
                    currency_code INTEGER NOT NULL,
                    amount_minor INTEGER NOT NULL,
                    swift_fee_minor INTEGER NOT NULL DEFAULT 0,
                    nbu_rate REAL NOT NULL,
                    uah_income REAL NOT NULL,
                    description TEXT NOT NULL,
                    counter_name TEXT NOT NULL,
                    included_in_income INTEGER NOT NULL DEFAULT 1,
                    exclude_reason TEXT NOT NULL DEFAULT '',
                    source TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    UNIQUE (user_id, ext_id)
                );
                INSERT INTO users (user_id, chat_id, username, first_name, esv_exempt, created_at, updated_at)
                VALUES (777, 777, 'oleks', 'Oleks', 1, '2026-01-01', '2026-01-01');
                INSERT INTO transactions (user_id, ext_id, account_id, tx_time, kyiv_date, year, quarter,
                    currency_code, amount_minor, nbu_rate, uah_income, description, counter_name, source, created_at)
                VALUES (777, 'mono:1', 'acc', 1000, '2026-12-15', 2026, 4,
                    840, 400000, 45.3354, 181341.6, 'Wire', 'Client', 'monobank', '2026-12-15');
                PRAGMA user_version = 2;
                ",
            )
            .unwrap();
        }

        let db = Db::open(path_str).unwrap();
        let u = db.get_user(777).unwrap().unwrap();
        assert!(u.esv_exempt);
        assert_eq!(u.kved, "62.01");
        let txs = db.list_transactions_by_year(777, 2026).unwrap();
        assert_eq!(txs.len(), 1);
        assert_eq!(txs[0].uah_income, 181341.6);

        db.set_taxpayer_profile(777, "Іваненко Олександр", "1234567890", "2650", "62.01")
            .unwrap();
        db.set_tax_requisite(
            777,
            "ep",
            "UA283000010000000026001234567",
            "37993783",
            "ГУК",
        )
        .unwrap();
        db.set_esv_overpayment(777, 11414.04).unwrap();
        db.set_dps_last_sync(777, "2027-01-01 23:10").unwrap();
        let u2 = db.get_user(777).unwrap().unwrap();
        assert!(u2.has_taxpayer_profile());
        assert!(u2.has_tax_requisite("ep"));
        assert_eq!(u2.esv_overpayment_uah, 11414.04);
        assert_eq!(u2.dps_last_sync, "2027-01-01 23:10");

        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn test_ai_daily_quota() {
        let db = Db::open(":memory:").unwrap();
        db.get_or_create_user(42, 42, "test", "Test").unwrap();
        assert!(db.check_and_increment_ai_quota(42, "2026-12-30", 2).unwrap());
        assert!(db.check_and_increment_ai_quota(42, "2026-12-30", 2).unwrap());
        assert!(!db.check_and_increment_ai_quota(42, "2026-12-30", 2).unwrap());
        // Next day resets quota
        assert!(db.check_and_increment_ai_quota(42, "2026-12-31", 2).unwrap());
    }
}
