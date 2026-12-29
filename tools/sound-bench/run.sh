#!/bin/sh
set -eu
cd "$(dirname "$0")"
export DOCKER_CONFIG="$PWD/../../target/docker"
export DOCKER_HOST
DOCKER_HOST=$(sed -n 's/^DOCKER_HOST = { value = "\([^"]*\)".*/\1/p' "$HOME/.cargo/config.toml")
unset DOCKER_CONTEXT
test -n "$DOCKER_HOST" && docker info --format '{{json .SecurityOptions}}' | grep -q 'name=rootless' || {
    echo 'Expected the rootless Docker daemon from Cargo' >&2
    exit 1
}
for base in debian:12 ubuntu:24.04 ubuntu:26.04; do
    image="sound-bench-$base"
    echo "$base"
    docker build -q --build-arg BASE="$base" -t "$image" -f Dockerfile ../.. >/dev/null
    docker run --rm --network none --tmpfs /run "$image"
done
