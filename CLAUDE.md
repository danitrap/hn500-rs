# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

This is a Rust application that fetches the newest Hacker News stories with >=500 points via the official Algolia API and sends new stories to a Telegram chat. The application runs continuously, checking for new stories every 10 minutes while maintaining a deduplication system to track previously seen items.

## Development Commands

### Common Development Tasks
- `make run` - Run the application with dotenv support
- `make watch` - Run with hot reload using cargo-watch
- `make build` - Build release version
- `make lint` - Run Rust code linting
- `make test` - Run tests with hot reload
- `make test-ci` - Run tests once (CI mode)
- `make gemini-test` - Run comprehensive tests including Docker build
- `make test-docker` - Test Docker build specifically
- `make clean` - Clean build artifacts

### Configuration
The application requires environment variables:
- `TELEGRAM_BOT_TOKEN` - Telegram bot token
- `TELEGRAM_CHAT_ID` - Target chat ID

For development, use the `dotenv` feature: `cargo run --features=dotenv`

## Architecture

### Core Components
- **main.rs**: Entry point with 10-minute interval loop and error handling
- **client.rs**: Queries `https://hn.algolia.com/api/v1/search_by_date` (`points>=500`, `tags=(story,poll)`) with explicit timeouts, HTTP status checks, and bounded exponential retries
- **broadcast.rs**: Sends messages to Telegram API with safe error logging (without exposing the bot token)
- **config.rs**: Environment variable configuration with optional dotenv support
- **models.rs**: Core data structures and deduplication logic
- **conversions.rs**: `AlgoliaHit` to internal `HnItem` conversion trait
- **utils.rs**: HTML stripping utility

### Key Design Patterns
- **Deduplication System**: `HackerNews` struct maintains a `HashSet` for O(1) lookups and `VecDeque` for chronological history (max 100 items)
- **Error Handling**: Custom `ApplicationError` enum preserving underlying HTTP/network/parsing failure details
- **Async Architecture**: Uses `tokio` runtime with a configured `reqwest::Client` (timeouts + user-agent) reused across polls
- **Trait-based Conversions**: `ConvertibleToHnItem` trait for converting API hits into `HnItem`

### Data Flow
1. Fetch matching stories from the Hacker News Algolia API with timeouts and retries
2. Parse JSON response into `AlgoliaResponse`
3. Convert `AlgoliaHit` items to `HnItem` via trait
4. Check for new items using deduplication system
5. Send new items to Telegram (skips first run)

## Testing

The codebase includes comprehensive unit tests in each module. Tests cover:
- HTML stripping functionality
- Algolia JSON parsing, HTTP retry classification, and backoff timing
- `AlgoliaHit` to `HnItem` conversion and missing-field handling
- Deduplication logic and history management

Run `make gemini-test` for the full test suite including Docker build validation.

## Code Style

- Uses `#![deny(clippy::all)]` for strict linting
- Follows Rust 2021 edition conventions
- Comprehensive documentation with module-level comments
- Error types are descriptive and context-specific
