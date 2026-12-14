#!/usr/bin/env bash
# Back up the bridge stack: homeserver DB, mautrix bridge DBs + configs, our
# bridge's DB, and .env (secrets). Stops the stack for a few seconds so every
# database is copied in a consistent state, then starts it again.
#
#   scripts/backup.sh [dest_dir]      default: ./backups, keeps the newest 14
#
# Back up the Bens Chat Postgres DB at the same time: data/bridge maps rooms
# to Bens Chat chat ids, so the two must be restored together.
#
# Restore: docker compose down; tar -xzf <file> -C <repo dir>; docker compose up -d
set -euo pipefail

cd "$(dirname "$0")/.."
DEST=${1:-backups}
KEEP=${KEEP:-14}
mkdir -p "$DEST"
FILE="$DEST/bc-bridge-$(date -u +%Y%m%dT%H%M%SZ).tar.gz"

restart() { docker compose start >/dev/null; }
docker compose stop >/dev/null
trap restart EXIT
# data/tuwunel and the mautrix DBs are owned by container users; read them as root
# (it holds .env, so it ends up owned by you and readable only by you)
docker run --rm -v "$PWD:/src:ro" -v "$(realpath "$DEST"):/dest" alpine sh -c \
  "umask 077 && tar -czf '/dest/$(basename "$FILE")' -C /src data config .env \
   && chown $(id -u):$(id -g) '/dest/$(basename "$FILE")'"
restart
trap - EXIT

ls -1t "$DEST"/bc-bridge-*.tar.gz | tail -n +$((KEEP + 1)) | xargs -r rm --
echo "backup: $FILE ($(du -h "$FILE" | cut -f1))"
