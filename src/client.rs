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
const RETRY_BACKOFF_SECS: [u64; (MAX_ATTEMPTS - 1) as usize] = [5, 15];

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
    err.is_timeout() || err.is_connect() || err.is_request() || err.is_body() || err.is_decode()
}

fn reqwest_error_kind(err: &reqwest::Error) -> Option<String> {
    if err.is_connect() && err.is_timeout() {
        Some(format!("connect timeout ({}s)", CONNECT_TIMEOUT.as_secs()))
    } else if err.is_timeout() {
        Some(format!("timeout ({}s)", REQUEST_TIMEOUT.as_secs()))
    } else if err.is_connect() {
        Some("connect".to_string())
    } else if err.is_body() {
        Some("body".to_string())
    } else if err.is_decode() {
        Some("decode".to_string())
    } else if err.is_redirect() {
        Some("redirect".to_string())
    } else if err.is_status() {
        Some("status".to_string())
    } else if err.is_request() {
        Some("request".to_string())
    } else if err.is_builder() {
        Some("builder".to_string())
    } else {
        None
    }
}

fn format_reqwest_error(err: reqwest::Error) -> (bool, String) {
    let err = err.without_url();
    let retryable = is_retryable_error(&err);
    let kind = reqwest_error_kind(&err);

    let mut causes = Vec::new();
    let mut source = std::error::Error::source(&err);
    while let Some(cause) = source {
        let mut msg = cause.to_string();
        if let Some(nested_url) = cause
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::url)
        {
            msg = msg.replace(&format!(" for url ({nested_url})"), "");
            msg = msg.replace(nested_url.as_str(), "[redacted-url]");
        }
        if !msg.is_empty() && causes.last().map(String::as_str) != Some(msg.as_str()) {
            causes.push(msg);
        }
        source = cause.source();
    }

    let top = err.to_string();
    let detail = if !causes.is_empty() {
        let chain = causes.join(": ");
        match kind {
            Some(kind) => format!("{kind}: {chain}"),
            None => format!("{top}: {chain}"),
        }
    } else {
        match kind {
            Some(kind) if top != kind => format!("{kind}: {top}"),
            _ => top,
        }
    };

    (retryable, detail)
}

fn retry_backoff(attempt: u32) -> Duration {
    let idx = attempt.saturating_sub(1) as usize;
    let secs = RETRY_BACKOFF_SECS
        .get(idx)
        .copied()
        .unwrap_or(RETRY_BACKOFF_SECS[RETRY_BACKOFF_SECS.len() - 1]);
    Duration::from_secs(secs)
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
    fn it_computes_retry_backoff() {
        assert_eq!(retry_backoff(1), Duration::from_secs(5));
        assert_eq!(retry_backoff(2), Duration::from_secs(15));
        assert_eq!(retry_backoff(3), Duration::from_secs(15));
    }

    #[tokio::test]
    async fn it_formats_timeout_error_with_cause_and_without_url() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(50))
            .build()
            .unwrap();
        let url = format!("http://{addr}/secret-path?token=supersecret");
        let err = client.get(&url).send().await.unwrap_err();

        let (retryable, detail) = format_reqwest_error(err);

        assert!(retryable);
        assert!(
            detail.starts_with("timeout (20s): "),
            "expected timeout prefix, got: {detail}"
        );
        assert!(
            detail.to_ascii_lowercase().contains("timed out"),
            "expected timeout cause chain, got: {detail}"
        );
        assert!(!detail.contains("secret-path"), "URL path leaked: {detail}");
        assert!(!detail.contains("supersecret"), "URL query leaked: {detail}");
    }

    #[tokio::test]
    async fn it_formats_connect_error_with_cause_chain_and_without_url() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let client = build_http_client().unwrap();
        let url = format!("http://{addr}/secret-path?token=supersecret");
        let err = client.get(&url).send().await.unwrap_err();

        let (retryable, detail) = format_reqwest_error(err);

        assert!(retryable);
        assert!(
            detail.starts_with("connect: "),
            "expected connect prefix, got: {detail}"
        );
        assert!(
            detail.contains("tcp connect error") || detail.to_ascii_lowercase().contains("refused"),
            "expected underlying connect cause, got: {detail}"
        );
        assert!(!detail.contains("secret-path"), "URL path leaked: {detail}");
        assert!(!detail.contains("supersecret"), "URL query leaked: {detail}");
    }

    #[tokio::test]
    async fn it_formats_body_error_with_cause_and_without_url() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let response = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\npartial";
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        });

        let client = build_http_client().unwrap();
        let url = format!("http://{addr}/secret-path?token=supersecret");
        let resp = client.get(&url).send().await.unwrap();
        let err = resp.text().await.unwrap_err();
        let _ = server.await;

        let (retryable, detail) = format_reqwest_error(err);

        assert!(retryable);
        assert!(
            detail.starts_with("decode: ") || detail.starts_with("body: "),
            "expected decode/body prefix, got: {detail}"
        );
        assert!(
            detail.to_ascii_lowercase().contains("end of file")
                || detail.to_ascii_lowercase().contains("incomplete")
                || detail.to_ascii_lowercase().contains("closed"),
            "expected truncated body cause in chain, got: {detail}"
        );
        assert!(!detail.contains("secret-path"), "URL path leaked: {detail}");
        assert!(!detail.contains("supersecret"), "URL query leaked: {detail}");
    }

    #[test]
    fn it_builds_http_client() {
        assert!(build_http_client().is_ok());
    }

    async fn serve_single_http_response(
        status_line: &'static str,
        extra_headers: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
            req
        });
        (format!("http://{addr}/api/v1/search_by_date"), handle)
    }

    #[tokio::test]
    async fn it_fetches_and_parses_stories_over_http() {
        let body = r#"{"hits":[{"objectID":"42","title":"Rust CI","url":"https://example.com","points":612,"num_comments":99}]}"#;
        let (url, server) =
            serve_single_http_response("200 OK", "Content-Type: application/json\r\n", body).await;
        let client = build_http_client().unwrap();

        let response = fetch_hacker_news_from(&client, &url).await;
        let raw_request = server.await.unwrap();

        assert!(raw_request.contains("numericFilters=points%3E%3D500"));
        assert!(raw_request.contains("hitsPerPage=20"));
        match response {
            Ok(parsed) => {
                assert_eq!(parsed.hits.len(), 1);
                assert_eq!(parsed.hits[0].object_id, "42");
                assert_eq!(parsed.hits[0].title.as_deref(), Some("Rust CI"));
            }
            Err(_) => panic!("expected Ok(AlgoliaResponse)"),
        }
    }

    #[tokio::test]
    async fn it_does_not_retry_client_errors_over_http() {
        let (url, server) = serve_single_http_response("400 Bad Request", "", "bad request").await;
        let client = build_http_client().unwrap();

        let result = fetch_hacker_news_from(&client, &url).await;
        let _ = server.await.unwrap();

        match result {
            Err(ApplicationError::Fetching(detail)) => assert_eq!(detail, "HTTP 400 Bad Request"),
            _ => panic!("expected ApplicationError::Fetching(HTTP 400 Bad Request)"),
        }
    }

    #[tokio::test]
    async fn it_does_not_follow_redirects() {
        let (url, server) = serve_single_http_response(
            "302 Found",
            "Location: http://127.0.0.1:1/should-not-follow\r\n",
            "",
        )
        .await;
        let client = build_http_client().unwrap();

        let result = fetch_hacker_news_from(&client, &url).await;
        let _ = server.await.unwrap();

        match result {
            Err(ApplicationError::Fetching(detail)) => assert_eq!(detail, "HTTP 302 Found"),
            _ => panic!("expected redirect to return HTTP 302 Found without following"),
        }
    }
}
