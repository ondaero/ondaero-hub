# From SQLite to PostgreSQL

> This needs `main`: `import-sqlite` and `export-sqlite` are not in a release yet (the latest is 0.10.1).

People and devices notice nothing: ids, token hashes and the order of everything stay, so nobody signs in or joins
again. The SQLite file is only read and is never deleted.

## What `import-sqlite` does

1. Takes the lease of the PostgreSQL database, so no hub works on it meanwhile.
2. Copies the file with SQLite's own backup, what is still in `-wal` included, to `<file>.before-postgres-<ms>` beside
   it. Refuses if a hub is still writing to the file.
3. Checks the schema version and every foreign key, and brings a second copy up to this version.
4. Puts all tables into the empty database in **one** transaction, reads them back, and compares the number of rows and
   a SHA-256 of each table.
5. Commits only if all are the same.

Cut off at any point, it leaves nothing behind: run it again. Run after it finished, it says `"already": true`. It
refuses a database that has anything in it, or that a hub has worked on since.

## Doing it

```sh
export ONDAERO_HUB_MODE=cloud ONDAERO_HUB_DATABASE_BACKEND=postgres   # and the rest of the hub's settings
ondaero-hub migrate                               # the empty schema
ondaero-hub import-sqlite /data/sync.db --dry-run # everything, then taken back
# stop the hub
ondaero-hub import-sqlite /data/sync.db
# start the hub with DATABASE_BACKEND=postgres
```

It needs free room beside the file for two more copies. Files (`attachments`, `files`, `transfers`) stay where they are:
only the database moves. To move them to a bucket: `ondaero-hub files move`, with the hub stopped.

## The way back

```sh
# stop the hub
ondaero-hub export-sqlite /data/back.db           # compared table by table too; an existing file is not touched
# start the same version with ONDAERO_HUB_DATABASE_BACKEND=sqlite, ONDAERO_HUB_DB=/data/back.db
```

What was written to PostgreSQL since the move is in it. Do not go back to the old `sync.db`: it is from before.

### To a version before schema 19

It starts on the newer schema, but knows nothing of what limits an API token to some spaces (`integration_grants`,
`space_policy`, `person_space_policy`): **such a token would see everything its person sees.** Put back the copy made
before the update, or, to keep what was written since, stop the hub and revoke those tokens first:

```sql
UPDATE api_tokens SET revoked_ms = CAST(strftime('%s','now') AS INTEGER) * 1000
WHERE revoked_ms IS NULL AND (
  id IN (SELECT id FROM integrations WHERE all_spaces = 0)
  OR id IN (SELECT integration_id FROM integration_grants)
  OR user_id IN (SELECT user_id FROM person_space_policy)
  OR EXISTS (SELECT 1 FROM space_policy));
```

## Moving production: the plan

Steps 1 and 3 were done on 2026-12-19, the import on a copy too (step 6). Each step that changes production waits for the owner.

| # | Step | If it goes wrong |
|---|---|---|
| 1 | This version has all that production runs (448cfa1 on 2026-12-19): look again on the day. CI green | nothing has changed |
| 2 | Staging from a copy of production's database: import, then every client signs in with its existing token | delete staging |
| 3 | Update production **still on SQLite**: set `ONDAERO_HUB_DATABASE_BACKEND=sqlite` first, or the new version does not start. The schema goes from 16 to 19 | put back the volume's copy made before |
| 4 | Watch it for a few days: errors, memory, mail | as 3 |
| 5 | Add PostgreSQL beside it, with backups running and one restored | remove it |
| 6 | `import-sqlite --dry-run` on a copy; note the time it takes | nothing has changed |
| 7 | Announce a short break. Stop the hub, copy the volume | start the hub |
| 8 | `import-sqlite`; keep its report | start the hub on SQLite, nothing was written elsewhere |
| 9 | Start with `postgres`; check `/healthz`, a sign-in, one task from a phone to a computer, a file, a reminder, MCP | `export-sqlite`, start on SQLite |
| 10 | Watch for a week with the dashboard; keep `sync.db` and its copy at least 30 days | `export-sqlite`, start on SQLite |

In step 7 no second copy of the hub may run on the SQLite file. On the hosting platform production uses, `restart`,
`healthcheck`, `ports` and `${…}` are not allowed in a Compose file: there PostgreSQL is one more service without
published ports, its password and the address are the site's secrets, and the address ends in `?sslmode=disable` only
because both are on one private network.
