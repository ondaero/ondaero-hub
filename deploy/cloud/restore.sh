#!/bin/bash
# Puts a backup back: ./restore.sh backups/20260101T000000Z [--check]
# Restores into a new database beside the one in use and shows how many rows it has; only then, without --check, the
# two change names. The database that was in use stays, as ondaero_before_<time>, until you drop it.
set -euo pipefail
cd "$(dirname "$0")"
backup=${1:?usage: ./restore.sh BACKUP_FOLDER [--check]}
check=${2:-}
[ -f "$backup/database.dump" ] || { echo "no database.dump in $backup" >&2; exit 1; }
(cd "$backup" && sha256sum -c --quiet SHA256SUMS)
sql() { docker compose exec -T postgres psql -v ON_ERROR_STOP=1 -U postgres -At -d "${2:-postgres}" -c "$1"; }
at=$(date -u +%Y%m%d%H%M%S)
new=ondaero_restored_$at

sql "CREATE DATABASE $new TEMPLATE template0"
# The schema's and the roles' rights come from the backup itself.
docker compose exec -T postgres pg_restore -U postgres -d "$new" --no-owner --role=postgres --exit-on-error < "$backup/database.dump"
sql "DO \$\$ DECLARE t record; BEGIN
  FOR t IN SELECT c.oid::regclass AS name, c.relkind FROM pg_class c WHERE c.relnamespace = 'public'::regnamespace
    AND c.relkind IN ('r', 'p', 'v') LOOP
    EXECUTE format('ALTER %s %s OWNER TO ondaero_migrate', CASE t.relkind WHEN 'v' THEN 'VIEW' ELSE 'TABLE' END, t.name);
  END LOOP;
  FOR t IN SELECT p.oid::regprocedure AS name FROM pg_proc p WHERE p.pronamespace = 'public'::regnamespace LOOP
    EXECUTE format('ALTER FUNCTION %s OWNER TO ondaero_migrate', t.name);
  END LOOP; END \$\$;
  GRANT USAGE, CREATE ON SCHEMA public TO ondaero_migrate; GRANT USAGE ON SCHEMA public TO ondaero_app, ondaero_backup;
  REVOKE ALL ON SCHEMA public FROM PUBLIC;
  GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO ondaero_app;
  GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA public TO ondaero_app;
  ALTER DEFAULT PRIVILEGES FOR ROLE ondaero_migrate IN SCHEMA public GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO ondaero_app;
  ALTER DEFAULT PRIVILEGES FOR ROLE ondaero_migrate IN SCHEMA public GRANT USAGE, SELECT, UPDATE ON SEQUENCES TO ondaero_app;
  REVOKE ALL ON DATABASE $new FROM PUBLIC;
  GRANT CONNECT ON DATABASE $new TO ondaero_migrate, ondaero_app, ondaero_backup, ondaero_monitor" "$new"
echo "restored: $(sql "SELECT (SELECT count(*) FROM users) || ' people, ' || (SELECT count(*) FROM devices) || ' devices, ' || (SELECT count(*) FROM tasks) || ' tasks'" "$new")"
echo "in use:   $(sql "SELECT (SELECT count(*) FROM users) || ' people, ' || (SELECT count(*) FROM devices) || ' devices, ' || (SELECT count(*) FROM tasks) || ' tasks'" ondaero || echo unreadable)"
if [ "$check" = --check ]; then
	sql "DROP DATABASE $new"
	echo "the backup is good; nothing was changed"
	exit 0
fi
docker compose stop hub backup
sql "ALTER DATABASE ondaero RENAME TO ondaero_before_$at"
sql "ALTER DATABASE $new RENAME TO ondaero"
if [ -f "$backup/files.tar" ]; then
	# Adds what is missing and removes nothing.
	docker compose run --rm -T files --skip-old-files -xpf - < "$backup/files.tar"
fi
docker compose up -d hub backup
echo "done. The database that was in use is ondaero_before_$at; drop it when you are sure."
