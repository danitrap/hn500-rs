FROM rust:1.100.1-bookworm AS build

WORKDIR /hn500-rs

COPY ./Cargo.lock ./Cargo.lock
COPY ./Cargo.toml ./Cargo.toml
COPY ./src ./src

RUN cargo build --release --locked

# our final base
FROM debian:bookworm-slim AS run

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libssl3 && rm -rf /var/lib/apt/lists/*

# create a non-root user
RUN useradd -m appuser
WORKDIR /home/appuser

# copy the build artifact from the build stage
COPY --from=build /hn500-rs/target/release/hn500-rs .
RUN chown appuser:appuser ./hn500-rs

# switch to non-root user
USER appuser

# set the startup command to run your binary
CMD ["./hn500-rs"]
