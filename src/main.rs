//! This is the entry point of the application.

#![deny(clippy::all)]

mod broadcast;
mod client;
mod config;
mod conversions;
mod models;
mod observability;
mod utils;

use broadcast::send_telegram_message;
use client::{build_http_client, fetch_hacker_news};
use config::Config;
use conversions::ConvertibleToHnItem;
use models::{ApplicationError, ApplicationError::*, HackerNews};
use tokio::time::{interval, Duration, MissedTickBehavior};

fn main() {
    #[cfg(feature = "dotenv")]
    let _ = dotenv::dotenv();

    // Initialize Sentry before building the Tokio runtime and keep the guard alive
    // for the entire process lifetime so panics and errors flush cleanly on exit.
    let _sentry_guard = observability::init_sentry_from_env();

    observability::init_logging().unwrap();
    log::info!(
        "Sentry error reporting {}",
        if _sentry_guard.is_some() {
            "enabled"
        } else {
            "disabled"
        }
    );

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            log::error!("Error creating Tokio runtime: {}", err);
            return;
        }
    };

    runtime.block_on(run());
}

async fn run() {
    let mut interval = interval(Duration::from_secs(60 * 10));
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut hacker_news = HackerNews::new();
    let mut first_run = true;

    let client = match build_http_client() {
        Ok(client) => client,
        Err(err) => {
            log::error!("Error creating HTTP client: {}", err);
            return;
        }
    };

    let config = match Config::new() {
        Ok(config) => config,
        Err(e) => {
            log::error!("Error loading config: {}", e);
            return;
        }
    };

    loop {
        interval.tick().await;

        log::info!("Fetching Hacker News");

        let items: Result<_, ApplicationError> = fetch_hacker_news(&client)
            .await
            .map(|response| {
                response
                    .hits
                    .iter()
                    .rev()
                    .filter_map(|hit| hit.convert_to_hn_item())
                    .collect::<Vec<_>>()
            })
            .and_then(|items| hacker_news.whats_new(items).ok_or(NoNewItems))
            .and_then(|items| {
                if first_run {
                    Err(SkippingFirstRun)
                } else {
                    Ok(items)
                }
            });

        match items {
            Err(Fetching(err)) => log::error!("Error fetching Hacker News: {}", err),
            Err(Parsing(err)) => log::error!("Error parsing Hacker News response: {}", err),
            Err(SkippingFirstRun) => {
                log::info!("Skipping first run");
                first_run = false;
            }
            Err(NoNewItems) => log::info!("No new items"),
            Ok(items) => {
                log::info!("Sending {} new items to Telegram", items.len());
                for item in items {
                    let message = format!("{}", item);
                    send_telegram_message(&client, &config, &message).await;
                }
            }
        };
    }
}
