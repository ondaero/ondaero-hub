# Database

SQLite for a self-hosted hub, PostgreSQL 17 for the cloud. The schema has the same version on both:
25 in `main`. The latest release, 0.10.1, has only SQLite, schema 13.

## Tables

| Table | What | Belongs to |
|---|---|---|
| `users` | people, e-mail (unique) | |
| `devices` | devices, SHA-256 of their tokens | `users` (`user_id`) |
| `spaces`, `space_members` | spaces and roles | `users` |
| `lists` | lists and boards, their columns | `spaces` |
| `tasks` | tasks, reminders, tags, subtasks, assignees, `version` | `lists`, `spaces` |
| `member_task_plan` | a person's own My day in a shared space | `tasks`, `users` |
| `member_list_layout` | how a person sees a list | `lists`, `users` |
| `member_task_rank` | a person's own order of My day ([task-order.md](task-order.md)) | `tasks`, `users` |
| `member_view_sort` | which views a person sorts by hand | `users` |
| `comments`, `attachments` | on a task | `tasks` |
| `board_access` | guests of one board | `lists`, `users` |
| `space_invites`, `email_space_invites`, `person_invites` | invitations (codes as hashes) | `spaces`, `lists`, `users` |
| `api_tokens`, `oauth_clients`, `oauth_tokens`, `signin_codes` | API and MCP access (hashes) | `users` |
| `external_identity_bindings`, `guest_recovery`, `person_state` | accounts | `users` |
| `transfers`, `transfer_blocks` | files offered to people | `users` |
| `sent_files` | files between a person's devices | `users` |
| `idempotency` | answers to requests that may be sent twice | who asked (`principal`) |
| `kv` | the hub's own values: mode, settings, timers | |

`list_access` is a view: who sees which list, through a space or a board. Every query of tasks goes through it.

## What differs

| | SQLite | PostgreSQL |
|---|---|---|
| Connections | one, on its own thread | pool, 2 to 20 |
| Integers, times | `INTEGER` | `BIGINT`, milliseconds since 1970 in both |
| Order of insertion | `rowid` | a `rowid` identity column, carried over by the import |
| A row about to change | the transaction holds the whole file | `FOR UPDATE` |
| "One at a time" across rows | the same | `pg_advisory_xact_lock` |
| Text order | bytes | `COLLATE "C"`, so bytes too |
| Foreign keys | on for every connection | always |

## Settings

| Variable (`ONDAERO_HUB_…`) | Default | |
|---|---|---|
| `DATABASE_BACKEND` | `sqlite` self-hosted; **required in the cloud** | `postgres` or `sqlite` |
| `DATABASE_URL` or `DATABASE_URL_FILE` | | `postgres://user:password@host:5432/name` |
| `DATABASE_MIGRATE_URL` (`_FILE`) | the same role | the role that may change tables |
| `DATABASE_MIGRATE` | `start` | `command`: only `ondaero-hub migrate` changes the schema |
| `DB_POOL_MIN`, `DB_POOL_MAX` | 2, 20 | |
| `DB_ACQUIRE_TIMEOUT_MS` | 5000 | to wait for a free connection, and as long again to make a new one |
| `DB_STATEMENT_TIMEOUT_MS` | 15000 | PostgreSQL's `statement_timeout` |
| `DB` | `sync.db` | the SQLite file |

To a server elsewhere the hub uses TLS and checks the certificate (`verify-full`) unless the address has its own
`sslmode`. Do not put PgBouncer in transaction mode in between: the lease is a session's lock.

## Migrations

Each runs in a transaction and is noted in `user_version` (SQLite) or `schema_version` (PostgreSQL). PostgreSQL starts
from a schema equal to SQLite's 16. A database newer than the program is refused. Two hubs that start at once migrate one
after the other. New migrations go to both, and `tests/postgres.rs` imports files of earlier versions to prove it.

## Roles

`deploy/cloud/postgres/10-roles.sh` makes them: `ondaero_migrate` owns the tables, `ondaero_app` only reads and writes
rows, `ondaero_backup` reads, `ondaero_monitor` sees statistics.
