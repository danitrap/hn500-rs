//! Fail-open, zero-PII Sentry initialization and logging integration.
//!
//! When `SENTRY_DSN` is absent, empty, or invalid, Sentry stays completely
//! inert (no background thread, no network activity, no startup error).
//! When active, default PII collection is disabled and every event and
//! breadcrumb passes through strict scrubbing so Telegram bot tokens,
//! chat IDs, authorization headers, query strings, and emails never leave
//! the container.

#![deny(clippy::all)]

use std::borrow::Cow;
use std::env;
use std::sync::Arc;

use sentry::integrations::log::{LogFilter, SentryLogger};
use sentry::protocol::{Breadcrumb, Context, Event, Map, Request, Value};
use sentry::types::{Dsn, Scheme};
use sentry::{ClientInitGuard, ClientOptions, MaxRequestBodySize, TracesSamplingStrategy};
use simple_logger::SimpleLogger;

const SENSITIVE_KEY_TOKENS: &[&str] = &[
    "authorization",
    "cookie",
    "set-cookie",
    "token",
    "secret",
    "password",
    "passwd",
    "pin",
    "email",
    "session",
    "api_key",
    "apikey",
    "api-key",
    "chat_id",
    "bot_token",
    "x-forwarded-for",
    "cf-connecting-ip",
    "remote_addr",
    "ip_address",
];

const URL_KEYS: &[&str] = &[
    "url",
    "url.full",
    "url.original",
    "href",
    "from",
    "to",
    "endpoint",
];

const BREADCRUMB_DROP_KEYS: &[&str] = &["headers", "cookies", "query_string", "body", "data"];

const SECRET_KV_KEYS: &[&str] = &[
    "telegram_bot_token",
    "telegram_chat_id",
    "bot_token",
    "chat_id",
    "authorization",
    "set-cookie",
    "cookie",
    "api_key",
    "apikey",
    "password",
    "passwd",
    "secret",
    "token",
];

/// Validates a Sentry HTTPS DSN; returns `None` on missing, empty, or untrusted input.
pub fn parse_sentry_dsn(raw: Option<&str>) -> Option<Dsn> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.contains('?') || trimmed.contains('#') {
        return None;
    }

    let dsn = trimmed.parse::<Dsn>().ok()?;
    if dsn.scheme() != Scheme::Https {
        return None;
    }
    if dsn.secret_key().is_some() {
        return None;
    }

    let host = dsn.host().to_ascii_lowercase();
    if host != "sentry.io" && !host.ends_with(".sentry.io") {
        return None;
    }

    let key = dsn.public_key();
    if !(16..=64).contains(&key.len()) || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }

    Some(dsn)
}

/// Resolves the Sentry environment name, defaulting to `"production"`.
pub fn parse_environment(raw: Option<&str>) -> Cow<'static, str> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(value) => Cow::Owned(value.to_owned()),
        None => Cow::Borrowed("production"),
    }
}

/// Scrubs credentials, Telegram tokens, chat IDs, query strings, and PII from Sentry payloads.
#[derive(Debug, Default, Clone)]
pub struct Scrubber {
    exact_secrets: Vec<String>,
}

impl Scrubber {
    /// Builds a scrubber seeded with exact runtime secret values (such as Telegram credentials).
    pub fn from_secrets<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut exact_secrets: Vec<String> = secrets
            .into_iter()
            .map(Into::into)
            .map(|s| s.trim().to_owned())
            .filter(|s| s.len() >= 4)
            .collect();
        exact_secrets.sort_by_key(|b| std::cmp::Reverse(b.len()));
        exact_secrets.dedup();
        Self { exact_secrets }
    }

    /// Scrubs an arbitrary text string in place-safe fashion.
    pub fn scrub_text(&self, input: &str) -> String {
        let mut out = input.to_owned();
        for secret in &self.exact_secrets {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), "[redacted]");
            }
        }
        out = sanitize_embedded_urls(&out);
        out = redact_telegram_bot_segments(&out);
        out = redact_telegram_token_pattern(&out);
        out = redact_jwt(&out);
        out = redact_auth_schemes(&out);
        out = redact_secret_kv(&out);
        out = redact_emails(&out);
        out
    }

    /// Strips credentials, query string, fragment, and Telegram bot path tokens from a URL.
    pub fn sanitize_url(&self, raw: &str) -> String {
        let trimmed = raw.trim();
        let cleaned = strip_single_url(trimmed);
        self.scrub_text(&cleaned)
    }

    /// Scrubs a Sentry breadcrumb.
    pub fn scrub_breadcrumb(&self, mut crumb: Breadcrumb) -> Breadcrumb {
        if let Some(message) = crumb.message.take() {
            crumb.message = Some(self.scrub_text(&message));
        }
        if !crumb.data.is_empty() {
            let old = std::mem::take(&mut crumb.data);
            let mut clean = Map::new();
            for (key, value) in old {
                let lower = key.to_ascii_lowercase();
                if BREADCRUMB_DROP_KEYS.contains(&lower.as_str()) || is_sensitive_key(&lower) {
                    continue;
                }
                if URL_KEYS.contains(&lower.as_str()) {
                    if let Value::String(url) = value {
                        let sanitized = self.sanitize_url(&url);
                        if !sanitized.is_empty() {
                            clean.insert(key, Value::String(sanitized));
                        }
                    }
                    continue;
                }
                clean.insert(key, self.scrub_value(value, 1));
            }
            crumb.data = clean;
        }
        crumb
    }

    /// Scrubs a Sentry event, stripping user identity, hostnames, request bodies/headers, and secrets.
    pub fn scrub_event(&self, mut event: Event<'static>) -> Event<'static> {
        event.user = None;
        event.server_name = None;

        if let Some(message) = event.message.take() {
            event.message = Some(self.scrub_text(&message));
        }

        if let Some(mut logentry) = event.logentry.take() {
            logentry.message = self.scrub_text(&logentry.message);
            logentry.params.clear();
            event.logentry = Some(logentry);
        }

        if let Some(req) = event.request.take() {
            event.request = Some(self.scrub_request(req));
        }

        for exc in &mut event.exception.values {
            if let Some(value) = exc.value.take() {
                exc.value = Some(self.scrub_text(&value));
            }
            if let Some(stacktrace) = exc.stacktrace.as_mut() {
                for frame in &mut stacktrace.frames {
                    frame.vars.clear();
                }
            }
            if let Some(stacktrace) = exc.raw_stacktrace.as_mut() {
                for frame in &mut stacktrace.frames {
                    frame.vars.clear();
                }
            }
        }

        if let Some(stacktrace) = event.stacktrace.as_mut() {
            for frame in &mut stacktrace.frames {
                frame.vars.clear();
            }
        }

        for crumb in &mut event.breadcrumbs.values {
            let owned = std::mem::take(crumb);
            *crumb = self.scrub_breadcrumb(owned);
        }

        if !event.tags.is_empty() {
            let old_tags = std::mem::take(&mut event.tags);
            let mut clean_tags = Map::new();
            for (key, value) in old_tags {
                let lower = key.to_ascii_lowercase();
                if is_sensitive_key(&lower) {
                    continue;
                }
                clean_tags.insert(key, self.scrub_text(&value));
            }
            event.tags = clean_tags;
        }

        if !event.extra.is_empty() {
            let old_extra = std::mem::take(&mut event.extra);
            event.extra = self.scrub_map(old_extra, 0);
        }

        if !event.contexts.is_empty() {
            let old_contexts = std::mem::take(&mut event.contexts);
            let mut clean_contexts = Map::new();
            for (key, context) in old_contexts {
                let lower = key.to_ascii_lowercase();
                if is_sensitive_key(&lower) {
                    continue;
                }
                let clean_context = match context {
                    Context::Other(map) => Context::Other(self.scrub_map(map, 0)),
                    Context::Response(mut resp) => {
                        resp.headers.clear();
                        resp.cookies = None;
                        resp.data = None;
                        Context::Response(resp)
                    }
                    other => other,
                };
                clean_contexts.insert(key, clean_context);
            }
            event.contexts = clean_contexts;
        }

        event
    }

    fn scrub_request(&self, req: Request) -> Request {
        let sanitized_url = req
            .url
            .and_then(|u| self.sanitize_url(u.as_str()).parse().ok());
        Request {
            url: sanitized_url,
            method: req.method,
            data: None,
            query_string: None,
            cookies: None,
            headers: Map::new(),
            env: Map::new(),
        }
    }

    fn scrub_map(&self, map: Map<String, Value>, depth: usize) -> Map<String, Value> {
        let mut clean = Map::new();
        for (key, value) in map {
            let lower = key.to_ascii_lowercase();
            if BREADCRUMB_DROP_KEYS.contains(&lower.as_str()) || is_sensitive_key(&lower) {
                clean.insert(key, Value::String("[redacted]".to_owned()));
            } else if URL_KEYS.contains(&lower.as_str()) {
                let sanitized = match value {
                    Value::String(url) => self.sanitize_url(&url),
                    _ => "[redacted]".to_owned(),
                };
                clean.insert(key, Value::String(sanitized));
            } else {
                clean.insert(key, self.scrub_value(value, depth + 1));
            }
        }
        clean
    }

    fn scrub_value(&self, value: Value, depth: usize) -> Value {
        if depth > 4 {
            return Value::String("[redacted-depth]".to_owned());
        }
        match value {
            Value::String(s) => Value::String(self.scrub_text(&s)),
            Value::Array(items) => Value::Array(
                items
                    .into_iter()
                    .take(20)
                    .map(|item| self.scrub_value(item, depth + 1))
                    .collect(),
            ),
            Value::Object(map) => {
                let mut clean = serde_json::Map::new();
                for (key, entry) in map {
                    let lower = key.to_ascii_lowercase();
                    if BREADCRUMB_DROP_KEYS.contains(&lower.as_str()) || is_sensitive_key(&lower) {
                        clean.insert(key, Value::String("[redacted]".to_owned()));
                    } else if URL_KEYS.contains(&lower.as_str()) {
                        let sanitized = match entry {
                            Value::String(url) => self.sanitize_url(&url),
                            _ => "[redacted]".to_owned(),
                        };
                        clean.insert(key, Value::String(sanitized));
                    } else {
                        clean.insert(key, self.scrub_value(entry, depth + 1));
                    }
                }
                Value::Object(clean)
            }
            other => other,
        }
    }
}

/// Builds zero-PII Sentry `ClientOptions` with `before_send` and `before_breadcrumb` hooks.
pub fn build_client_options(
    dsn: Dsn,
    environment: Cow<'static, str>,
    scrubber: Arc<Scrubber>,
) -> ClientOptions {
    let event_scrubber = Arc::clone(&scrubber);
    let crumb_scrubber = scrubber;

    let mut options = ClientOptions::default();
    options.dsn = Some(dsn);
    options.release = Some(Cow::Borrowed(concat!(
        env!("CARGO_PKG_NAME"),
        "@",
        env!("CARGO_PKG_VERSION")
    )));
    options.environment = Some(environment);
    options.send_default_pii = false;
    options.server_name = None;
    options.max_request_body_size = MaxRequestBodySize::None;
    options.traces_sampling_strategy = TracesSamplingStrategy::Disabled;
    options.before_send = Some(Arc::new(move |event| Some(event_scrubber.scrub_event(event))));
    options.before_breadcrumb = Some(Arc::new(move |crumb| {
        Some(crumb_scrubber.scrub_breadcrumb(crumb))
    }));
    options
}

/// Initializes Sentry fail-open from explicit configuration values.
pub fn init_sentry_from_values(
    raw_dsn: Option<&str>,
    raw_environment: Option<&str>,
    scrubber: Arc<Scrubber>,
) -> Option<ClientInitGuard> {
    let dsn = parse_sentry_dsn(raw_dsn)?;
    let environment = parse_environment(raw_environment);
    let guard = sentry::init(build_client_options(dsn, environment, scrubber));
    if guard.is_enabled() {
        Some(guard)
    } else {
        None
    }
}

/// Initializes Sentry fail-open from process environment variables.
///
/// Must be called before starting the Tokio runtime and its returned guard
/// must remain alive for the entire duration of `main`.
pub fn init_sentry_from_env() -> Option<ClientInitGuard> {
    let raw_dsn = env::var("SENTRY_DSN").ok();
    let raw_env = env::var("SENTRY_ENVIRONMENT").ok();
    let secrets: Vec<String> = [
        env::var("TELEGRAM_BOT_TOKEN").ok(),
        env::var("TELEGRAM_CHAT_ID").ok(),
    ]
    .into_iter()
    .flatten()
    .collect();
    let scrubber = Arc::new(Scrubber::from_secrets(secrets));
    init_sentry_from_values(raw_dsn.as_deref(), raw_env.as_deref(), scrubber)
}

/// Maps `log` records to Sentry items without capturing noisy third-party crate chatter.
pub fn sentry_log_filter(metadata: &log::Metadata<'_>) -> LogFilter {
    match metadata.level() {
        log::Level::Error => LogFilter::Event,
        log::Level::Warn => LogFilter::Breadcrumb,
        log::Level::Info if metadata.target().starts_with("hn500_rs") => LogFilter::Breadcrumb,
        _ => LogFilter::Ignore,
    }
}

/// Initializes `SimpleLogger` wrapped in `SentryLogger` with the application's log levels.
pub fn init_logging() -> Result<(), log::SetLoggerError> {
    let simple = SimpleLogger::new()
        .with_level(log::LevelFilter::Info)
        .with_module_level("hn500_rs", log::LevelFilter::Debug)
        .with_module_level("reqwest", log::LevelFilter::Warn);
    let max_level = simple.max_level();
    let logger = SentryLogger::with_dest(simple).filter(sentry_log_filter);
    log::set_boxed_logger(Box::new(logger))?;
    log::set_max_level(max_level);
    Ok(())
}

fn is_sensitive_key(lower: &str) -> bool {
    SENSITIVE_KEY_TOKENS
        .iter()
        .any(|needle| lower.contains(needle))
}

fn is_url_terminating(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}')
}

fn strip_single_url(raw: &str) -> String {
    let Some(scheme_pos) = raw.find("://") else {
        return raw
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .to_owned();
    };
    let scheme = &raw[..scheme_pos];
    let after_scheme = &raw[scheme_pos + 3..];
    let without_query = after_scheme.split(['?', '#']).next().unwrap_or_default();

    let (authority, path) = match without_query.find('/') {
        Some(slash) => (&without_query[..slash], &without_query[slash..]),
        None => (without_query, ""),
    };
    let host_port = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    format!("{}://{}{}", scheme.to_ascii_lowercase(), host_port, path)
}

fn sanitize_embedded_urls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(pos) = find_http_scheme(rest) {
        out.push_str(&rest[..pos]);
        let candidate = &rest[pos..];
        let mut end = candidate
            .find(is_url_terminating)
            .unwrap_or(candidate.len());
        while end > 0 {
            let last = candidate[..end].chars().next_back().unwrap_or(' ');
            if matches!(last, '.' | ',' | ';' | ':') {
                end -= last.len_utf8();
            } else {
                break;
            }
        }
        let url_slice = &candidate[..end];
        out.push_str(&strip_single_url(url_slice));
        rest = &candidate[end..];
    }

    out.push_str(rest);
    out
}

fn find_http_scheme(haystack: &str) -> Option<usize> {
    let lower = haystack.to_ascii_lowercase();
    let https = lower.find("https://");
    let http = lower.find("http://");
    match (https, http) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '~' | '+' | '/' | '=' | ':')
}

fn is_path_segment_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.')
}

/// Redacts Telegram Bot API URL path segments (`/bot<token>`).
fn redact_telegram_bot_segments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(pos) = rest.find("/bot") {
        let after = &rest[pos + 4..];
        let seg_len = after
            .find(|c: char| !is_path_segment_char(c))
            .unwrap_or(after.len());
        let segment = &after[..seg_len];
        if seg_len >= 4 && segment != "[redacted]" {
            out.push_str(&rest[..pos]);
            out.push_str("/bot[redacted]");
            rest = &after[seg_len..];
        } else {
            out.push_str(&rest[..pos + 4]);
            rest = after;
        }
    }

    out.push_str(rest);
    out
}

/// Redacts standalone Telegram bot tokens shaped like `<6+ digits>:<20+ token chars>`.
fn redact_telegram_token_pattern(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j - start >= 6 && j < bytes.len() && bytes[j] == b':' {
                let mut k = j + 1;
                while k < bytes.len()
                    && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_' || bytes[k] == b'-')
                {
                    k += 1;
                }
                if k - (j + 1) >= 20 {
                    out.push_str("[redacted-telegram-token]");
                    i = k;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn redact_jwt(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(pos) = rest.find("eyJ") {
        let prefix_ok = pos == 0
            || !rest[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        let candidate = &rest[pos..];
        let end = candidate
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
            .unwrap_or(candidate.len());
        let token = &candidate[..end];
        let parts: Vec<&str> = token.split('.').collect();
        if prefix_ok
            && parts.len() == 3
            && parts.iter().all(|part| !part.is_empty())
            && parts[0].len() >= 4
            && parts[1].len() >= 4
        {
            out.push_str(&rest[..pos]);
            out.push_str("[redacted-jwt]");
            rest = &candidate[end..];
        } else {
            out.push_str(&rest[..pos + 3]);
            rest = &candidate[3..];
        }
    }

    out.push_str(rest);
    out
}

fn redact_auth_schemes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;

    while idx < input.len() {
        let slice = &input[idx..];
        let scheme_len = if starts_with_ascii_ci(slice, "Bearer ") {
            Some(7)
        } else if starts_with_ascii_ci(slice, "Basic ") {
            Some(6)
        } else {
            None
        };

        let boundary_ok = idx == 0
            || !input[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');

        if let (true, Some(prefix_len)) = (boundary_ok, scheme_len) {
            let after_scheme = &slice[prefix_len..];
            let ws_len = after_scheme
                .find(|c: char| !c.is_ascii_whitespace())
                .unwrap_or(after_scheme.len());
            let token_part = &after_scheme[ws_len..];
            let token_len = token_part
                .find(|c: char| !is_token_char(c))
                .unwrap_or(token_part.len());
            if token_len > 0 {
                out.push_str("[redacted-auth]");
                idx += prefix_len + ws_len + token_len;
                continue;
            }
        }

        let ch = slice.chars().next().unwrap_or(' ');
        out.push(ch);
        idx += ch.len_utf8();
    }

    out
}

fn redact_secret_kv(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;

    while idx < input.len() {
        let slice = &input[idx..];
        let boundary_ok = idx == 0
            || !input[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');

        let matched_key = if boundary_ok {
            SECRET_KV_KEYS
                .iter()
                .copied()
                .find(|key| starts_with_ascii_ci(slice, key))
        } else {
            None
        };

        if let Some(key) = matched_key {
            let after_key = &slice[key.len()..];
            let ws1 = after_key
                .find(|c: char| !matches!(c, ' ' | '\t'))
                .unwrap_or(after_key.len());
            let after_ws1 = &after_key[ws1..];
            if let Some(sep) = after_ws1.chars().next().filter(|c| matches!(c, '=' | ':')) {
                let after_sep = &after_ws1[sep.len_utf8()..];
                let ws2 = after_sep
                    .find(|c: char| !matches!(c, ' ' | '\t'))
                    .unwrap_or(after_sep.len());
                let val_part = &after_sep[ws2..];
                let val_len = val_part
                    .find(|c: char| {
                        c.is_whitespace() || matches!(c, '&' | ';' | ',' | '}' | '"' | '\'' | ')')
                    })
                    .unwrap_or(val_part.len());
                if val_len > 0 {
                    out.push_str(&slice[..key.len()]);
                    out.push(sep);
                    out.push_str("[redacted]");
                    idx += key.len() + ws1 + sep.len_utf8() + ws2 + val_len;
                    continue;
                }
            }
        }

        let ch = slice.chars().next().unwrap_or(' ');
        out.push(ch);
        idx += ch.len_utf8();
    }

    out
}

fn redact_emails(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;

    while idx < input.len() {
        let slice = &input[idx..];
        if let Some(at_rel) = slice.find('@') {
            let at = idx + at_rel;
            let local_start = input[..at]
                .rfind(|c: char| {
                    !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-'))
                })
                .map(|p| p + input[p..].chars().next().map_or(1, char::len_utf8))
                .unwrap_or(0)
                .max(idx);
            let local = &input[local_start..at];

            let after_at = &input[at + 1..];
            let domain_len = after_at
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-')))
                .unwrap_or(after_at.len());
            let mut domain = &after_at[..domain_len];
            while domain.ends_with('.') {
                domain = &domain[..domain.len() - 1];
            }

            let valid_domain = domain.contains('.')
                && domain
                    .rsplit('.')
                    .next()
                    .is_some_and(|tld| tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic()));

            if !local.is_empty() && valid_domain {
                out.push_str(&input[idx..local_start]);
                out.push_str("[redacted-email]");
                idx = at + 1 + domain.len();
                continue;
            }

            out.push_str(&input[idx..=at]);
            idx = at + 1;
        } else {
            out.push_str(slice);
            break;
        }
    }

    out
}

fn starts_with_ascii_ci(haystack: &str, prefix: &str) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::Log;
    use sentry::protocol::{Frame, LogEntry, Stacktrace, User};
    use sentry::test::with_captured_events_options;
    use serde_json::json;

    fn synthetic_dsn_de() -> String {
        format!("https://{}@o12345.ingest.de.sentry.io/987654", "a".repeat(32))
    }

    fn synthetic_dsn_us() -> String {
        format!("https://{}@o12345.ingest.us.sentry.io/987654", "b".repeat(32))
    }

    fn synthetic_tg_token() -> String {
        format!("123456789:{}", "A".repeat(28))
    }

    fn synthetic_jwt() -> String {
        ["eyJhbGciOiJSUzI1NiJ9", "eyJ1c2VyIjoiRGFuaWVsZSJ9", "sig"].join(".")
    }

    #[test]
    fn it_parses_only_valid_https_sentry_dsns() {
        let key = "a".repeat(32);
        let invalid = [
            None,
            Some(""),
            Some("   "),
            Some("not-a-url"),
            Some("http://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa@o12345.ingest.sentry.io/123"),
            Some("https://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa@evil.example/123"),
            Some("https://short@o12345.ingest.sentry.io/123"),
            Some("https://zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz@o12345.ingest.sentry.io/123"),
            Some("https://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:secret@o12345.ingest.sentry.io/123"),
            Some("https://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa@o12345.ingest.sentry.io/123?foo=bar"),
        ];
        for case in invalid {
            assert!(
                parse_sentry_dsn(case).is_none(),
                "expected None for {case:?}"
            );
        }
        assert!(parse_sentry_dsn(Some(&format!("https://{key}@o12345.ingest.sentry.io/42"))).is_some());
        assert!(parse_sentry_dsn(Some(&synthetic_dsn_de())).is_some());
        assert!(parse_sentry_dsn(Some(&format!("  {}  ", synthetic_dsn_us()))).is_some());
    }

    #[test]
    fn it_defaults_environment_to_production() {
        assert_eq!(parse_environment(None), "production");
        assert_eq!(parse_environment(Some("")), "production");
        assert_eq!(parse_environment(Some("   ")), "production");
        assert_eq!(parse_environment(Some(" staging ")), "staging");
    }

    #[test]
    fn it_fails_open_when_dsn_missing_or_invalid() {
        let scrubber = Arc::new(Scrubber::default());
        assert!(init_sentry_from_values(None, None, Arc::clone(&scrubber)).is_none());
        assert!(init_sentry_from_values(Some(""), Some("production"), Arc::clone(&scrubber)).is_none());
        assert!(
            init_sentry_from_values(
                Some("http://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa@o1.ingest.sentry.io/1"),
                None,
                Arc::clone(&scrubber),
            )
            .is_none()
        );
        assert!(
            init_sentry_from_values(Some("https://evil.example/1"), None, scrubber).is_none()
        );
    }

    #[test]
    fn it_scrubs_telegram_tokens_chat_ids_auth_and_pii_from_events_and_breadcrumbs() {
        let tg_token = synthetic_tg_token();
        let chat_id = "-1009988776655";
        let bearer = "x".repeat(24);
        let jwt = synthetic_jwt();
        let email = ["alice", "example.com"].join("@");

        let scrubber = Scrubber::from_secrets([tg_token.as_str(), chat_id]);

        let mut raw_event = Event::new();
        raw_event.message = Some(format!(
            "Failed POST https://api.telegram.org/bot{tg_token}/sendMessage?chat_id={chat_id} \
             Bearer {bearer} {jwt} {email} telegram_bot_token={tg_token}"
        ));
        raw_event.user = Some(User {
            username: Some("Daniele".to_owned()),
            email: Some(email.clone()),
            ..Default::default()
        });
        raw_event.server_name = Some(Cow::Borrowed("tomacco.local"));
        raw_event.logentry = Some(LogEntry {
            message: format!("Telegram error for chat_id={chat_id}"),
            params: vec![json!(tg_token)],
        });
        raw_event.request = Some(Request {
            url: format!("https://api.telegram.org/bot{tg_token}/sendMessage?chat_id={chat_id}")
                .parse()
                .ok(),
            method: Some("POST".to_owned()),
            data: Some(format!("{{\"chat_id\":\"{chat_id}\"}}")),
            query_string: Some(format!("chat_id={chat_id}")),
            cookies: Some("session=secret".to_owned()),
            headers: [(
                "Authorization".to_owned(),
                format!("Bearer {bearer}"),
            )]
            .into_iter()
            .collect(),
            env: [("TELEGRAM_BOT_TOKEN".to_owned(), tg_token.clone())]
                .into_iter()
                .collect(),
        });
        raw_event.tags.insert("service".to_owned(), "hn500-rs".to_owned());
        raw_event
            .tags
            .insert("authorization".to_owned(), format!("Bearer {bearer}"));
        raw_event.extra.insert("status".to_owned(), json!(502));
        raw_event
            .extra
            .insert("chat_id".to_owned(), json!(chat_id));
        raw_event.extra.insert(
            "url".to_owned(),
            json!(format!(
                "https://api.telegram.org/bot{tg_token}/sendMessage?chat_id={chat_id}"
            )),
        );
        raw_event.breadcrumbs.values.push(Breadcrumb {
            category: Some("hn500_rs::broadcast".to_owned()),
            message: Some(format!(
                "Sending to https://api.telegram.org/bot{tg_token}/sendMessage?chat_id={chat_id}"
            )),
            data: [
                (
                    "url".to_owned(),
                    json!(format!(
                        "https://api.telegram.org/bot{tg_token}/sendMessage?chat_id={chat_id}"
                    )),
                ),
                ("headers".to_owned(), json!({"Authorization": format!("Bearer {bearer}")})),
                ("chat_id".to_owned(), json!(chat_id)),
                ("attempt".to_owned(), json!(2)),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        });
        let mut frame = Frame::default();
        frame
            .vars
            .insert("bot_token".to_owned(), Value::String(tg_token.clone()));
        raw_event.stacktrace = Some(Stacktrace {
            frames: vec![frame],
            ..Default::default()
        });

        let scrubbed = scrubber.scrub_event(raw_event);
        let serialized = serde_json::to_string(&scrubbed).unwrap();

        assert!(scrubbed.user.is_none());
        assert!(scrubbed.server_name.is_none());
        assert_eq!(scrubbed.tags.get("service").map(String::as_str), Some("hn500-rs"));
        assert!(!scrubbed.tags.contains_key("authorization"));
        assert_eq!(scrubbed.extra.get("status"), Some(&json!(502)));
        assert_eq!(scrubbed.extra.get("chat_id"), Some(&json!("[redacted]")));
        assert!(scrubbed.logentry.as_ref().unwrap().params.is_empty());
        assert!(scrubbed.stacktrace.as_ref().unwrap().frames[0].vars.is_empty());

        let req = scrubbed.request.as_ref().unwrap();
        assert_eq!(req.method.as_deref(), Some("POST"));
        assert!(req.headers.is_empty());
        assert!(req.cookies.is_none());
        assert!(req.data.is_none());
        assert!(req.query_string.is_none());
        assert!(req.env.is_empty());

        let crumb = &scrubbed.breadcrumbs.values[0];
        assert_eq!(crumb.data.get("attempt"), Some(&json!(2)));
        assert!(!crumb.data.contains_key("headers"));
        assert!(!crumb.data.contains_key("chat_id"));
        assert_eq!(
            crumb.data.get("url"),
            Some(&json!("https://api.telegram.org/bot[redacted]/sendMessage"))
        );

        for secret in [
            tg_token.as_str(),
            chat_id,
            bearer.as_str(),
            jwt.as_str(),
            email.as_str(),
            "Daniele",
            "tomacco.local",
            "session=secret",
        ] {
            assert!(
                !serialized.contains(secret),
                "unexpectedly leaked {secret:?} in {serialized}"
            );
        }
    }

    #[test]
    fn it_captures_scrubbed_events_through_real_sentry_options_and_logger() {
        let tg_token = synthetic_tg_token();
        let chat_id = "-1001122334455";
        let dsn = parse_sentry_dsn(Some(&synthetic_dsn_de())).unwrap();
        let scrubber = Arc::new(Scrubber::from_secrets([tg_token.as_str(), chat_id]));
        let options = build_client_options(dsn, Cow::Borrowed("production"), scrubber);
        assert!(!options.send_default_pii);
        assert!(options.server_name.is_none());

        let logger = SentryLogger::new().filter(sentry_log_filter);

        let events = with_captured_events_options(
            || {
                logger.log(
                    &log::Record::builder()
                        .level(log::Level::Warn)
                        .target("hn500_rs::client")
                        .args(format_args!(
                            "Retrying https://api.telegram.org/bot{tg_token}/sendMessage?chat_id={chat_id}"
                        ))
                        .build(),
                );

                logger.log(
                    &log::Record::builder()
                        .level(log::Level::Error)
                        .target("hn500_rs::broadcast")
                        .args(format_args!(
                            "Telegram failed bot_token={tg_token} chat_id={chat_id}"
                        ))
                        .build(),
                );
            },
            options,
        );

        assert_eq!(events.len(), 1);
        let serialized = serde_json::to_string(&events[0]).unwrap();
        assert!(events[0].user.is_none());
        assert!(events[0].server_name.is_none());
        assert!(!serialized.contains(&tg_token));
        assert!(!serialized.contains(chat_id));
        assert_eq!(events[0].breadcrumbs.values.len(), 1);
        assert!(events[0].breadcrumbs.values[0]
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("https://api.telegram.org/bot[redacted]/sendMessage"));
    }

    #[test]
    fn it_filters_log_levels_and_third_party_targets_for_sentry() {
        let err_meta = log::Metadata::builder()
            .level(log::Level::Error)
            .target("reqwest::connect")
            .build();
        let warn_meta = log::Metadata::builder()
            .level(log::Level::Warn)
            .target("reqwest::connect")
            .build();
        let app_info_meta = log::Metadata::builder()
            .level(log::Level::Info)
            .target("hn500_rs::client")
            .build();
        let dep_info_meta = log::Metadata::builder()
            .level(log::Level::Info)
            .target("reqwest::connect")
            .build();
        let debug_meta = log::Metadata::builder()
            .level(log::Level::Debug)
            .target("hn500_rs::models")
            .build();

        assert_eq!(sentry_log_filter(&err_meta), LogFilter::Event);
        assert_eq!(sentry_log_filter(&warn_meta), LogFilter::Breadcrumb);
        assert_eq!(sentry_log_filter(&app_info_meta), LogFilter::Breadcrumb);
        assert_eq!(sentry_log_filter(&dep_info_meta), LogFilter::Ignore);
        assert_eq!(sentry_log_filter(&debug_meta), LogFilter::Ignore);
    }

    #[test]
    fn it_scrubs_patterns_even_without_seeded_env_secrets() {
        let tg_token = synthetic_tg_token();
        let scrubber = Scrubber::default();
        let raw = format!(
            "POST https://api.telegram.org/bot{tg_token}/sendMessage?chat_id=999 \
             standalone {tg_token} Bearer secret123 token=xyz"
        );
        let scrubbed = scrubber.scrub_text(&raw);
        assert!(scrubbed.contains("https://api.telegram.org/bot[redacted]/sendMessage"));
        assert!(!scrubbed.contains(&tg_token));
        assert!(!scrubbed.contains("999"));
        assert!(!scrubbed.contains("secret123"));
        assert!(!scrubbed.contains("xyz"));
    }
}
