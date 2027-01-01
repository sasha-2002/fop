use anyhow::{anyhow, Result};
use chrono::NaiveDate;
use encoding_rs::WINDOWS_1251;

use crate::db::{TransactionRow, UserSettings};
use crate::tax::{compute_quarter_summary, round2};

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Generates a DPS `F0103309` (single tax declaration for FOP Group 3, including Military Levy)
/// XML file encoded in `windows-1251` along with the standard DPS filename.
pub fn generate_f0103309_xml(
    user: &UserSettings,
    year: i32,
    quarter: u32,
    year_txs: &[TransactionRow],
    today: NaiveDate,
) -> Result<(String, Vec<u8>)> {
    if user.fop_group != 3 {
        return Err(anyhow!(
            "Форма F0103309 підтримується лише для ФОП 3 групи."
        ));
    }
    if !(1..=4).contains(&quarter) {
        return Err(anyhow!("Некоректний квартал: {}", quarter));
    }

    let tin = user.tin.trim();
    if tin.len() != 10 || !tin.chars().all(|c| c.is_ascii_digit()) {
        return Err(anyhow!(
            "ІПН (РНОКПП) має містити рівно 10 цифр. Заповни профіль у /settings → Профіль для XML."
        ));
    }

    let sti = user.sti_code.trim();
    if sti.len() != 4 || !sti.chars().all(|c| c.is_ascii_digit()) {
        return Err(anyhow!(
            "Код ДПІ має містити рівно 4 цифри (наприклад, 2650). Заповни профіль у /settings → Профіль для XML."
        ));
    }

    let full_name = user.full_name.trim();
    if full_name.is_empty() {
        return Err(anyhow!(
            "ПІБ не заповнено. Заповни профіль у /settings → Профіль для XML."
        ));
    }

    let kved = if user.kved.trim().is_empty() {
        "62.01"
    } else {
        user.kved.trim()
    };

    let c_reg = &sti[0..2];
    let c_raj = &sti[2..4];
    let (period_month, period_type, kv_tag) = match quarter {
        1 => (3u32, 2u32, "H1KV"),
        2 => (6u32, 3u32, "H2KV"),
        3 => (9u32, 4u32, "H3KV"),
        _ => (12u32, 5u32, "H4KV"),
    };
    let d_fill = today.format("%d%m%Y").to_string();

    let cur = compute_quarter_summary(year_txs, year, quarter, user);
    let (ep_prev, vz_prev) = if quarter > 1 {
        let prev = compute_quarter_summary(year_txs, year, quarter - 1, user);
        (prev.ep_ytd_uah, prev.vz_ytd_uah)
    } else {
        (0.0, 0.0)
    };
    let ep_curr = round2(cur.ep_ytd_uah - ep_prev);
    let vz_curr = round2(cur.vz_ytd_uah - vz_prev);

    let income_tag = if user.vat_payer { "R005G3" } else { "R006G3" };
    let ep_rate_tag = if user.vat_payer { "R009G3" } else { "R010G3" };
    let opt_nil = |val: f64, tag: &str| {
        if val > 0.0 {
            format!("    <{}>{:.2}</{}>", tag, val, tag)
        } else {
            format!("    <{} xsi:nil=\"true\"/>", tag)
        }
    };

    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"windows-1251\"?>\r\n\
<DECLAR xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:noNamespaceSchemaLocation=\"F0103309.xsd\">\r\n\
  <DECLARHEAD>\r\n\
    <TIN>{tin}</TIN>\r\n\
    <C_DOC>F01</C_DOC>\r\n\
    <C_DOC_SUB>033</C_DOC_SUB>\r\n\
    <C_DOC_VER>9</C_DOC_VER>\r\n\
    <C_DOC_TYPE>0</C_DOC_TYPE>\r\n\
    <C_DOC_CNT>1</C_DOC_CNT>\r\n\
    <C_REG>{c_reg}</C_REG>\r\n\
    <C_RAJ>{c_raj}</C_RAJ>\r\n\
    <PERIOD_MONTH>{period_month}</PERIOD_MONTH>\r\n\
    <PERIOD_TYPE>{period_type}</PERIOD_TYPE>\r\n\
    <PERIOD_YEAR>{year}</PERIOD_YEAR>\r\n\
    <C_DOC_STAN>1</C_DOC_STAN>\r\n\
    <C_STI_ORIG>{sti}</C_STI_ORIG>\r\n\
    <LINKED_DOCS xsi:nil=\"true\"/>\r\n\
    <D_FILL>{d_fill}</D_FILL>\r\n\
    <SOFTWARE>FOP-BOT</SOFTWARE>\r\n\
  </DECLARHEAD>\r\n\
  <DECLARBODY>\r\n\
    <HZ>1</HZ>\r\n\
    <HZY>{year}</HZY>\r\n\
    <{kv_tag}>1</{kv_tag}>\r\n\
    <HNAME>{name}</HNAME>\r\n\
    <HTIN>{tin}</HTIN>\r\n\
    <T1RXXXXG2S ROWNUM=\"1\">{kved}</T1RXXXXG2S>\r\n\
    <{income_tag}>{ytd_income:.2}</{income_tag}>\r\n\
    <R008G3>{ytd_income:.2}</R008G3>\r\n\
    <{ep_rate_tag}>{ep_ytd:.2}</{ep_rate_tag}>\r\n\
    <R011G3>{ep_ytd:.2}</R011G3>\r\n\
    <R012G3>{ep_ytd:.2}</R012G3>\r\n\
{ep_prev_line}\r\n\
    <R014G3>{ep_curr:.2}</R014G3>\r\n\
    <R023G3>{vz_ytd:.2}</R023G3>\r\n\
{vz_prev_line}\r\n\
    <R025G3>{vz_curr:.2}</R025G3>\r\n\
    <HFILL>{d_fill}</HFILL>\r\n\
  </DECLARBODY>\r\n\
</DECLAR>\r\n",
        tin = tin,
        c_reg = c_reg,
        c_raj = c_raj,
        period_month = period_month,
        period_type = period_type,
        year = year,
        sti = sti,
        d_fill = d_fill,
        kv_tag = kv_tag,
        name = xml_escape(full_name),
        kved = xml_escape(kved),
        income_tag = income_tag,
        ep_rate_tag = ep_rate_tag,
        ytd_income = cur.ytd_income_uah,
        ep_ytd = cur.ep_ytd_uah,
        ep_prev_line = opt_nil(ep_prev, "R013G3"),
        ep_curr = ep_curr,
        vz_ytd = cur.vz_ytd_uah,
        vz_prev_line = opt_nil(vz_prev, "R024G3"),
        vz_curr = vz_curr,
    );

    let (encoded, _, _) = WINDOWS_1251.encode(&xml);
    let filename = format!(
        "{sti}{tin}F01033091000000001{period_type}{period_month:02}{year}{sti}.xml"
    );

    Ok((filename, encoded.into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{DEFAULT_ESV_MONTHLY_UAH, DEFAULT_LIMIT_GROUP_3};

    fn test_user() -> UserSettings {
        UserSettings {
            user_id: 1,
            chat_id: 1,
            username: String::new(),
            first_name: String::new(),
            fop_group: 3,
            vat_payer: false,
            ep_percent: 5.0,
            vz_percent: 1.0,
            annual_limit_uah: DEFAULT_LIMIT_GROUP_3,
            esv_exempt: true,
            esv_monthly_uah: DEFAULT_ESV_MONTHLY_UAH,
            monobank_token_enc: String::new(),
            auto_sync_enabled: true,
            reminders_enabled: true,
            pending_action: String::new(),
            last_mono_sync: String::new(),
            full_name: "ІВАНЕНКО ОЛЕКСАНДР & КО".to_string(),
            tin: "1234567890".to_string(),
            sti_code: "2650".to_string(),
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

    fn make_tx(id: i64, q: u32, uah: f64) -> TransactionRow {
        TransactionRow {
            row_id: id,
            ext_id: format!("t{}", id),
            account_id: "a".to_string(),
            tx_time: id,
            kyiv_date: "2026-12-15".to_string(),
            year: 2026,
            quarter: q,
            currency_code: 840,
            amount_minor: 100_000,
            swift_fee_minor: 0,
            nbu_rate: 45.0,
            uah_income: uah,
            description: "Invoice".to_string(),
            counter_name: "Client".to_string(),
            included_in_income: true,
            exclude_reason: String::new(),
            source: "monobank".to_string(),
        }
    }

    #[test]
    fn test_xml_q1_and_q4_windows1251() {
        let user = test_user();
        let txs = vec![
            make_tx(1, 1, 100_000.0),
            make_tx(2, 4, 200_000.0),
        ];
        let today = NaiveDate::from_ymd_opt(2027, 1, 15).unwrap();

        let (fname_q1, bytes_q1) = generate_f0103309_xml(&user, 2026, 1, &txs, today).unwrap();
        assert_eq!(fname_q1, "26501234567890F0103309100000000120320262650.xml");
        let (xml_q1, _, had_errors) = WINDOWS_1251.decode(&bytes_q1);
        assert!(!had_errors);
        assert!(xml_q1.contains("<H1KV>1</H1KV>"));
        assert!(xml_q1.contains("<HNAME>ІВАНЕНКО ОЛЕКСАНДР &amp; КО</HNAME>"));
        assert!(xml_q1.contains("<R006G3>100000.00</R006G3>"));
        assert!(xml_q1.contains("<R013G3 xsi:nil=\"true\"/>"));
        assert!(xml_q1.contains("<R014G3>5000.00</R014G3>"));
        assert!(xml_q1.contains("<R023G3>1000.00</R023G3>"));
        assert!(xml_q1.contains("<R024G3 xsi:nil=\"true\"/>"));
        assert!(xml_q1.contains("<R025G3>1000.00</R025G3>"));

        let (fname_q4, bytes_q4) = generate_f0103309_xml(&user, 2026, 4, &txs, today).unwrap();
        assert_eq!(fname_q4, "26501234567890F0103309100000000151220262650.xml");
        let (xml_q4, _, _) = WINDOWS_1251.decode(&bytes_q4);
        assert!(xml_q4.contains("<H4KV>1</H4KV>"));
        assert!(xml_q4.contains("<R006G3>300000.00</R006G3>"));
        assert!(xml_q4.contains("<R012G3>15000.00</R012G3>"));
        assert!(xml_q4.contains("<R013G3>5000.00</R013G3>"));
        assert!(xml_q4.contains("<R014G3>10000.00</R014G3>"));
        assert!(xml_q4.contains("<R023G3>3000.00</R023G3>"));
        assert!(xml_q4.contains("<R024G3>1000.00</R024G3>"));
        assert!(xml_q4.contains("<R025G3>2000.00</R025G3>"));
    }
}
