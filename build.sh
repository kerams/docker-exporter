#!/bin/sh
set -e

GIT_REPO=$(basename "$(git rev-parse --show-toplevel)")
GIT_COMMIT=$(git rev-parse HEAD)
BUILD_TIME=$(date -u +"%Y-%m-%dT%H-%M-%SZ")
IMAGE_NAME="keramss/$GIT_REPO:$BUILD_TIME"
IMAGE_NAME_LATEST="keramss/$GIT_REPO:latest"
BUILDER=docker-exporter

cargo b -r --target x86_64-unknown-linux-musl
cargo b -r --target aarch64-unknown-linux-musl

docker buildx inspect "$BUILDER" >/dev/null 2>&1 || docker buildx create --name "$BUILDER" --driver docker-container

docker buildx build --builder "$BUILDER" \
    --platform linux/amd64,linux/arm64 \
    --label GIT_COMMIT="$GIT_COMMIT" \
    -t "$IMAGE_NAME" -t "$IMAGE_NAME_LATEST" \
    --push .