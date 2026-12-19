#!/bin/bash
# Runs once, when the database is made. Four roles besides the superuser, which nothing uses day to day:
#   ondaero_migrate  owns the tables and changes them (ondaero-hub migrate, import-sqlite)
#   ondaero_app      the running hub: reads and writes rows, cannot change tables
#   ondaero_backup   reads everything (pg_dump)
#   ondaero_monitor  sees statistics, no rows
# In a shell of its own: without the executable bit PostgreSQL's image reads this file into its own.
(
set -euo pipefail
password() { tr -d '\r\n' < "/run/secrets/$1_password"; }
psql -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB" \
	-v db="$POSTGRES_DB" -v migrate="$(password migrate)" -v app="$(password app)" \
	-v backup="$(password backup)" -v monitor="$(password monitor)" <<'SQL'
CREATE ROLE ondaero_migrate LOGIN PASSWORD :'migrate' CONNECTION LIMIT 5;
CREATE ROLE ondaero_app LOGIN PASSWORD :'app' CONNECTION LIMIT 50;
CREATE ROLE ondaero_backup LOGIN PASSWORD :'backup' CONNECTION LIMIT 3;
CREATE ROLE ondaero_monitor LOGIN PASSWORD :'monitor' CONNECTION LIMIT 5;
GRANT pg_read_all_data TO ondaero_backup;
GRANT pg_monitor TO ondaero_monitor;
REVOKE ALL ON DATABASE :"db" FROM PUBLIC;
GRANT CONNECT ON DATABASE :"db" TO ondaero_migrate, ondaero_app, ondaero_backup, ondaero_monitor;
REVOKE ALL ON SCHEMA public FROM PUBLIC;
GRANT USAGE, CREATE ON SCHEMA public TO ondaero_migrate;
GRANT USAGE ON SCHEMA public TO ondaero_app, ondaero_backup;
ALTER DEFAULT PRIVILEGES FOR ROLE ondaero_migrate IN SCHEMA public
	GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO ondaero_app;
ALTER DEFAULT PRIVILEGES FOR ROLE ondaero_migrate IN SCHEMA public
	GRANT USAGE, SELECT, UPDATE ON SEQUENCES TO ondaero_app;
SQL
)
