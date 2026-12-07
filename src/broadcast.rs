//! This module is responsible for sending messages to the Telegram chat.

#![deny(clippy::all)]

use crate::config::Config;
use serde_json::json;

/// Sends a message to the Telegram chat without exposing the bot token in error logs.
pub async fn send_telegram_message(client: &reqwest::Client, config: &Config, message: &str) {
    match client
        .post(format!(
            "https://api.telegram.org/bot{}/sendMessage",
            config.bot_token
        ))
        .json(&json!({
            "chat_id": config.chat_id,
            "text": message,
        }))
        .send()
        .await
    {
        Ok(resp) if !resp.status().is_success() => {
            log::error!("Telegram API returned HTTP {}", resp.status());
        }
        Ok(_) => {}
        Err(err) => {
            log::error!("Error sending Telegram message: {}", err.without_url());
        }
    }
}
