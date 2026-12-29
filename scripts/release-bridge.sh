#!/usr/bin/env bash
# Build the bridge image (bridge binary + setup website) and push it to Docker
# Hub, tagged with the version in bridge/Cargo.toml (and :latest). The server
# then only pulls it.
#
#   scripts/release-bridge.sh            build + push maxthemerman/bc-bridge:<version>
#   REPO=someone/bc-bridge scripts/release-bridge.sh
#
# Bump `version` in bridge/Cargo.toml for each release (a pushed tag should
# never change), then update the default BRIDGE_IMAGE in docker-compose.yml
# (or BRIDGE_IMAGE in the server's .env) and on the server:
#   docker compose pull bridge && docker compose up -d bridge
set -euo pipefail
cd "$(dirname "$0")/.."

REPO=${REPO:-maxthemerman/bc-bridge}
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' bridge/Cargo.toml | head -1)
[[ -n $VERSION ]] || { echo "no version in bridge/Cargo.toml" >&2; exit 1; }

if docker manifest inspect "$REPO:$VERSION" >/dev/null 2>&1; then
  echo "$REPO:$VERSION already exists on Docker Hub; bump the version in bridge/Cargo.toml" >&2
  exit 1
fi
# The image holds the bridge binary and the setup website (setup_ui/, built by
# dx inside the Dockerfile), so both must match the commit.
if [[ -n $(git status --porcelain -- bridge/ setup_ui/ .dockerignore) ]]; then
  echo "bridge/ or setup_ui/ has uncommitted (or untracked) changes; commit first so the image matches a commit" >&2
  exit 1
fi

# Build context = repo root (see .dockerignore), Dockerfile in bridge/.
docker build --platform linux/amd64 -f bridge/Dockerfile -t "$REPO:$VERSION" -t "$REPO:latest" .
docker push "$REPO:$VERSION"
docker push "$REPO:latest"
echo "pushed $REPO:$VERSION ($(git rev-parse --short HEAD))"
