# Architecture

One program, two ways to run it. Both have the same REST, MCP and WebSocket code; only the database, where files are
kept and who is let in differ.

| | Self-hosted | Cloud |
|---|---|---|
| `ONDAERO_HUB_MODE` | `selfhost` (default) | `cloud` |
| Database | SQLite, one file | PostgreSQL 17 |
| Files | the data folder | the data folder or an S3-compatible bucket |
| Needs | nothing else | mail, an HTTPS proxy |
| Devices | TLS of the hub's own, pinned; found on the local network | through the proxy |

A cloud hub never picks a database by itself. Without `ONDAERO_HUB_DATABASE_BACKEND` or `ONDAERO_HUB_DATABASE_URL` it
does not start, and with PostgreSQL away it answers 503 until it is back. It never opens a SQLite file instead.

## Parts

| File | What |
|---|---|
| `config.rs` | settings from the environment, checked before anything starts |
| `db.rs` | one interface over SQLite and PostgreSQL: pool, connection, transaction, values, errors |
| `store.rs`, `schema_postgres.sql` | both schemas, migrations, devices, values |
| `tasks.rs`, `transfers.rs`, `api/` | the rules: who may do what, written once |
| `hub.rs`, `live.rs` | who is connected, queues, turns, what is told to whom |
| `http/` | REST, the device socket, files |
| `storage.rs`, `storage/s3.rs` | files: the data folder or a bucket |
| `lease.rs` | one working hub per PostgreSQL database |
| `import.rs` | SQLite to PostgreSQL and back, compared |
| `metrics.rs`, `monitor.rs` | `/metrics`, `/livez`, `/readyz` |

## Why SQLx

The hub used `rusqlite`: synchronous, one connection behind one mutex, called from Tokio's threads. SQLx has both
databases, is asynchronous, has a pool, and gives SQLite a thread of its own. An ORM would have meant writing some 250
queries again, with the access rules in them. Two drivers (`rusqlite` and `tokio-postgres`) would have meant two copies
of each query. Queries stay plain SQL both databases understand; `db.rs` turns `?` into `$1`. The few that differ ask
`db.postgres()`. SQLx's compile-time checks are not used: they check against one database.

## A change, from a device to the others

1. The socket task takes a message (at most 256 KiB, 2000 at once, then 50 a second).
2. It takes a database connection, then the *turn* of what is changed (a task, a person's shared state): others who
   change the same wait, nobody else does.
3. One short transaction: access is checked in it, the row is locked (`FOR UPDATE`), changed, committed.
4. In memory, under a lock never held across an `await`, the change goes into the queue of each socket that may see it.
5. Each socket has a writer of its own. A queue holds at most 20 000 messages or 8 MiB; a device that reads slower is
   let go, connects again and gets everything as it is.

Locks are always taken in that order: connection, turn, memory. A change that could not be kept is not told to anyone:
the socket is closed with 1013 and the device sends it again.

## What was in the way before

| Found | Now |
|---|---|
| All SQL ran on Tokio's threads, under one mutex for the whole hub | Asynchronous, a pool, turns per task or person |
| The reminder loop read every task each time | An index on the time; only what is due |
| A query for each row (N+1) in spaces, lists, comments, transfers | One query each |
| Each event looked at every device | Devices are found by person |
| A socket's queue had no limit | 20 000 messages or 8 MiB |
| `last_seen` and the battery written at each message | Written when changed, together, every 30 s at most |
| Old rows were deleted by requests that read | A background job |
| The room left was counted by reading folders at each upload | Kept in the database, and reserved before an upload |
| 256 KiB of buffers for each open socket | 8 KiB |
| Thousands coming back at once took every connection | They enter some at a time (half of the pool) |
| After an outage the hub stayed down for minutes | Waiting for a connection and making one have a limit each |

The last three were found by the load tests ([LOAD-TEST-REPORT.md](LOAD-TEST-REPORT.md)).
