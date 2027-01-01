use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use qrcode::QrCode;

/// Normalizes an IBAN by removing whitespace and uppercasing.
pub fn normalize_iban(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_uppercase()
}

/// Validates a Ukrainian IBAN (`UA` + 27 alphanumeric characters = 29 total).
pub fn is_valid_ua_iban(iban: &str) -> bool {
    iban.len() == 29
        && iban.starts_with("UA")
        && iban.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Validates an EDRPOU (8 digits) or TIN/RNOKPP (10 digits).
pub fn is_valid_edrpou(raw: &str) -> bool {
    let trimmed = raw.trim();
    (trimmed.len() == 8 || trimmed.len() == 10) && trimmed.chars().all(|c| c.is_ascii_digit())
}

/// Replaces typographic apostrophes/newlines that can break mobile bank QR parsers.
fn sanitize_field(s: &str) -> String {
    s.replace(['ʼ', '’', '`'], "'")
        .replace(['\r', '\n'], " ")
        .trim()
        .to_string()
}

/// Builds an NBU QR v002 payment URL (`https://bank.gov.ua/qr/<base64url>`).
/// Follows the 13-line BCD/002/1/UCT specification supported by Monobank, Privat24, etc.
pub fn build_nbu_qr_url(
    recipient_name: &str,
    raw_iban: &str,
    amount_uah: f64,
    raw_edrpou: &str,
    purpose: &str,
) -> Result<String> {
    let iban = normalize_iban(raw_iban);
    if !is_valid_ua_iban(&iban) {
        return Err(anyhow!(
            "Некоректний IBAN (має бути UA + 27 символів, разом 29): {}",
            raw_iban
        ));
    }
    let edrpou = raw_edrpou.trim();
    if !is_valid_edrpou(edrpou) {
        return Err(anyhow!(
            "Некоректний ЄДРПОУ/ІПН (має бути 8 або 10 цифр): {}",
            raw_edrpou
        ));
    }
    if !amount_uah.is_finite() || amount_uah <= 0.0 {
        return Err(anyhow!("Сума має бути більшою за 0: {}", amount_uah));
    }
    let clean_name = sanitize_field(recipient_name);
    if clean_name.is_empty() {
        return Err(anyhow!("Назва отримувача не може бути порожньою"));
    }
    let clean_purpose = sanitize_field(purpose);
    if clean_purpose.is_empty() {
        return Err(anyhow!("Призначення платежу не може бути порожнім"));
    }

    let amount_str = format!("UAH{:.2}", amount_uah);
    let payload = [
        "BCD",
        "002",
        "1",
        "UCT",
        "",
        &clean_name,
        &iban,
        &amount_str,
        edrpou,
        "",
        "",
        &clean_purpose,
        "",
    ]
    .join("\n");

    let encoded = URL_SAFE_NO_PAD.encode(payload.as_bytes());
    Ok(format!("https://bank.gov.ua/qr/{}", encoded))
}

/// Renders `data` into a crisp grayscale PNG QR code (module size 8px, quiet zone 4 modules).
pub fn render_qr_png(data: &str) -> Result<Vec<u8>> {
    let code = QrCode::new(data.as_bytes()).context("Failed to encode QR code")?;
    let width = code.width();
    let quiet = 4usize;
    let scale = 8usize;
    let img_side = (width + quiet * 2) * scale;

    let mut pixels = vec![255u8; img_side * img_side];
    for y in 0..width {
        for x in 0..width {
            if code[(x, y)] == qrcode::Color::Dark {
                let px_x = (x + quiet) * scale;
                let px_y = (y + quiet) * scale;
                for dy in 0..scale {
                    let row_offset = (px_y + dy) * img_side;
                    for dx in 0..scale {
                        pixels[row_offset + px_x + dx] = 0;
                    }
                }
            }
        }
    }

    let mut buf = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut buf, img_side as u32, img_side as u32);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .context("Failed to write PNG header")?;
        writer
            .write_image_data(&pixels)
            .context("Failed to write PNG image data")?;
    }

    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_nbu_qr_url_roundtrip() {
        let iban = "ua28 3000 0100 0000 0026 0012 3456 7";
        let url = build_nbu_qr_url(
            "ГУК у м.Києві/м.Київ/18050400",
            iban,
            9067.08,
            "37993783",
            "101 Сплата єдиного податку за Q4 2026",
        )
        .unwrap();

        assert!(url.starts_with("https://bank.gov.ua/qr/"));
        let b64 = url.strip_prefix("https://bank.gov.ua/qr/").unwrap();
        let decoded = String::from_utf8(URL_SAFE_NO_PAD.decode(b64).unwrap()).unwrap();
        let lines: Vec<&str> = decoded.split('\n').collect();
        assert_eq!(lines.len(), 13);
        assert_eq!(lines[0], "BCD");
        assert_eq!(lines[1], "002");
        assert_eq!(lines[2], "1");
        assert_eq!(lines[3], "UCT");
        assert_eq!(lines[4], "");
        assert_eq!(lines[5], "ГУК у м.Києві/м.Київ/18050400");
        assert_eq!(lines[6], "UA283000010000000026001234567");
        assert_eq!(lines[7], "UAH9067.08");
        assert_eq!(lines[8], "37993783");
        assert_eq!(lines[9], "");
        assert_eq!(lines[10], "");
        assert_eq!(lines[11], "101 Сплата єдиного податку за Q4 2026");
        assert_eq!(lines[12], "");
    }

    #[test]
    fn test_validation_rejects_bad_inputs() {
        assert!(build_nbu_qr_url("Test", "UA123", 100.0, "12345678", "101 test").is_err());
        assert!(
            build_nbu_qr_url("Test", "UA283000010000000026001234567", 100.0, "123", "101 test")
                .is_err()
        );
        assert!(build_nbu_qr_url(
            "Test",
            "UA283000010000000026001234567",
            0.0,
            "12345678",
            "101 test"
        )
        .is_err());
    }

    #[test]
    fn test_render_qr_png_header() {
        let url = build_nbu_qr_url(
            "ГУК",
            "UA283000010000000026001234567",
            150.50,
            "37993783",
            "101 Податок",
        )
        .unwrap();
        let png = render_qr_png(&url).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.len() > 200);
    }
}
