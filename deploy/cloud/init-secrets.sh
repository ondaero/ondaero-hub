#!/bin/bash
# Makes ./secrets with a password for each role. Run again it only adds what is missing: it never changes one.
set -euo pipefail
cd "$(dirname "$0")"
umask 077
mkdir -p secrets
# The folder keeps others on this server out; the files are readable so that the hub, which is not root in its
# container, can read what is mounted into it.
make() { [ -s "secrets/$1" ] || { printf %s "$2" > "secrets/$1"; chmod 444 "secrets/$1"; echo "made secrets/$1"; }; }
random() { od -An -tx1 -N24 /dev/urandom | tr -d ' \n'; }
for role in postgres migrate app backup monitor grafana; do make "${role}_password" "$(random)"; done
make admin_token "$(random)"
# No TLS inside the Compose network: it has no way out, and nothing else is on it. To a PostgreSQL elsewhere leave
# `sslmode` out: the hub then insists on TLS and a certificate it can check.
make app_url "postgres://ondaero_app:$(cat secrets/app_password)@postgres:5432/ondaero?sslmode=disable"
make migrate_url "postgres://ondaero_migrate:$(cat secrets/migrate_password)@postgres:5432/ondaero?sslmode=disable"
if [ ! -s secrets/smtp_password ]; then
	if [ -n "${SMTP_PASSWORD:-}" ]; then make smtp_password "$SMTP_PASSWORD"
	else echo "Put the mail account's password into secrets/smtp_password (chmod 444)." >&2; fi
fi
