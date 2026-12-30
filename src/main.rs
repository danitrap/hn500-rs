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

const CONSECUTIVE_FAILURE_ERROR_THRESHOLD: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureSeverity {
    Warn,
    Error,
}

impl FailureSeverity {
    const fn log_level(self) -> log::Level {
        match self {
            Self::Warn => log::Level::Warn,
            Self::Error => log::Level::Error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PollFailureTracker {
    consecutive_failures: u32,
    error_threshold: u32,
}

impl PollFailureTracker {
    const fn new(error_threshold: u32) -> Self {
        Self {
            consecutive_failures: 0,
            error_threshold,
        }
    }

    fn record_failure(&mut self) -> (u32, FailureSeverity) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let severity = if self.consecutive_failures >= self.error_threshold {
            FailureSeverity::Error
        } else {
            FailureSeverity::Warn
        };
        (self.consecutive_failures, severity)
    }

    fn record_success(&mut self) -> u32 {
        let previous = self.consecutive_failures;
        self.consecutive_failures = 0;
        previous
    }
}

fn format_poll_failure_message(
    context: &str,
    count: u32,
    threshold: u32,
    severity: FailureSeverity,
    err: &str,
) -> String {
    match severity {
        FailureSeverity::Warn => {
            format!("{context} (consecutive failure {count}/{threshold}): {err}")
        }
        FailureSeverity::Error => {
            format!("{context} ({count} consecutive failures): {err}")
        }
    }
}

fn log_poll_failure(tracker: &mut PollFailureTracker, context: &str, err: &str) {
    let (count, severity) = tracker.record_failure();
    let message =
        format_poll_failure_message(context, count, tracker.error_threshold, severity, err);
    log::log!(severity.log_level(), "{}", message);
}

fn record_poll_success(tracker: &mut PollFailureTracker) {
    let previous_failures = tracker.record_success();
    if previous_failures > 0 {
        log::info!(
            "Hacker News poll recovered after {} consecutive failure(s)",
            previous_failures
        );
    }
}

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
    let mut failure_tracker = PollFailureTracker::new(CONSECUTIVE_FAILURE_ERROR_THRESHOLD);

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
            Err(Fetching(err)) => {
                log_poll_failure(&mut failure_tracker, "Error fetching Hacker News", &err);
            }
            Err(Parsing(err)) => {
                log_poll_failure(
                    &mut failure_tracker,
                    "Error parsing Hacker News response",
                    &err,
                );
            }
            Err(SkippingFirstRun) => {
                record_poll_success(&mut failure_tracker);
                log::info!("Skipping first run");
                first_run = false;
            }
            Err(NoNewItems) => {
                record_poll_success(&mut failure_tracker);
                log::info!("No new items");
            }
            Ok(items) => {
                record_poll_success(&mut failure_tracker);
                log::info!("Sending {} new items to Telegram", items.len());
                for item in items {
                    let message = format!("{}", item);
                    send_telegram_message(&client, &config, &message).await;
                }
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_warns_until_third_consecutive_failure_then_escalates_to_error() {
        let mut tracker = PollFailureTracker::new(CONSECUTIVE_FAILURE_ERROR_THRESHOLD);

        assert_eq!(tracker.record_failure(), (1, FailureSeverity::Warn));
        assert_eq!(tracker.record_failure(), (2, FailureSeverity::Warn));
        assert_eq!(tracker.record_failure(), (3, FailureSeverity::Error));
        assert_eq!(tracker.record_failure(), (4, FailureSeverity::Error));
    }

    #[test]
    fn it_resets_consecutive_failure_counter_after_success() {
        let mut tracker = PollFailureTracker::new(CONSECUTIVE_FAILURE_ERROR_THRESHOLD);

        assert_eq!(tracker.record_failure(), (1, FailureSeverity::Warn));
        assert_eq!(tracker.record_failure(), (2, FailureSeverity::Warn));
        assert_eq!(tracker.record_success(), 2);
        assert_eq!(tracker.record_success(), 0);

        assert_eq!(tracker.record_failure(), (1, FailureSeverity::Warn));
        assert_eq!(tracker.record_failure(), (2, FailureSeverity::Warn));
        assert_eq!(tracker.record_failure(), (3, FailureSeverity::Error));
        assert_eq!(tracker.record_success(), 3);
        assert_eq!(tracker.record_failure(), (1, FailureSeverity::Warn));
    }

    #[test]
    fn it_saturates_without_overflow_on_sustained_outage() {
        let mut tracker = PollFailureTracker {
            consecutive_failures: u32::MAX,
            error_threshold: CONSECUTIVE_FAILURE_ERROR_THRESHOLD,
        };

        assert_eq!(tracker.record_failure(), (u32::MAX, FailureSeverity::Error));
    }

    #[test]
    fn it_emits_sentry_event_only_on_third_consecutive_failure() {
        use log::Log;
        use sentry::integrations::log::SentryLogger;
        use sentry::test::with_captured_events_options;
        use std::borrow::Cow;
        use std::sync::Arc;

        let dsn = observability::parse_sentry_dsn(Some(&format!(
            "https://{}@o12345.ingest.de.sentry.io/987654",
            "a".repeat(32)
        )))
        .unwrap();
        let options = observability::build_client_options(
            dsn,
            Cow::Borrowed("production"),
            Arc::new(observability::Scrubber::default()),
        );
        let logger = SentryLogger::new().filter(observability::sentry_log_filter);
        let mut tracker = PollFailureTracker::new(CONSECUTIVE_FAILURE_ERROR_THRESHOLD);

        let events = with_captured_events_options(
            || {
                for _ in 0..3 {
                    let (count, severity) = tracker.record_failure();
                    let msg = format_poll_failure_message(
                        "Error fetching Hacker News",
                        count,
                        tracker.error_threshold,
                        severity,
                        "timeout (20s): operation timed out",
                    );
                    logger.log(
                        &log::Record::builder()
                            .level(severity.log_level())
                            .target("hn500_rs")
                            .args(format_args!("{msg}"))
                            .build(),
                    );
                }
            },
            options,
        );

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].breadcrumbs.values.len(), 2);
        assert!(events[0]
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("3 consecutive failures"));
    }
}
