#!/usr/bin/env bash
set -euo pipefail
export HUB_IMAGE=${1:?pass the native image}
export HUB_PUBLIC_URL=https://hub.example.test SMTP_HOST=smtp.example.test SMTP_FROM=hub@example.test
tmp=$(mktemp -d)
home=(docker compose -p test-home -f compose.yaml)
cloud=(docker compose -p test-cloud -f compose.cloud.yaml)
cleanup() {
  "${home[@]}" down -v
  "${cloud[@]}" down -v
  sudo chown -R "$(id -u):$(id -g)" "$tmp"
  rm -rf "$tmp"
}
trap cleanup EXIT
test "$(docker image inspect "$HUB_IMAGE" -f '{{.Config.User}}')" = 10001:10001
start() {
  "${home[@]}" up --wait --wait-timeout 60 --pull never --force-recreate
}
cli() { "${home[@]}" exec -T hub /ondaero-hub "$@"; }
info() { curl -kfsS --max-time 5 https://127.0.0.1:47801/v1/info | jq -er '.fingerprint | select(length == 64)'; }
start
pin=$(info)
cli user add PersistenceTest >/dev/null
id=$("${home[@]}" ps -q hub)
docker stop -t 10 "$id"
test "$(docker inspect -f '{{.State.ExitCode}}' "$id")" = 0
"${home[@]}" up --wait --wait-timeout 60 --pull never
test "$pin" = "$(info)"
start
test "$pin" = "$(info)"
cli users | grep -q PersistenceTest
"${home[@]}" stop
docker cp "$("${home[@]}" ps -aq hub):/data/sync.db" "$tmp/check.db"
python3 - "$tmp/check.db" <<'PY'
import sqlite3, sys
with sqlite3.connect(sys.argv[1]) as db:
    assert db.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
    assert db.execute("SELECT count(*) FROM sqlite_master").fetchone()[0] > 0
PY

# Run migrations on a disposable copy of a pre-roles database.
cp tests/fixtures/sync-old.db "$tmp/sync.db"
sudo chown -R 10001:10001 "$tmp"
docker run --rm -v "$tmp:/data" "$HUB_IMAGE" devices | jq -e '.devices | length > 0' >/dev/null
"${cloud[@]}" up --wait --wait-timeout 60 --pull never
test "$(curl -fsS http://127.0.0.1:8080/healthz)" = ok
curl -fsS http://127.0.0.1:8080/v1/info | jq -e '.cloud and (.setup == false)'
