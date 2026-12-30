use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::{Arc, Mutex};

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
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("Failed to create database directory {:?}", parent))?;
                }
            }
        }

        let conn = Connection::open(path)
            .with_context(|| format!("Failed to open SQLite database at {}", path))?;

        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS accounts (
                id TEXT PRIMARY KEY,
                iban TEXT NOT NULL DEFAULT '',
                currency_code INTEGER NOT NULL,
                account_type TEXT NOT NULL,
                balance INTEGER NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS transactions (
                row_id INTEGER PRIMARY KEY AUTOINCREMENT,
                ext_id TEXT UNIQUE NOT NULL,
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
                created_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_tx_year_quarter ON transactions (year, quarter, tx_time);

            CREATE TABLE IF NOT EXISTS nbu_rates (
                currency_code INTEGER NOT NULL,
                rate_date TEXT NOT NULL,
                rate REAL NOT NULL,
                PRIMARY KEY (currency_code, rate_date)
            );

            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS chat_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id INTEGER NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_chat_history_chat ON chat_history (chat_id, id);
            ",
        )
        .context("Failed to initialize SQLite schema")?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn upsert_account(&self, acc: &AccountRow) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO accounts (id, iban, currency_code, account_type, balance, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                 iban = excluded.iban,
                 currency_code = excluded.currency_code,
                 account_type = excluded.account_type,
                 balance = excluded.balance,
                 updated_at = excluded.updated_at",
            params![acc.id, acc.iban, acc.currency_code, acc.account_type, acc.balance, now],
        )?;
        Ok(())
    }

    /// Inserts a transaction if `ext_id` does not exist yet.
    /// Returns `Some(TransactionRow)` if newly inserted, or `None` if it already existed
    /// (preserving user's manual `included_in_income` / `swift_fee_minor` overrides).
    pub fn insert_transaction_if_new(&self, tx: &NewTransaction) -> Result<Option<TransactionRow>> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        let changed = conn.execute(
            "INSERT OR IGNORE INTO transactions (
                ext_id, account_id, tx_time, kyiv_date, year, quarter,
                currency_code, amount_minor, swift_fee_minor, nbu_rate, uah_income,
                description, counter_name, included_in_income, exclude_reason, source, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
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

    pub fn list_transactions_by_year(&self, year: i32) -> Result<Vec<TransactionRow>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT row_id, ext_id, account_id, tx_time, kyiv_date, year, quarter,
                    currency_code, amount_minor, swift_fee_minor, nbu_rate, uah_income,
                    description, counter_name, included_in_income, exclude_reason, source
             FROM transactions
             WHERE year = ?1
             ORDER BY tx_time ASC, row_id ASC",
        )?;
        let rows = stmt
            .query_map(params![year], map_tx_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_transactions_by_quarter(&self, year: i32, quarter: u32) -> Result<Vec<TransactionRow>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT row_id, ext_id, account_id, tx_time, kyiv_date, year, quarter,
                    currency_code, amount_minor, swift_fee_minor, nbu_rate, uah_income,
                    description, counter_name, included_in_income, exclude_reason, source
             FROM transactions
             WHERE year = ?1 AND quarter = ?2
             ORDER BY tx_time ASC, row_id ASC",
        )?;
        let rows = stmt
            .query_map(params![year, quarter], map_tx_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_recent_transactions(&self, limit: usize) -> Result<Vec<TransactionRow>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT row_id, ext_id, account_id, tx_time, kyiv_date, year, quarter,
                    currency_code, amount_minor, swift_fee_minor, nbu_rate, uah_income,
                    description, counter_name, included_in_income, exclude_reason, source
             FROM transactions
             ORDER BY tx_time DESC, row_id DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit as i64], map_tx_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn toggle_transaction_included(&self, row_id: i64) -> Result<Option<TransactionRow>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let current: Option<i64> = conn
            .query_row(
                "SELECT included_in_income FROM transactions WHERE row_id = ?1",
                params![row_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(val) = current else {
            return Ok(None);
        };
        let new_val = if val == 0 { 1 } else { 0 };
        let new_reason = if new_val == 0 { "Виключено вручну" } else { "" };
        conn.execute(
            "UPDATE transactions SET included_in_income = ?1, exclude_reason = ?2 WHERE row_id = ?3",
            params![new_val, new_reason, row_id],
        )?;
        let row = conn.query_row(
            "SELECT row_id, ext_id, account_id, tx_time, kyiv_date, year, quarter,
                    currency_code, amount_minor, swift_fee_minor, nbu_rate, uah_income,
                    description, counter_name, included_in_income, exclude_reason, source
             FROM transactions
             WHERE row_id = ?1",
            params![row_id],
            map_tx_row,
        )?;
        Ok(Some(row))
    }

    pub fn set_transaction_swift_fee(&self, row_id: i64, fee_minor: i64) -> Result<Option<TransactionRow>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let found: Option<(i64, f64)> = conn
            .query_row(
                "SELECT amount_minor, nbu_rate FROM transactions WHERE row_id = ?1",
                params![row_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((amount_minor, nbu_rate)) = found else {
            return Ok(None);
        };
        let total_minor = amount_minor + fee_minor;
        let uah_income = ((total_minor as f64 / 100.0) * nbu_rate * 100.0).round() / 100.0;
        conn.execute(
            "UPDATE transactions SET swift_fee_minor = ?1, uah_income = ?2 WHERE row_id = ?3",
            params![fee_minor, uah_income, row_id],
        )?;
        let row = conn.query_row(
            "SELECT row_id, ext_id, account_id, tx_time, kyiv_date, year, quarter,
                    currency_code, amount_minor, swift_fee_minor, nbu_rate, uah_income,
                    description, counter_name, included_in_income, exclude_reason, source
             FROM transactions
             WHERE row_id = ?1",
            params![row_id],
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

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let val = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| r.get(0))
            .optional()?;
        Ok(val)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn append_chat(&self, chat_id: i64, role: &str, content: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO chat_history (chat_id, role, content, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![chat_id, role, content, now],
        )?;
        // Keep only the latest 24 messages (12 turns) per chat.
        conn.execute(
            "DELETE FROM chat_history
             WHERE chat_id = ?1 AND id NOT IN (
                 SELECT id FROM chat_history WHERE chat_id = ?1 ORDER BY id DESC LIMIT 24
             )",
            params![chat_id],
        )?;
        Ok(())
    }

    pub fn get_chat_history(&self, chat_id: i64, limit: usize) -> Result<Vec<ChatMessage>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT role, content FROM (
                 SELECT id, role, content FROM chat_history
                 WHERE chat_id = ?1
                 ORDER BY id DESC
                 LIMIT ?2
             ) ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![chat_id, limit as i64], |r| {
                Ok(ChatMessage {
                    role: r.get(0)?,
                    content: r.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn clear_chat_history(&self, chat_id: i64) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute("DELETE FROM chat_history WHERE chat_id = ?1", params![chat_id])?;
        Ok(())
    }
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
