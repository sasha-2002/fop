use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc, Weekday};
use chrono_tz::Europe::Kyiv;

use crate::db::{Db, TransactionRow, UserSettings};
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

/// Returns the first calendar day of the quarter immediately preceding `date`.
/// Guarantees that syncing from this date covers the entire previous reporting quarter
/// (even on the last filing/payment day) plus the current quarter to date.
pub fn prev_quarter_start(date: NaiveDate) -> NaiveDate {
    let (year, q) = date_to_quarter(date);
    match q {
        1 => NaiveDate::from_ymd_opt(year - 1, 10, 1).unwrap(),
        2 => NaiveDate::from_ymd_opt(year, 1, 1).unwrap(),
        3 => NaiveDate::from_ymd_opt(year, 4, 1).unwrap(),
        _ => NaiveDate::from_ymd_opt(year, 7, 1).unwrap(),
    }
}

/// Returns `(year, quarter, is_reporting_period)`.
/// While `today` is within the declaration/payment window for the immediately preceding quarter
/// (40 days declaration + 10 days payment, shifted for weekends), returns that previous quarter
/// with `is_reporting_period = true`. Otherwise returns the current calendar quarter.
pub fn active_reporting_quarter(today: NaiveDate) -> (i32, u32, bool) {
    let (cur_year, cur_q) = date_to_quarter(today);
    let (prev_year, prev_q, prev_q_end) = match cur_q {
        1 => (cur_year - 1, 4, NaiveDate::from_ymd_opt(cur_year - 1, 12, 31).unwrap()),
        2 => (cur_year, 1, NaiveDate::from_ymd_opt(cur_year, 3, 31).unwrap()),
        3 => (cur_year, 2, NaiveDate::from_ymd_opt(cur_year, 6, 30).unwrap()),
        _ => (cur_year, 3, NaiveDate::from_ymd_opt(cur_year, 9, 30).unwrap()),
    };
    let decl_date = shift_weekend_to_monday(prev_q_end + Duration::days(40));
    let pay_date = shift_weekend_to_monday(decl_date + Duration::days(10));
    if today <= pay_date {
        (prev_year, prev_q, true)
    } else {
        (cur_year, cur_q, false)
    }
}

pub fn compute_quarter_summary(
    year_txs: &[TransactionRow],
    year: i32,
    quarter: u32,
    user: &UserSettings,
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
    let ep_rate = user.ep_percent / 100.0;
    let vz_rate = user.vz_percent / 100.0;

    let ep_quarter_uah = round2(quarter_income_uah * ep_rate);
    let vz_quarter_uah = round2(quarter_income_uah * vz_rate);
    let ep_ytd_uah = round2(ytd_income_uah * ep_rate);
    let vz_ytd_uah = round2(ytd_income_uah * vz_rate);
    let total_tax_quarter_uah = round2(ep_quarter_uah + vz_quarter_uah);

    let limit_uah = user.annual_limit_uah;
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

pub fn upcoming_deadlines(today: NaiveDate, user: &UserSettings) -> Vec<DeadlineItem> {
    let mut items = Vec::new();
    let start_year = today.year() - 1;
    let end_year = today.year() + 1;

    if user.fop_group == 3 {
        for year in start_year..=end_year {
            let periods = [
                (1u32, NaiveDate::from_ymd_opt(year, 3, 31).unwrap(), "I кв."),
                (2u32, NaiveDate::from_ymd_opt(year, 6, 30).unwrap(), "II кв."),
                (3u32, NaiveDate::from_ymd_opt(year, 9, 30).unwrap(), "III кв."),
                (
                    4u32,
                    NaiveDate::from_ymd_opt(year, 12, 31).unwrap(),
                    "річна / IV кв.",
                ),
            ];

            for (q, q_end, label) in periods {
                let decl_date = shift_weekend_to_monday(q_end + Duration::days(40));
                let pay_date = shift_weekend_to_monday(decl_date + Duration::days(10));

                let decl_note = if q == 4 {
                    if user.esv_exempt {
                        "Дія / ЕКПП. Перевір ОК-5: якщо всі 12 міс. ЄСВ сплачено роботодавцем/компанією — без Додатку 1."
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
                    title: format!(
                        "Сплата ЄП {:.0}% і ВЗ {:.0}% ({} {})",
                        user.ep_percent, user.vz_percent, label, year
                    ),
                    note: "Звір актуальні IBAN-рахунки в cabinet.tax.gov.ua перед оплатою.".to_string(),
                    days_left: (pay_date - today).num_days(),
                });

                add_esv_or_ok5_deadlines(&mut items, today, year, q, label, user);
            }
        }
    } else {
        // Groups 1 and 2: monthly advance payments of fixed EP + VZ by the 20th, annual declaration within 60 days.
        for year in start_year..=end_year {
            for month in 1..=12u32 {
                let pay_date =
                    shift_weekend_to_monday(NaiveDate::from_ymd_opt(year, month, 20).unwrap());
                items.push(DeadlineItem {
                    key: format!("adv_{}_{:02}", year, month),
                    date: pay_date,
                    title: format!(
                        "Авансовий внесок ЄП + ВЗ ({:02}.{}, {} гр.)",
                        month, year, user.fop_group
                    ),
                    note: "Фіксована ставка ЄП + ВЗ. Перевір актуальну суму та реквізити в cabinet.tax.gov.ua.".to_string(),
                    days_left: (pay_date - today).num_days(),
                });
            }

            let year_end = NaiveDate::from_ymd_opt(year, 12, 31).unwrap();
            let decl_date = shift_weekend_to_monday(year_end + Duration::days(60));
            let decl_note = if user.esv_exempt {
                "Річна декларація (1–2 група). Перевір ОК-5: якщо ЄСВ сплачено за всі 12 міс. — без Додатку 1."
            } else {
                "Річна декларація (1–2 група) разом із Додатком 1 (ЄСВ)."
            };
            items.push(DeadlineItem {
                key: format!("decl_annual_{}", year),
                date: decl_date,
                title: format!("Подача річної декларації за {} рік ({} гр.)", year, user.fop_group),
                note: decl_note.to_string(),
                days_left: (decl_date - today).num_days(),
            });

            for (q, label) in [(1u32, "I кв."), (2, "II кв."), (3, "III кв."), (4, "IV кв.")] {
                add_esv_or_ok5_deadlines(&mut items, today, year, q, label, user);
            }
        }
    }

    items.retain(|i| i.days_left >= 0);
    items.sort_by_key(|i| (i.date, i.title.clone()));
    items
}

fn add_esv_or_ok5_deadlines(
    items: &mut Vec<DeadlineItem>,
    today: NaiveDate,
    year: i32,
    q: u32,
    label: &str,
    user: &UserSettings,
) {
    if user.esv_exempt {
        if q == 4 {
            let ok5_date = NaiveDate::from_ymd_opt(year + 1, 1, 15).unwrap();
            items.push(DeadlineItem {
                key: format!("ok5_{}", year),
                date: ok5_date,
                title: format!("Перевірка довідки ОК-5 за {} рік", year),
                note: "У Дії або на portal.pfu.gov.ua переконайся, що ЄСВ сплачено за всі 12 місяців.".to_string(),
                days_left: (ok5_date - today).num_days(),
            });
        }
    } else {
        let esv_raw = match q {
            1 => NaiveDate::from_ymd_opt(year, 4, 19).unwrap(),
            2 => NaiveDate::from_ymd_opt(year, 7, 19).unwrap(),
            3 => NaiveDate::from_ymd_opt(year, 10, 19).unwrap(),
            _ => NaiveDate::from_ymd_opt(year + 1, 1, 19).unwrap(),
        };
        let esv_date = shift_weekend_to_monday(esv_raw);
        let q_esv = round2(user.esv_monthly_uah * 3.0);
        items.push(DeadlineItem {
            key: format!("esv_{}_q{}", year, q),
            date: esv_date,
            title: format!("Сплата ЄСВ за себе ({} {})", label, year),
            note: format!(
                "Орієнтовно {} за квартал (22% від МЗП × 3 міс.). Звір реквізити в cabinet.tax.gov.ua.",
                format_uah(q_esv)
            ),
            days_left: (esv_date - today).num_days(),
        });
    }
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
            if tx.included_in_income {
                "ТАК".to_string()
            } else {
                "НІ".to_string()
            },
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

pub fn format_context_for_ai(db: &Db, user: &UserSettings) -> String {
    let now = kyiv_now();
    let today = now.date_naive();
    let (year, cur_q) = date_to_quarter(today);
    let year_txs = db.list_transactions_by_year(user.user_id, year).unwrap_or_default();
    let prev_year_txs = db
        .list_transactions_by_year(user.user_id, year - 1)
        .unwrap_or_default();
    let accounts = db.list_user_accounts(user.user_id).unwrap_or_default();

    let (rep_year, rep_q, is_reporting) = active_reporting_quarter(today);
    let mut ctx = String::new();
    ctx.push_str(&format!(
        "Поточна дата (Київ): {} (рік {}, {} квартал)\n",
        today, year, cur_q
    ));
    if is_reporting {
        ctx.push_str(&format!(
            "Активний звітний період: Q{} {}\n",
            rep_q, rep_year
        ));
    }
    ctx.push_str(&format!(
        "Профіль ФОП: {}, річний ліміт = {}, ЄСВ за себе = {}\n",
        user.profile_label(),
        format_uah(user.annual_limit_uah),
        if user.esv_exempt {
            "ЗВІЛЬНЕНИЙ (гіг-контракт / основна робота / пільга)".to_string()
        } else {
            format!(
                "ПЛАТИТЬ САМ (~{}/міс, {}/кв)",
                format_uah(user.esv_monthly_uah),
                format_uah(round2(user.esv_monthly_uah * 3.0))
            )
        }
    ));

    if user.has_monobank() {
        let acc_list: Vec<String> = accounts
            .iter()
            .map(|a| format!("{} ({})", currency_label(a.currency_code), format_minor(a.balance, a.currency_code)))
            .collect();
        ctx.push_str(&format!(
            "Monobank: підключено, остання синхронізація = {}, рахунки: {}\n",
            if user.last_mono_sync.is_empty() {
                "ще не було"
            } else {
                &user.last_mono_sync
            },
            if acc_list.is_empty() {
                "ще не завантажено".to_string()
            } else {
                acc_list.join(", ")
            }
        ));
    } else {
        ctx.push_str("Monobank: ще не підключено\n");
    }

    ctx.push_str(&format!("\nЗведення по кварталах {} року:\n", year));
    for q in 1..=4u32 {
        let s = compute_quarter_summary(&year_txs, year, q, user);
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
        let s = compute_quarter_summary(&prev_year_txs, year - 1, 4, user);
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

    let deadlines = upcoming_deadlines(today, user);
    ctx.push_str("\nНайближчі дедлайни:\n");
    for d in deadlines.iter().take(5) {
        ctx.push_str(&format!("- {} ({}, через {} дн.)\n", d.title, d.date, d.days_left));
    }

    let recent = db.list_recent_transactions(user.user_id, 15).unwrap_or_default();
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
                if tx.included_in_income {
                    "включено"
                } else {
                    "виключено"
                },
                tx.description.chars().take(80).collect::<String>()
            ));
        }
    }

    ctx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{DEFAULT_ESV_MONTHLY_UAH, DEFAULT_LIMIT_GROUP_2, DEFAULT_LIMIT_GROUP_3};

    fn test_user(group: u8, ep: f64, vz: f64, limit: f64, esv_exempt: bool) -> UserSettings {
        UserSettings {
            user_id: 1,
            chat_id: 1,
            username: String::new(),
            first_name: "Test".to_string(),
            fop_group: group,
            vat_payer: ep == 3.0,
            ep_percent: ep,
            vz_percent: vz,
            annual_limit_uah: limit,
            esv_exempt,
            esv_monthly_uah: DEFAULT_ESV_MONTHLY_UAH,
            monobank_token_enc: String::new(),
            auto_sync_enabled: true,
            reminders_enabled: true,
            pending_action: String::new(),
            last_mono_sync: String::new(),
            full_name: String::new(),
            tin: String::new(),
            sti_code: String::new(),
            kved: "62.01".to_string(),
            tax_ep_iban: String::new(),
            tax_ep_edrpou: String::new(),
            tax_ep_name: String::new(),
            tax_vz_iban: String::new(),
            tax_vz_edrpou: String::new(),
            tax_vz_name: String::new(),
            tax_esv_iban: String::new(),
            tax_esv_edrpou: String::new(),
            tax_esv_name: String::new(),
            esv_overpayment_uah: 0.0,
            dps_last_sync: String::new(),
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
    fn test_quarter_summary_group3_and_group2() {
        let u3 = test_user(3, 5.0, 1.0, DEFAULT_LIMIT_GROUP_3, true);
        let txs = vec![
            make_tx(1, 2026, 1, 100_000.0, true),
            make_tx(2, 2026, 1, 50_000.0, false),
            make_tx(3, 2026, 2, 200_000.0, true),
        ];

        let q1 = compute_quarter_summary(&txs, 2026, 1, &u3);
        assert_eq!(q1.tx_count, 1);
        assert_eq!(q1.excluded_count, 1);
        assert_eq!(q1.ep_quarter_uah, 5_000.0);
        assert_eq!(q1.vz_quarter_uah, 1_000.0);
        assert_eq!(q1.total_tax_quarter_uah, 6_000.0);

        let q2 = compute_quarter_summary(&txs, 2026, 2, &u3);
        assert_eq!(q2.ytd_income_uah, 300_000.0);
        assert_eq!(q2.ep_ytd_uah, 15_000.0);
        assert_eq!(q2.vz_ytd_uah, 3_000.0);
        assert_eq!(q2.limit_remaining_uah, 9_791_049.0);

        let u2 = test_user(2, 0.0, 0.0, DEFAULT_LIMIT_GROUP_2, false);
        let g2 = compute_quarter_summary(&txs, 2026, 2, &u2);
        assert_eq!(g2.ytd_income_uah, 300_000.0);
        assert_eq!(g2.total_tax_quarter_uah, 0.0);
        assert_eq!(g2.limit_remaining_uah, 6_911_598.0);
    }

    #[test]
    fn test_deadlines_by_group_and_esv() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();

        let u3_exempt = test_user(3, 5.0, 1.0, DEFAULT_LIMIT_GROUP_3, true);
        let ds_exempt = upcoming_deadlines(today, &u3_exempt);
        assert!(ds_exempt.iter().any(|d| d.key == "ok5_2026"));
        assert!(!ds_exempt.iter().any(|d| d.key.starts_with("esv_")));
        assert!(ds_exempt
            .iter()
            .any(|d| d.key == "decl_2026_q4" && d.date == NaiveDate::from_ymd_opt(2027, 2, 9).unwrap()));

        let u3_pays_esv = test_user(3, 3.0, 1.0, DEFAULT_LIMIT_GROUP_3, false);
        let ds_esv = upcoming_deadlines(today, &u3_pays_esv);
        assert!(ds_esv.iter().any(|d| d.key == "esv_2026_q4"));
        assert!(!ds_esv.iter().any(|d| d.key == "ok5_2026"));

        let u2 = test_user(2, 0.0, 0.0, DEFAULT_LIMIT_GROUP_2, false);
        let ds_g2 = upcoming_deadlines(today, &u2);
        assert!(ds_g2.iter().any(|d| d.key == "adv_2027_01"));
        assert!(ds_g2.iter().any(|d| d.key == "decl_annual_2026"));
        assert!(ds_g2.iter().any(|d| d.key == "esv_2026_q4"));
    }

    #[test]
    fn test_prev_quarter_start() {
        assert_eq!(
            prev_quarter_start(NaiveDate::from_ymd_opt(2027, 2, 9).unwrap()),
            NaiveDate::from_ymd_opt(2026, 10, 1).unwrap()
        );
        assert_eq!(
            prev_quarter_start(NaiveDate::from_ymd_opt(2026, 5, 11).unwrap()),
            NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()
        );
        assert_eq!(
            prev_quarter_start(NaiveDate::from_ymd_opt(2026, 8, 17).unwrap()),
            NaiveDate::from_ymd_opt(2026, 4, 1).unwrap()
        );
        assert_eq!(
            prev_quarter_start(NaiveDate::from_ymd_opt(2026, 12, 30).unwrap()),
            NaiveDate::from_ymd_opt(2026, 7, 1).unwrap()
        );
    }

    #[test]
    fn test_active_reporting_quarter() {
        assert_eq!(
            active_reporting_quarter(NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()),
            (2026, 4, true)
        );
        assert_eq!(
            active_reporting_quarter(NaiveDate::from_ymd_opt(2027, 2, 19).unwrap()),
            (2026, 4, true)
        );
        assert_eq!(
            active_reporting_quarter(NaiveDate::from_ymd_opt(2027, 2, 20).unwrap()),
            (2027, 1, false)
        );
        assert_eq!(
            active_reporting_quarter(NaiveDate::from_ymd_opt(2026, 5, 15).unwrap()),
            (2026, 1, true)
        );
        assert_eq!(
            active_reporting_quarter(NaiveDate::from_ymd_opt(2026, 6, 1).unwrap()),
            (2026, 2, false)
        );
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
