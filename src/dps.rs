use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Cursor, Read};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{info, warn};

use crate::autofill::ExtractedRequisite;
use crate::nbu_qr::{is_valid_edrpou, is_valid_ua_iban, normalize_iban};
use crate::tax::round2;

pub const DEFAULT_KEP_HELPER_PATH: &str = "/var/www/fop-bot/kep-helper/sign.js";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct KepSignRequest<'a> {
    key_base64: String,
    #[serde(default)]
    certs_base64: Vec<String>,
    password: &'a str,
    tin_hint: &'a str,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KepSignResponse {
    ok: bool,
    #[serde(default)]
    tin: String,
    #[serde(default)]
    full_name: String,
    #[serde(default)]
    auth_header: String,
    #[serde(default)]
    error: String,
}

#[derive(Clone, Debug)]
pub struct KepSignResult {
    pub tin: String,
    pub full_name: String,
    pub auth_header: String,
}

#[derive(Clone, Debug, Default)]
pub struct DpsProfile {
    pub full_name: String,
    pub tin: String,
    pub sti_code: String,
    pub kved: String,
    pub fop_group: Option<u8>,
    pub ep_percent: Option<f64>,
    pub vat_payer: Option<bool>,
}

#[derive(Clone, Debug, Default)]
pub struct DpsTaxBalance {
    pub kind: String,
    pub overpayment_uah: f64,
    pub debt_uah: f64,
}

#[derive(Clone, Debug, Default)]
pub struct DpsCabinetSnapshot {
    pub profile: DpsProfile,
    pub requisites: Vec<ExtractedRequisite>,
    pub balances: Vec<DpsTaxBalance>,
    pub esv_overpayment_uah: f64,
}

/// Extracts a KEP private key and optional certificate files from a raw key or in-RAM `.zip` bundle.
/// Never writes anything to disk.
pub fn extract_kep_bundle_from_bytes(raw: &[u8]) -> Result<(Vec<u8>, Vec<Vec<u8>>)> {
    const MAX_ENTRY_BYTES: u64 = 2 * 1024 * 1024;
    const MAX_CERT_BYTES: u64 = 128 * 1024;
    const MAX_CERTS: usize = 16;

    if !raw.starts_with(&[0x50, 0x4B, 0x03, 0x04]) {
        return Ok((raw.to_vec(), Vec::new()));
    }

    let mut archive = zip::ZipArchive::new(Cursor::new(raw))
        .context("Не вдалося відкрити ZIP-архів із КЕП")?;

    let mut best_key: Option<(u8, Vec<u8>)> = None;
    let mut certs: Vec<Vec<u8>> = Vec::new();

    for i in 0..archive.len() {
        let mut entry = match archive.by_index(i) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if entry.is_dir() || entry.size() == 0 || entry.size() > MAX_ENTRY_BYTES {
            continue;
        }
        let name_lower = entry.name().to_lowercase();
        let file_name = name_lower
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&name_lower);

        let key_priority = if file_name == "key-6.dat" {
            Some(0u8)
        } else if file_name.ends_with(".jks") || file_name.ends_with(".pfx") {
            Some(1u8)
        } else if file_name.ends_with(".dat")
            || file_name.ends_with(".zs2")
            || file_name.ends_with(".pk8")
            || file_name.ends_with(".key")
        {
            Some(2u8)
        } else {
            None
        };

        if let Some(prio) = key_priority {
            if best_key.as_ref().map(|(p, _)| prio < *p).unwrap_or(true) {
                let mut buf = Vec::with_capacity(entry.size() as usize);
                if entry.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                    if let Some((_, mut prev)) = best_key.replace((prio, buf)) {
                        prev.fill(0);
                    }
                }
            }
            continue;
        }

        let is_cert = file_name.ends_with(".cer")
            || file_name.ends_with(".crt")
            || file_name.ends_with(".pem");
        if is_cert && certs.len() < MAX_CERTS && entry.size() <= MAX_CERT_BYTES {
            let mut buf = Vec::with_capacity(entry.size() as usize);
            if entry.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                certs.push(buf);
            }
        }
    }

    let Some((_, key_bytes)) = best_key else {
        for c in &mut certs {
            c.fill(0);
        }
        return Err(anyhow!(
            "У ZIP-архіві не знайдено файл ключа (.dat/.jks/.pfx/.zs2)."
        ));
    };

    Ok((key_bytes, certs))
}

/// Runs the ephemeral Node.js `jkurwa` DSTU 4145 signer passing key + password ONLY via stdin.
/// Nothing is written to disk. Enforces a 30s timeout.
pub async fn sign_kep_in_ram(
    helper_path: &str,
    key_bytes: &[u8],
    password: &str,
    tin_hint: &str,
) -> Result<KepSignResult> {
    let (mut key_buf, mut cert_bufs) = extract_kep_bundle_from_bytes(key_bytes)?;
    let key_base64 = STANDARD.encode(&key_buf);
    key_buf.fill(0);

    let certs_base64: Vec<String> = cert_bufs.iter().map(|c| STANDARD.encode(c)).collect();
    for c in &mut cert_bufs {
        c.fill(0);
    }

    let mut payload = serde_json::to_vec(&KepSignRequest {
        key_base64,
        certs_base64,
        password,
        tin_hint,
    })
    .context("Failed to serialize KEP sign request")?;

    let mut child = Command::new("node")
        .arg(helper_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("Не вдалося запустити крипто-модуль ({})", helper_path))?;

    if let Some(mut stdin) = child.stdin.take() {
        let write_res = stdin.write_all(&payload).await;
        payload.fill(0);
        write_res.context("Не вдалося передати КЕП у крипто-модуль")?;
        drop(stdin);
    } else {
        payload.fill(0);
    }

    let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .map_err(|_| anyhow!("Таймаут читання/підпису КЕП (30 сек). Перевір ключ і спробуй ще раз."))?
        .context("Помилка виконання крипто-модуля")?;

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout_str.trim();
    if trimmed.is_empty() {
        let stderr_str = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!(
            "Крипто-модуль повернув порожню відповідь: {}",
            stderr_str.chars().take(200).collect::<String>()
        ));
    }

    let parsed: KepSignResponse = serde_json::from_str(trimmed)
        .context("Некоректна JSON-відповідь крипто-модуля")?;

    if !parsed.ok {
        return Err(anyhow!(
            "Не вдалося відкрити КЕП: {}",
            if parsed.error.is_empty() {
                "невірний пароль або непідтримуваний формат ключа"
            } else {
                &parsed.error
            }
        ));
    }

    if parsed.auth_header.trim().is_empty() {
        return Err(anyhow!("Крипто-модуль не повернув заголовок Authorization."));
    }

    Ok(KepSignResult {
        tin: parsed.tin,
        full_name: parsed.full_name,
        auth_header: parsed.auth_header,
    })
}

/// Fetches taxpayer profile (`payer_card`) and budget settlements/requisites (`ta/splatp`)
/// from `cabinet.tax.gov.ua/ws/public_api` using the signed `Authorization` header.
pub async fn fetch_dps_cabinet(auth_header: &str, year: i32) -> Result<DpsCabinetSnapshot> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("fop-bot/0.2")
        .build()?;

    let card_url = "https://cabinet.tax.gov.ua/ws/public_api/payer_card";
    let splatp_url = format!(
        "https://cabinet.tax.gov.ua/ws/public_api/ta/splatp?year={}",
        year
    );

    let mut snap = DpsCabinetSnapshot::default();

    // 1. Fetch payer_card
    let card_resp = http
        .get(card_url)
        .header("Authorization", auth_header)
        .header("Accept", "application/json")
        .send()
        .await
        .context("Не вдалося звернутися до cabinet.tax.gov.ua (payer_card)")?;

    let card_status = card_resp.status();
    let card_body = card_resp.text().await.unwrap_or_default();
    info!("DPS payer_card HTTP {} (len={})", card_status, card_body.len());

    if card_status.is_success() {
        if let Ok(val) = serde_json::from_str::<Value>(&card_body) {
            snap.profile = parse_payer_card_json(&val);
        } else {
            warn!("DPS payer_card returned non-JSON body");
        }
    } else if card_status.as_u16() == 401 || card_status.as_u16() == 403 {
        return Err(anyhow!(
            "ДПС відхилила підпис КЕП (HTTP {}). Перевір, чи ключ дійсний та зареєстрований для твого ФОП.",
            card_status
        ));
    } else {
        warn!(
            "DPS payer_card non-success HTTP {}: {}",
            card_status,
            card_body.chars().take(160).collect::<String>()
        );
    }

    // 2. Fetch ta/splatp (budget settlements, overpayments, IBANs)
    let splatp_resp = http
        .get(&splatp_url)
        .header("Authorization", auth_header)
        .header("Accept", "application/json")
        .send()
        .await
        .context("Не вдалося звернутися до cabinet.tax.gov.ua (ta/splatp)")?;

    let splatp_status = splatp_resp.status();
    let splatp_body = splatp_resp.text().await.unwrap_or_default();
    info!("DPS ta/splatp HTTP {} (len={})", splatp_status, splatp_body.len());

    if splatp_status.is_success() {
        if let Ok(val) = serde_json::from_str::<Value>(&splatp_body) {
            let (reqs, balances, esv_over) = parse_splatp_json(&val);
            snap.requisites = reqs;
            snap.balances = balances;
            snap.esv_overpayment_uah = esv_over;
        } else {
            warn!("DPS ta/splatp returned non-JSON body");
        }
    } else {
        warn!(
            "DPS ta/splatp non-success HTTP {}: {}",
            splatp_status,
            splatp_body.chars().take(160).collect::<String>()
        );
    }

    if !card_status.is_success() && !splatp_status.is_success() {
        return Err(anyhow!(
            "Кабінет ДПС повернув помилку: payer_card={}, splatp={}",
            card_status,
            splatp_status
        ));
    }

    Ok(snap)
}

pub fn parse_payer_card_json(val: &Value) -> DpsProfile {
    let mut profile = DpsProfile::default();
    let mut objects = Vec::new();
    collect_objects(val, &mut objects);

    for obj in objects {
        for (k, v) in obj {
            let kl = k.to_lowercase();
            let s = value_as_clean_str(v);
            if s.is_empty() {
                continue;
            }

            if profile.tin.is_empty()
                && (kl == "tin" || kl == "rnokpp" || kl == "edrpou" || kl == "ipn")
                && s.len() == 10
                && s.chars().all(|c| c.is_ascii_digit())
            {
                profile.tin = s;
            } else if profile.full_name.is_empty()
                && (kl == "name" || kl == "fullname" || kl == "full_name" || kl == "pib" || kl == "hname")
                && s.len() >= 5
                && !s.chars().all(|c| c.is_ascii_digit())
            {
                profile.full_name = s;
            } else if profile.sti_code.is_empty()
                && (kl == "c_sti" || kl == "sti" || kl == "c_sti_main" || kl == "c_sti_orig" || kl == "sticode")
            {
                let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
                if digits.len() == 4 {
                    profile.sti_code = digits;
                }
            } else if profile.kved.is_empty() && (kl == "kved" || kl == "kvedcode" || kl == "hkved") {
                if let Some(code) = find_kved(&s) {
                    profile.kved = code;
                }
            } else if profile.fop_group.is_none() && (kl == "group" || kl == "epgroup" || kl == "fopgroup" || kl == "ep_group") {
                if let Ok(g) = s.parse::<u8>() {
                    if (1..=3).contains(&g) {
                        profile.fop_group = Some(g);
                    }
                }
            } else if profile.ep_percent.is_none() && (kl == "rate" || kl == "eprate" || kl == "ep_rate") {
                if let Ok(r) = s.replace(',', ".").parse::<f64>() {
                    if (r - 5.0).abs() < 0.01 {
                        profile.ep_percent = Some(5.0);
                        profile.vat_payer = Some(false);
                    } else if (r - 3.0).abs() < 0.01 {
                        profile.ep_percent = Some(3.0);
                        profile.vat_payer = Some(true);
                    }
                }
            }
        }
    }

    profile
}

pub fn parse_splatp_json(val: &Value) -> (Vec<ExtractedRequisite>, Vec<DpsTaxBalance>, f64) {
    let mut requisites: Vec<ExtractedRequisite> = Vec::new();
    let mut balances: Vec<DpsTaxBalance> = Vec::new();
    let mut esv_overpayment = 0.0f64;

    let mut objects = Vec::new();
    collect_objects(val, &mut objects);

    for obj in objects {
        // Combine text hints to classify this record as ep / vz / esv
        let mut combined = String::new();
        let mut iban = String::new();
        let mut edrpou = String::new();
        let mut name = String::new();
        let mut overpay: Option<f64> = None;
        let mut debt: Option<f64> = None;
        let mut signed_balance: Option<f64> = None;

        for (k, v) in obj {
            let kl = k.to_lowercase();
            let s = value_as_clean_str(v);
            if s.is_empty() {
                continue;
            }
            if kl.contains("shot")
                || kl.contains("kbk")
                || kl.contains("code")
                || kl.contains("name")
                || kl.contains("pay")
                || kl.contains("pod")
                || kl.contains("desc")
            {
                combined.push(' ');
                combined.push_str(&s.to_lowercase());
            }

            if iban.is_empty() && (kl.contains("iban") || kl == "account" || kl == "rah") {
                let norm = normalize_iban(&s);
                if is_valid_ua_iban(&norm) {
                    iban = norm;
                }
            } else if edrpou.is_empty()
                && (kl.contains("edrpou") || kl.contains("zkpo") || kl == "okpo" || kl == "tin_rec")
                && is_valid_edrpou(&s)
            {
                edrpou = s;
            } else if name.is_empty()
                && (kl.contains("receiver") || kl.contains("recipient") || kl == "poluch" || kl == "gu_name" || kl == "payname")
                && s.len() >= 3
            {
                name = s;
            }

            if let Some(num) = parse_json_amount(v) {
                if kl.contains("overpay") || kl.contains("perepl") || kl == "perez" || kl.contains("saldo_plus") {
                    overpay = Some(num.abs());
                } else if kl.contains("debt") || kl.contains("borg") || kl.contains("nedoim") || kl.contains("zal_borg") {
                    debt = Some(num.abs());
                } else if kl.contains("saldo") || kl.contains("balance") || kl == "rest" {
                    signed_balance = Some(num);
                }
            }
        }

        let kind = classify_tax_kind(&combined);
        let Some(kind) = kind else {
            continue;
        };

        if !iban.is_empty() && !edrpou.is_empty() {
            let final_name = if name.is_empty() {
                "ГУК / Казначейство".to_string()
            } else {
                name
            };
            if !requisites.iter().any(|r| r.kind == kind) {
                requisites.push(ExtractedRequisite {
                    kind: kind.to_string(),
                    iban,
                    edrpou,
                    name: final_name,
                });
            }
        }

        let (ov, db_amt) = match (overpay, debt, signed_balance) {
            (Some(o), Some(d), _) => (o, d),
            (Some(o), None, _) => (o, 0.0),
            (None, Some(d), _) => (0.0, d),
            (None, None, Some(b)) if b > 0.0 => (b, 0.0),
            (None, None, Some(b)) if b < 0.0 => (0.0, b.abs()),
            _ => continue,
        };

        if ov > 0.0 || db_amt > 0.0 {
            if kind == "esv" && ov > esv_overpayment {
                esv_overpayment = round2(ov);
            }
            if let Some(existing) = balances.iter_mut().find(|b| b.kind == kind) {
                existing.overpayment_uah = round2(existing.overpayment_uah.max(ov));
                existing.debt_uah = round2(existing.debt_uah.max(db_amt));
            } else {
                balances.push(DpsTaxBalance {
                    kind: kind.to_string(),
                    overpayment_uah: round2(ov),
                    debt_uah: round2(db_amt),
                });
            }
        }
    }

    (requisites, balances, esv_overpayment)
}

fn classify_tax_kind(text_lower: &str) -> Option<&'static str> {
    if text_lower.contains("18050400")
        || text_lower.contains("єдиного податку")
        || text_lower.contains("єдиний податок")
    {
        Some("ep")
    } else if text_lower.contains("11011700")
        || text_lower.contains("військового збору")
        || text_lower.contains("військовий збір")
    {
        Some("vz")
    } else if text_lower.contains("71040000")
        || text_lower.contains("204")
        || text_lower.contains("єдиного внеску")
        || text_lower.contains("єдиний внесок")
        || text_lower.contains("єсв")
    {
        Some("esv")
    } else {
        None
    }
}

fn collect_objects<'a>(val: &'a Value, out: &mut Vec<&'a serde_json::Map<String, Value>>) {
    match val {
        Value::Object(map) => {
            out.push(map);
            for v in map.values() {
                collect_objects(v, out);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_objects(v, out);
            }
        }
        _ => {}
    }
}

fn value_as_clean_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn parse_json_amount(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.replace([' ', '\u{00a0}'], "").replace(',', ".").parse::<f64>().ok(),
        _ => None,
    }
    .filter(|x| x.is_finite())
}

fn find_kved(line: &str) -> Option<String> {
    for tok in line.split(|c: char| !c.is_ascii_digit() && c != '.') {
        let cleaned = tok.trim_matches('.');
        let mut parts = cleaned.split('.');
        if let (Some(a), Some(b), None) = (parts.next(), parts.next(), parts.next()) {
            if a.len() == 2
                && b.len() == 2
                && a.chars().all(|c| c.is_ascii_digit())
                && b.chars().all(|c| c.is_ascii_digit())
            {
                return Some(format!("{}.{}", a, b));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    #[test]
    fn test_extract_kep_bundle_raw_and_zip() {
        let raw = b"RAW_KEY_BYTES";
        let (k, c) = extract_kep_bundle_from_bytes(raw).unwrap();
        assert_eq!(k, raw);
        assert!(c.is_empty());

        let mut zip_buf = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(Cursor::new(&mut zip_buf));
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("folder/Key-6.dat", opts).unwrap();
            zw.write_all(b"KEY_CONTENT").unwrap();
            zw.start_file("folder/user.cer", opts).unwrap();
            zw.write_all(b"CERT_CONTENT").unwrap();
            zw.start_file("folder/readme.txt", opts).unwrap();
            zw.write_all(b"IGNORE_ME").unwrap();
            zw.finish().unwrap();
        }
        let (k2, c2) = extract_kep_bundle_from_bytes(&zip_buf).unwrap();
        assert_eq!(k2, b"KEY_CONTENT");
        assert_eq!(c2.len(), 1);
        assert_eq!(c2[0], b"CERT_CONTENT");
    }

    #[test]
    fn test_parse_payer_card_json() {
        let raw = json!({
            "tin": "2956222454",
            "fullName": "ЗАГАЄЦЬКИЙ ОЛЕКСАНДР АНАТОЛІЙОВИЧ",
            "c_sti_main": "2650",
            "kved": "62.01",
            "epGroup": 3,
            "epRate": 5
        });
        let p = parse_payer_card_json(&raw);
        assert_eq!(p.tin, "2956222454");
        assert_eq!(p.full_name, "ЗАГАЄЦЬКИЙ ОЛЕКСАНДР АНАТОЛІЙОВИЧ");
        assert_eq!(p.sti_code, "2650");
        assert_eq!(p.kved, "62.01");
        assert_eq!(p.fop_group, Some(3));
        assert_eq!(p.ep_percent, Some(5.0));
        assert_eq!(p.vat_payer, Some(false));
    }

    #[test]
    fn test_parse_splatp_json() {
        let raw = json!({
            "rows": [
                {
                    "shot": "18050400",
                    "name": "Єдиний податок",
                    "iban": "UA48 8999 9803 1409 0512 0000 2600 1",
                    "edrpou": "37993783",
                    "receiverName": "ГУК у м.Києві/18050400",
                    "overpay": 100.0
                },
                {
                    "shot": "11011700",
                    "name": "Військовий збір",
                    "iban": "UA128999980313050117000026001",
                    "edrpou": "37993783",
                    "receiverName": "ГУК у м.Києві/11011700",
                    "debt": 50.0
                },
                {
                    "kbk": "71040000",
                    "name": "Єдиний внесок (ЄСВ)",
                    "iban": "UA558999980000355689201022040",
                    "edrpou": "43174711",
                    "receiverName": "ГУ ДПС/204",
                    "saldo": 11414.04
                }
            ]
        });
        let (reqs, balances, esv_over) = parse_splatp_json(&raw);
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0].kind, "ep");
        assert_eq!(reqs[1].kind, "vz");
        assert_eq!(reqs[2].kind, "esv");
        assert_eq!(balances.len(), 3);
        assert_eq!(esv_over, 11414.04);
    }
}
