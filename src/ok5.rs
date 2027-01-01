use anyhow::{anyhow, Context, Result};
use std::io::{Cursor, Read};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const MAX_EXTRACTED_PDF_BYTES: u64 = 10 * 1024 * 1024;

/// Finds and extracts the first `.pdf` file from a `.zip` archive (e.g. Diia / PFU archive
/// containing `ok5.pdf` + `ok5.pdf.p7s`), skipping directories, `__MACOSX/`, and `.p7s` signatures.
pub fn extract_pdf_from_zip(zip_bytes: &[u8]) -> Result<(String, Vec<u8>)> {
    let cursor = Cursor::new(zip_bytes);
    let mut archive =
        zip::ZipArchive::new(cursor).context("Не вдалося відкрити ZIP-архів (пошкоджений файл?).")?;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .context("Помилка читання запису в ZIP-архіві")?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().to_string();
        let lower = name.to_lowercase();
        if lower.starts_with("__macosx/") || lower.ends_with(".p7s") || !lower.ends_with(".pdf") {
            continue;
        }

        let mut buf = Vec::new();
        entry
            .by_ref()
            .take(MAX_EXTRACTED_PDF_BYTES + 1)
            .read_to_end(&mut buf)
            .context("Не вдалося розпакувати PDF із ZIP-архіву")?;

        if buf.len() as u64 > MAX_EXTRACTED_PDF_BYTES {
            return Err(anyhow!("PDF усередині архіву перевищує ліміт 10 МБ."));
        }
        if buf.is_empty() {
            continue;
        }
        return Ok((name, buf));
    }

    Err(anyhow!(
        "У цьому ZIP-архіві не знайдено PDF-файлу (перевір, чи всередині є довідка ОК-5 або Витяг ЄП у форматі .pdf)."
    ))
}

use crate::tax::{format_uah, round2};

const MONTH_NAMES: [&str; 12] = [
    "січень",
    "лютий",
    "березень",
    "квітень",
    "травень",
    "червень",
    "липень",
    "серпень",
    "вересень",
    "жовтень",
    "листопад",
    "грудень",
];

const MONTH_DISPLAY: [&str; 12] = [
    "Січень",
    "Лютий",
    "Березень",
    "Квітень",
    "Травень",
    "Червень",
    "Липень",
    "Серпень",
    "Вересень",
    "Жовтень",
    "Листопад",
    "Грудень",
];

#[derive(Clone, Debug)]
pub struct Ok5Report {
    pub year: i32,
    pub months_paid: [bool; 12],
    pub paid_count: usize,
    pub missing_months: Vec<u32>,
    pub detected_employers: Vec<String>,
}

/// Extracts UTF-8 text from PDF bytes using `pdftotext -layout - -`.
pub async fn extract_pdf_text(pdf_bytes: &[u8]) -> Result<String> {
    if pdf_bytes.is_empty() {
        return Err(anyhow!("PDF файл порожній."));
    }

    let mut child = Command::new("pdftotext")
        .args(["-layout", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Не вдалося запустити pdftotext (перевір встановлення poppler-utils).")?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(pdf_bytes)
            .await
            .context("Не вдалося передати PDF у pdftotext")?;
        drop(stdin);
    }

    let output = child
        .wait_with_output()
        .await
        .context("Помилка очікування pdftotext")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!(
            "Не вдалося прочитати PDF (можливо, файл пошкоджений або запаролений): {}",
            stderr.trim()
        ));
    }

    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    if text.trim().is_empty() {
        return Err(anyhow!(
            "У PDF немає текстового шару (схоже на скан або зображення). Завантаж оригінальний PDF ОК-5 з Дії або portal.pfu.gov.ua."
        ));
    }
    Ok(text)
}

pub fn parse_ok5_text(text: &str, target_year: Option<i32>) -> Result<Ok5Report> {
    let lower = text.to_lowercase();
    let looks_like_ok5 = lower.contains("ок-5")
        || lower.contains("ok-5")
        || lower.contains("застраховану особу")
        || lower.contains("пенсійний фонд")
        || lower.contains("страховий стаж");

    if !looks_like_ok5 {
        return Err(anyhow!(
            "Цей PDF не схожий на довідку ОК-5 від Пенсійного фонду України."
        ));
    }

    let mut found_years: Vec<i32> = Vec::new();
    for token in text.split(|c: char| !c.is_ascii_digit()) {
        if token.len() == 4 {
            if let Ok(y) = token.parse::<i32>() {
                if (2020..=2035).contains(&y) && !found_years.contains(&y) {
                    found_years.push(y);
                }
            }
        }
    }
    found_years.sort();

    let year = match target_year {
        Some(ty) if found_years.contains(&ty) => ty,
        _ => *found_years
            .last()
            .ok_or_else(|| anyhow!("Не вдалося знайти рік у довідці ОК-5."))?,
    };

    let year_str = year.to_string();
    let mut months_paid = [false; 12];
    let mut fallback_paid = [false; 12];
    let mut saw_horizontal_yes_no = false;
    let mut current_section_year: Option<i32> = None;
    let mut detected_employers: Vec<String> = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line_lower = trimmed.to_lowercase();

        // Track active reporting-year heading inside ОК-5 blocks:
        // e.g. "Звітний рік: 2026", "Рік: 2026", "За 2026 рік"
        if line_lower.contains("звітний рік")
            || line_lower.contains("рік:")
            || (line_lower.contains("за ") && line_lower.contains("рік"))
        {
            for tok in trimmed.split(|c: char| !c.is_ascii_digit()) {
                if tok.len() == 4 {
                    if let Ok(y) = tok.parse::<i32>() {
                        if (2020..=2035).contains(&y) {
                            current_section_year = Some(y);
                        }
                    }
                }
            }
        }

        // Capture employer lines when present (e.g. "Страхувальник: ТОВ ...")
        if line_lower.contains("страхувальник") {
            if let Some((_, rest)) = trimmed.split_once(':') {
                let emp = rest.trim();
                if !emp.is_empty()
                    && emp.len() <= 80
                    && !detected_employers.contains(&emp.to_string())
                {
                    detected_employers.push(emp.to_string());
                }
            }
        }

        let in_section = current_section_year == Some(year);
        if in_section {
            // Capture 8-digit employer EDRPOU at the start of a row in the horizontal ОК-5 table
            if let Some(first_tok) = trimmed.split(|c: char| !c.is_ascii_digit()).find(|t| !t.is_empty()) {
                if first_tok.len() == 8 && trimmed.starts_with(first_tok) {
                    let label = format!("ЄДРПОУ {}", first_tok);
                    if !detected_employers.contains(&label) {
                        detected_employers.push(label);
                    }
                }
            }

            // 1. Primary real ПФУ horizontal format: denominator row containing 12 Так/Ні tokens
            let yes_no_tokens: Vec<&str> = line_lower
                .split(|c: char| !c.is_alphabetic())
                .filter(|t| *t == "так" || *t == "ні")
                .collect();
            if yes_no_tokens.len() == 12 {
                saw_horizontal_yes_no = true;
                for (idx, tok) in yes_no_tokens.iter().enumerate() {
                    if *tok == "так" {
                        months_paid[idx] = true;
                    }
                }
                continue;
            }

            // 2. Horizontal fallback rows ("Для пенсії, грн." or "Страховий стаж") with 12 numeric values
            if line_lower.starts_with("для пенсії") || line_lower.starts_with("страховий стаж") {
                let nums: Vec<f64> = trimmed
                    .split_whitespace()
                    .filter_map(|t| {
                        let cleaned = t.replace(',', ".");
                        let num = cleaned.trim_matches(|c: char| !c.is_ascii_digit() && c != '.');
                        if num.is_empty() {
                            None
                        } else {
                            num.parse::<f64>().ok()
                        }
                    })
                    .collect();
                if nums.len() == 12 {
                    for (idx, &v) in nums.iter().enumerate() {
                        if v > 0.0 {
                            fallback_paid[idx] = true;
                        }
                    }
                }
            }
        }

        let in_target_year = line.contains(&year_str) || in_section;
        if !in_target_year {
            continue;
        }

        // Match Ukrainian month names (vertical format fallback)
        for (idx, m_name) in MONTH_NAMES.iter().enumerate() {
            if line_lower.contains(m_name) && line_indicates_paid(&line_lower, m_name, &year_str) {
                months_paid[idx] = true;
            }
        }

        // Match numeric month format like "01   2026 ..." or "2026 01 ..." or "01.2026"
        if line.contains(&year_str) {
            if let Some(m_idx) = detect_numeric_month(trimmed, &year_str) {
                if line_indicates_paid(&line_lower, "", &year_str) {
                    months_paid[m_idx] = true;
                }
            }
        }
    }

    if !saw_horizontal_yes_no && months_paid.iter().all(|&p| !p) && fallback_paid.iter().any(|&p| p) {
        months_paid = fallback_paid;
    }

    let paid_count = months_paid.iter().filter(|&&p| p).count();
    let missing_months: Vec<u32> = months_paid
        .iter()
        .enumerate()
        .filter_map(|(i, &p)| if !p { Some((i + 1) as u32) } else { None })
        .collect();

    Ok(Ok5Report {
        year,
        months_paid,
        paid_count,
        missing_months,
        detected_employers,
    })
}

fn detect_numeric_month(line: &str, year_str: &str) -> Option<usize> {
    // Pattern MM.YYYY or YYYY-MM
    for tok in line.split_whitespace() {
        let clean = tok.trim_matches(|c: char| !c.is_ascii_digit() && c != '.' && c != '-' && c != '/');
        if let Some((a, b)) = clean
            .split_once('.')
            .or_else(|| clean.split_once('-'))
            .or_else(|| clean.split_once('/'))
        {
            if b == year_str && a.len() <= 2 {
                if let Ok(m) = a.parse::<usize>() {
                    if (1..=12).contains(&m) {
                        return Some(m - 1);
                    }
                }
            }
            if a == year_str && b.len() <= 2 {
                if let Ok(m) = b.parse::<usize>() {
                    if (1..=12).contains(&m) {
                        return Some(m - 1);
                    }
                }
            }
        }
    }

    // Pattern starting with month number "01 ..." on a line containing `year_str`
    let first = line.split_whitespace().next()?;
    if first.len() <= 2 && first.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(m) = first.parse::<usize>() {
            if (1..=12).contains(&m) {
                return Some(m - 1);
            }
        }
    }

    None
}

fn line_indicates_paid(line_lower: &str, month_name: &str, year_str: &str) -> bool {
    let stripped = if month_name.is_empty() {
        line_lower.to_string()
    } else {
        line_lower.replace(month_name, " ")
    };

    // Explicit yes/no markers in Ukrainian ОК-5 tables
    let has_yes = stripped
        .split(|c: char| !c.is_alphabetic() && c != '+')
        .any(|t| t == "так" || t == "+");
    if has_yes {
        return true;
    }
    let has_no = stripped
        .split(|c: char| !c.is_alphabetic())
        .any(|t| t == "ні");

    // Check for any positive monetary / day number other than the year and standalone month number
    let mut has_positive_amount = false;
    for tok in stripped.split_whitespace() {
        let cleaned = tok.replace(',', ".");
        let num_str = cleaned.trim_matches(|c: char| !c.is_ascii_digit() && c != '.');
        if num_str.is_empty() || num_str == year_str {
            continue;
        }
        if let Ok(val) = num_str.parse::<f64>() {
            if num_str.contains('.') && val > 0.0 {
                has_positive_amount = true;
            } else if !num_str.contains('.') && val >= 1.0 && val <= 31.0 {
                // Only treat as day count if line doesn't explicitly say "ні"
                if !has_no && stripped.contains('.') {
                    has_positive_amount = true;
                }
            } else if val > 31.0 && num_str.len() != 4 {
                has_positive_amount = true;
            }
        }
    }

    if has_no {
        return false;
    }
    has_positive_amount
}

pub fn format_ok5_report(
    report: &Ok5Report,
    esv_monthly_uah: f64,
    esv_overpayment_uah: f64,
) -> String {
    let mut out = format!(
        "<b>🛡 Перевірка довідки ОК-5 за {} рік</b>\n\n",
        report.year
    );

    for (i, &paid) in report.months_paid.iter().enumerate() {
        let icon = if paid { "✅" } else { "❌" };
        out.push_str(&format!("{} {:<9}", icon, MONTH_DISPLAY[i]));
        if i % 2 == 1 {
            out.push('\n');
        } else {
            out.push_str("  ");
        }
    }

    out.push_str(&format!(
        "\n<b>Сплачено місяців:</b> {}/12\n",
        report.paid_count
    ));

    if !report.detected_employers.is_empty() {
        out.push_str(&format!(
            "<b>Страхувальники:</b> {}\n",
            crate::telegram::escape_html(&report.detected_employers.join(", "))
        ));
    }

    if report.missing_months.is_empty() {
        out.push_str(
            "\n<b>Висновок:</b> Усі 12 місяців закрито! Якщо ти на спрощеній системі і за кожен місяць сплачено не менше мінімального ЄСВ — <b>Додаток 1 (ЄСВ) до річної декларації НЕ подавай</b>.",
        );
    } else {
        let missing_names: Vec<&str> = report
            .missing_months
            .iter()
            .filter_map(|&m| MONTH_DISPLAY.get((m - 1) as usize).copied())
            .collect();
        let est_due = round2(report.missing_months.len() as f64 * esv_monthly_uah);
        out.push_str(&format!(
            "\n<b>Увага! Немає оплати за {} міс.:</b> {}\nПотрібно за ці місяці: <b>{}</b>",
            report.missing_months.len(),
            missing_names.join(", "),
            format_uah(est_due)
        ));
        if esv_overpayment_uah > 0.0 {
            let remaining = round2((est_due - esv_overpayment_uah).max(0.0));
            out.push_str(&format!(
                "\nПереплата ЄСВ у ДПС: <b>{}</b>\nЗалишилось доплатити: <b>{}</b>",
                format_uah(esv_overpayment_uah),
                format_uah(remaining)
            ));
            if remaining <= 0.0 {
                out.push_str("\n✅ <b>Переплата в ДПС повністю покриває ці місяці</b> — доплачувати нічого не треба, лише подай Додаток 1!");
            } else {
                out.push_str("\nПодай Додаток 1 із цими місяцями та доплати залишок.");
            }
        } else {
            out.push_str(" та подати Додаток 1 із цими місяцями.");
        }
    }

    out.push_str(
        "\n\n<i>Примітка: автоматичний розбір носить інформаційний характер — переконайся, що сума внеску за кожен місяць не менша за мінімальний ЄСВ.</i>",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_ok5_all_12_months_paid() {
        let sample = "\
Пенсійний фонд України
Індивідуальні відомості про застраховану особу (Форма ОК-5)
Страхувальник: ТОВ РОЗРОБКА
Рік: 2026
Січень      2026   8647.00   1902.34   31   Так
Лютий       2026   8647.00   1902.34   28   Так
Березень    2026   8647.00   1902.34   31   Так
Квітень     2026   8647.00   1902.34   30   Так
Травень     2026   8647.00   1902.34   31   Так
Червень     2026   8647.00   1902.34   30   Так
Липень      2026   8647.00   1902.34   31   Так
Серпень     2026   8647.00   1902.34   31   Так
Вересень    2026   8647.00   1902.34   30   Так
Жовтень     2026   8647.00   1902.34   31   Так
Листопад    2026   8647.00   1902.34   30   Так
Грудень     2026   8647.00   1902.34   31   Так
";
        let report = parse_ok5_text(sample, Some(2026)).unwrap();
        assert_eq!(report.year, 2026);
        assert_eq!(report.paid_count, 12);
        assert!(report.missing_months.is_empty());
        assert_eq!(report.detected_employers, vec!["ТОВ РОЗРОБКА".to_string()]);
    }

    #[test]
    fn test_parse_ok5_missing_months() {
        let sample = "\
Пенсійний фонд України
Форма ОК-5
За 2026 рік
Січень   2026   0.00   0.00   0   Ні
Лютий    2026   0.00   0.00   0   Ні
Березень 2026   8647.00  1902.34  31  Так
Квітень  2026   8647.00  1902.34  30  Так
";
        let report = parse_ok5_text(sample, Some(2026)).unwrap();
        assert_eq!(report.year, 2026);
        assert_eq!(report.paid_count, 2);
        assert!(report.months_paid[2]);
        assert!(report.months_paid[3]);
        assert!(!report.months_paid[0]);
        assert!(!report.months_paid[1]);
        assert_eq!(report.missing_months.len(), 10);
    }

    #[test]
    fn test_parse_ok5_real_pfu_horizontal_matrix() {
        let sample = "\
Пенсійний фонд України
Індивідуальні відомості про застраховану особу (Форма ОК-5)
Звітний рік: 2025
44841810    8000.00  8000.00  8000.00  8000.00  8000.00  8000.00  8000.00  8000.00  8000.00  8000.00  8000.00  8000.00
             31 Так   28 Так   31 Так   30 Так   31 Так   30 Так   31 Так   31 Так   30 Так   31 Так   30 Так   31 Так
Усього за рік: 96000.00 грн.              Усього за рік для пенсії: 96000.00 грн.

Звітний рік: 2026
Страхувальник
Код   Філія  1        2        3        4        5        6        7        8        9       10       11       12
44841810    8000.00  8000.00  8000.00  8000.00  8000.00  8000.00  8000.00  8000.00     0.00     0.00     0.00     0.00
             31|Так   28|Так   31|Так   30|Так   31|Так   30|Так   31|Так   31|Ні     0|Ні     0|Ні     0|Ні     0|Ні
Усього, грн. 8000.00  8000.00  8000.00  8000.00  8000.00  8000.00  8000.00  8000.00     0.00     0.00     0.00     0.00
Для пенсії, грн. 8000.00  8000.00  8000.00  8000.00  8000.00  8000.00  8000.00     0.00     0.00     0.00     0.00     0.00
Страховий стаж    28       25       28       27       28       27       28        0        0        0        0        0
Усього за рік: 64000.00 грн.              Усього за рік для пенсії: 56000.00 грн.
";
        let report = parse_ok5_text(sample, Some(2026)).unwrap();
        assert_eq!(report.year, 2026);
        assert_eq!(report.paid_count, 7);
        assert_eq!(report.months_paid, [true, true, true, true, true, true, true, false, false, false, false, false]);
        assert_eq!(report.missing_months, vec![8, 9, 10, 11, 12]);
        assert_eq!(report.detected_employers, vec!["ЄДРПОУ 44841810".to_string()]);
    }

    #[test]
    fn test_extract_pdf_from_zip() {
        use std::io::Write;
        let mut buf = Vec::new();
        {
            let mut writer = zip::ZipWriter::new(Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default();
            writer.start_file("ok5.pdf.p7s", opts).unwrap();
            writer.write_all(b"signature").unwrap();
            writer.start_file("ok5.pdf", opts).unwrap();
            writer.write_all(b"%PDF-1.4 sample content").unwrap();
            writer.finish().unwrap();
        }

        let (name, pdf) = extract_pdf_from_zip(&buf).unwrap();
        assert_eq!(name, "ok5.pdf");
        assert_eq!(pdf, b"%PDF-1.4 sample content");
    }

    #[test]
    fn test_parse_ok5_rejects_unrelated_pdf() {
        let sample = "Інвойс №42 за послуги розробки програмного забезпечення. Сума: $3000.";
        assert!(parse_ok5_text(sample, None).is_err());
    }
}
