use anyhow::{anyhow, Context, Result};
use serde::Deserialize;

use crate::nbu_qr::{is_valid_edrpou, is_valid_ua_iban, normalize_iban};

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AutofillProfile {
    #[serde(default)]
    pub full_name: String,
    #[serde(default)]
    pub tin: String,
    #[serde(default)]
    pub sti_code: String,
    #[serde(default)]
    pub kved: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ExtractedRequisite {
    pub kind: String,
    pub iban: String,
    pub edrpou: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AutofillPayload {
    #[serde(default)]
    pub profile: AutofillProfile,
    #[serde(default)]
    pub requisites: Vec<ExtractedRequisite>,
}

#[derive(Clone, Debug)]
pub struct VytyahEpData {
    pub full_name: Option<String>,
    pub tin: Option<String>,
    pub sti_code: Option<String>,
    pub kved: Option<String>,
    pub fop_group: Option<u8>,
    pub ep_percent: Option<f64>,
    pub vat_payer: Option<bool>,
}

/// Extracts `(full_name, tin)` heuristically from an ОК-5 PDF text dump.
pub fn extract_ok5_identity(text: &str) -> (Option<String>, Option<String>) {
    let mut tin: Option<String> = None;
    let mut full_name: Option<String> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_lowercase();

        if tin.is_none()
            && (lower.contains("рнокпп")
                || lower.contains("іпн")
                || lower.contains("реєстраційний номер")
                || lower.contains("облікової картки"))
        {
            if let Some(d) = find_exact_digits(trimmed, 10) {
                tin = Some(d);
            }
        }

        if full_name.is_none()
            && (lower.contains("прізвище")
                || lower.contains("піб")
                || lower.contains("застрахована особа"))
        {
            if let Some((_, rest)) = trimmed.split_once(':') {
                let candidate = clean_person_name(rest);
                if looks_like_person_name(&candidate) {
                    full_name = Some(candidate);
                }
            }
        }
    }

    // Fallback: first standalone 10-digit number in top 25 lines (often TIN in header)
    if tin.is_none() {
        for line in text.lines().take(25) {
            if let Some(d) = find_exact_digits(line, 10) {
                tin = Some(d);
                break;
            }
        }
    }

    (full_name, tin)
}

/// Detects and parses a PDF text dump of "Витяг з реєстру платників єдиного податку".
pub fn parse_vytyah_ep_text(text: &str) -> Result<VytyahEpData> {
    let lower = text.to_lowercase();
    let is_vytyah = lower.contains("витяг з реєстру платників єдиного податку")
        || lower.contains("реєстру платників єдиного податку");
    if !is_vytyah {
        return Err(anyhow!(
            "Цей PDF не схожий на Витяг з реєстру платників єдиного податку."
        ));
    }

    let mut full_name: Option<String> = None;
    let mut tin: Option<String> = None;
    let mut sti_code: Option<String> = None;
    let mut kved: Option<String> = None;
    let mut fop_group: Option<u8> = None;
    let mut ep_percent: Option<f64> = None;
    let mut vat_payer: Option<bool> = None;

    let lines: Vec<&str> = text.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ll = trimmed.to_lowercase();

        if tin.is_none()
            && (ll.contains("рнокпп")
                || ll.contains("податковий номер")
                || ll.contains("іпн")
                || ll.contains("код згідно"))
        {
            if let Some(d) = find_exact_digits(trimmed, 10) {
                tin = Some(d);
            } else if idx + 1 < lines.len() {
                if let Some(d) = find_exact_digits(lines[idx + 1], 10) {
                    tin = Some(d);
                }
            }
        }

        if full_name.is_none()
            && (ll.contains("найменування")
                || ll.contains("прізвище, ім")
                || ll.contains("піб"))
        {
            if let Some((_, rest)) = trimmed.split_once(':') {
                let cleaned = clean_person_name(rest);
                if looks_like_person_name(&cleaned) {
                    full_name = Some(cleaned);
                }
            } else if idx + 1 < lines.len() {
                let cleaned = clean_person_name(lines[idx + 1]);
                if looks_like_person_name(&cleaned) {
                    full_name = Some(cleaned);
                }
            }
        }

        if sti_code.is_none() && (ll.contains("код дпі") || ll.contains("код органу дпс")) {
            if let Some(d) = find_exact_digits(trimmed, 4) {
                sti_code = Some(d);
            }
        }

        if fop_group.is_none() && ll.contains("груп") {
            if ll.contains("трет") || ll.contains("3 груп") || ll.contains("група 3") || ll.contains("iii") {
                fop_group = Some(3);
            } else if ll.contains("друг") || ll.contains("2 груп") || ll.contains("група 2") || ll.contains("ii") {
                fop_group = Some(2);
            } else if ll.contains("перш") || ll.contains("1 груп") || ll.contains("група 1") {
                fop_group = Some(1);
            }
        }

        if ep_percent.is_none() && (ll.contains("ставк") || ll.contains("%")) {
            if ll.contains("5%") || ll.contains("5 %") || ll.contains("5,0") || ll.contains("5.0") {
                ep_percent = Some(5.0);
                vat_payer = Some(false);
                if fop_group.is_none() {
                    fop_group = Some(3);
                }
            } else if ll.contains("3%") || ll.contains("3 %") || ll.contains("3,0") || ll.contains("3.0") {
                ep_percent = Some(3.0);
                vat_payer = Some(true);
                if fop_group.is_none() {
                    fop_group = Some(3);
                }
            }
        }

        if kved.is_none() {
            if let Some(code) = find_kved_code(trimmed) {
                kved = Some(code);
            }
        }
    }

    Ok(VytyahEpData {
        full_name,
        tin,
        sti_code,
        kved,
        fop_group,
        ep_percent,
        vat_payer,
    })
}

/// Deterministically parses tax requisites (IBAN, EDRPOU, recipient name, kind) from plain text.
pub fn parse_requisites_from_text(text: &str) -> Vec<ExtractedRequisite> {
    let mut results: Vec<ExtractedRequisite> = Vec::new();
    let lines: Vec<&str> = text.lines().collect();

    for (i, line) in lines.iter().enumerate() {
        let Some(iban) = find_ua_iban(line) else {
            continue;
        };
        if results.iter().any(|r| r.iban == iban) {
            continue;
        }

        // Inspect a small window around the IBAN line to find kind, EDRPOU, and recipient name.
        let win_start = i.saturating_sub(3);
        let win_end = (i + 4).min(lines.len());
        let window_text = lines[win_start..win_end].join("\n");
        let window_lower = window_text.to_lowercase();

        let kind = if window_lower.contains("18050400")
            || window_lower.contains("єдиного податку")
            || window_lower.contains("єдиний податок")
            || window_lower.contains(" єп ")
            || window_lower.starts_with("єп")
        {
            "ep"
        } else if window_lower.contains("11011700")
            || window_lower.contains("військового збору")
            || window_lower.contains("військовий збір")
            || window_lower.contains(" вз ")
            || window_lower.starts_with("вз")
        {
            "vz"
        } else if window_lower.contains("71040000")
            || window_lower.contains("/204")
            || window_lower.contains("єдиний внесок")
            || window_lower.contains("єдиного внеску")
            || window_lower.contains("єсв")
        {
            "esv"
        } else {
            continue;
        };

        let mut edrpou = None;
        for l in &lines[win_start..win_end] {
            if let Some(d) = find_exact_digits(l, 8) {
                if d != "18050400" && d != "11011700" && d != "71040000" {
                    edrpou = Some(d);
                    break;
                }
            }
        }
        let Some(edrpou) = edrpou else {
            continue;
        };

        let name = lines[win_start..win_end]
            .iter()
            .map(|l| l.trim())
            .find(|l| {
                let ll = l.to_lowercase();
                ll.contains("гук ") || ll.contains("гу дпс") || ll.contains("ук у ")
            })
            .map(|l| clean_recipient_name(l))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "ГУК / Казначейство".to_string());

        results.push(ExtractedRequisite {
            kind: kind.to_string(),
            iban,
            edrpou,
            name,
        });
    }

    results
}

/// Parses and strictly validates JSON returned by Gemini multimodal extraction.
pub fn parse_gemini_autofill_json(raw: &str) -> Result<AutofillPayload> {
    let trimmed = raw.trim();
    let without_fence = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|s| s.trim_start())
        .unwrap_or(trimmed);
    let clean = without_fence
        .strip_suffix("```")
        .map(|s| s.trim_end())
        .unwrap_or(without_fence)
        .trim();

    let parsed: AutofillPayload =
        serde_json::from_str(clean).context("Не вдалося розібрати JSON-відповідь AI")?;

    let profile = AutofillProfile {
        full_name: parsed.profile.full_name.trim().to_string(),
        tin: {
            let t = parsed.profile.tin.trim();
            if t.len() == 10 && t.chars().all(|c| c.is_ascii_digit()) {
                t.to_string()
            } else {
                String::new()
            }
        },
        sti_code: {
            let s = parsed.profile.sti_code.trim();
            if s.len() == 4 && s.chars().all(|c| c.is_ascii_digit()) {
                s.to_string()
            } else {
                String::new()
            }
        },
        kved: {
            let k = parsed.profile.kved.trim();
            find_kved_code(k).unwrap_or_default()
        },
    };

    let mut requisites = Vec::new();
    for r in parsed.requisites {
        let kind = r.kind.trim().to_lowercase();
        if !matches!(kind.as_str(), "ep" | "vz" | "esv") {
            continue;
        }
        let iban = normalize_iban(&r.iban);
        let edrpou = r.edrpou.trim().to_string();
        let name = r.name.trim().to_string();
        if is_valid_ua_iban(&iban) && is_valid_edrpou(&edrpou) && !name.is_empty() {
            if !requisites.iter().any(|existing: &ExtractedRequisite| existing.kind == kind) {
                requisites.push(ExtractedRequisite {
                    kind,
                    iban,
                    edrpou,
                    name,
                });
            }
        }
    }

    Ok(AutofillPayload {
        profile,
        requisites,
    })
}

fn find_exact_digits(line: &str, len: usize) -> Option<String> {
    for tok in line.split(|c: char| !c.is_ascii_digit()) {
        if tok.len() == len {
            return Some(tok.to_string());
        }
    }
    None
}

fn find_ua_iban(line: &str) -> Option<String> {
    // Strip spaces inside line to handle formatted IBANs like "UA28 3000 0100 ..."
    let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    let upper = compact.to_uppercase();
    let bytes = upper.as_bytes();
    if bytes.len() < 29 {
        return None;
    }
    for i in 0..=(bytes.len() - 29) {
        if bytes[i] == b'U' && bytes[i + 1] == b'A' && bytes[i + 2].is_ascii_digit() {
            let slice = &upper[i..i + 29];
            if is_valid_ua_iban(slice) {
                return Some(slice.to_string());
            }
        }
    }
    None
}

fn find_kved_code(line: &str) -> Option<String> {
    for tok in line.split(|c: char| !c.is_ascii_digit() && c != '.') {
        let cleaned = tok.trim_matches('.');
        let mut parts = cleaned.split('.');
        if let (Some(a), Some(b), None) = (parts.next(), parts.next(), parts.next()) {
            if a.len() == 2 && b.len() == 2 && a.chars().all(|c| c.is_ascii_digit()) && b.chars().all(|c| c.is_ascii_digit()) {
                return Some(format!("{}.{}", a, b));
            }
        }
    }
    None
}

fn clean_person_name(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_start_matches(|c: char| !c.is_alphabetic())
        .replace("ФОП", "")
        .replace("ФІЗИЧНА ОСОБА - ПІДПРИЄМЕЦЬ", "")
        .replace("Фізична особа - підприємець", "");
    trimmed.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn looks_like_person_name(s: &str) -> bool {
    let words: Vec<&str> = s.split_whitespace().collect();
    words.len() >= 2 && words.len() <= 4 && s.chars().count() >= 5 && s.chars().count() <= 80
}

fn clean_recipient_name(line: &str) -> String {
    let after_colon = line
        .split_once(':')
        .map(|(_, r)| r)
        .unwrap_or(line)
        .trim();
    after_colon.chars().take(70).collect::<String>().trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_ok5_identity() {
        let sample = "\
Пенсійний фонд України
Форма ОК-5
Прізвище, ім'я, по батькові: Іваненко Олександр Сергійович
РНОКПП: 3456789012
Січень 2026 8647.00 1902.34 Так
";
        let (name, tin) = extract_ok5_identity(sample);
        assert_eq!(name.as_deref(), Some("Іваненко Олександр Сергійович"));
        assert_eq!(tin.as_deref(), Some("3456789012"));
    }

    #[test]
    fn test_parse_vytyah_ep_text() {
        let sample = "\
ВИТЯГ З РЕЄСТРУ ПЛАТНИКІВ ЄДИНОГО ПОДАТКУ
Найменування суб'єкта господарювання: Петренко Марія Іванівна
Податковий номер (РНОКПП): 2987654321
Код ДПІ: 2650
Група платника: третя група
Ставка єдиного податку: 5%
Види господарської діяльності: 62.01 Комп'ютерне програмування
";
        let data = parse_vytyah_ep_text(sample).unwrap();
        assert_eq!(data.full_name.as_deref(), Some("Петренко Марія Іванівна"));
        assert_eq!(data.tin.as_deref(), Some("2987654321"));
        assert_eq!(data.sti_code.as_deref(), Some("2650"));
        assert_eq!(data.fop_group, Some(3));
        assert_eq!(data.ep_percent, Some(5.0));
        assert_eq!(data.vat_payer, Some(false));
        assert_eq!(data.kved.as_deref(), Some("62.01"));
    }

    #[test]
    fn test_parse_requisites_from_text() {
        let sample = "\
Єдиний податок (18050400)
Отримувач: ГУК у м.Києві/м.Київ/18050400
ЄДРПОУ: 37993783
IBAN: UA48 8999 9803 1409 0512 0000 2600 1

Військовий збір (11011700)
Отримувач: ГУК у м.Києві/м.Київ/11011700
ЄДРПОУ: 37993783
IBAN: UA128999980313050117000026001
";
        let reqs = parse_requisites_from_text(sample);
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].kind, "ep");
        assert_eq!(reqs[0].iban, "UA488999980314090512000026001");
        assert_eq!(reqs[0].edrpou, "37993783");
        assert_eq!(reqs[1].kind, "vz");
        assert_eq!(reqs[1].iban, "UA128999980313050117000026001");
    }

    #[test]
    fn test_parse_gemini_autofill_json_validates() {
        let raw = r#"```json
{
  "profile": { "full_name": "Тест Тестович", "tin": "1234567890", "sti_code": "2650", "kved": "62.01" },
  "requisites": [
    { "kind": "ep", "iban": "UA48 8999 9803 1409 0512 0000 2600 1", "edrpou": "37993783", "name": "ГУК у м.Києві" },
    { "kind": "vz", "iban": "INVALID", "edrpou": "37993783", "name": "ГУК" }
  ]
}
```"#;
        let payload = parse_gemini_autofill_json(raw).unwrap();
        assert_eq!(payload.profile.tin, "1234567890");
        assert_eq!(payload.profile.sti_code, "2650");
        assert_eq!(payload.requisites.len(), 1);
        assert_eq!(payload.requisites[0].kind, "ep");
        assert_eq!(payload.requisites[0].iban, "UA488999980314090512000026001");
    }
}
