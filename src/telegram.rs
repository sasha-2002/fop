use anyhow::{anyhow, Context, Result};
use reqwest::multipart;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;
use tracing::warn;

#[derive(Clone)]
pub struct TelegramClient {
    http: reqwest::Client,
    base_url: String,
    file_base_url: String,
}

#[derive(Debug, Deserialize)]
struct FileInfo {
    file_path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiResponse<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Update {
    pub update_id: i64,
    pub message: Option<Message>,
    pub callback_query: Option<CallbackQuery>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct CallbackQuery {
    pub id: String,
    pub from: User,
    pub message: Option<Message>,
    pub data: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Message {
    pub message_id: i64,
    pub chat: Chat,
    pub from: Option<User>,
    pub text: Option<String>,
    pub document: Option<Document>,
    pub photo: Option<Vec<PhotoSize>>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct PhotoSize {
    pub file_id: String,
    #[serde(default)]
    pub file_size: Option<u64>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Document {
    pub file_id: String,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Chat {
    pub id: i64,
}

#[derive(Debug, Deserialize, Clone)]
pub struct User {
    pub id: i64,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub first_name: String,
}

#[derive(Debug, Serialize)]
pub struct BotCommand {
    pub command: String,
    pub description: String,
}

impl TelegramClient {
    pub fn new(token: String) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .user_agent("fop-bot/0.2")
            .build()?;
        let base_url = format!("https://api.telegram.org/bot{}", token);
        let file_base_url = format!("https://api.telegram.org/file/bot{}", token);
        Ok(Self {
            http,
            base_url,
            file_base_url,
        })
    }

    pub async fn get_updates(&self, offset: i64, timeout_secs: u64) -> Result<Vec<Update>> {
        let url = format!("{}/getUpdates", self.base_url);
        let payload = json!({
            "offset": offset,
            "timeout": timeout_secs,
            "allowed_updates": ["message", "callback_query"]
        });

        let resp = self
            .http
            .post(&url)
            .json(&payload)
            .send()
            .await
            .context("Telegram getUpdates request failed")?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow!("Telegram getUpdates HTTP {}: {}", status, body));
        }

        let parsed: ApiResponse<Vec<Update>> =
            serde_json::from_str(&body).context("Failed to parse Telegram getUpdates JSON")?;
        if !parsed.ok {
            return Err(anyhow!(
                "Telegram getUpdates error: {}",
                parsed.description.unwrap_or_default()
            ));
        }
        Ok(parsed.result.unwrap_or_default())
    }

    pub async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        parse_mode: Option<&str>,
        reply_markup: Option<serde_json::Value>,
    ) -> Result<()> {
        let chunks = split_message(text, 3900);
        let last_idx = chunks.len().saturating_sub(1);

        for (idx, chunk) in chunks.iter().enumerate() {
            let markup = if idx == last_idx {
                reply_markup.clone()
            } else {
                None
            };
            self.send_single_message(chat_id, chunk, parse_mode, markup)
                .await?;
        }
        Ok(())
    }

    pub async fn send_message_returning_id(
        &self,
        chat_id: i64,
        text: &str,
        parse_mode: Option<&str>,
        reply_markup: Option<serde_json::Value>,
    ) -> Result<Option<i64>> {
        let url = format!("{}/sendMessage", self.base_url);
        let mut payload = json!({
            "chat_id": chat_id,
            "text": text,
            "disable_web_page_preview": true
        });
        if let Some(pm) = parse_mode {
            payload["parse_mode"] = json!(pm);
        }
        if let Some(rm) = reply_markup {
            payload["reply_markup"] = rm;
        }

        let resp = self.http.post(&url).json(&payload).send().await?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow!("Telegram sendMessage HTTP {}: {}", status, body));
        }
        let parsed: ApiResponse<Message> = serde_json::from_str(&body)
            .context("Failed to parse Telegram sendMessage response")?;
        Ok(parsed.result.map(|m| m.message_id))
    }

    async fn send_single_message(
        &self,
        chat_id: i64,
        text: &str,
        parse_mode: Option<&str>,
        reply_markup: Option<serde_json::Value>,
    ) -> Result<()> {
        let url = format!("{}/sendMessage", self.base_url);
        let mut payload = json!({
            "chat_id": chat_id,
            "text": text,
            "disable_web_page_preview": true
        });
        if let Some(pm) = parse_mode {
            payload["parse_mode"] = json!(pm);
        }
        if let Some(rm) = reply_markup.clone() {
            payload["reply_markup"] = rm;
        }

        let resp = self.http.post(&url).json(&payload).send().await?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();

        if status.is_success() {
            return Ok(());
        }

        if parse_mode.is_some() && status.as_u16() == 400 {
            warn!("Telegram HTML send failed ({}), retrying as plain text", body);
            let mut plain = json!({
                "chat_id": chat_id,
                "text": text,
                "disable_web_page_preview": true
            });
            if let Some(rm) = reply_markup {
                plain["reply_markup"] = rm;
            }
            let retry_resp = self.http.post(&url).json(&plain).send().await?;
            if retry_resp.status().is_success() {
                return Ok(());
            }
            let retry_body = retry_resp.text().await.unwrap_or_default();
            return Err(anyhow!("Telegram sendMessage fallback failed: {}", retry_body));
        }

        Err(anyhow!("Telegram sendMessage HTTP {}: {}", status, body))
    }

    pub async fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        parse_mode: Option<&str>,
        reply_markup: Option<serde_json::Value>,
    ) -> Result<()> {
        let url = format!("{}/editMessageText", self.base_url);
        let mut payload = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": text,
            "disable_web_page_preview": true
        });
        if let Some(pm) = parse_mode {
            payload["parse_mode"] = json!(pm);
        }
        if let Some(rm) = reply_markup {
            payload["reply_markup"] = rm;
        }

        let resp = self.http.post(&url).json(&payload).send().await?;
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        let body = resp.text().await.unwrap_or_default();
        if status.as_u16() == 400 && body.contains("message is not modified") {
            return Ok(());
        }
        Err(anyhow!("Telegram editMessageText HTTP {}: {}", status, body))
    }

    pub async fn answer_callback_query(&self, callback_query_id: &str, text: Option<&str>) {
        let url = format!("{}/answerCallbackQuery", self.base_url);
        let mut payload = json!({ "callback_query_id": callback_query_id });
        if let Some(t) = text {
            payload["text"] = json!(t);
        }
        let _ = self.http.post(&url).json(&payload).send().await;
    }

    pub async fn delete_message(&self, chat_id: i64, message_id: i64) {
        let url = format!("{}/deleteMessage", self.base_url);
        match self
            .http
            .post(&url)
            .json(&json!({ "chat_id": chat_id, "message_id": message_id }))
            .send()
            .await
        {
            Ok(resp) if !resp.status().is_success() => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                warn!("deleteMessage HTTP {}: {}", status, body);
            }
            Err(e) => {
                warn!("deleteMessage failed: {}", e);
            }
            _ => {}
        }
    }

    pub async fn get_file(&self, file_id: &str) -> Result<String> {
        let url = format!("{}/getFile", self.base_url);
        let resp = self
            .http
            .post(&url)
            .json(&json!({ "file_id": file_id }))
            .send()
            .await
            .context("Telegram getFile request failed")?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow!("Telegram getFile HTTP {}: {}", status, body));
        }
        let parsed: ApiResponse<FileInfo> =
            serde_json::from_str(&body).context("Failed to parse Telegram getFile JSON")?;
        parsed
            .result
            .and_then(|f| f.file_path)
            .ok_or_else(|| anyhow!("Telegram getFile returned empty file_path"))
    }

    pub async fn download_file(&self, file_path: &str) -> Result<Vec<u8>> {
        let url = format!("{}/{}", self.file_base_url, file_path);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .context("Failed to download Telegram file")?;
        if !resp.status().is_success() {
            return Err(anyhow!("Telegram file download HTTP {}", resp.status()));
        }
        let bytes = resp.bytes().await.context("Failed to read file bytes")?;
        if bytes.len() > 10 * 1024 * 1024 {
            return Err(anyhow!("Файл завеликий (ліміт 10 МБ)."));
        }
        Ok(bytes.to_vec())
    }

    pub async fn send_photo(
        &self,
        chat_id: i64,
        filename: &str,
        png_bytes: Vec<u8>,
        caption: &str,
        parse_mode: Option<&str>,
    ) -> Result<()> {
        let url = format!("{}/sendPhoto", self.base_url);
        let part = multipart::Part::bytes(png_bytes)
            .file_name(filename.to_string())
            .mime_str("image/png")?;

        let mut form = multipart::Form::new()
            .text("chat_id", chat_id.to_string())
            .text("caption", caption.to_string())
            .part("photo", part);
        if let Some(pm) = parse_mode {
            form = form.text("parse_mode", pm.to_string());
        }

        let resp = self.http.post(&url).multipart(form).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!("Telegram sendPhoto HTTP {}: {}", status, body));
        }
        Ok(())
    }

    pub async fn send_document(
        &self,
        chat_id: i64,
        filename: &str,
        bytes: Vec<u8>,
        caption: &str,
        mime_type: &str,
    ) -> Result<()> {
        let url = format!("{}/sendDocument", self.base_url);
        let part = multipart::Part::bytes(bytes)
            .file_name(filename.to_string())
            .mime_str(mime_type)?;

        let form = multipart::Form::new()
            .text("chat_id", chat_id.to_string())
            .text("caption", caption.to_string())
            .part("document", part);

        let resp = self.http.post(&url).multipart(form).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!("Telegram sendDocument HTTP {}: {}", status, body));
        }
        Ok(())
    }

    pub async fn send_chat_action(&self, chat_id: i64, action: &str) {
        let url = format!("{}/sendChatAction", self.base_url);
        let _ = self
            .http
            .post(&url)
            .json(&json!({ "chat_id": chat_id, "action": action }))
            .send()
            .await;
    }

    pub async fn set_my_commands(&self, commands: &[BotCommand]) -> Result<()> {
        let url = format!("{}/setMyCommands", self.base_url);
        let resp = self
            .http
            .post(&url)
            .json(&json!({ "commands": commands }))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            warn!("setMyCommands HTTP {}: {}", status, body);
        }
        Ok(())
    }
}

pub fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn main_keyboard() -> serde_json::Value {
    json!({
        "keyboard": [
            ["📊 Статус", "🔄 Синхр. Mono"],
            ["📝 Декларація", "📅 Дедлайни"],
            ["📋 Операції", "⚙️ Налаштування"]
        ],
        "resize_keyboard": true,
        "is_persistent": true
    })
}

fn split_message(text: &str, max_chars: usize) -> Vec<String> {
    if text.chars().count() <= max_chars {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    for line in text.split('\n') {
        let line_len = line.chars().count();
        if current_len > 0 && current_len + 1 + line_len > max_chars {
            chunks.push(current);
            current = String::new();
            current_len = 0;
        }
        if line_len > max_chars {
            let mut buf = String::new();
            let mut buf_len = 0;
            for ch in line.chars() {
                if buf_len >= max_chars {
                    chunks.push(buf);
                    buf = String::new();
                    buf_len = 0;
                }
                buf.push(ch);
                buf_len += 1;
            }
            if !buf.is_empty() {
                current = buf;
                current_len = buf_len;
            }
        } else {
            if current_len > 0 {
                current.push('\n');
                current_len += 1;
            }
            current.push_str(line);
            current_len += line_len;
        }
    }

    if !current.is_empty() {
        chunks.push(current);
    }

    chunks
}
