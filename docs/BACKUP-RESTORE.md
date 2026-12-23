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

Copy the **whole data folder** with the hub stopped. For Docker the commands are in
[docker.md](docker.md#offline-backup-update-and-restore). What is in it:

| | |
|---|---|
| `sync.db`, with `sync.db-wal` and `sync.db-shm` | the database; the newest changes may be only in `-wal` |
| `tls/` | the hub's certificate and key. Devices are pinned to it: without it each has to join again |
| `secrets.key` | encrypts the calendars' passwords in the database (`main` only, not in 0.10.1). Without it people connect their calendars again |
| `attachments`, `files`, `transfers` | files on tasks, between a person's devices, and between people |
| `app` | the Android app's builds, if you put any there |

The database alone can be copied while the hub runs, but this is not a full backup:

```sh
sqlite3 sync.db ".backup '/backup/sync.db'"
```

The copy holds everything people wrote, and the hub's keys: encrypt it and keep one on another machine.

**Going back** to an earlier version takes that version *and* the copy made before the update. 0.10.1 does not refuse a
database that a newer hub has changed: it starts on it, without knowing what was added. Do not run it on such a file.
