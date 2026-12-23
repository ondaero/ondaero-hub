# Ondaero sync protocol, version 2

Every device of a person talks to one Ondaero Hub. Each device has its own token; the hub keeps only its SHA-256.

## Finding and trusting the hub

- **TLS on port 47801.** The hub makes its own certificate on first start (ECDSA P-256, kept in `<data>/tls`).
  Devices do not check it against a certificate authority: they **pin its SHA-256 fingerprint** (of the DER
  certificate, lowercase hex) and refuse any other certificate from then on.
- **Local network.** A device broadcasts the 8 bytes `ONDAERO?` to UDP port 47802; each hub answers with its
  announcement (below), and the address it answered from is its address.
- **`GET /v1/info`** (no token) gives the same announcement, for an address typed by hand:

  ```json
  {"ondaero": 1, "protocol": 2, "version": "0.6.0", "name": "Ondaero Hub", "port": 47801,
   "fingerprint": "…", "setup": false, "email_signin": false}
  ```

  `setup: true` means the hub has no devices yet: it is set up from an app with the setup code from the hub's log
  (see Setting up a new hub). `email_signin: true` means the hub has mail set up, so a person's new device may sign
  in with a code by e-mail (see Signing in with a code by e-mail). `name` is the name given at setup, if any, else
  the configured one. Devices ignore fields they do not know.

A fingerprint learnt from the network is only a candidate: joining (below) proves the device and the hub saw the
same certificate.

## Joining

1. **An invite.** An owner device asks `POST /v1/invites` `{"role": "owner"|"member"}` →
   `{"code": "ABCD-EFGH-JKLM", "expires_in": 600, "fingerprint", "port", "name"}`. The code is good for one device
   for ten minutes. The device shows it as text and as a QR code:

   ```
   ondaero://join?v=2&c=ABCDEFGHJKLM&fp=<fingerprint>&a=<host>,<host>&p=47801&n=<hub name>
   ```

   `a` lists the addresses the inviting device reaches the hub at (local first). An empty hub's first code (its
   setup code, see Setting up a new hub) is written to its log and to `<data>/first-code.txt`.
2. **The proof.** The new device connects with TLS, takes the fingerprint of the certificate it sees, and sends
   `POST /v1/join` `{"proof", "name", "kind", "platform", "app_version"}` where

   ```
   proof = hex(HMAC-SHA256(key = code without dashes, upper case, message = "ondaero-join:" + fingerprint))
   ```

   The code itself never travels. A hub in the middle shows another certificate, so the proof does not match
   there; it cannot make a valid proof without the code. Wrong proofs: 403; ten from one address in ten minutes:
   429. Answer: `{"join", "check": "123456", "status", "expires_in": 300}`.
3. **The yes.** The new device shows the six-digit `check`. The inviting device (and every other owner online)
   gets `{"t": "join_request", "join_id", "name", "kind", "platform", "check", "expires_in", "people"}` and shows
   the same number with Allow and Deny. `people` (`[{id, name}]`) lists everyone on the hub.

   It answers `POST /v1/joins/<join_id>` `{"allow": true|false}`, and with a yes it says whose device it will be:
   - `"person_id"`: someone in `people`;
   - `"new_person": "Anna"`: a new person, with a space and a list of their own;
   - neither: the answering owner's own person.

   An unknown `person_id` is 400, and the request stays pending. Every owner then gets
   `{"t": "join_done", "join_id", "allowed", "person_id"}`. The device sees only its person's spaces, lists and
   tasks. Owner and member are device roles, apart from the roles in a space.
4. **The token.** The new device asks `GET /v1/joins/<join>?wait=25` (waits up to 25 s for the answer) →
   `{"status": "pending"}`, `{"status": "denied"}`, or once:
   `{"status": "approved", "token", "device", "server": {"name", "fingerprint", "port"}}`.
   These are approved at once, with no yes: the setup code of an empty hub (an owner device of the first person),
   an e-mailed sign-in code (see Signing in with a code by e-mail) and a person invite (see Inviting a new
   person).

## Setting up a new hub

While a hub has no devices it is in setup (`setup: true`). Its first code is then a **setup code**: good once, for
24 hours from when it was made; a new one is made when it runs out while the hub still has no devices (and kept
across restarts while it is good). The hub writes it to `<data>/first-code.txt` and to its log:

```
Setup code for Ondaero: ABCD-EFGH-JKLM (valid 24 h). In the Ondaero app choose Set up a new hub.
```

`POST /v1/setup`

```json
{"proof", "hub_name"?, "owner_name", "owner_email"?, "name", "kind", "platform", "app_version"}
```

- `proof` is made from the setup code as for joining (`"ondaero-join:" + fingerprint`).
- `owner_name`: trimmed, 1 to 40 characters. `owner_email`: an e-mail address (kept in lower case), or none.
  `hub_name`: trimmed, cut to 40 characters; none or empty keeps the configured name.
- Only while the hub has no devices, else 409. A wrong or expired code is 403, with the same limit as joining
  (ten wrong codes from one address in ten minutes: 429). A field that does not pass is 400, and the code stays
  good.
- In one step: the hub's first person (`Owner`) gets `owner_name` and `owner_email`, the hub keeps `hub_name` (from
  then on its name in `/v1/info`, the local network and `welcome.server.name`), the device comes in as an owner of
  that person, and the setup code is gone.
- Answer, with the token this once:

  ```json
  {"token", "device_id", "person_id", "role": "owner", "name": "<hub name>", "device", "server": {"name",
   "fingerprint", "port"}}
  ```

A hub before this answers 404: an app then joins with the first code over `POST /v1/join`, which still works.

## Signing in with a code by e-mail

Only with `email_signin: true`. `POST /v1/email-code` `{"email"}` always answers **202** `{"status": "accepted"}`,
so nobody learns which addresses are on the hub. If the address is a person's (in any case), the hub mails them a
code `ABCD-EFGH` (eight letters), good once for 15 minutes. At most three codes an hour go to one address (more
asks are 202 with nothing sent); one network address may ask ten times an hour, then 429.

The device then joins with `POST /v1/join` and the proof of that code. It comes in at once as that person: an
owner device if the person owns the hub (the hub's first person, or anyone with an owner device), else a member.
Every owner device gets `{"t": "device_signed_in", "device", "person_id", "person_name", "via": "email"}`.

## A cloud hub

A hub run as a public service (`ONDAERO_HUB_MODE=cloud`): anyone with an e-mail address may have an account,
and an account sees only its own devices and the spaces it is in. It is found by its address, not on the local
network, and speaks plain HTTP behind the operator's HTTPS proxy: devices trust the proxy's certificate, not a
fingerprint. Everything below the connection (the socket, tasks, teams, files) works as on a self-hosted hub,
with these differences.

`GET /v1/info` answers `{"ondaero", "protocol", "version", "name", "cloud": true, "signup", "url", "port",
"fingerprint": "", "setup": false, "email_signin": true}`: `signup` is whether new accounts may be made, `url` the
hub's public `https://` address. A cloud hub has no setup code and no hub owner: nobody owns it, every device is
an `owner` of its own account. `/v1/register`, `/v1/setup` and the protocol 1 requests are not there. `GET
/healthz` answers `ok`.

### Signing up and signing in

`POST /v1/email-code` `{"email"}` answers **202** `{"status": "accepted"}`. The hub mails a code of six digits,
good for 10 minutes and five wrong tries: "Your Ondaero sign-in code" to an account's address, "Create your
Ondaero account" to a new one (none to a disabled account). At most three codes an hour and ten a day go to one
address, and one client (its address as the proxy says it, IPv6 by /64) may ask ten times an hour: past either, 429
`rate_limited` with `retry_after` (seconds, also the `Retry-After` header) and nothing sent, whether the address has
an account or not. The hub mails at most 1000 an hour in all, then 503 `mail_busy`.
While sign-up is closed, an address with no account gets **403** `signup_closed` and no mail; an account's
address signs in as ever.

On a cloud hub the errors of these requests (and of `/v1/account/*`) are JSON with a stable code, `{"error":
{"code", "message"}}`: `signup_closed`, `wrong_code`, `rate_limited`, `mail_busy`, `account_disabled`,
`device_limit`, `no_email`. Other errors (a body that is not JSON, 401, 404) are plain text, as everywhere.

`POST /v1/email-signin` `{"email", "proof", "name", "kind", "platform", "app_version", "tz"?, "person_name"?,
"recover"?, "install"?}`: `proof` is `joining::proof` of the code (as for `/v1/join`), `name` the device's name, `tz` its IANA
time zone, `person_name` the name of a new account. `install` (here, in `/v1/join` and in `hello`) is 64 hex digits
the device makes of its system's id for the app, the same once the app is installed again: a device that signs in with
the `install`, kind and role of one the person already has is that one, with a new token (the old one stops working,
its sockets close with code 4009), not another in the list. It proves nothing by itself: the code or the yes is asked
as ever. The hub keeps only a digest of it, bound to the person. While sign-up is closed, an address with no account is
**403** `signup_closed` whatever the proof. A wrong or expired proof is **403** `wrong_code`; twenty of these
from a client in 10 minutes and it gets 429 `rate_limited`. A disabled account is 403 `account_disabled`. Then:

- a new address makes the account (at most five new accounts a day from one client, then 429 `rate_limited`),
  and the device comes in at once;
- an account with no devices: the device comes in at once;
- an account with devices and `email_code_only: true` in `GET /v1/info` (cloud setting `ONDAERO_HUB_EMAIL_SIGNIN=code_only`): a valid sign-in code approves the device immediately. The hub still checks limits and sends sign-in notices. This setting only applies to e-mail sign-in.
- an account with devices and `email_code_only` absent or false: one of them says yes. The answer is `{"status": "pending", "join", "check",
  "expires_in", "person_id", "created": false, "recover_after_ms"}`; the account's devices (only its own) get
  `join_request` with the six-digit `check`, and answer as for any join (`POST /v1/joins/{join}`); the new
  device waits on `GET /v1/joins/{join}?wait=…` as for a join;
- no device to say yes: from `recover_after_ms` on (24 hours after the first wait), a fresh code with
  `"recover": true` lets the device in without one.

Coming in answers **200** `{"status": "approved", "token", "device_id", "person_id", "created", "device",
"server": {"name", "url"}}`; `created` is whether the account was made now. An account has at most 10 devices
(409 `device_limit` then). Every new device is told to the account's other devices (`device_signed_in`, `via` `email`,
`approved` or `recovery`) and mailed to its address ("New sign-in to your Ondaero account", with the device's
kind and platform).

### What changes for an account

- `profile {email}` never answers `email_taken`: it answers `ok` with `"pending": "email"` and mails a code to the
  new address; `profile {email_code}` (the code as typed) makes it the account's e-mail. An address someone else
  has is `invalid` only then. An account's e-mail is never removed.
- `person_invite_create` is `forbidden` (people sign up themselves), `welcome.team_capabilities` has
  `person_invites: false`, `mcp: true` (at `/mcp`, with OAuth or an API token) and `account: true`. `account: true` (absent on a self-hosted hub) tells an app
  it is on an account hub: a device is its account's, signs in by e-mail code, and may delete the account; `/v1/info`
  says the same with `"cloud": true`.
- Sent files (`/v1/files`) are only the account's devices' to fetch; another account's id is 404. A file is at
  most 25 MB, and an account's files, offered files and attachments at most 1 GB in all, of which files in transit
  256 MB; a guest account (no e-mail) keeps at most 50 MB (413).
- A device of an account the operator disabled is closed with 4003 `disabled`, and its token answers 401.

### Leaving

`POST /v1/account/delete-code` (a device's token) mails a code to the account's address, good for 10 minutes;
`POST /v1/account/delete` `{"proof"}` with its proof deletes the account: its devices (their sockets close with
4003 `account_deleted`), its tokens, invitations and plan, and the spaces no one else is in, with their lists,
tasks, comments and files. In a space shared with others its comments, tasks and attachments stay, by "Deleted
account"; if it was the space's last owner, the member longest in the space becomes its owner. `GET
/api/v1/me/export` (a device's token, see `docs/api.md`) gives everything the account can read first.

### Coming in by a mailed invitation

`invite_email` (a space) and `board_invite_create` / `POST /api/v1/board-invites` with an `email` (one list) mail the
address an invitation: a code `ABCD-EFGH-JKLM-NPQR` and a link `<ONDAERO_HUB_APP_URL>/join#<code>`. Both are the same
secret, good once, for 7 days; a newer invitation of that address to the same place replaces it, and taking the
person out of the place ends it. The answer does not tell whether the address has an account. For a list this is
only on a cloud hub, and only asked from a device: an API token shares as before, with no letter.

- `POST /v1/invite-look` `{"code"}` → `{"kind": "space"|"list", "place", "role", "inviter", "email", "account",
  "signup"}`. It uses nothing up. `email` is null for an invitation from before addresses were kept.
- `POST /v1/invite-signin` `{"code", "person_name"?, "name", "kind", "platform", "app_version", "tz"?, "lang"?}`, for an
  `email` with no account: makes it, with this device its first, in the space or list at once. The answer is that of
  `/v1/email-signin` with `space_id` (`board:<list>` for a list) and `joined`. An address that has an account is 409
  `account_exists`, and the code stays good: a letter that lasts days and may be forwarded never opens an existing
  account. 403 `signup_closed` while sign-up is closed.
- Someone signed in claims the code with `invite_email_claim` `{"code"}`, or on a cloud hub `POST /v1/invite-claim`
  `{"code"}` with the device's token → `{"space_id", "joined"}`, whatever their address.

A wrong, used or expired code is 403 `wrong_code`, counted with wrong sign-in codes (20 from one client in ten
minutes: 429). Send the code only in a body: the page reads it from after `#`, which browsers send to no server.

## Inviting a new person

A `team` op over the socket (see Team and assistant): `person_invite_create`
`{"name", "email"?, "space_id"?, "role"?}`, from an owner device, or from the owner of `space_id`. `role` is the
workspace role, `editor` (the default) or `viewer`. `result`:

```json
{"id", "code": "ABCD-EFGH-JKLM", "link": "ondaero://join?v=2&c=…&fp=…&a=<host>&p=47801&n=<hub name>",
 "expires_ms", "emailed": false}
```

The code is good once, for 7 days; the hub keeps only the SHA-256 of its proof. `a` in the link is the host the
inviting device reaches the hub at. With an `email` and mail set up, the hub also mails the code and the link
("<inviter> invited you to Ondaero") and `emailed` is true. An `email` someone on the hub has already is
`email_taken`.

The new device joins with `POST /v1/join` and the proof of that code. It comes in at once, a `member` device of a
new person with that name and e-mail (made now, with a space and a list of their own), put in `space_id` with the
role if the inviter still owns it. Owners get `device_signed_in` with `"via": "invite"`.
`person_invites_list` (`[{id, name, email, space_id, space_name, role, invited_by, expires_ms}]`, never the code)
and `person_invite_revoke` `{"invite_id"}`: a hub owner's device sees and revokes all, anyone else their own.

`kind`: `phone`, `windows`, `gnome`, `other`, and on a cloud hub `web` (a browser; a self-hosted hub keeps it as `other`). `platform`: free text such as `Android 16` or `Windows 11 24H2`.

## Taking an account back (cloud)

When an account's e-mail changes, the earlier address gets a letter with a link, `/v1/email-undo?t=<token>&lang=<en|ru>`,
good for 7 days. `GET` is a page with one button and changes nothing; `POST` to the same address makes the earlier
address the account's e-mail again and signs everyone out: devices (sockets close with 4001), API tokens, assistants.
Then one signs in with a code as ever. After several changes each earlier address has its link, and using one ends the
others. 404: used or too old; 409: the address has another account by now. The operator's `user email` tells nobody.
While a link is good, `POST /v1/account/delete-code` mails its code to the first such address, not to the new one.

## Devices and roles

An **owner** invites, lets devices in, renames and removes any device. A **member** uses what is shared and may
rename or remove only itself. The last owner cannot be removed while other devices are in.

A device talks only to the devices of its own person, on every hub: `welcome.devices`, presence, notes, calls, commands,
media, shared settings, the timer, the focus log and `/v1/files` never cross to another person (an owner of a self-hosted
hub is no exception). Being an owner of a self-hosted hub is only about managing it: its `GET /v1/devices` has the
devices of everyone, each with `person_id`, and it may rename or remove them. What protocol 1 sends and hears is the
hub's first person's. A hub that shared one mesh before gives its state to the first person as it starts; the others
keep a copy of the settings.

| Request | Who | Answer |
|---|---|---|
| `GET /v1/devices` | device | `{"devices": [...]}` |
| `PATCH /v1/devices/<id>` `{"name"}` | owner, or the device itself | `{"device"}` |
| `DELETE /v1/devices/<id>` | owner, or the device itself | `{"removed"}`; its sockets close with code 4001 at once |

A removed device's token stops working at once; it comes back only with a new invite.

Device: `{"id", "name", "kind", "role", "platform", "app_version", "accepts", "battery", "charging", "online",
"last_seen_ms"}`.

Tokens go only in `Authorization: Bearer …`, never in an address.

## Files

| Request | Answer |
|---|---|
| `POST /v1/files?name=<name>` (body: the file, up to 512 MB; 4 GB for all files at once) | `{"id", "name", "size"}` |
| `GET /v1/files/<id>` | the file; kept 24 hours |

Files on a task (with the device's token; kept with the task):

| Request | Answer |
|---|---|
| `POST /v1/tasks/<task>/attachments?name=<name>` (body: the file, `Content-Type` its type; 25 MB a file, 100 MB a task, 2 GB for the hub) | 201 `{"id", "name", "size", "mime", "created_ms", "by"}`; 403 if the person only views the task's space, 404 if they do not see it, 413 if it does not fit |
| `GET /v1/attachments/<id>` | the file, to anyone who sees the task |
| `DELETE /v1/attachments/<id>` | 204; by anyone who may change the task |

After each, the task's devices get it again with its `attachments`.

### Files to other people

`/v1/files` is for a person's own devices (another's file is 404). Someone else gets a file only after they say yes
(`welcome.team_capabilities.people_transfers`). Only people who share a space, or a board as a guest, may offer each
other files; that is asked again at the yes and at the download. Everything about another's transfer is 404.

| Request | Answer |
|---|---|
| `POST /v1/transfers?to=<person>&name=<name>` (body: the file; the limits of `/v1/files`) | 201, the transfer. 404 `not_found`: no one you share with; 403 `blocked`; 429 `too_many`: 20 of yours or 100 in all wait for this person, or over 60 offered in an hour; 413 if it does not fit |
| `GET /v1/transfers` | `{"transfers": […]}`: to and from this person, those ended in the last 7 days included |
| `POST /v1/transfers/<id>/accept` | the recipient says yes: only the device that asked fetches it, for 24 hours from then. 409 `taken` if another device was first or it is over |
| `GET /v1/transfers/<id>/content` | the file, to that device only, until it says `received` |
| `POST /v1/transfers/<id>/received` | it is kept: the transfer is `done` and the hub drops the file |
| `POST /v1/transfers/<id>/decline` | the recipient says no |
| `POST /v1/transfers/<id>/block` | declines this and all else from the sender, and takes no more from them |
| `POST /v1/transfers/<id>/cancel` | the sender takes it back, even after a yes |
| `GET /v1/transfer-blocks`, `DELETE /v1/transfer-blocks/<person>` | `{"people": [{person_id, name}]}`; 204, they may offer again |

Errors are `{"error": {"code", "message"}}`, but for 401 and 413 (plain text).

A transfer: `{id, incoming, from: {person_id, name}, to: {person_id, name}, place, name, size, sha256, executable,
status, created_ms, expires_ms}`, and for the recipient `device_id`, the device that said yes. `place` is a space or
board they share, or `null`. `status` is `offered`, `accepted`, then `done`, `declined`, `cancelled` (also when they
no longer share anything, or an account goes) or `expired` (no answer in 24 hours). Each change is told to both
people's devices as `people_transfer` `{transfer}`, and `welcome.transfers` is the list of `GET /v1/transfers`.

An app asks with the sender's name, `place`, the file's name and size, warns when `executable` is true, never says yes
by itself, and checks `sha256` before it says `received`. `name` and `place` are other people's words: text only. If
the accepting device is removed before it fetched the file, the file is `offered` again to the person's others.

## The Android app's own updates (outside Google Play)

`GET /v1/app` → `{"version_code", "version_name"}`; `GET /v1/app/apk` → the APK (`<data>/app/ondaero.apk`).

## The connection

`GET /v1/ws` — WebSocket with the token in the header. The hub pings every 25 s. Messages are JSON objects with
`t`.

A browser cannot set that header on a WebSocket. On a cloud hub it may give the token as a subprotocol instead:
`new WebSocket(url, ["ondaero.v1", "bearer." + token])`, that is `Sec-WebSocket-Protocol: ondaero.v1,
bearer.<token>` (in any order). The hub answers `Sec-WebSocket-Protocol: ondaero.v1`, never the token. Without
`ondaero.v1`, or with a token it does not know, the upgrade is refused with 401 (`unauthorized`). A header
`Authorization: Bearer <token>`, when given, is used instead. The hub logs neither. A self-hosted hub takes the
token from the header only.

### From the hub

| `t` | Fields | When |
|---|---|---|
| `welcome` | `protocol`, `server: {name, version}`, `tls: {port, fingerprint}`, `you`, `server_ms`, `devices`, `timer`, `tasks`, `lists`, `media`, `settings`, `focus_log` | right after connecting (`tasks` and `lists`: those of this device's person). Also `me: {person_id, name, email}` (`email`: a string or `null`; a hub before it has no `email`), `spaces: [{id, name, role}]` (its role there) and `members: [{space_id, person_id, name, role}]`, and `team_capabilities` (see Team and assistant below) |
| `device` | `device` | a device came, went, or changed |
| `device_removed` | `id` | a device was removed |
| `join_request`, `join_done` | see Joining | to owners |
| `event` | `from`, `kind` (`note`/`call`/`mixer`), `data` | another device's event. `from: "hub"`: the hub's own note, with `code` and `args` so each device words it in its own language (`battery_low`, `battery_full`, `reminder`); `title`/`text` are English |
| `settings` | `data` | shared settings changed |
| `focus_log` | `entry: {end_ms, minutes}` | a focus session ran to its end (kept 60 days) |
| `command` | `id`, `ms`, `from`, `name`, `args` | a request to this device. Run one `id` once |
| `media` | `device`, `data` or `null` | something plays, changed, or stopped |
| `timer` | `state`, sometimes `finished`/`next` | the timer changed |
| `task` | `op: "put"`, `task` / `op: "delete"`, `id`, `updated_ms` | a task changed |
| `list` | `op: "put"`, `list: {id, space_id, name, position, default, updated_ms, columns}` / `op: "delete"`, `id`, `updated_ms` | a list was made or changed / deleted (its tasks were deleted with it: a `task` `op: "delete"` for each comes first). `columns`: see Board columns below; tasks a change of columns moved come first, as `task` puts |
| `list_result` | `op: "delete"`, `id`, `ok`, `error`?, `request_id`? | the answer to a device's `list` delete, to that device only. `error`: `forbidden` (a viewer), `default_list` (a person's default list), `internal`. A delete that did not take while the list is still there also sends that device the list and its tasks again |
| `space` | `op: "put"`, `space: {id, name, role}` | this device's person was put in a space (its people, lists and tasks follow) |
| `member` | `op: "put"`, `member: {space_id, person_id, name, role}` / `op: "delete"`, `space_id`, `person_id` | someone was put in a space, given another role, or left (if it is this device's person, the space's lists and tasks are gone for it) |
| `comment` | `op: "put"`, `comment: {id, task_id, text, by, by_name, created_ms, updated_ms}` / `op: "delete"`, `id`, `task_id` | a comment on a task of the space |
| `comments` | `task_id`, `items`, `error`? | the answer to `comments`: the task's comments, the oldest first (`error: "not_found"`: no such task for this person) |
| `team_result` | `request_id`, `op`, `ok`, `result` or `error` | the answer to `team`, to the asking device only |
| `profile_result` | `request_id`?, `ok`, `me` or `error` | the answer to `profile`, to the asking device only. `error`: `invalid`, `email_taken`, `internal` |
| `me` | `person_id`, `name`, `email` | this device's person changed their name or e-mail (on any of their devices, or over REST); the spaces they are in get a `member` put with the new name |
| `device_signed_in` | `device`, `person_id`, `person_name`, `via` (`email` or `invite`) | to owners: a device came in at once with an e-mailed code or a person invite |
| `team_plan_changed` | `task_id`, `day` (`YYYY-MM-DD` or `null`) | this device's person changed their own My day for a task (on any of their devices) |
| `team_order_changed` | `task_id`, `rank` or `view`, `sort` | this device's person changed their own order ([task-order.md](task-order.md)) |
| `team_invites_changed` | — | this device's person was invited to a space, or accepted an invite: ask `invites_list` again |
| `assistant_chat_result` | `request_id`, `ok`, `messages` or `error` | the answer to `assistant_chat`, to the asking device only |

### From a device

| `t` | Fields | What the hub does |
|---|---|---|
| `hello` | `platform`, `app_version`, `accepts: [command names]`, `install`? (below) | keeps them; commands outside `accepts` are not sent to this device |
| `event` | `kind: "note"`, `data: {app,title,text,key,reply}` | to the others |
| `event` | `kind: "call"`, `data: {state,app,name,number}` | to the others; `state`: `ringing`, `missed`, `end` |
| `event` | `kind: "battery"`, `data: {level,charging}` | keeps it; tells the others when a threshold is crossed |
| `event` | `kind: "mixer"`, `data: {apps: [...]}` | to the others |
| `settings` | `data: {key: value}` | merges, sends `settings` to all |
| `command` | `to`, `name`, `args` | to `to`: a device id, `others`, `computers`, `phones`, `all` |
| `media` | `data` or `null` | to the others |
| `timer` | `action`: `start`, `pause`, `stop`, `skip`, `phase`, `config`, `set` | applies, sends `timer` to all |
| `task` | `op: "put"`, `task: {id,title,done,done_at_ms,created_ms,updated_ms,due_ms}` (and, from a device of the Tasks screen, `list_id`, `note`, `due_date`, `due_time`, `plan_day`, `remind_at_ms`, `remind_repeat`, `column_id`) / `op: "delete"`, `id`, `updated_ms` | keeps the newer if the person may change the task; fields not sent stay as they are; a time more than a minute ahead of the hub's clock is taken as now |
| `list` | `op: "put"`, `list: {id, name, position?, updated_ms, space_id?, columns?}` | makes or renames a list (the device makes its id, as for tasks), and with `columns` sets its board columns (see Board columns below); keeps the newer if the person may change lists there; a new one with no `space_id`, or `null`, goes to their default list's space, one with a `space_id` they may change lists in goes there, and any other is dropped; a rename with `null` keeps the list where it is; sends `list` to the space's devices. `op: "delete"`, `id`, `updated_ms`, `request_id`? (with `list_delete` in `team_capabilities`): deletes the list and its tasks (their comments, files and plan entries) if the person may change lists there and it is not their default list; a delete not newer than the list's last change is ignored, and one of a list that is gone (or not theirs to see) is fine; answers with `list_result` |
| `comment` | `op: "put"`, `comment: {id, task_id, text, created_ms?, updated_ms}` / `op: "delete"`, `id` | makes a comment (the device makes its id; up to 10,000 characters) or edits or deletes one of its person's own; only on a task the person may change; the space hears of it |
| `comments` | `task_id` | answers with `comments` |
| `team` | `op`, `request_id` (up to 128 characters), and the op's fields | a team operation as this device's person (see Team and assistant below); answers with `team_result` |
| `assistant_chat` | `op`, `request_id` (up to 80 characters), `text`? | the hosted assistant (see Team and assistant below); answers with `assistant_chat_result` |
| `rename` | `name` | renames this device |
| `profile` | `name`?, `email`?, `request_id`? | changes this device's person: `name` trimmed, 1 to 40 characters; `email` checked and lower-cased, `""` removes it; one someone else has is `email_taken`. Answers with `profile_result`, then sends `me` to every device of the person |

### Commands

Each device decides what it runs: dangerous ones (`power`, `open`, `file`, `key`, `clip`) need the person's
yes on that device unless they allowed that sender for it.

| `name` | `args` | Runs on |
|---|---|---|
| `reject`, `answer`, `silence` | — | phone: a call |
| `find` | — | phone: rings loudly |
| `reply` | `key`, `text` | phone: answers a notification |
| `media` | `action`: `play_pause`, `next`, `previous` | where it plays |
| `volume` | `level` 0–100 or `step` ±N, `mute` | computer |
| `mixer` | `action`: `list`, `set`, `mute` | computer; answers with a `mixer` event |
| `dnd` | `on` | computer |
| `lock` | — | computer |
| `open` | `url` (http/https) | any |
| `clip` | `text` | any |
| `file` | `id`, `name`, `size` | any: downloads `/v1/files/<id>` |
| `key` | `key`: `next`, `previous` | computer: slides |
| `power` | `action`: `sleep`, `shutdown` | computer |

### Shared settings

| Key | Default | Meaning |
|---|---|---|
| `focus_quiet` | `true` | during focus: Do Not Disturb on phones, no pop-ups on computers |
| `battery_low` | `20` | tell the others at this level (0: never) |
| `battery_full` | `80` | tell the others when charged to this (0: never) |
| `look` | — | the Android app's look, the same on every phone |

### Timer and tasks

`state`: `{"phase":"idle|focus|short_break|long_break","running","ends_at_ms","started_at_ms","remaining_ms",
"duration_ms","completed_sessions","config":{...}}` — times in ms UTC; a device corrects for its clock with
`server_ms`. Task ids are UUIDs; the larger `updated_ms` wins; deletions are kept 30 days.

A task, as the hub sends it, has protocol 2's seven fields and then those of the Tasks screen:

- `list_id`, `note` and `version` (it grows with every change).
- `due_date` (`YYYY-MM-DD`) and `due_time` (`HH:MM` on the hub's clock, or `null`). For devices that know only
  `due_ms`, the hub keeps that as the same moment: a due date without a time is midnight there. A device that
  sends only `due_ms` changes the due date only if the moment differs from the one it was given.
- `plan_day`: the date the task is in My day of (not its due date).
- `remind_at_ms`: its reminder, apart from the due date. At that moment the hub sends a `note` event with code
  `reminder` and `args: {title, task_id}`. With no reminder, a task with a due time is reminded at its due time,
  as before.
- `remind_repeat`: `null`, `daily`, `weekly`, `monthly` or `yearly`. When a repeating reminder goes off, the hub
  moves `remind_at_ms` to the next time on its wall clock (the due date stays) and sends the task again.
- `pinned`; `tags` (up to 20, each trimmed and at most 32 characters, each once); `subtasks`
  (`[{id, title, done, position}]`, up to 100, ids made by the device; the whole list is the newer put's).
- `assignee_ids`: people who may change tasks in the space; others are dropped without a word. Someone newly assigned
  gets a `note` with code `assigned` and `args: {title, task_id, by}` (`by`: the name of whoever assigned them).
- A reminder rings for the assignees. With none, it rings for whoever set it; at the due time, for whoever made the
  task.
- `attachments` (`[{id, name, size, mime, created_ms, by}]`): kept by the hub; a put's `attachments` is ignored.
- `column_id`: its board column (see Board columns below).
- `rank`: its place in the order made by hand, or `null` ([task-order.md](task-order.md)).
- A note may be 60,000 characters long.

A device sees, and is told about, only the tasks of the spaces its person is in (the person picked when the device was let in;
devices from before belong to the first person). Programs use the REST API and MCP on the hub's API port ([api.md](api.md)), not this
socket.

### Board columns

With `board_columns` in `team_capabilities`, a list has `columns: [{"id", "name"}]`, in display order (`[]`: the
list has no columns), and a task has `column_id`: one of its list's columns, or `null`. A client shows a task whose
`column_id` is `null` or unknown in the first column.

A device's `list` put:

- without a `columns` key (or with something other than an array) leaves the columns as they are, so older clients
  never wipe them;
- with an array, replaces them all: names are trimmed and cut to 40 characters and empty ones dropped; ids are at
  most 64 characters, a repeated id drops the later column, and a column with no id (or an empty one) gets one from
  the hub; at most 12 columns are kept;
- from a viewer of the space is ignored whole, as before.

When a column id disappears, every live task of the list whose `column_id` is not one of the columns left moves to
the first column left (or to `null` when none is left). The hub bumps each one's `updated_ms` and `version` and
sends a `task` put for it to the space, then the `list` put.

A device's `task` put:

- with `column_id` sets it; a value that is not one of the task's list's columns becomes `null`;
- without it leaves the column as it is;
- that moves the task to another list sets `column_id` to `null`, unless the same put gives a column of the new
  list.

Over REST and MCP: [api.md](api.md) (`PATCH /api/v1/lists/{id}`, `update_list`, and `column_id` on tasks).

### Team and assistant

`welcome.team_capabilities` tells what this hub offers this device; a hub without it is older and has none of
this, so a device keeps these features off:

```json
{"team": true, "personal_plan": true, "list_delete": true, "board_columns": true, "profile": true,
 "person_invites": true, "invite_email": false, "assistant_chat": false}
```

- `team`: the `team` message below, and `team_result` / `team_invites_changed`.
- `personal_plan`: `plan_list` and `plan_set`, and `team_plan_changed` ([personal-plan.md](personal-plan.md)).
- `task_order`: `rank` on tasks, `welcome.order`, and the ops `task_move`, `day_rank_set` and `sort_set`
  ([task-order.md](task-order.md)).
- `list_delete`: a device may delete lists (`list` `op: "delete"`); show "Delete list" only when it is there.
- `board_columns`: lists have board columns and tasks a `column_id` (see Board columns below). Send `columns` and
  `column_id` only when it is there.
- `profile`: the `profile` message and `me`. (`welcome.me.email` being there tells the same.)
- `person_invites`: the `person_invite_*` team ops (see Inviting a new person).
- `invite_email`: the hub can send invitations by email (`invite_email`; [workspace-email.md](workspace-email.md)).
- `assistant_chat`: the hosted assistant is set up for this device's person ([hosted-assistant-chat.md](hosted-assistant-chat.md)).
  For anyone else `assistant_chat` answers `not_configured`.

`team` operations (`op`, the fields it needs, and `result` on success):

| `op` | Fields | `result` |
|---|---|---|
| `plan_list` | — | `[{task_id, day}]`: this person's own My day |
| `plan_set` | `task_id`, `day` (`YYYY-MM-DD` or `null` to clear) | `{task_id, day}`; also `team_plan_changed` to the person's devices |
| `space_create` | `name` | `{space_id, list}`: the person owns the new space; `space` and `member` follow |
| `invite_create` | `space_id`, `person_id`, `role` (`editor` or `viewer`) | the invite `{id, space_id, person_id, invited_by, role, expires_ms, space_name}`; the invitee's devices get `team_invites_changed`. Only space owners, and only people who already share a space with the inviter; anyone else, or no such person, is `not_found` |
| `board_invite_create` | `list_id`, `email` or known contact `person_id`, `role` (`editor` or `viewer`) | Requires `team_capabilities.board_invites` and workspace ownership. Returns `{"status":"processed"}`. Matching accounts receive `team_invites_changed`. Never substitute `invite_create`. |
| `member_role` | `space_id` (or `board:<list_id>`), `person_id`, `role` | Requires `team_capabilities.member_manage`. `{space_id, person_id}`; a space owner gives a member, or a board's guest (`editor` or `viewer`), another role; `member` follows. It never puts anyone in |
| `member_remove` | `space_id` (or `board:<list_id>`), `person_id` | `{space_id, person_id}`; a space owner takes a member or a board's guest out, or the person leaves; `member` `op: "delete"` follows |
| `invites_list` | — | the person's pending invites. Board invitations have a `list_id` and the board title in `space_name`. Accept with `invite_accept` to receive a group scoped to one board (`board:<list_id>`) |
| `invite_accept` | `invite_id` | `{space_id, joined}` |
| `invite_revoke` | `invite_id` | `{}` (the space's owners) |
| `invite_email` | `space_id`, `email`, `role` | `{status: "queued"}` |
| `invite_email_claim` | `code` | `{space_id, joined}` |
| `person_invite_create` | `name`, `email`?, `space_id`?, `role`? | `{id, code, link, expires_ms, emailed}` (see Inviting a new person) |
| `person_invites_list` | — | the pending person invites (all to a hub owner's device, else the person's own) |
| `person_invite_revoke` | `invite_id` | `{}` |

Errors (`ok: false`): `not_found`, `forbidden`, `invalid`, `email_taken`, `internal`, and for email
`mail_unavailable`, `mail_failed`, `mail_rate_limit`. A `team` without a `request_id` is ignored.

`assistant_chat` ops are `capabilities`, `history` and `send` (with `text`); only `t`, `op`, `request_id` and
`text` are allowed (anything else is `invalid`). The answer may take up to 15 s and comes when it is ready, while
the socket goes on as usual; a device has one request at a time, and another meanwhile is answered `busy`. Errors:
`invalid`, `not_configured`, `busy`, `provider_unavailable`.

## Moving from protocol 1

A hub that still has the old setup token (`ONDAERO_HUB_TOKEN_FILE`) also listens on the plain port 47800 and keeps
`POST /v1/register` and the first hub's GET lines. A device that connects there gets `welcome.tls` and moves to
TLS, pinning that fingerprint (the line it learnt it on was already authenticated by its own token). When every
device moved, set `ONDAERO_HUB_PLAIN=0` (or remove the token file): the plain port and the old requests close.

`ONDAERO_HUB_PLAIN=0` keeps the token file, so a phone set up only by `ONDAERO_HUB_PHONE_FILE` (an automation, not
the Ondaero app) can still be asked to reject a call. The Ondaero apps send the phone's notifications, calls and
batteries as protocol 2 `event`s and device updates, and they leave the first hub's line alone while protocol 2 is
up.

### Sign in on a PC with a phone

Cloud hubs that advertise `qr_signin` in /v1/info accept JSON POST /v1/qr-signin.
The PC sends action `start`, name and app_version, receiving id, secret, check and expires_in (180 seconds).
Only `ondaero://pc/v1/<id>` goes in the QR. Keep the separate secret in memory and out of URLs.
A signed-in owner scans it and sends `preview` with id to its own server, compares name and check,
then explicitly sends `approve` or `deny` with id and check. No account is selected by the PC.
The PC sends id and secret for `poll` (pending, denied, or ready with a masked account label),
`cancel` or `finish` after local confirmation. Only a successful finish adds the device and returns
the normal approved payload with the account email. Expired or reused requests return 404.

## Opt-in personal routines

A phone owner gets eligible device IDs, busy and active flags in welcome.routine. One phone publishes
a small next-action state with t=routine, op=publish and a list of peers. Only Windows, GNOME and web
owner devices belonging to that same person may be selected. The next action contains title, key,
phase, at (milliseconds), auto, done and total. An unselected peer receives no summary. Clear removes
the route. Disabling a peer sends it a null state.

Selected PCs may send start, resume or shutdown when auto is on. Clients send done, skip or later
with the current key and a fresh id. The server supplies time and authenticated sender. The phone
acknowledges routine_event by id with its next publish and asks for pending events with pull=true
after reconnect. At most 32 outstanding events, maximum replay age 15 minutes. A summary expires
after 48 hours without refresh. Device authentication also covers GET /v1/routine (private, no-store)
and POST /v1/routine (actions only, 409 on stale or denied requests). An accepted action is pending
until the phone publishes its new state. Team feeds and calendars receive no routine events.
