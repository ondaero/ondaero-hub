# From SQLite to PostgreSQL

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

## Moving production: the plan

Nothing here has been done. Each step that changes production waits for the owner.

| # | Step | If it goes wrong |
|---|---|---|
| 1 | Bring in what production runs and this version lacks: 448cfa1 (a device that signs in again is the same one). CI green | nothing has changed |
| 2 | Staging from a copy of production's database: import, then every client signs in with its existing token | delete staging |
| 3 | Update production **still on SQLite**: set `ONDAERO_HUB_DATABASE_BACKEND=sqlite` first, or the new version does not start. The schema goes from 16 to 17 | put back the volume's copy made before |
| 4 | Watch it for a few days: errors, memory, mail | as 3 |
| 5 | Add PostgreSQL beside it, with backups running and one restored | remove it |
| 6 | `import-sqlite --dry-run` on a copy; note the time it takes | nothing has changed |
| 7 | Announce a short break. Stop the hub, copy the volume | start the hub |
| 8 | `import-sqlite`; keep its report | start the hub on SQLite, nothing was written elsewhere |
| 9 | Start with `postgres`; check `/healthz`, a sign-in, one task from a phone to a computer, a file, a reminder, MCP | `export-sqlite`, start on SQLite |
| 10 | Watch for a week with the dashboard; keep `sync.db` and its copy at least 30 days | `export-sqlite`, start on SQLite |

Without step 1 an update would take that feature away from production, and `import-sqlite` would refuse its file: it has
a column, `devices.install`, that this version's PostgreSQL schema does not.

In step 7 no second copy of the hub may run on the SQLite file. On the hosting platform production uses, `restart`,
`healthcheck`, `ports` and `${…}` are not allowed in a Compose file: there PostgreSQL is one more service without
published ports, its password and the address are the site's secrets, and the address ends in `?sslmode=disable` only
because both are on one private network.
