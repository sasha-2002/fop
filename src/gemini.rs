use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;

use crate::db::{ChatMessage, UserSettings};

#[derive(Clone)]
pub struct GeminiClient {
    http: reqwest::Client,
    api_key: String,
    model: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateRequest {
    system_instruction: GeminiContent,
    contents: Vec<GeminiContent>,
    generation_config: GenerationConfig,
}

#[derive(Debug, Serialize, Deserialize)]
struct GeminiContent {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    parts: Vec<GeminiPart>,
}

#[derive(Debug, Serialize, Deserialize)]
struct GeminiPart {
    text: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerationConfig {
    temperature: f32,
    max_output_tokens: u32,
}

#[derive(Debug, Deserialize)]
struct GenerateResponse {
    #[serde(default)]
    candidates: Vec<Candidate>,
}

#[derive(Debug, Deserialize)]
struct Candidate {
    content: Option<GeminiContent>,
}

impl GeminiClient {
    pub fn new(api_key: String, model: String) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(45))
            .user_agent("fop-bot/0.2")
            .build()?;
        Ok(Self {
            http,
            api_key,
            model,
        })
    }

    pub async fn ask(
        &self,
        user: &UserSettings,
        fop_context: &str,
        history: &[ChatMessage],
        user_question: &str,
    ) -> Result<String> {
        let tax_rule = match user.fop_group {
            1 | 2 => format!(
                "Користувач на {} групі ЄП (фіксовані щомісячні платежі ЄП та ВЗ, річна декларація).",
                user.fop_group
            ),
            _ => format!(
                "Користувач на 3 групі ЄП: ставка ЄП {:.0}% + ВЗ {:.0}% від доходу у грн ({}).",
                user.ep_percent,
                user.vz_percent,
                if user.vat_payer { "платник ПДВ" } else { "без ПДВ" }
            ),
        };
        let esv_rule = if user.esv_exempt {
            "Користувач позначив звільнення від ЄСВ за себе (наприклад, гіг-контракт Дія.City, основне місце роботи або пільга). Доходи по найму/гіг-контракту не входять у декларацію ФОП і не зменшують ліміт."
        } else {
            "Користувач сплачує мінімальний ЄСВ за себе щокварталу (22% від МЗП)."
        };

        let system_prompt = format!(
            "Ти — персональний AI-бухгалтер українського ФОП.\n\
            Профіль поточного користувача:\n\
            - {}\n\
            - {}\n\
            - Валютні надходження (USD/EUR) перераховуються у гривню за офіційним курсом НБУ на дату зарахування на валютний рахунок ФОП (не на дату продажу).\n\
            - Продаж валюти на гривневий рахунок ФОП не є повторним доходом.\n\
            - SWIFT-комісію банків-посередників безпечніше включати в базу доходу (команда /fee).\n\n\
            Правила відповідей:\n\
            1. Відповідай стисло, практично і по суті українською мовою.\n\
            2. Для сум доходів, податків, ліміту та дедлайнів ВИКОРИСТОВУЙ ВИКЛЮЧНО наведений нижче актуальний розрахунок з бази бота. Ніколи не вигадуй цифри.\n\
            3. Якщо питання стосується актуальних реквізитів, боргів чи змін у законах — нагадай перевірити cabinet.tax.gov.ua та довідку ОК-5 у Дії.\n\
            4. У нестандартних юридичних чи спірних податкових ситуаціях чесно порадь уточнити у живого бухгалтера.\n\
            5. Не використовуй складну markdown-розмітку — пиши чистим, зручним для Telegram текстом.\n\n\
            Актуальні дані користувача з бази бота:\n{}",
            tax_rule, esv_rule, fop_context
        );

        let mut contents: Vec<GeminiContent> = Vec::new();
        for msg in history {
            let role = if msg.role == "model" { "model" } else { "user" };
            contents.push(GeminiContent {
                role: Some(role.to_string()),
                parts: vec![GeminiPart {
                    text: msg.content.clone(),
                }],
            });
        }
        contents.push(GeminiContent {
            role: Some("user".to_string()),
            parts: vec![GeminiPart {
                text: user_question.to_string(),
            }],
        });

        let payload = GenerateRequest {
            system_instruction: GeminiContent {
                role: None,
                parts: vec![GeminiPart {
                    text: system_prompt,
                }],
            },
            contents,
            generation_config: GenerationConfig {
                temperature: 0.3,
                max_output_tokens: 1500,
            },
        };

        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
            self.model
        );

        let resp = self
            .http
            .post(&url)
            .header("x-goog-api-key", &self.api_key)
            .json(&payload)
            .send()
            .await
            .context("Failed to send request to Gemini API")?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();

        if !status.is_success() {
            return Err(anyhow!("Gemini API HTTP {}: {}", status, body));
        }

        let parsed: GenerateResponse =
            serde_json::from_str(&body).context("Failed to parse Gemini API response")?;

        let text = parsed
            .candidates
            .first()
            .and_then(|c| c.content.as_ref())
            .map(|c| {
                c.parts
                    .iter()
                    .map(|p| p.text.as_str())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .unwrap_or_default()
            .trim()
            .to_string();

        if text.is_empty() {
            return Err(anyhow!("Gemini API returned empty answer"));
        }

        Ok(text)
    }

    pub async fn extract_autofill_json(
        &self,
        text_opt: Option<&str>,
        image_opt: Option<(&[u8], &str)>,
    ) -> Result<String> {
        let prompt = "Ти — точний парсер українських податкових документів та банківських реквізитів.\n\
Витягни з наданого зображення або тексту дані ФОП і/або бюджетні реквізити для сплати податків.\n\
Правила визначення kind у requisites:\n\
- код 18050400 або згадка 'єдиний податок' / 'єдиного податку' / 'ЄП' -> \"ep\"\n\
- код 11011700 або згадка 'військовий збір' / 'військового збору' / 'ВЗ' -> \"vz\"\n\
- код 71040000 або '/204' або 'єдиний внесок' / 'ЄСВ' -> \"esv\"\n\
IBAN повертай без пробілів (29 символів, починається з UA).\n\
ЄДРПОУ — 8 цифр (або 10 цифр РНОКПП).\n\
ІПН (tin) — 10 цифр.\n\
Код ДПІ (sti_code) — 4 цифри.\n\
КВЕД — формат XX.XX.\n\
Якщо поле відсутнє — залиш порожній рядок \"\".\n\
Поверни ВИКЛЮЧНО валідний JSON без пояснень та без markdown-блоків:\n\
{\"profile\":{\"full_name\":\"\",\"tin\":\"\",\"sti_code\":\"\",\"kved\":\"\"},\"requisites\":[{\"kind\":\"ep\",\"iban\":\"\",\"edrpou\":\"\",\"name\":\"\"}]}";

        let mut parts = vec![json!({ "text": prompt })];
        if let Some(t) = text_opt {
            parts.push(json!({ "text": format!("Текст:\n{}", t) }));
        }
        if let Some((bytes, mime_type)) = image_opt {
            let b64 = STANDARD.encode(bytes);
            parts.push(json!({
                "inlineData": {
                    "mimeType": mime_type,
                    "data": b64
                }
            }));
        }

        let payload = json!({
            "contents": [{ "role": "user", "parts": parts }],
            "generationConfig": {
                "temperature": 0.0,
                "maxOutputTokens": 1000,
                "responseMimeType": "application/json"
            }
        });

        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
            self.model
        );

        let resp = self
            .http
            .post(&url)
            .header("x-goog-api-key", &self.api_key)
            .json(&payload)
            .send()
            .await
            .context("Failed to send autofill request to Gemini API")?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow!("Gemini API HTTP {}: {}", status, body));
        }

        let parsed: GenerateResponse =
            serde_json::from_str(&body).context("Failed to parse Gemini autofill response")?;

        let text = parsed
            .candidates
            .first()
            .and_then(|c| c.content.as_ref())
            .map(|c| {
                c.parts
                    .iter()
                    .map(|p| p.text.as_str())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .unwrap_or_default()
            .trim()
            .to_string();

        if text.is_empty() {
            return Err(anyhow!("Gemini API returned empty JSON"));
        }

        Ok(text)
    }
}
