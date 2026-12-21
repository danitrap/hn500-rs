#!/usr/bin/env bash
set -euo pipefail

IMAGE_TAG="hn500-rs-ci-test:$$"
ARCHIVE_PATHS=(Dockerfile Cargo.lock Cargo.toml src)

cleanup() {
  docker image rm -f "$IMAGE_TAG" >/dev/null 2>&1 || true
}
trap cleanup EXIT

echo "Building Docker image from production archive paths (${ARCHIVE_PATHS[*]})..."

if git rev-parse --is-inside-work-tree >/dev/null 2>&1 \
  && [ -z "$(git status --porcelain -- "${ARCHIVE_PATHS[@]}")" ]; then
  git archive HEAD "${ARCHIVE_PATHS[@]}" | docker build -t "$IMAGE_TAG" -
elif tar --version 2>/dev/null | grep -qi "GNU tar"; then
  tar --mtime='2020-01-01 00:00:00Z' -cf - "${ARCHIVE_PATHS[@]}" | docker build -t "$IMAGE_TAG" -
else
  tar -cf - "${ARCHIVE_PATHS[@]}" | docker build -t "$IMAGE_TAG" -
fi

echo "Inspecting packaged binary..."
docker run --rm --network=none --read-only --entrypoint ls "$IMAGE_TAG" -lh /home/appuser/hn500-rs

echo "Smoke-testing packaged binary without env vars..."
set +e
output="$(docker run --rm --network=none --read-only "$IMAGE_TAG" 2>&1)"
status=$?
set -e

echo "$output"

if [ "$status" -ne 0 ]; then
  echo "Unexpected non-zero exit code during missing-config smoke test: $status" >&2
  exit 1
fi

if printf '%s\n' "$output" | grep -Fq "Hello, world!"; then
  echo "Packaged binary is the cargo dummy placeholder instead of hn500-rs." >&2
  exit 1
fi

if ! printf '%s\n' "$output" | grep -Fq "Error loading config:"; then
  echo "Packaged binary did not produce expected hn500-rs startup error." >&2
  exit 1
fi

echo "Docker image built and verified successfully."
