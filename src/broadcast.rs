//! This module is responsible for sending messages to the Telegram chat.

#![deny(clippy::all)]

use crate::config::Config;
use serde_json::json;

const TELEGRAM_API_BASE_URL: &str = "https://api.telegram.org";

/// Sends a message to the Telegram chat without exposing the bot token in error logs.
pub async fn send_telegram_message(client: &reqwest::Client, config: &Config, message: &str) {
    send_telegram_message_to(client, TELEGRAM_API_BASE_URL, config, message).await;
}

async fn send_telegram_message_to(
    client: &reqwest::Client,
    api_base_url: &str,
    config: &Config,
    message: &str,
) {
    match client
        .post(format!(
            "{}/bot{}/sendMessage",
            api_base_url, config.bot_token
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::build_http_client;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn it_posts_expected_telegram_payload() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let response = "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
            req
        });

        let client = build_http_client().unwrap();
        let config = Config {
            bot_token: "test-token".to_string(),
            chat_id: "123456".to_string(),
        };

        send_telegram_message_to(&client, &format!("http://{addr}"), &config, "Title: HN").await;
        let raw_request = server.await.unwrap();

        assert!(raw_request.starts_with("POST /bottest-token/sendMessage HTTP/1.1\r\n"));
        let body = raw_request.split("\r\n\r\n").nth(1).unwrap_or("");
        let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(parsed["chat_id"], "123456");
        assert_eq!(parsed["text"], "Title: HN");
    }
}
