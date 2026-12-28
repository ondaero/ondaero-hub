# Ondaero Hub: tasks API and MCP

The hub's tasks can be read and changed by programs:

- **REST**, under `/api/v1`. The full description is at `GET /api/v1/openapi.json` (OpenAPI 3.1).
- **MCP**, at `/mcp`, for AI assistants.

Both use the same code (`src/tasks.rs` under `src/api/ops.rs`), the same database, the same access rules, and
the same sync. Whatever they change reaches the devices at once, over the devices' own socket. What the devices
change, the API reads next.

## Where it listens

A listener of its own, apart from the devices' port:

| Setting (`ONDAERO_HUB_…`) | Default | |
|---|---|---|
| `API_PORT` | `47803` | `0` turns it off |
| `API_BIND` | `127.0.0.1` | only this computer reaches it |
| `PUBLIC_URL` | `http://127.0.0.1:47803` | the address clients use: the OAuth issuer and the MCP address are made from it |
| `API_ORIGINS` | none | web pages (`Origin`) allowed to call MCP from a browser, comma-separated |
| `TZ` | the system's | the time zone of due times, "today" and reminders given without an offset (IANA, such as `Europe/Kyiv`) |

In Docker, the API must listen inside the container: set `ONDAERO_HUB_API_BIND=0.0.0.0` and publish the port only
to the host's own address, `-p 127.0.0.1:47803:47803`.

It speaks plain HTTP. For anything other than this computer, put a reverse proxy with a real certificate in
front (Caddy, nginx, a Cloudflare Tunnel), keep `API_BIND=127.0.0.1`, and set `PUBLIC_URL` to the proxy's
`https://` address. Do not open the plain port to a network.

### On a cloud hub

A cloud hub (`ONDAERO_HUB_MODE=cloud`, see `docs/protocol.md`) serves REST on its one public port, next to the
devices' requests, at `ONDAERO_HUB_PUBLIC_URL`; there is no separate API listener. MCP is at `/mcp` there
too (or at the address of `ONDAERO_HUB_MCP_URL`), with OAuth or an API token (`odt_…`) the person made on a device.
`/oauth/authorize` sends the person to the website (`/connect`), where they choose what the client sees.
`ondaero-hub signin-code` refuses a cloud database. See [mcp.md](mcp.md).

What an account reaches is its own: `GET /api/v1/people` lists only the caller and the people they share a space
with; a task, list, space, invite, token or attachment of another account answers as an unknown one.
`PATCH /api/v1/me` `{"email"}` answers the caller with `"pending": "email"` and mails a code to the new address;
`{"email_code"}` with that code makes it theirs (422 `email` if someone else has it by then). The earlier address is
told, with a link that takes the account back for 7 days; 422 `mail_failed` if it could not be, and nothing changes.

`GET /api/v1/me/export`, with a device's token only (403 for an API token): everything the caller can read,
`{me, exported_ms, spaces, lists, tasks, comments, plan, attachments: [{id, task_id, name, size, url}]}`; each
attachment is fetched at its `url` with the same token.

### A cloud hub's account requests, exactly

What the web app and the apps send to a cloud hub, and what comes back. The page and the hub share an origin
(the site proxies `/api` and `/v1` to the hub), so no CORS is involved. Bodies are JSON (`Content-Type:
application/json`); a device's token goes as `Authorization: Bearer <token>`.

**Errors.** The requests under `/v1/email-*` and `/v1/account/*`, and `POST /v1/joins/{join}` at the device
limit, answer errors as `{"error": {"code": "<code>", "message": "<text for people>"}}`:

| Status | `code` | When |
|---|---|---|
| 400 | `bad_request` | `intent` is neither `signin` nor `signup` |
| 403 | `signup_closed` | sign-up is closed and the address has no account |
| 404 | `no_account` | `intent` is `signin` and the address has no account |
| 409 | `account_exists` | `intent` is `signup` and the address has an account |
| 403 | `wrong_code` | wrong, expired, used or too often tried code (its proof) |
| 403 | `account_disabled` | the operator disabled the account |
| 409 | `device_limit` | the account has as many devices as it may (10) |
| 409 | `no_email` | the account has no e-mail (for deleting it) |
| 429 | `rate_limited` | too many asks from this client or for this address; try later |
| 503 | `mail_busy` | the hub sends no more mail for now |

401 (no or unknown token), 404 and a body that is not JSON (400) are plain text. REST (`/api/v1`) errors are
`{"error": {"code", "message", "field"?}}` as everywhere in this API (`unauthorized` 401, `forbidden` 403,
`not_found` 404, `invalid` 422 with `field`).

**The proof.** A code never travels after it is typed: requests carry `proof = hex(HMAC-SHA256(key = code,
message = "ondaero-join:" + url))`, where the code is as typed in upper case with everything but letters and
digits dropped (six digits here) and `url` is `GET /v1/info`'s `url`: the hub's public address in its one
spelling, scheme and host in lower case, no default port, no trailing slash (such as `https://hub.example.com`).
Use it as given rather than the page's own origin.

#### Signing in

`POST /v1/email-code`

```json
{"email": "ann@example.com", "intent": "signin"}
```

`intent` (optional) says what the person came for: `signin` (a Sign in screen) only for an address that has an
account, `signup` (a Create account screen) only for one that has none. Without it either goes, as before. Send
the same `intent` to `/v1/email-signin`.

`lang` (optional, `en` or `ru`; a tag such as `ru-RU` will do) is the language of the app's screen: the e-mail
comes in it. Without it the request's `Accept-Language` says, then the language the account was last signed in
with, then English. Send the same `lang` to `/v1/email-signin`: it is kept with the account, and every later
e-mail to it (a new sign-in, a code to change the e-mail or delete the account, an invitation it sends) is in it.

202 `{"status": "accepted"}`: a code is mailed if one may be (not more than three an hour and ten a day to one
address). Errors: 404 `no_account`, 409 `account_exists`, 403 `signup_closed`, 429 `rate_limited` (past that, or
after ten asks an hour from one client: no code is mailed; `error.retry_after` and the `Retry-After` header say in
how many seconds to ask again), 503 `mail_busy`.

`POST /v1/email-signin`

```json
{"email": "ann@example.com", "proof": "<64 hex>", "name": "Chrome on Windows", "kind": "web",
 "platform": "Windows 11", "app_version": "1.4.0", "tz": "Europe/Kyiv", "person_name": "Ann"}
```

`name` is the device's (up to 40 characters; the web app names the browser and system), `kind` one of `phone`,
`windows`, `gnome`, `other`, `web`; `tz` (IANA) and `person_name` (a new account's name, else the address's part
before `@`) may be left out. `"recover": true` is added only to recover (below). Answers:

- **The device is in** (a new account, or an account with no devices): 200

  ```json
  {"status": "approved", "token": "<device token>", "device_id": "<id>", "person_id": "<id>", "created": true,
   "device": {"id", "name", "kind", "battery": null, "charging": false, "online": false, "last_seen_ms": 0,
              "role": "owner", "platform", "app_version", "accepts": null},
   "server": {"name": "Ondaero", "url": "https://hub.example.com"}}
  ```

  `created` is whether the account was made now. Keep the token: it is shown this once.
- **One of the account's devices must say yes**: 200

  ```json
  {"status": "pending", "join": "<join id>", "check": "123456", "expires_in": 300, "person_id": "<id>",
   "created": false, "recover_after_ms": 1797636683658}
  ```

  Show `check`: the account's devices show the same six digits in their `join_request`. Wait for the answer with
  `GET /v1/joins/{join}?wait=25` (no token), again and again: it holds up to `wait` seconds (at most 25) until
  there is an answer, then says
  - `{"status": "pending"}`: ask again;
  - `{"status": "approved", "token", "device_id", "person_id", "created": false, "device": {…}, "server":
    {"name", "url"}}`, given once (the same shape as above);
  - `{"status": "denied"}`, given once;
  - 404 `no such request` (plain text): it ran out after `expires_in` seconds, or its answer was already given.
    Start again with a new code.
- **Recovery** (no device of the account can say yes): from `recover_after_ms` on, 24 hours after the first such
  wait, a new code and the same request with `"recover": true` gives `"status": "approved"` at once. Before that,
  `recover` does nothing (the answer is pending again). The account's devices and its mailbox are told.
- Errors: 404 `no_account` and 409 `account_exists` (for `intent`, whatever the proof; each counts as a wrong
  code), 403 `signup_closed`, 403 `wrong_code` (20 of these from one client in 10 minutes and it is 429
  `rate_limited`), 403 `account_disabled`, 409 `device_limit`, 429 `rate_limited` (five new accounts a day from one
  client).

Every device that comes in is mailed to the account ("New sign-in to your Ondaero account") and told to its other
devices: `{"t": "device_signed_in", "device", "person_id", "person_name", "via": "email" | "approved" |
"recovery"}`.

**Saying yes from a device.** The account's devices get, over their socket, `{"t": "join_request", "join_id",
"name", "kind", "platform", "check", "expires_in", "people": [{"id", "name"}]}` (`people` is the account
itself). The device answers `POST /v1/joins/{join_id}` with its token and `{"allow": true}` or `{"allow":
false}` (no `person_id` or `new_person` on a cloud hub: 403), and gets `{"status": "approved" | "denied"}`; 404
for a request of another account, one that ran out or one already answered; 409 `device_limit`. Its devices then
hear `{"t": "join_done", "join_id", "allowed", "person_id"}`.

**The socket.** `GET /v1/ws` with `Authorization: Bearer <token>`, or from a browser
`new WebSocket("wss://<host>/v1/ws", ["ondaero.v1", "bearer." + token])`: the hub answers the subprotocol
`ondaero.v1`. A refused token is 401 before the upgrade; a device removed or an account deleted or disabled while
connected is closed with 4001 `removed`, 4003 `account_deleted` or 4003 `disabled` (see `docs/protocol.md`).

#### Devices

With a device's token; only the account's own devices are seen or touched (another account's id is 404, as an
unknown one).

- `GET /v1/devices` → 200 `{"devices": [{"id", "name", "kind", "battery", "charging", "online", "last_seen_ms",
  "role", "platform", "app_version", "accepts"}]}`.
- `PATCH /v1/devices/{id}` `{"name": "Work laptop"}` → 200 `{"device": {…}}`; 400 `name` (plain text) for an
  empty name.
- `DELETE /v1/devices/{id}` → 200 `{"removed": "<id>"}`. Its token stops working at once, its sockets close with
  4001 `removed`, and the account's devices hear `{"t": "device_removed", "id"}`. A device may remove itself
  (signing out).

#### Changing the e-mail

`PATCH /api/v1/me` with a device's token (or an API token with `tasks:write`):

1. `{"email": "new@example.com"}` (with `"name"` too, if wanted) → 200, the caller as `GET /api/v1/me` gives it,
   with the e-mail still the old one, and `"pending": "email"`:

   ```json
   {"user": {"id", "name", "email": "ann@example.com"}, "scopes": ["tasks:read", "tasks:write"],
    "spaces": [{"id", "name", "role"}], "today": "2026-12-18", "pending": "email"}
   ```

   A code is mailed to the new address ("Confirm your new Ondaero e-mail", good for 10 minutes). The answer is the
   same whether someone has that address or not. The same address as now: no `pending`, nothing mailed.
2. `{"email_code": "123456"}` (as typed) → 200, the same shape with the new `email` and no `pending`.

Errors (422, `{"error": {"code": "invalid", "message", "field"}}`): `field` `email` (not an address, or by now
someone else's), `email_code` (wrong or expired code), `mail_rate_limit` (too many codes asked for this address,
wait an hour), `mail_failed` (the code could not be sent). Over the socket the same is `{"t": "profile", "email"}`
then `{"t": "profile", "email_code"}`, answered with `profile_result` (`"pending": "email"`, or `"error":
"invalid" | "mail_rate_limit"`).

#### How many people use the hub

`GET /v1/usage`, for anyone, with no token; 404 unless the hub runs with `ONDAERO_HUB_PUBLIC_USAGE=1`. Numbers, never
who:

```json
{"people": 10, "online": 3, "week": 7}
```

`people` have an account, `online` have a connected device, `week` were seen in the last 7 days: each person once
however many devices they have. Only devices still signed in count: someone who signed out everywhere is in `people`
alone. Disabled accounts and the app stores' reviewers are left out. The numbers are up to a minute old.

#### Deleting the account

1. `POST /v1/account/delete-code` with a device's token, body `{}` → 200 `{"sent": true, "expires_in": 600}`: a
   code to the account's address. Errors: 409 `no_email`, 429 `rate_limited`, 503 `mail_busy`.
2. `POST /v1/account/delete` with the token and `{"proof": "<proof of that code>"}` → 200 `{"deleted": true}`.
   The account and its devices are gone at once (sockets close with 4003 `account_deleted`); what it wrote in
   spaces it shared stays, by "Deleted account". Error: 403 `wrong_code`.

Take the export first if wanted: `GET /api/v1/me/export` (above).

## The model

- A **person** (user) has a name, an optional e-mail (unique on the hub), devices and tokens. A hub that existed
  before this API keeps all its devices and tasks under its first person, `Owner` (renamed by whoever sets a new
  hub up from an app).
- A **space** holds lists. Its members are owners, editors or viewers. Owners and editors change what is in the
  space; viewers only read. Each person gets a space of their own, `Personal`, with a list in it, `Tasks`.
- Deleting a list (`DELETE /lists/{id}`, MCP `delete_list(list_id)`) deletes every task in it, with their
  comments, files and personal plan entries, for everyone in the space. Owners and editors may; a viewer gets
  `403`. A person's default list, `Tasks`, is never deleted (`422`, code `default_list`). A list that is already
  gone, or one the caller does not see, answers `204` as well.
- A list may have **board columns**, `columns: [{id, name}]` in display order (`[]`: none). `GET /lists` shows them;
  `PATCH /lists/{id}` (MCP `update_list(list_id, name?, columns?)`) renames the list or replaces all its columns.
  Names are trimmed and cut to 40 characters and empty ones dropped, at most 12 are kept, a repeated id drops the
  later column, and a column with no id gets one from the hub. Owners and editors may; a viewer gets `403`. The
  tasks of a column that is gone move to the first column left (or to none), each as a change of the task.
- A **task** is in one list. It has a title, a note, a status (`open`/`done`), and three things kept apart:
  - **`due`**: a date (`YYYY-MM-DD`), with a time (`HH:MM`) or without one. A date is a calendar date: it never
    moves with a time zone.
  - **`my_day`**: the date the task is planned for, shown in My day of that day. It is not the due date.
  - **`reminder`**: a moment. `reminder.state` says honestly what happened:
    - `saved`: only the time is stored so far;
    - `sent`: at that time the hub sent a note to the devices that were online, and `devices` says how many
      (the hub does not learn whether a note was shown);
    - `missed`: no device was online.

    A task with no reminder but a due time is reminded at its due time, as before.

    A reminder may **repeat** (`daily`, `weekly`, `monthly` or `yearly`). When it goes off it moves on to the
    next time on the hub's wall clock, and the due date stays as it is. From the 31st, a monthly one comes on
    the last day of a shorter month and goes on from there. While the next time waits, `state` is `saved` and
    `sent_at`/`devices` tell of the last time.
- A task also has:
  - `pinned` (it stays in My day day after day);
  - `tags`: up to 20, each up to 32 characters;
  - `subtasks`: up to 100 steps, `{id, title, done, position}`;
  - `assignee_ids`;
  - `column_id`: its board column, one of its list's `columns` (another is `422`), or `null`. Moved to another
    list without one, a task has none;
  - `attachments`, files kept by the hub (devices put them; see `docs/protocol.md`).

  A note may be 60,000 characters long.

  A change to tags, subtasks or assignees gives the whole list, which replaces the old one.
- **`version`** grows with every change. An edit names the version it was made on. If the task changed since,
  nothing is written and the answer is a conflict, with the task as it is now.

## Teams

- `POST /spaces` makes a space to share: the caller owns it, and it gets a first list.
- `PUT /spaces/{space}/members/{person}` with `{"role"}` puts a person in, or changes their role. Only owners do
  this, and only for someone who already shares a space with them (a member of this one included): anyone else
  is `404`, the same as an id of no one. Others are invited by email from a device. On a cloud hub it only changes the
  role of someone already in: anyone else joins by accepting an invitation (`422`). With `board:<list_id>` as the
  space it changes a board guest's role (`editor` or `viewer`).
- `DELETE` on the same path takes a person out (with `board:<list_id>`, a board's guest): an owner does it, or the person leaves. A space always keeps an
  owner, and a person keeps their own space.
- `GET /spaces` lists the caller, their spaces and the people in them. `GET /people` lists everyone on the hub.
- `GET /me` tells who the caller is (`user: {id, name, email}`), the token's scopes and spaces. `PATCH /me` with
  `{"name"?, "email"?}` changes the caller's own name (trimmed, 1 to 40 characters) or e-mail (lower-cased; `""`
  removes it); it needs write. A name or address that does not pass is `422 invalid`, an e-mail of someone else's
  `409 email_taken`. Their devices get `me`, and the spaces they are in a `member` put. An e-mail is shown only to
  its person (`/me`, `/spaces`' `me`, MCP `list_people`'s `me`), never in the people of a space or `/people`.
- A task can be assigned only to people who may change tasks in its space. Those newly assigned get a note on their
  devices (`code: "assigned"`), from whoever assigned them.
- A reminder rings for the task's assignees. With none, it rings for whoever set it; for a reminder at the due
  time, for whoever made the task.
- A device is a person's. The owner who lets it in picks whose it is: someone on the hub, a new person, or by
  default their own (`docs/protocol.md`, Joining). Devices from before have the first person. To move one, run
  `ondaero-hub device person DEVICE PERSON` on the hub's computer and restart the hub.

## Access

Every request carries `Authorization: Bearer <token>`. A token is never put in an address, and the hub never
writes one, nor anything a task says, to its log.

| Token | Where | What |
|---|---|---|
| API token `odt_…` | REST and MCP | reads only, unless made with write |
| OAuth access token `oda_…` | MCP only | what the person allowed when signing in (an hour, renewed by a refresh token) |
| a device's own token | REST only | the device's person, read and write |

Every operation checks that the task's space has the caller's person in it. Someone else's id answers 404, just
like an id that does not exist, and so does one of a space this token was not given or the space's owner closed to
integrations ([mcp.md](mcp.md#what-a-connection-may-do)). A read-only token gets 403 `insufficient_scope` when it tries to change
something.

Tokens are made on the hub's computer:

```sh
ondaero-hub token add --name "My script"              # reads only
ondaero-hub token add --name "Claude" --write         # reads and writes
ondaero-hub token add --user <id> --days 30           # another person's, expiring
ondaero-hub tokens                                    # list (never the tokens themselves)
ondaero-hub token revoke <id>
ondaero-hub users                                     # people; ondaero-hub user add NAME
ondaero-hub user rename <id> NAME                     # a person's name; user email <id> EMAIL ('' removes it)
```

A device can also make a token for its own person with `POST /api/v1/tokens`: the website's Settings and the Windows
app's Devices page do. It ends when that device is removed or signs out. A person has at most 50 working tokens. `GET
/api/v1/tokens` lists them with the `device` each was made on; `DELETE /api/v1/tokens/{id}` revokes one, with a
device's token (an API token may revoke only itself).

## REST in short

Errors look like `{"error": {"code", "message", "field"?}}`:

| Status | Codes |
|---|---|
| 401 | `unauthorized` |
| 403 | `insufficient_scope`, `forbidden` |
| 404 | `not_found` |
| 409 | `version_conflict` (with `current`) |
| 422 | `invalid` (with `field`), `idempotency_key_reused` |
| 428 | `version_required` |

A change answers `{"task_id", "changed", "version", "task"}`. `changed: false` means the task already was so.

```sh
H=http://127.0.0.1:47803/api/v1; T="Authorization: Bearer $TOKEN"; J="Content-Type: application/json"

curl -s -H "$T" $H/lists                                  # lists, and today's date and weekday here
curl -s -H "$T" -H "$J" $H/lists -d '{"name": "Work projects"}'
curl -s -X PATCH -H "$T" -H "$J" $H/lists/<list> -d '{"columns": [{"name": "To do"}, {"name": "Done"}]}'
curl -s -X DELETE -H "$T" $H/lists/<list>                # the list and all its tasks (204)

# A task; the same Idempotency-Key and body again within a day gives back the same task (200, not 201).
curl -s -H "$T" -H "$J" -H "Idempotency-Key: 6f1c…" $H/tasks \
     -d '{"title": "Report", "list_name": "Work projects", "due_date": "2026-12-18",
          "my_day": "2026-12-23", "reminder_at": "2026-12-23T10:00"}'

curl -s -H "$T" "$H/tasks?list_id=…&status=open&due_to=2026-12-31&query=report&limit=50"
curl -s -H "$T" "$H/tasks?cursor=<next_cursor>"           # the next page
curl -si -H "$T" $H/tasks/<id>                            # ETag: "3"

curl -s -X PATCH -H "$T" -H "$J" -H 'If-Match: "3"' $H/tasks/<id> -d '{"title": "Report v2", "note": null}'
curl -s -X POST -H "$T" $H/tasks/<id>/complete            # …/reopen
curl -s -X PUT -H "$T" -H "$J" $H/tasks/<id>/my-day -d '{"date": "2026-12-23"}'   # DELETE takes it out
curl -s -X PUT -H "$T" -H "$J" $H/tasks/<id>/reminder -d '{"at": "2026-12-23T10:00", "repeat": "weekly"}'  # DELETE takes it away

curl -s -H "$T" -H "$J" $H/spaces -d '{"name": "Office"}'              # a space to share; GET lists yours and their people
curl -s -X PUT -H "$T" -H "$J" $H/spaces/<space>/members/<person> -d '{"role": "editor"}'
curl -s -X PATCH -H "$T" -H "$J" -H 'If-Match: "4"' $H/tasks/<id> -d '{"assignee_ids": ["<person>"], "tags": ["office"]}'
```

Dates accept `today` and `tomorrow`. Times are `HH:MM` on the 24-hour clock. A reminder is
`2026-12-23T10:00` in the hub's time zone, or RFC 3339 with an offset, and must be in the future.
`DELETE /tasks/<id>` and MCP `delete_task(task_id)` delete one task for everyone who sees it. This cannot be undone.
Both require `tasks:write` and edit access to the board. An integration shares one limit of 30 deletions per hour
across REST and MCP. A task held by another agent cannot be deleted by the integration.

## Integrations and agents

Managed with a device's token only (403 for any other): an integration never widens its own rights.

| Request | |
|---|---|
| `GET /integrations` | the person's connections and keys, each space's `policy` and `mine`, `mcp_url`, `notifications`: a key may be given `notify`, and `notify_people`: it may be given that |
| `PATCH /integrations/{id}` | `name`, `access` (`read`, `write`), and `all_spaces` or `spaces: [{space_id, list_id?, access}]`, `create_spaces`, `calendar` (`off`, `read`, `write`), `approval` (every change waits for the person), `notify` (it may send notifications to the person), `notify_people` (and to others, below) |
| `DELETE /integrations/{id}` | ends it at once |
| `GET /integrations/{id}/log` | what it did; of a notification also `people`, the names of those it was for (one that reached no device is not kept) |
| `GET`, `PUT /spaces/{space}/integrations` | `policy` (the owner's) and `mine`: `off`, `read` or `write` |

With any token that sees the space:

| Request | |
|---|---|
| `GET /agents` | the agents of the spaces the caller sees |
| `GET /spaces/{space}/statistics` | the dashboard's numbers |
| `PATCH /tasks/{id}/work` | `priority`, `acceptance`, `agent_id` |
| `POST /tasks/{id}/status` | `status`, `reason` |
| `POST`, `DELETE /tasks/{id}/claim` | take it (`lease_minutes`), give it back; for integrations |
| `POST /tasks/{id}/links`, `/reports` | `kind`, `url`, `title`; `outcome`, `summary` |
| `GET /tasks/{id}/history` | what agents did with it |

### Notifications

`POST /notifications` shows a notification on the person's own devices, the way a phone's notifications come to the
island. The person first lets the key do it (`notify`, off by default; it does not depend on `access`, so a key that
only reads may have it).

```sh
curl -s -H "$T" -H "$J" $H/notifications -d '{"title": "Build is ready", "text": "v1.2", "list_id": "<list>"}'
# {"delivered": 2, "people": 1}
```

`title` is needed (200 characters), `text` (1000) and `list_id` are not. The source shown is the key's name, and with
`list_id` the board's: "Deploy · Production". The caller cannot choose it. A board the key does not see answers 404.
Without `notify_people` only the key's own person is notified. `delivered` counts the connections it went to, `people` whom it was for; a
device that is away does not get it later. At most 30 a minute for a key (429). The log keeps that it was sent and
about which board, not what it said. Devices get it as `event` `note` from `hub` with `code: "api"`
([protocol.md](protocol.md)).

**Other people.** The owner of a space may choose who else gets a key's notifications, from the whole space or from one
of its boards (its guests too), in `POST /tokens` or `PATCH /integrations/{id}`:

```json
{"notify_people": [{"space_id": "<space>", "person_id": "<person>"},
                   {"space_id": "<space>", "list_id": "<board>", "person_id": "<person>"}]}
```

The list replaces the one before (at most 500). A person who does not see the space or the board is 404, a space the
caller does not own 403. A notification without `list_id` goes to everyone chosen; with it, to those chosen for that
board and for its whole space. It is checked with every notification that the caller still owns the space, that it is open to
integrations and that the person still sees the place. They see the key's name with the board's, or else with the name
of the key's person.

`person_ids` narrows one notification to some of them (and, with `notify`, the key's own person): whoever else is named
is left out, and `people` in the answer says how many it was for. `GET /notifications/people` tells a key whom it may
name: `{"people": [{"person_id", "name", "self", "muted"}]}`.

Each of them may turn a key off for themselves: `GET /notifications/sources` lists other people's keys that notify the
caller, `PATCH /notifications/sources/{id}` takes `{"muted": true}` (a device's token only). `GET /integrations` shows
the owner who did (`muted`).

`POST /tokens` also takes `spaces`, `all_spaces`, `create_spaces`, `calendar`, `approval` and `notify`. A token with `approval` only
reads over REST; its writes go through MCP, where they wait for the person.

## Time zones

`today`, `tomorrow 09:00` and times without an offset are read where the person is: the zone they chose
(`PATCH /me` with `time_zone`, an IANA name; `null` goes back), else the one their device told, else the hub's
(`ONDAERO_HUB_TZ`). `GET /me` says which (`time_zone_from`: `chosen`, `device`, `hub`). Dates without a time never move.

## Calendars and approvals

| Request | |
|---|---|
| `GET /calendars` | connected calendars; a device also sees the accounts |
| `GET /calendars/events` | `start_date`, `end_date`, `calendar_ids`, `query`, `limit`, `cursor` |
| `GET /calendars/events/{id}` | one event |
| `POST /calendars/accounts` | `provider`: `caldav` (`address`, `username`, `password`), `ics` (`address`) or `google` (answers `open`, the page to go to) |
| `POST /calendars/google/finish` | `state`, `code` as Google sent them back |
| `DELETE /calendars/accounts/{id}`, `POST /calendars/sync` | forget an account; read all now |
| `PATCH /calendars/{id}` | `shown`, `agents` (`off`, `read`, `write`) |
| `GET /approvals`, `POST /approvals/{id}/approve`, `/reject` | what assistants ask for, and the person's answer |
| `GET /tags` | tags in use, `space_id` to narrow |

All but the reading of calendars, events and tags is for a device's token only. Events are made and changed through MCP:
see [Calendars](mcp.md#calendars). An event has `private`; with an API token a private one is only a time that is taken
(`title` `Busy`, no other text). Passwords and refresh tokens are kept encrypted (`ONDAERO_HUB_SECRETS_KEY`) and never
given back.

## Planning

- `GET /api/v1/tasks` and `list_tasks` accept `column_id` with `list_id`. The first column
  includes tasks with no explicit column. Filtering happens before pagination.
- Subtasks may include `assignee_ids` for board editors. An empty array or null clears the assignment.
  Older clients that omit the field keep existing owners for each retained step id.
- [Planning through MCP](mcp.md#planning-through-mcp) documents batches, individual steps,
  previews and the MCP Apps resource. These tools use the same connection permissions as single operations.

## MCP

Streamable HTTP at `<PUBLIC_URL>/mcp`. Each answer is one JSON object. Supported revisions:

- **2026-07-28** (current): stateless, with `server/discover`, the `Mcp-Method` and `Mcp-Name` headers, and
  `resultType`.
- **2025-11-25, 2025-06-18, 2025-03-26** (`initialize` first): served too. No session id is given.

Tools:

| Tool | Arguments |
|---|---|
| `list_lists` | none |
| `update_list` | `list_id`, `name`, `columns` (all of them, in order; keep an `id` to keep that column) |
| `delete_list` | `list_id`: the list and all its tasks go (never a person's default list) |
| `list_people` | none: the caller, their spaces and the people in them |
| `list_tasks` | `list_id`, `column_id`, `status`, `due_from`, `due_to`, `my_day`, `query`, `tag`, `pinned`, `assignee`, `sort`, `limit`, `cursor` |
| `get_task` | `task_id` |
| `create_task` | `title`, `note`, `list_id` or `list_name`, `due_date`, `due_time`, `my_day`, `reminder_at`, `reminder_repeat`, `pinned`, `tags`, `subtasks`, `assignee_ids`, `column_id`, `request_id` |
| `update_task` | `task_id`, `expected_version`, and the fields to change (`null` clears) |
| `complete_task`, `reopen_task` | `task_id` |
| `delete_task` | `task_id` only. Returns `{"task_id":"…","deleted":true}`. A deleted or inaccessible task returns `not_found`. |
| `set_my_day` | `task_id`, `date` (`null` takes it out) |
| `set_reminder` | `task_id`, `at` (`null` takes it away), `repeat` |

Every write gives back the task's id and its new state. Any part of the request that is not right comes back as
the tool's error (`isError`), with the field and the reason. `create_task` with the same `request_id` gives back
the task made the first time. With no `request_id`, the same request within ten minutes does the same.

This version has no bulk delete, no access to the whole database, and no other commands.

### Connecting a client

**On the hub's own computer** (self-hosted, local), with an API token:

```sh
claude mcp add --transport http ondaero http://127.0.0.1:47803/mcp --header "Authorization: Bearer odt_…"
```

or, in a client's JSON config:

```json
{"mcpServers": {"ondaero": {"type": "http", "url": "http://127.0.0.1:47803/mcp",
                            "headers": {"Authorization": "Bearer odt_…"}}}}
```

**From elsewhere** (another computer, or a cloud assistant such as claude.ai):

1. Put the API listener behind HTTPS (see "Where it listens") and set `ONDAERO_HUB_PUBLIC_URL`.
2. Add `<PUBLIC_URL>/mcp` as a remote MCP server (on claude.ai: a custom connector). With no token, the client
   gets 401 and finds the sign-in itself:
   - `/.well-known/oauth-protected-resource/mcp`, then `/.well-known/oauth-authorization-server`;
   - a Client ID Metadata Document, or `POST /oauth/register`;
   - PKCE S256.
3. The hub's sign-in page asks for a code. Make one on the hub's computer:
   `ondaero-hub signin-code` (it lasts ten minutes and works once). Add `--write` to let it allow changes. On the
   page, tick "Also allow it to change tasks" only if it should.

### What was checked, and what was not

Checked (`cargo test`, `tests/api.rs`, and a run on a copy of a real hub's database, 2026-12-17):

- REST and MCP:
  - access, scopes, other people's ids, versions and conflicts;
  - idempotency, pages, dates in a far time zone;
  - a reminder going out, and a repeating one moving on (also across a change of summer time);
  - lists made and renamed on devices;
  - pins, tags and steps on the socket; teams, assigning, whom reminders ring for; files on tasks; comments;
  - the transport rules of 2026-07-28 and of the earlier handshake.
- The OAuth flow, against the hub's own endpoints, with a test client:
  - metadata, registration, sign-in with a code, PKCE, `iss`;
  - refresh rotation, the audience check, `insufficient_scope`.
- The official MCP Python SDK (2.3) as the client, over local HTTP with API tokens.
  - It went through `server/discover` to 2026-07-28, and also through the earlier `initialize` handshake.
  - It made a task in the list "Рабочие проекты": due Friday, in My day of Wednesday, with its own reminder.
  - The same request again gave back the same id with `created: false`.
  - A read-only token was refused, and another person got "not found".
- Two devices on the protocol 2 socket, standing in for the PC and the phone.
  - Both got the task with the same id and fields.
  - The "phone" marked it done with protocol 2's fields only. The "PC" heard it, and REST then read `done`, with
    the list, due date, My day and reminder unchanged.
- That run used a copy of a real hub's database. Its migration kept every device and task.

Not checked:

- claude.ai, ChatGPT and other cloud clients. (Claude Code and Codex signed in on 2026-12-19, see [mcp.md](mcp.md).)
- Behind an HTTPS proxy.
- The Windows and Android apps themselves: their Tasks screens do not use the hub's lists, My day or reminders yet.

### Team operations and task views

- MCP `list_spaces`, `create_space(name)` and `create_list(name, space_id?)` use the same operations as REST. Creating a space makes the caller its owner. Use `list_people` to resolve visible assignees.
- How a team is doing: `GET /api/v1/spaces/{space}/overview?days=7` or MCP `team_overview(space_id, days?)`. It gives each person's and each list's count of open, overdue, due in 7 days and lately done tasks, those tasks and the newest comments (at most 20 of each; the counts count all). Any member sees it, a viewer too; a board's guest asks for `board:<list_id>`; a space the caller is not in is 404. A task counts for each person assigned to it: the hub does not record who ticked it off.
- `list_tasks` and `GET /api/v1/tasks` also take `space_id`, `assignee=none` (nobody's), and `done_from` / `done_to` (days in the hub's time zone; done tasks only).
- Read task comments using REST `GET /api/v1/tasks/{id}/comments` or MCP `list_comments(task_id)`. To add one, POST `{"text":"..."}` to that path, or call MCP `add_comment(task_id,text)`. A write needs token write scope and task edit permission: a viewer of the space gets 403, and a task the caller does not see is 404. A successful reply includes the comment ID. If a request times out, read the comments before retrying.
- For a person's own My Day use the personal plan below (`list_personal_plan()`, then those tasks): in a shared space each member plans their own day. `list_tasks(my_day=date)`, with the Hub's date from `list_lists`, matches the older shared task plan date instead, which every member of the space sees alike. For Next Seven Days, filter `due_from=today` through `due_to=today+6 calendar days`, inclusive, and set `sort=due`. For All Tasks use `status=all` without date filters. Follow `next_cursor`. REST uses those same filters on `GET /api/v1/tasks`.
- Codex and Claude Code should connect to the same privately reachable Hub. Start with a personal read credential; grant write scope only when needed. The Hub continues to enforce space membership. Do not put live credentials in prompts, repository files or checked-in MCP configuration. The Hub tests exercise the transport; they do not configure either assistant.
- To invite someone to **one board**, check `board_invites` in `GET /api/v1/spaces`. Send `POST /api/v1/board-invites` with `{"list_id":"…","email":"guest@example.org","role":"viewer"}`. Only the owner of a shared workspace can invite. Use `editor` to allow changes to the board and tasks. A known contact's `person_id` can replace `email`. The reply `{"status":"processed"}` does not confirm account existence. Delivery is in-app for an existing account on this hub. There is no email delivery or fallback to workspace access.
- Board invitations expire in seven days. They appear in `GET /api/v1/invites` with `list_id` and the board title in `space_name`. Use the existing acceptance and pending revocation endpoints with the encoded invite ID. Acceptance creates a board-specific group with ID `board:<list_id>` for navigation and role checks. It grants no rights to sibling lists or workspace administration. Existing workspace membership takes precedence.
- Invite a person who already shares a space with you using `create_invite(space_id,person_id,role)` or REST `POST /api/v1/invites`; anyone else, like an unknown id, is not found (others are invited by email from a device). Role is editor or viewer. Membership changes only after that person accepts via `accept_invite(invite_id)` or `POST /api/v1/invites/{id}/accept`. Their `list_invites` or REST GET shows pending invites; the owner can revoke with `revoke_invite` or REST DELETE. This does not email the recipient.
- Order by hand: `POST /api/v1/tasks/{id}/move`, `GET /api/v1/order`, `PUT /api/v1/order/views/{view}` and `PUT /api/v1/order/my-day/{id}`, see [task-order.md](task-order.md). A task's `rank` is its place, `null` until someone moves it.
- For **your own** My Day in a shared workspace, use `list_personal_plan()` and `set_personal_plan(task_id,day)`, or REST `GET /api/v1/personal-plan` and `PUT /api/v1/personal-plan/{task_id}` with `{"day":"YYYY-MM-DD"}`. Pass `null` explicitly to clear a selection. The result lists task IDs and plan dates visible only to the caller. This does not change other members’ plans or the task’s deadline; `my_day` on the legacy task endpoints keeps its previous semantics.

## Public roadmap (cloud only, schema 20)

Disabled by default. The operator sets `ONDAERO_HUB_ROADMAP_SPACE_ID` to the single approved space ID.
The space must also be named exactly **Ondaero Development Dashboard**. The request never selects a
space. The configured ID has no fallback, including to a different space with the same name. A rename
hides the feed until the original name returns. With the setting empty, the routes return 404.
By default a task needs separate owner approval. Set `ONDAERO_HUB_ROADMAP_AUTO=1` to publish
every live task on every live list in that space automatically, including future tasks. Manual
copies are ignored and all three per-task publication methods return 404 for development tasks in automatic mode.
Moving out or deleting removes the card. Moving in publishes it, except for inbox submissions. Disabling automatic mode
restores manual approvals, so check any saved copies before switching modes.

Automatic cards carry only controlled English and Russian titles (`title` and `title_ru`),
a public ID derived with a private per-database salt, a stage, the UTC day of the last task
update in `updated_ms` and fixed area and platform classifications (possibly no platforms).
Automatic descriptions (`description` and `description_ru`, up to 160 characters) come from the same public vocabulary. No source text, source IDs, links, people, or precise timestamps are returned.
Hub matches words locally against the bilingual vocabulary in src/api/roadmap/titles.rs.
The most specific matching rule wins. No internal text is interpolated or sent to another service.
For overlapping titles Hub uses predefined platform and activity details where available, then
an ordinal for remaining ties. Unknown subjects fall back to a broader label. Both languages
are unique across the full automatic feed before filters or paging. Titles can change with
edits or similar new tasks, so use the public ID for identity. Activity counts and dates are public.

* `GET /api/v1/roadmap` requires no authentication. Optional `area` and `platform` filters combine.
  Use `offset` (default 0) and `limit` (1–100, default 40). The answer contains `cards`, `total`, `counts`
  by stage, `next` (offset or null), `completed_7d` and `completed_30d`. Counts cover all matching
  cards before the optional `stage` filter. This filter accepts planned, developing, testing and
  released. It applies to cards, total and next. Completion counts use the current completed tasks with a recorded completion in the
  rolling window, including completions before approval. Reopening or revoking removes them.
  Each manually approved card has a separate random `id`, `title`, `description`, `area`, `platforms`, `status` and
  `updated_ms` (Unix milliseconds of publication, public edit or task status/column change).
  Done tasks or Done columns map to `released`, Review and Testing to `testing`, In Progress to
  `developing`, everything else to `planned`. Column matching follows Hub status aliases.
* `GET /api/v1/roadmap/events` is anonymous SSE. Each message says only `refresh`. Re-fetch the
  current page on connect, reconnect and events. One worker checks the public snapshot every two
  seconds while subscribed. The two public routes share 120 requests per minute per client address.
  Configure trusted proxies correctly and proxy SSE without buffering. No CDN or disk cache. Use
  the ETag in memory with If-None-Match. The Hub rechecks the current projection before replying 304.
* `GET /api/v1/tasks/{id}/roadmap` returns `{"card":null}` or the approved copy. In manual mode only a device
  session belonging to a space owner can read or change it. Outside this space and for other
  members it returns 404. API keys and MCP clients cannot manage publication.
  `PUT` replaces the approved copy and publishes it immediately. Supply only `title` (1–90),
  `description` (1–360), `platforms` (one or more distinct Web, Windows, Linux, Android, Hub)
  and `area` (workspace, devices, island, integrations, cloud). No private fields are copied.
  `DELETE` revokes it. Moving to another list or deleting the task also revokes approval.
  Owners must review public wording for privacy, security and commercial sensitivity. Validation
  rejects unknown fields, links with a scheme and common credential markers, but cannot judge meaning.

### Community suggestions and voting (schema 22)

This optional feature requires automatic mode and both ONDAERO_HUB_IDEAS_SPACE_ID and
ONDAERO_HUB_IDEAS_LIST_ID. Choose a separate private space named Ondaero Community Ideas.
Its ID must differ from the development space. Never grant website visitors access to the board.

* POST /api/v1/roadmap/ideas takes a JSON title (3–90 characters), description (10–360)
  and optional blank website field. No contact details or links. Returns 202 with queued=true,
  never a task ID. Five attempts per hour per address. Exact retries within ten minutes are
  acknowledged once. Treat visitor text as untrusted input. No account, assignment or email.
* Only the owner in Web can prepare separate public text on an inbox submission using
  GET/PUT/DELETE /api/v1/tasks/{id}/roadmap. The response includes idea=true. Platforms
  can be empty for ideas. A change of column never approves an idea. Unpublishing,
  moving to another board or deleting removes it. Submissions are excluded from automatic
  publication even if moved into the development space.
* The first page of GET /api/v1/roadmap has a separate ideas array. Ideas never count as
  development progress. An idea's status is approved, planned, developing, testing, blocked or released.
  Before linking it follows its inbox column. After linking it follows the development task.
  Completion overrides the column. Moving between columns
  keeps the approved text, public id, vote totals and each visitor's choice. No internal column is exposed.
  With this feature enabled both types of card include votes with
  up/down counts and mine (-1, 0, 1). An optional X-Roadmap-Voter header carries a random
  32-digit hexadecimal browser identifier. Without it mine is zero. Use no-store.
* `GET /api/v1/lists/{id}/roadmap-votes` is for device sessions with read access to that list.
  Returns `{"community":true,"votes":{"task-id":{"up":4,"down":1},"pending-id":null}}`.
  When both lists are accessible the optional links map is keyed by local task id. Each entry contains
  task_id and list_id of the other task plus the current public status. Both tasks show the same votes.
  The configured inbox also includes idea_stages mapping its column ids to these public stages for Web.
  The configured inbox includes only website submissions. Null means unpublished. Published ideas with
  no votes have two zeros. In the configured development space community is false and only automatic
  cards are counted. No visitor keys or public card IDs are returned. Other lists and disabled voting
  return 404. This route is independent of owner-only moderation and must never be cached.
* POST /api/v1/roadmap/votes requires that header and JSON with a public id and choice
  (-1, 0 to withdraw, 1). Returns the updated counts. One vote per card and browser key,
  stored as a hash. This is anonymous feedback, not verified unique people. Limit 45
  requests per address per minute. Both POSTs require same-origin JSON in the browser.
  SSE refreshes include public idea and vote changes. No submission by itself is published.

For rollback, disable the setting and restart Hub, verify 404 and remove the site link or revert Web.
Leave the additive table in place. To permanently revoke, unpublish before disabling the endpoint.
Take a database backup before migration. Older PostgreSQL binaries require their matching schema.
Do not downgrade a live database or overwrite newer tasks with a backup.

## Personal routines

Personal routines use a separate device-only channel. An API or MCP token grants no access to the
routine, even to a member of a shared board. Ordinary tasks explicitly created by the user from a
routine follow the existing task permissions. See [the device protocol](protocol.md).

### Linked development tasks (cloud, schema 23)

Set ONDAERO_HUB_IDEAS_DEVELOPMENT_LIST_ID to a board in the configured development space with an
In Progress column. Moving an approved submission to the development column of the configured inbox
creates a single task in the same transaction. Approving a submission already in development also
creates the task. Both boards must be writable by the actor. Only the approved title and description
are used. The association survives revisits, editing the copy and revocation. Revocation still removes votes.
The development task is excluded from standalone automatic cards. Completion or Done displays released,
Review or Testing displays testing, Blocked displays blocked, In Progress displays developing and other
columns display planned. If the target leaves the dashboard or is deleted the published idea displays
approved. The website never receives the internal link or task text.
A linked task marked complete or placed in Done closes the published submission in the configured
inbox and moves it to Завершено. Clearing both completion signals reopens it in В разработке.
This transaction preserves the approved copy, public ID and votes. The website groups released
ideas separately. A revoked proposal is never published or updated by these transitions.
## Manual order from MCP

set_task_rank calls the rank-only subset of POST /tasks/{id}/move. get_task_order reads GET /order.
set_list_sort calls PUT /order/views/{id} for a list. All three share REST access checks.
See [MCP](mcp.md#manual-board-order).
