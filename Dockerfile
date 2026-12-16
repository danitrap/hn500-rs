FROM rust:1.100.1-bookworm AS build

# create a new empty shell project
RUN USER=root cargo new --bin hn500-rs
WORKDIR /hn500-rs

# copy over your manifests
COPY ./Cargo.lock ./Cargo.lock
COPY ./Cargo.toml ./Cargo.toml

# this build step will cache your dependencies
RUN cargo build --release --locked
RUN rm src/*.rs

# copy your source tree
COPY ./src ./src

# build for release
RUN rm -f ./target/release/deps/hn500* ./target/release/hn500-rs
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
