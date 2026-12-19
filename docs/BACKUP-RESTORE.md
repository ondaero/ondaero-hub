# Backups

## Cloud

The `backup` service makes one every 6 hours and keeps 14 days, each in a folder of its own:
`database.dump` (`pg_dump`, custom format), `files.tar`, `SHA256SUMS`. It is read back before it gets its name, and only
then is `ondaero_backup_timestamp_seconds` moved; `BackupOld` fires after 13 hours.

**They are on the same server.** Copy `./backups` elsewhere, encrypted: they hold everything people wrote. For example
`restic -r … backup ./backups`.

At most 6 hours are lost. For less, archive PostgreSQL's WAL (pgBackRest or a managed PostgreSQL): not set up here.

```sh
docker compose exec backup bash /backup.sh once    # now
bash restore.sh backups/20261219T060000Z --check   # restore beside, count, drop: nothing changes
bash restore.sh backups/20261219T060000Z           # put it back
```

A restore goes into a new database first; then the names are changed. The one that was in use stays as
`ondaero_before_<time>` until you drop it. Files are only added. Try `--check` once a month: a backup nobody restored is a
hope.

Secrets are not in a backup. Keep `deploy/cloud/secrets` and `.env` in a password manager.

## Self-hosted

`sync.db` alone is not enough while the hub runs: the newest changes are in `sync.db-wal`.

```sh
sqlite3 sync.db ".backup '/backup/sync.db'"        # while it runs
```

Or stop the hub and copy the whole data folder. Files are in `attachments`, `files` and `transfers` beside it.
