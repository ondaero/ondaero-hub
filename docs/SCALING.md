# Scaling

What was measured is in [LOAD-TEST-REPORT.md](LOAD-TEST-REPORT.md). Anything beyond it is an expectation, and said so.

| Devices connected | What to run | Measured |
|---|---|---|
| 500 to 2 000 | one server, 2 vCPU and 4 GB, everything on it | the numbers on 4 vCPU; a smaller server was not tried |
| 5 000 | one server, 4 vCPU and 8 GB | yes |
| 10 000 | the same | yes, with the load from the same computer, without a proxy |
| over 10 000 | the hub and PostgreSQL on servers of their own | **no** |
| 50 000 and more | several working hubs; see below | **no**, and it needs code that does not exist yet |

## Several hubs on one database

One works, the others wait. Who works is decided by a lease in PostgreSQL (an advisory lock on a connection of its own).
When the working one stops or dies, a waiting one takes over: measured 1.4 s after a kill. So a reminder or
a message is never sent twice, and an update has almost no break. `/readyz` is 503 on those that wait; point the proxy
at what is ready.

It is for staying up, **not for more load**. Sockets, sign-in codes, limits and timers are in the memory of the hub that
works.

## What more than one working hub would need

1. Events between hubs. They all end in one place (`Hub::send` in `hub.rs`), so PostgreSQL's `LISTEN/NOTIFY` with
   the ids of what changed is enough to begin with; a broker such as Redis or NATS only once that is measured to be slow.
2. Who is connected where, sign-in codes, limits: in the database, or each account always on the same hub (by a hash of
   the account in the proxy). The second is simpler, but a space shared by people on two hubs still needs 1.
3. Turns (`live::Turns`) become PostgreSQL's locks. Rows are locked already, so data is safe without them.
4. Reminders are taken with one `UPDATE` in the database already: only one hub can get each.

## Before that

- `DB_POOL_MAX`: raise it only if `ondaero_db_pool_wait_seconds` is high while PostgreSQL's processors are not busy.
- Open files: one for each socket. Set `nofile` to over twice the devices expected, for the hub and the proxy.
- Files in a bucket, so that the server's disk and network are the sockets' and the database's.
- A read replica does not help: what devices ask for has to be what they just wrote.
