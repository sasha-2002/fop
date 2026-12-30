use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc, Weekday};
use chrono_tz::Europe::Kyiv;

use crate::config::Config;
use crate::db::{Db, TransactionRow};
use crate::nbu::currency_label;

#[derive(Clone, Debug)]
pub struct QuarterSummary {
    pub year: i32,
    pub quarter: u32,
    pub tx_count: usize,
    pub excluded_count: usize,
    pub quarter_income_uah: f64,
    pub ytd_income_uah: f64,
    pub ep_quarter_uah: f64,
    pub vz_quarter_uah: f64,
    pub ep_ytd_uah: f64,
    pub vz_ytd_uah: f64,
    pub total_tax_quarter_uah: f64,
    pub limit_uah: f64,
    pub limit_used_percent: f64,
    pub limit_remaining_uah: f64,
}

#[derive(Clone, Debug)]
pub struct DeadlineItem {
    pub key: String,
    pub date: NaiveDate,
    pub title: String,
    pub note: String,
    pub days_left: i64,
}

pub fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

pub fn kyiv_now() -> DateTime<chrono_tz::Tz> {
    Utc::now().with_timezone(&Kyiv)
}

pub fn date_to_quarter(date: NaiveDate) -> (i32, u32) {
    let q = (date.month() - 1) / 3 + 1;
    (date.year(), q)
}

pub fn compute_quarter_summary(
    year_txs: &[TransactionRow],
    year: i32,
    quarter: u32,
    config: &Config,
) -> QuarterSummary {
    let mut tx_count = 0usize;
    let mut excluded_count = 0usize;
    let mut quarter_income = 0.0f64;
    let mut ytd_income = 0.0f64;

    for tx in year_txs {
        if tx.year != year {
            continue;
        }
        if tx.quarter == quarter {
            if tx.included_in_income {
                tx_count += 1;
                quarter_income += tx.uah_income;
            } else {
                excluded_count += 1;
            }
        }
        if tx.quarter <= quarter && tx.included_in_income {
            ytd_income += tx.uah_income;
        }
    }

    let quarter_income_uah = round2(quarter_income);
    let ytd_income_uah = round2(ytd_income);
    let ep_rate = config.fop_tax_ep_percent / 100.0;
    let vz_rate = config.fop_tax_vz_percent / 100.0;

    let ep_quarter_uah = round2(quarter_income_uah * ep_rate);
    let vz_quarter_uah = round2(quarter_income_uah * vz_rate);
    let ep_ytd_uah = round2(ytd_income_uah * ep_rate);
    let vz_ytd_uah = round2(ytd_income_uah * vz_rate);
    let total_tax_quarter_uah = round2(ep_quarter_uah + vz_quarter_uah);

    let limit_uah = config.fop_annual_limit_uah;
    let limit_used_percent = if limit_uah > 0.0 {
        round2((ytd_income_uah / limit_uah) * 100.0)
    } else {
        0.0
    };
    let limit_remaining_uah = round2((limit_uah - ytd_income_uah).max(0.0));

    QuarterSummary {
        year,
        quarter,
        tx_count,
        excluded_count,
        quarter_income_uah,
        ytd_income_uah,
        ep_quarter_uah,
        vz_quarter_uah,
        ep_ytd_uah,
        vz_ytd_uah,
        total_tax_quarter_uah,
        limit_uah,
        limit_used_percent,
        limit_remaining_uah,
    }
}

pub fn shift_weekend_to_monday(date: NaiveDate) -> NaiveDate {
    match date.weekday() {
        Weekday::Sat => date + Duration::days(2),
        Weekday::Sun => date + Duration::days(1),
        _ => date,
    }
}

/// Computes upcoming FOP Group 3 deadlines from `today` across the current and next year.
pub fn upcoming_deadlines(today: NaiveDate, gig_exempt: bool) -> Vec<DeadlineItem> {
    let mut items = Vec::new();
    let start_year = today.year() - 1;
    let end_year = today.year() + 1;

    for year in start_year..=end_year {
        let periods = [
            (1u32, NaiveDate::from_ymd_opt(year, 3, 31).unwrap(), "I кв."),
            (2u32, NaiveDate::from_ymd_opt(year, 6, 30).unwrap(), "II кв."),
            (3u32, NaiveDate::from_ymd_opt(year, 9, 30).unwrap(), "III кв."),
            (4u32, NaiveDate::from_ymd_opt(year, 12, 31).unwrap(), "річна / IV кв."),
        ];

        for (q, q_end, label) in periods {
            let decl_date = shift_weekend_to_monday(q_end + Duration::days(40));
            let pay_date = shift_weekend_to_monday(decl_date + Duration::days(10));

            let decl_note = if q == 4 {
                if gig_exempt {
                    "Дія / ЕКПП. Перевір ОК-5: якщо всі 12 міс. ЄСВ сплачено по гіг-контракту — без Додатку 1."
                } else {
                    "Дія / ЕКПП. Подай річну декларацію разом із Додатком 1 (ЄСВ)."
                }
            } else {
                "Дія → Податки ФОП → Декларація платника єдиного податку."
            };

            items.push(DeadlineItem {
                key: format!("decl_{}_q{}", year, q),
                date: decl_date,
                title: format!("Подача декларації ({} {})", label, year),
                note: decl_note.to_string(),
                days_left: (decl_date - today).num_days(),
            });

            items.push(DeadlineItem {
                key: format!("pay_{}_q{}", year, q),
                date: pay_date,
                title: format!("Сплата ЄП 5% і ВЗ 1% ({} {})", label, year),
                note: "Звір актуальні IBAN-рахунки в cabinet.tax.gov.ua перед оплатою.".to_string(),
                days_left: (pay_date - today).num_days(),
            });

            if gig_exempt && q == 4 {
                let ok5_date = NaiveDate::from_ymd_opt(year + 1, 1, 15).unwrap();
                items.push(DeadlineItem {
                    key: format!("ok5_{}", year),
                    date: ok5_date,
                    title: format!("Перевірка довідки ОК-5 за {} рік", year),
                    note: "У Дії або на portal.pfu.gov.ua переконайся, що компанія сплатила ЄСВ за всі 12 місяців.".to_string(),
                    days_left: (ok5_date - today).num_days(),
                });
            }

            if !gig_exempt {
                let esv_raw = match q {
                    1 => NaiveDate::from_ymd_opt(year, 4, 19).unwrap(),
                    2 => NaiveDate::from_ymd_opt(year, 7, 19).unwrap(),
                    3 => NaiveDate::from_ymd_opt(year, 10, 19).unwrap(),
                    _ => NaiveDate::from_ymd_opt(year + 1, 1, 19).unwrap(),
                };
                let esv_date = shift_weekend_to_monday(esv_raw);
                items.push(DeadlineItem {
                    key: format!("esv_{}_q{}", year, q),
                    date: esv_date,
                    title: format!("Сплата ЄСВ за себе ({} {})", label, year),
                    note: "Мінімальний ЄСВ (22% від МЗП) за квартал.".to_string(),
                    days_left: (esv_date - today).num_days(),
                });
            }
        }
    }

    items.retain(|i| i.days_left >= 0);
    items.sort_by_key(|i| (i.date, i.title.clone()));
    items
}

pub fn format_uah(v: f64) -> String {
    let rounded = round2(v);
    let sign = if rounded < 0.0 { "-" } else { "" };
    let abs = rounded.abs();
    let raw = format!("{:.2}", abs);
    let mut parts = raw.split('.');
    let int_part = parts.next().unwrap_or("0");
    let frac_part = parts.next().unwrap_or("00");

    let mut out = String::new();
    let chars: Vec<char> = int_part.chars().rev().collect();
    for (i, ch) in chars.iter().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(' ');
        }
        out.push(*ch);
    }
    let grouped: String = out.chars().rev().collect();
    format!("{}{}.{} грн", sign, grouped, frac_part)
}

pub fn format_minor(minor: i64, currency_code: i32) -> String {
    format!("{:.2} {}", minor as f64 / 100.0, currency_label(currency_code))
}

pub fn export_csv(txs: &[TransactionRow]) -> Vec<u8> {
    let mut out = String::from("\u{FEFF}");
    out.push_str("ID,Дата (Київ),Рік,Квартал,Валюта,Сума,SWIFT комісія,Курс НБУ,Дохід (грн),Включено в дохід,Примітка/Причина,Контрагент,Призначення,Джерело,ExtID\r\n");

    for tx in txs {
        let fields = [
            tx.row_id.to_string(),
            csv_escape(&tx.kyiv_date),
            tx.year.to_string(),
            tx.quarter.to_string(),
            currency_label(tx.currency_code),
            format!("{:.2}", tx.amount_minor as f64 / 100.0),
            format!("{:.2}", tx.swift_fee_minor as f64 / 100.0),
            format!("{:.4}", tx.nbu_rate),
            format!("{:.2}", tx.uah_income),
            if tx.included_in_income { "ТАК".to_string() } else { "НІ".to_string() },
            csv_escape(&tx.exclude_reason),
            csv_escape(&tx.counter_name),
            csv_escape(&tx.description),
            csv_escape(&tx.source),
            csv_escape(&tx.ext_id),
        ];
        out.push_str(&fields.join(","));
        out.push_str("\r\n");
    }

    out.into_bytes()
}

fn csv_escape(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

pub fn format_context_for_ai(db: &Db, config: &Config) -> String {
    let now = kyiv_now();
    let today = now.date_naive();
    let (year, cur_q) = date_to_quarter(today);
    let year_txs = db.list_transactions_by_year(year).unwrap_or_default();
    let prev_year_txs = db.list_transactions_by_year(year - 1).unwrap_or_default();

    let mut ctx = String::new();
    ctx.push_str(&format!("Поточна дата (Київ): {} (рік {}, {} квартал)\n", today, year, cur_q));
    ctx.push_str(&format!(
        "Параметри ФОП 3 групи: ЄП = {:.1}%, ВЗ = {:.1}%, річний ліміт = {}, гіг-контракт (звільнення від ЄСВ) = {}\n",
        config.fop_tax_ep_percent,
        config.fop_tax_vz_percent,
        format_uah(config.fop_annual_limit_uah),
        if config.gig_contract_esv_exempt { "ТАК" } else { "НІ" }
    ));

    if let Ok(Some(last_sync)) = db.get_meta("last_mono_sync") {
        ctx.push_str(&format!("Остання синхронізація Monobank: {}\n", last_sync));
    } else {
        ctx.push_str("Остання синхронізація Monobank: ще не виконувалась\n");
    }

    ctx.push_str(&format!("\nЗведення по кварталах {} року:\n", year));
    for q in 1..=4u32 {
        let s = compute_quarter_summary(&year_txs, year, q, config);
        if s.tx_count > 0 || s.excluded_count > 0 || q == cur_q {
            ctx.push_str(&format!(
                "- Q{}: дохід={}, наростаючий={}, ЄП_кв={}, ВЗ_кв={}, разом_кв={}, операцій={}, виключено={}, використано_ліміту={:.2}%\n",
                q,
                format_uah(s.quarter_income_uah),
                format_uah(s.ytd_income_uah),
                format_uah(s.ep_quarter_uah),
                format_uah(s.vz_quarter_uah),
                format_uah(s.total_tax_quarter_uah),
                s.tx_count,
                s.excluded_count,
                s.limit_used_percent
            ));
        }
    }

    if !prev_year_txs.is_empty() {
        let s = compute_quarter_summary(&prev_year_txs, year - 1, 4, config);
        ctx.push_str(&format!(
            "\n{} рік (всього): дохід={}, ЄП_рік={}, ВЗ_рік={}, Q4_дохід={}, Q4_ЄП={}, Q4_ВЗ={}\n",
            year - 1,
            format_uah(s.ytd_income_uah),
            format_uah(s.ep_ytd_uah),
            format_uah(s.vz_ytd_uah),
            format_uah(s.quarter_income_uah),
            format_uah(s.ep_quarter_uah),
            format_uah(s.vz_quarter_uah),
        ));
    }

    let deadlines = upcoming_deadlines(today, config.gig_contract_esv_exempt);
    ctx.push_str("\nНайближчі дедлайни:\n");
    for d in deadlines.iter().take(4) {
        ctx.push_str(&format!("- {} ({}, через {} дн.)\n", d.title, d.date, d.days_left));
    }

    let recent = db.list_recent_transactions(15).unwrap_or_default();
    if !recent.is_empty() {
        ctx.push_str("\nОстанні операції (до 15):\n");
        for tx in recent {
            ctx.push_str(&format!(
                "- #{} | {} | {} (fee {}) | курс {:.4} | {} | {} | {}\n",
                tx.row_id,
                tx.kyiv_date,
                format_minor(tx.amount_minor, tx.currency_code),
                format_minor(tx.swift_fee_minor, tx.currency_code),
                tx.nbu_rate,
                format_uah(tx.uah_income),
                if tx.included_in_income { "включено" } else { "виключено" },
                tx.description.chars().take(80).collect::<String>()
            ));
        }
    }

    ctx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> Config {
        Config {
            telegram_bot_token: String::new(),
            allowed_telegram_ids: vec![],
            monobank_token: String::new(),
            gemini_api_key: String::new(),
            gemini_model: "gemini-2.5-flash".to_string(),
            fop_tax_ep_percent: 5.0,
            fop_tax_vz_percent: 1.0,
            fop_annual_limit_uah: 10_091_049.0,
            gig_contract_esv_exempt: true,
            sync_interval_minutes: 180,
            database_path: ":memory:".to_string(),
        }
    }

    fn make_tx(row_id: i64, year: i32, quarter: u32, uah: f64, included: bool) -> TransactionRow {
        TransactionRow {
            row_id,
            ext_id: format!("t{}", row_id),
            account_id: "acc".to_string(),
            tx_time: 1,
            kyiv_date: format!("{}-01-15", year),
            year,
            quarter,
            currency_code: 840,
            amount_minor: 100_000,
            swift_fee_minor: 0,
            nbu_rate: 40.0,
            uah_income: uah,
            description: "Payment, \"Test\"".to_string(),
            counter_name: "Client LLC".to_string(),
            included_in_income: included,
            exclude_reason: String::new(),
            source: "monobank".to_string(),
        }
    }

    #[test]
    fn test_quarter_summary_math() {
        let cfg = test_config();
        let txs = vec![
            make_tx(1, 2026, 1, 100_000.0, true),
            make_tx(2, 2026, 1, 50_000.0, false), // excluded FX sale
            make_tx(3, 2026, 2, 200_000.0, true),
        ];

        let q1 = compute_quarter_summary(&txs, 2026, 1, &cfg);
        assert_eq!(q1.tx_count, 1);
        assert_eq!(q1.excluded_count, 1);
        assert_eq!(q1.quarter_income_uah, 100_000.0);
        assert_eq!(q1.ytd_income_uah, 100_000.0);
        assert_eq!(q1.ep_quarter_uah, 5_000.0);
        assert_eq!(q1.vz_quarter_uah, 1_000.0);
        assert_eq!(q1.total_tax_quarter_uah, 6_000.0);

        let q2 = compute_quarter_summary(&txs, 2026, 2, &cfg);
        assert_eq!(q2.quarter_income_uah, 200_000.0);
        assert_eq!(q2.ytd_income_uah, 300_000.0);
        assert_eq!(q2.ep_quarter_uah, 10_000.0);
        assert_eq!(q2.vz_quarter_uah, 2_000.0);
        assert_eq!(q2.ep_ytd_uah, 15_000.0);
        assert_eq!(q2.vz_ytd_uah, 3_000.0);
        assert_eq!(q2.limit_remaining_uah, 9_791_049.0);
    }

    #[test]
    fn test_weekend_shift_and_deadlines() {
        // 2026-05-10 is Sunday -> shifted to Monday 2026-05-11
        let sun = NaiveDate::from_ymd_opt(2026, 5, 10).unwrap();
        assert_eq!(shift_weekend_to_monday(sun), NaiveDate::from_ymd_opt(2026, 5, 11).unwrap());

        let today = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        let ds = upcoming_deadlines(today, true);
        assert!(ds.iter().any(|d| d.key == "ok5_2026"));
        assert!(ds.iter().any(|d| d.key == "decl_2026_q4" && d.date == NaiveDate::from_ymd_opt(2027, 2, 9).unwrap()));
        assert!(ds.iter().any(|d| d.key == "pay_2026_q4" && d.date == NaiveDate::from_ymd_opt(2027, 2, 19).unwrap()));
        assert!(!ds.iter().any(|d| d.key.starts_with("esv_")));
    }

    #[test]
    fn test_csv_export_bom_and_escape() {
        let txs = vec![make_tx(1, 2026, 1, 40_000.0, true)];
        let bytes = export_csv(&txs);
        assert!(bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("\"Payment, \"\"Test\"\"\""));
        assert!(text.contains("40000.00"));
    }
}
