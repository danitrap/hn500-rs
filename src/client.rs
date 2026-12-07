//! This module is responsible for fetching new stories from Hacker News that have >=500 points via Algolia.

#![deny(clippy::all)]

use crate::models::ApplicationError;
use reqwest::StatusCode;
use serde::Deserialize;
use std::time::Duration;

const HN_ALGOLIA_URL: &str = "https://hn.algolia.com/api/v1/search_by_date";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_ATTEMPTS: u32 = 3;
const BASE_BACKOFF_SECS: u64 = 2;

/// Response payload returned by the Hacker News Algolia search API.
#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct AlgoliaResponse {
    /// Matching stories ordered newest-first.
    pub hits: Vec<AlgoliaHit>,
}

/// A single Hacker News item returned by the Algolia search API.
#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct AlgoliaHit {
    /// Unique Hacker News item ID.
    #[serde(rename = "objectID")]
    pub object_id: String,
    /// Story title.
    pub title: Option<String>,
    /// External article URL (absent for Ask HN / Show HN text posts / polls).
    pub url: Option<String>,
    /// Current score in points.
    pub points: Option<u64>,
    /// Current comment count.
    pub num_comments: Option<u64>,
}

/// Builds a reusable `reqwest::Client` with explicit timeouts and redirects disabled
/// so sensitive URLs (such as the Telegram bot token endpoint) are never followed or logged.
pub fn build_http_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!(
            env!("CARGO_PKG_NAME"),
            "/",
            env!("CARGO_PKG_VERSION")
        ))
        .build()
}

/// Parses an Algolia JSON response body into an [`AlgoliaResponse`].
pub fn parse_algolia_response(body: &str) -> Result<AlgoliaResponse, serde_json::Error> {
    serde_json::from_str(body)
}

fn is_retryable_status(status: StatusCode) -> bool {
    status.is_server_error()
        || status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
}

fn is_retryable_error(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect() || err.is_request() || err.is_body()
}

fn format_reqwest_error(err: reqwest::Error) -> (bool, String) {
    let retryable = is_retryable_error(&err);
    let detail = err.without_url().to_string();
    (retryable, detail)
}

fn retry_backoff(attempt: u32) -> Duration {
    Duration::from_secs(BASE_BACKOFF_SECS.saturating_mul(1u64 << attempt.saturating_sub(1)))
}

/// Fetches new stories from Hacker News that have >=500 points via Algolia.
pub async fn fetch_hacker_news(client: &reqwest::Client) -> Result<AlgoliaResponse, ApplicationError> {
    fetch_hacker_news_from(client, HN_ALGOLIA_URL).await
}

/// Fetches new stories from the given Algolia-compatible endpoint with status checks and retries.
pub async fn fetch_hacker_news_from(
    client: &reqwest::Client,
    url: &str,
) -> Result<AlgoliaResponse, ApplicationError> {
    for attempt in 1..=MAX_ATTEMPTS {
        let response = client
            .get(url)
            .query(&[
                ("numericFilters", "points>=500"),
                ("tags", "(story,poll)"),
                ("hitsPerPage", "20"),
            ])
            .send()
            .await;

        match response {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    let body = match resp.text().await {
                        Ok(body) => body,
                        Err(err) => {
                            let (retryable, detail) = format_reqwest_error(err);
                            if attempt < MAX_ATTEMPTS && retryable {
                                let delay = retry_backoff(attempt);
                                log::warn!(
                                    "Error reading HN Algolia body (attempt {}/{}): {}; retrying in {}s",
                                    attempt,
                                    MAX_ATTEMPTS,
                                    detail,
                                    delay.as_secs()
                                );
                                tokio::time::sleep(delay).await;
                                continue;
                            }
                            return Err(ApplicationError::Fetching(detail));
                        }
                    };
                    return parse_algolia_response(&body)
                        .map_err(|err| ApplicationError::Parsing(err.to_string()));
                }

                let detail = format!("HTTP {status}");
                if attempt < MAX_ATTEMPTS && is_retryable_status(status) {
                    let delay = retry_backoff(attempt);
                    log::warn!(
                        "HN Algolia returned {} (attempt {}/{}); retrying in {}s",
                        detail,
                        attempt,
                        MAX_ATTEMPTS,
                        delay.as_secs()
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
                return Err(ApplicationError::Fetching(detail));
            }
            Err(err) => {
                let (retryable, detail) = format_reqwest_error(err);
                if attempt < MAX_ATTEMPTS && retryable {
                    let delay = retry_backoff(attempt);
                    log::warn!(
                        "Error fetching HN Algolia (attempt {}/{}): {}; retrying in {}s",
                        attempt,
                        MAX_ATTEMPTS,
                        detail,
                        delay.as_secs()
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
                return Err(ApplicationError::Fetching(detail));
            }
        }
    }

    unreachable!("loop returns on attempt == MAX_ATTEMPTS")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_parses_algolia_response() {
        let json = r#"{
            "hits": [
                {
                    "objectID": "50790743",
                    "title": "Pelican Ride",
                    "url": "https://example.com/pelican",
                    "points": 637,
                    "num_comments": 140
                }
            ]
        }"#;
        let parsed = parse_algolia_response(json).unwrap();
        assert_eq!(parsed.hits.len(), 1);
        assert_eq!(parsed.hits[0].object_id, "50790743");
        assert_eq!(parsed.hits[0].title.as_deref(), Some("Pelican Ride"));
        assert_eq!(parsed.hits[0].points, Some(637));
        assert_eq!(parsed.hits[0].num_comments, Some(140));
    }

    #[test]
    fn it_fails_to_parse_html_error_page() {
        let html = "<html><head><title>502 Bad Gateway</title></head></html>";
        assert!(parse_algolia_response(html).is_err());
    }

    #[test]
    fn it_classifies_retryable_statuses() {
        assert!(is_retryable_status(StatusCode::BAD_GATEWAY));
        assert!(is_retryable_status(StatusCode::SERVICE_UNAVAILABLE));
        assert!(is_retryable_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(is_retryable_status(StatusCode::REQUEST_TIMEOUT));
        assert!(!is_retryable_status(StatusCode::BAD_REQUEST));
        assert!(!is_retryable_status(StatusCode::NOT_FOUND));
        assert!(!is_retryable_status(StatusCode::OK));
    }

    #[test]
    fn it_computes_exponential_backoff() {
        assert_eq!(retry_backoff(1), Duration::from_secs(2));
        assert_eq!(retry_backoff(2), Duration::from_secs(4));
        assert_eq!(retry_backoff(3), Duration::from_secs(8));
    }

    #[test]
    fn it_builds_http_client() {
        assert!(build_http_client().is_ok());
    }
}
