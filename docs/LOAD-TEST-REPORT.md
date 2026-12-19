# Load tests, 19 December 2026

## What was measured, and what not

One computer, Windows 11. The hub and PostgreSQL 17.12 together on **4 logical processors**, the load on others.
`shared_buffers` 1 GB, 20 connections, `fsync` on, files in a folder.

**This is not the production server.** The connections were local: no internet, HTTPS or proxy between. Four logical
processors of a desktop are not four vCPU of a rented server. Other programs ran on it. Take the numbers as what the
program can do, and repeat the runs on staging before counting on them.

Not tested: over 10 000 devices, Linux, Caddy under load, the S3 bucket under load, days of work, a database larger than 1.1 GB.

The data: 10 000 accounts, 20 000 devices, 500 000 tasks, 20 spaces of 50 people. The tool is
`examples/load.rs`; it speaks the devices' own protocol, which k6 would need written again.

## Devices connected, with REST and MCP at the same time

Each device changes a task every 20 s (10 s in the first row); 8 clients use REST and 2 MCP without a pause. Times in
milliseconds. *Delivery* is from sending a change to it being at the account's devices.

| Devices | Open at the end | Delivery p50 / p95 / p99 | REST read p95 / p99 | REST write p95 / p99 | REST a second | Hub, cores / MB | PostgreSQL, cores | Failures |
|---|---|---|---|---|---|---|---|---|
| 500 ¹ | 500 | 4 / 46 / 139 | 5 / 28 | 36 / 88 | 1 677 | 1.5 / 123 | 1.2 | 0 |
| 1 000 ¹ | 1 000 | 4 / 41 / 206 | 5 / 22 | 33 / 61 | 1 758 | 1.6 / 212 | 1.3 | 0 |
| 2 000 ² | 2 000 | 12 / 77 / 212 | 8 / 37 | 43 / 78 | 1 042 | 1.3 / 158 | 1.0 | 0 |
| 5 000 ² | 5 000 | 6 / 67 / 215 | 8 / 34 | 39 / 67 | 1 376 | 1.5 / 310 | 1.2 | 0 |
| 10 000 | 10 000 | 2 / 9 / 24 | 12 / 57 | 11 / 25 | 1 803 | 2.0 / 689 | 1.5 | 0 |

¹ before the socket buffers were made smaller. ² before the last two changes below. Only the 10 000 row, the outage and
the second long run are of builds with all three. Runs differ with what else the computer does: two earlier runs with 10 000 gave a
delivery p99 of 1.7 s and, right after a reconnect storm, 9 s. Expect between these.

## Everyone comes back at once

| Devices | All in again after | Refused at first and tried again |
|---|---|---|
| 2 000 | 2.7 to 3.2 s | 0 |
| 5 000 | 5.2 to 7.6 s | up to 2 787 |
| 10 000 | 9.3 to 10.4 s | up to 5 578 |

Refused ones are the system's queue of new connections being full (1 024); clients try again by themselves.

## One space, many editors

50 people each changed the same tasks 20 times: 51 200 deliveries, p99 86 ms, no failure. All 50 devices ended with the
same state.

## Devices that do not read

20 devices that stopped reading, 2 000 changes to each: everybody else's REST p99 stayed at 17 ms, the hub's memory at
100 MB. None reached the limit of its queue in this run; that it is then let go is checked by a test.

## Files

8 at once, 1 MB each, with 500 devices: 2 111 up (p50 164, p99 311 ms) and 2 111 down (p50 4, p99 15 ms).

## PostgreSQL killed under load

2 000 devices. PostgreSQL was killed without a warning and started again 17 s later.

| | Before the fix | After |
|---|---|---|
| Hub works again after PostgreSQL does | **152 s** | **2 s** |
| Devices back | 907 of 2 000 | 2 000 of 2 000 |

Meanwhile the hub answered 503 and made no SQLite file. The last state of every change reached the devices.

## The hub killed

A second hub, waiting, worked 1.4 s later.

## 30 minutes

2 000 devices, each changing a task every 20 s, 4 REST and 1 MCP clients without a pause: 2.5 million requests and
137 000 changes, **no failure, no reconnect**. Delivery p50 3, p95 37, p99 79 ms; REST read p99 21, write p99 45 ms. The
slowest of all took 5 s. The hub's memory was 196 MB after two minutes and 201 MB from the tenth to the last.

This was the second try. The first ran while other programs were compiled on the same computer. For 16 seconds
PostgreSQL's writes stood still, most likely the disk: 84 devices connected again and 4 requests were answered 500
(number 4 below). There was no other database error in its 30 minutes. A slow disk is what this setup feels first.

## What the tests found, and what was changed

1. **Memory for sockets.** 128 KiB twice for each, whether used or not. Now 4 KiB twice: 2 000 devices took 389 MB, then
   158 MB.
2. **10 000 devices did not stay.** Those coming in took every database connection, others timed out, were closed and
   came back too: 2 889 of 10 000 were left. Now they come in some at a time, and a device's message waits its turn.
3. **Minutes of silence after an outage.** Whoever got a free place for a connection had used up its time waiting, gave
   up while connecting, and so did the next. `many_waiting_when_the_database_comes_back` fails without the fix.
4. **500 instead of 503** when a query or a lock took too long, so clients did not know to try again.

During one of the first runs the computer ran out of memory for all programs and PostgreSQL crashed. It recovered by
itself; that run was thrown away.

## Again

```sh
cargo build --release --example load
target/release/examples/load seed …      # into an empty database, see the top of examples/load.rs
target/release/examples/load run --sockets 10000 --ramp 60 --seconds 60 --every 20 --rest 8 --mcp 2 --hub … --tokens …
target/release/examples/load storm --sockets 10000 --rounds 2 …
```
