#!/bin/bash
# Backups of the hub's database and files, in the `backup` service: `once`, or `loop` every BACKUP_EVERY seconds.
# Each is a folder of its own that gets its final name only when it is whole and was read back.
set -euo pipefail
umask 077
export PGHOST=${PGHOST:-postgres} PGUSER=${PGUSER:-ondaero_backup} PGDATABASE=${PGDATABASE:-ondaero}

once() {
	PGPASSWORD=$(tr -d '\r\n' < /run/secrets/backup_password)
	export PGPASSWORD
	local name part
	name=$(date -u +%Y%m%dT%H%M%SZ)
	part=/backups/.part-$name
	rm -rf /backups/.part-*
	mkdir "$part"
	pg_dump --format=custom --no-owner --file="$part/database.dump"
	# The database first: a file that a row in it names was there before the row.
	if [ -d /files ]; then
		# A file removed meanwhile is no failure (1); anything else is.
		tar -C /files -cf "$part/files.tar" . || [ $? -eq 1 ]
		tar -tf "$part/files.tar" > /dev/null
	fi
	# Reads every block back and checks it can be turned into SQL.
	pg_restore --file=/dev/null "$part/database.dump"
	(cd "$part" && sha256sum -- * > SHA256SUMS)
	mv "$part" "/backups/$name"
	touch /stamp/last-good && chmod 644 /stamp/last-good
	find /backups -mindepth 1 -maxdepth 1 -type d -name '2*Z' -mtime "+${BACKUP_KEEP_DAYS:-14}" -exec rm -rf {} +
	echo "backup $name: $(du -sh "/backups/$name" | cut -f1)"
}

case "${1:-once}" in
once) once ;;
loop)
	trap 'exit 0' TERM INT
	while true; do
		# In a shell of its own: `set -e` does nothing inside a function that is tested.
		/bin/bash "$0" once || echo "BACKUP FAILED" >&2
		sleep "${BACKUP_EVERY:-21600}" & wait $!
	done
	;;
*) echo "usage: backup.sh once|loop" >&2; exit 2 ;;
esac
