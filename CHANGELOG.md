# Changelog

## Unreleased

- Cloud hubs: the built-in assistant answers with `gpt-6-luna`, reasoning off. OpenAI shuts `gpt-4.1-mini` down on
  14 January 2027.
- API keys can also send notifications to other people: a space's owner chooses them from the space or one of its boards
  (`notify_people`), and each of them may turn a key off for themselves (`/api/v1/notifications/sources`). Migration 27.
  A key may name some of them for one notification (`person_ids`; `GET /api/v1/notifications/people` tells whom it may).
- Cloud hubs: with `ONDAERO_HUB_PUBLIC_USAGE=1`, `GET /v1/usage` tells anyone how many people have an account, are online
  and were seen in the last week. Three numbers, off by default.
- API keys can send notifications to their person's devices: `POST /api/v1/notifications` (`title`, `text`, `list_id`).
  Each key needs the person's permission for it (`notify`, off by default). Migration 26.

- Cloud hubs: `POST /v1/email-code` answers 429 `rate_limited` once an address was mailed its three codes an hour or
  ten a day. It answered 202 and sent nothing, so people waited for a letter that never came. This 429, the one for a
  client that asks too often and the one for too many wrong codes say in how many seconds to try again (`retry_after`,
  `Retry-After`).

- Cloud hubs: an optional sign-in for app store reviewers, one address with a lasting code (`ONDAERO_HUB_REVIEW_EMAIL`,
  `ONDAERO_HUB_REVIEW_CODE`). Off by default; it opens only an account of its own.

- Completing a linked development task now closes the approved proposal and moves it to the
  completed column. Reopening development restores the proposal to the active board.

- Schema 23 links approved suggestions to a dedicated development board. Moving a suggestion into
  development creates one task using only reviewed copy. The website follows that task with the original votes.

- Approved suggestions now follow their board stage and retain their votes throughout development.

- Ondaero devices can read website vote totals for accessible roadmap lists and rank suggestions in Web.

- **Privacy:** assistants and API tokens no longer see what private calendar events are about, only that the time is
  taken; they cannot find them by text, change or delete them. Migration 25 has every calendar read again; until then
  its events count as private.
- **Security, self-hosted hubs:** the devices of different people no longer see one another. Before, someone invited to
  the hub got the notes of everyone's devices and could send them commands (`reply`, `lock`). Commands, notes, presence,
  media, files, the timer and the shared settings now stay with their person. Hub owners still list, rename and remove
  every device (`GET /v1/devices` gives them `person_id`), but `welcome.devices` has only the person's own. To give
  someone a file use `/v1/transfers`. Also in 0.10.1.
- **Security, cloud hubs:** when an account's e-mail changes, the earlier address is told and can take the account back
  for 7 days (`/v1/email-undo`): every device, API token and connected assistant is then signed out. Until then the code
  that deletes the account goes to that earlier address. Also in 0.10.1.
- Schema 22 adds an optional private suggestions inbox, owner-approved community ideas and anonymous roadmap votes.
- Personal routines can share the next action and exchange acknowledged PC events with selected owner devices.
  This optional device channel is independent of board access, REST personal access tokens and MCP.
- MCP: set_task_rank, set_list_sort and get_task_order for shared task positions and personal sorting.

- Tasks in an order made by hand: shared on a list or board (`rank`, `POST /tasks/{id}/move`), each person's own in My
  day, and a choice per view between by hand and by due date ([task-order.md](docs/task-order.md)). Older apps keep
  working and leave the order as it is. Migration 24.
- Calendars: a person connects CalDAV, Google or an iCal link; the hub reads them and gives their events to the person's
  apps and, where the person allows it, to assistants (six MCP tools, `GET /calendars…`). Changes and invitations are
  shown first. Migration 21.
- A connection can be made to ask the person before every change (`approval`): they decide in Ondaero, with no way
  around over MCP or REST. Previews outlive a restart, can be cancelled, and a repeated `confirm_preview` gives back what
  was done instead of an error.
- Dates and times are read in the person's own time zone, which they can choose (`PATCH /me` with `time_zone`).
- `create_list` invites people to the new board (`members`); `list_tags` and `GET /tags`.
- Public roadmap cards include short English and Russian explanations chosen without reading task notes.
- Automatic roadmap titles distinguish individual tasks in both languages and stay consistent across pages and filters.
- Cloud operators may opt in to automatic roadmap cards with fixed bilingual topics, stages and UTC dates. Added stage filtering.
- Schema 20 adds an opt-in public roadmap for cloud hubs. Only space owners can approve or revoke separate public text.
- MCP makes up to 25 tasks or lists at once (`create_tasks`, `create_lists`), changes single steps (`create_subtasks`,
  `update_subtask`) and shows task edits before they are applied (`update_task_preview`, `confirm_preview`). Steps may
  have owners (`assignee_ids`). `column_id` filters tasks by board column, on REST too.
- MCP `delete_task(task_id)` deletes one task for everyone. It uses the same permissions, agent claims and
  hourly limit as REST. The tool is marked destructive.

- PostgreSQL 17 for a cloud hub (`ONDAERO_HUB_DATABASE_BACKEND=postgres`, `ONDAERO_HUB_DATABASE_URL`); a self-hosted
  hub keeps SQLite and needs no new setting. `ondaero-hub import-sqlite` moves everything, compared table by table;
  devices keep their tokens. `export-sqlite` is the way back. Schema 18.
- **Before updating a cloud hub that has a SQLite file, set `ONDAERO_HUB_DATABASE_BACKEND=sqlite`**: a cloud hub no
  longer picks a database by itself and does not start without it.
- Files in an S3-compatible bucket (`ONDAERO_HUB_FILES=s3`, `ondaero-hub files move`).
- `/metrics`, `/livez`, `/readyz` on a port of their own (`ONDAERO_HUB_METRICS_PORT`), `ondaero-hub healthcheck`.
- A second hub on the same PostgreSQL database waits and takes over.
- A device that reads too slowly or sends too much is let go; it connects again by itself.
- While the database is away the hub answers 503 and goes on when it is back.
- Fixed: the answer to a refused upload could be lost; a device let in could see its request as still waiting; an open
  socket used 256 KiB of buffers.
- Outside integrations (MCP clients, API tokens) get spaces and boards one by one, to read or to change. A space's owner
  and each member can close it to them; the strictest rule wins, and a closed space answers as one that does not exist.
  Every connection is listed with its history and can be ended at once. Tokens from before keep what they had.
  A connection allowed only to read can be raised to change things later, without connecting anew.
- OAuth on a cloud hub: the person allows a client on the website and chooses what it sees. Codes work once, also across
  a restart; a copied refresh token ends the connection. `ONDAERO_HUB_MCP_URL` gives MCP an address of its own.
- For agents sharing a board: claim a task for a while, status, priority, acceptance criteria, links, test reports,
  history and statistics, over MCP and REST. `create_list` makes a board with columns, and no second one of the name.
- At most 240 requests a minute and 30 deleted tasks an hour for each integration.
- A new token of a cloud hub no longer manages invites or changes the account. On a hub of one's own, a token that was
  cut to some spaces no longer opens the OAuth page. Migration 19.
- A device that signs in again (its app installed anew) is the same device with a new token, not a second one, when it
  says the same `install` (`/v1/email-signin`, `/v1/join`, `hello`). Migration 18.
- `DELETE /api/v1/tasks/{id}`. API tokens: at most 50 working ones per person, listed with the device they were made
  on; an API token may revoke only itself.
- For assistants: how a team is doing in one answer (MCP `team_overview`, REST `GET /spaces/{space}/overview`), and
  tasks by `space_id`, by `done_from` / `done_to` and of nobody (`assignee=none`).
- A cloud hub serves MCP at `/mcp`, with an API token made on a device (no OAuth yet); `team_capabilities.mcp` is true.
- Files to other people (`/v1/transfers`): offered to someone who shares a space or a board, and fetched only after
  they accept, by the device that did. Decline, take back, block; 24 hours to answer. Migration 15.
- Board guests can be given another role or taken off, and can leave (`board:<list_id>`); `member_role` and
  `member_remove` on the device socket.
- API tokens made on a device stop working when that device is removed. Tokens made before this are not tied to one.
- Uploads take their room before they start, so several at once cannot pass the limits. On a cloud hub a guest account
  keeps at most 50 MB, an account's files in transit at most 256 MB, and 1 GB of the disk stays free. An upload
  silent for a minute is dropped.
- On a cloud hub `PUT /spaces/{space}/members/{person}` no longer puts in people who did not accept an invitation.
- Cloud mode (`ONDAERO_HUB_MODE=cloud`), a hub run as a public service: accounts by six-digit e-mail codes (sign-up
  closed unless `ONDAERO_HUB_SIGNUP=open`); a new device of an account needs the code and a yes from one of the
  account's devices (or a second code a day later); every sign-in is mailed. Each account sees only its own
  devices, settings, timer and focus log, and only the people it shares a space with. Plain HTTP on one port
  behind trusted proxies, no discovery, setup, hub owner, MCP or OAuth. Verified e-mail changes, per-account
  storage (1 GB, 25 MB a file, 10 devices), account deletion and export, and an operator listener on 127.0.0.1
  with `ondaero-hub admin`. Migration 10. A database keeps its mode (`--force-mode` to change it). A
  self-hosted hub works as before. See the README and `docs/protocol.md`.
- Teams on the device socket: `team` operations (spaces, invites by person and by email, a person's own My day)
  answered with `team_result`, and `team_plan_changed` and `team_invites_changed`. `welcome.team_capabilities`
  tells a device what this hub offers it (`team`, `personal_plan`, `invite_email`, `assistant_chat`).
- A person's own My day in shared spaces over REST (`/api/v1/personal-plan`) and MCP (`list_personal_plan`,
  `set_personal_plan`); spaces, lists, comments and invites over MCP and REST.
- Workspace invitations by email through the host's SMTP (`ONDAERO_HUB_SMTP_*`), off unless set.
- A private hosted assistant chat for one person (`ONDAERO_HUB_ASSISTANT_OPENAI_PERSON` and a systemd
  credential), off unless set. Its answers no longer hold up the device's socket.
- Inviting by person id works only for people who already share a space with the inviter; anyone else is
  not found.
- A viewer adding a comment over REST or MCP gets 403.
- A list made on a phone with `"space_id": null` goes to the person's default space again.
- Lists can be deleted, with all their tasks (and the tasks' comments, files and plan entries): from a device
  (`list` `op: "delete"`, answered with `list_result`; `team_capabilities.list_delete`), REST
  `DELETE /api/v1/lists/{id}` and MCP `delete_list`. Owners and editors only; never a person's default list.
- Board columns, kept on the hub: a list's `columns` (`[{id, name}]`, at most 12) and a task's `column_id`, on
  the socket (`team_capabilities.board_columns`), REST (`PATCH /api/v1/lists/{id}`, `column_id` on tasks) and MCP
  (`update_list`, `column_id` in `create_task` and `update_task`). A list put without `columns` keeps them; the
  tasks of a deleted column move to the first column left. Migration 8.
- `PUT /api/v1/spaces/{space}/members/{person}` puts in only people who already share a space with the owner;
  anyone else is not found.
- Onboarding:
  - A new hub is set up from an app: the first code is now a setup code, good once for 24 hours and made again
    when it runs out while the hub has no devices; the log says "Setup code for Ondaero: … In the Ondaero app
    choose Set up a new hub." `POST /v1/setup` names the hub's first person and the hub (its name in `/v1/info`,
    the local network and the welcome from then on) and returns the owner device's token. `/v1/join` with the
    first code still works for older apps.
  - People have an optional e-mail (unique on the hub) and change their own name and e-mail: the `profile`
    message (`profile_result`, then `me` to their devices and `member` puts to their spaces), `PATCH
    /api/v1/me`, `ondaero-hub user rename` and `user email`. `welcome.me` has `email`.
  - Inviting a new person: the team op `person_invite_create` (an owner device, or the owner of the workspace)
    gives a 7-day code and an `ondaero://join` link, mailed when mail is set up; the device that uses it comes in
    at once as the new person, in the workspace if one was named. `person_invites_list`, `person_invite_revoke`.
  - Signing in with a code by e-mail: `POST /v1/email-code` (always 202) mails a person a code for 15 minutes; the
    device then joins at once as them. `/v1/info` and the local network answer carry `email_signin`. Owner
    devices get `device_signed_in`.
  - `welcome.team_capabilities` gains `profile` and `person_invites`.
  - Migration 9: `users.email` and `person_invites`.

## 0.10.0

- Tasks can be pinned, and have tags, subtasks (steps) and assignees. A note may be 60,000 characters long.
  On the socket these merge like the other fields, so older builds wipe nothing. In the API and MCP they can be
  filtered by.
- Teams:
  - shared spaces with owners, editors and viewers (`/api/v1/spaces`, `/api/v1/people`);
  - devices get `me`, `spaces` and `members`, and `space` and `member` messages;
  - the newly assigned get a note;
  - a reminder rings for the assignees, else for whoever set it;
  - the owner who lets a device in picks whose it is (someone on the hub, a new person, or their own);
  - `ondaero-hub device person` gives a device to another person.
- Files on tasks (`/v1/tasks/{id}/attachments`, `/v1/attachments/{id}`): 25 MB a file, 100 MB a task. Those who
  may change a task put and remove them; everyone who sees it reads them.
- Comments on tasks over the socket: `comment` and `comments`.
- MCP: `list_people`, and the new fields in `create_task`, `update_task` and `list_tasks`.
- Migration 3. Hubs 0.8 and 0.9 still run on the file and leave the new fields as they are.

## 0.9.0

- Devices make and rename lists over their socket (`{"t":"list","op":"put"}`), with ids of their own, as for
  tasks. The hub tells every device of the space.
- A reminder may repeat daily, weekly, monthly or yearly (`remind_repeat` on the socket, `reminder_repeat` and
  `repeat` in the API and MCP). When it goes off it moves on to the next time on the hub's wall clock, and the due
  date stays as it is.

## 0.8.0

- A tasks API: REST under `/api/v1`, with an OpenAPI description and curl examples in `docs/api.md`.
  - Lists, search and filters, with pages.
  - Create and edit tasks: errors name the field, a retry does not create a second task (`Idempotency-Key`),
    and an edit of an older version is a conflict.
  - Complete and reopen; My day; reminders.
- MCP over Streamable HTTP (2026-07-28 and the earlier handshake) at `/mcp`, with nine tools. MCP clients sign in
  with OAuth 2.1:
  - protected-resource metadata, PKCE, Client ID Metadata Documents or registration;
  - a one-time sign-in code from `ondaero-hub signin-code`.
- People, spaces and lists. A task has a list, a note, a due date with or without a time, a day in My day and a
  reminder, each kept apart. Dates do not move with time zones (`ONDAERO_HUB_TZ`).
- Devices get the new fields and `list` messages over the same socket. A device that does not know them keeps
  working, and what it does not send stays as it was.
- API tokens read only unless made to write (`ondaero-hub token add`). Every operation checks the token's person
  against the task's space; someone else's task is "not found".
- The API and MCP listen on 127.0.0.1:47803 only unless told otherwise. The hub logs neither tokens nor what
  tasks say.
- The database gains its first numbered migration. The Python hub and 0.7 still run on it.

## 0.7.0

- The hub is written in Rust: one static program, no Python to install. The protocol, the database and the
  certificate are the same, so devices keep their tokens and pins, and the Python hub can still take over the data.
- `ondaero-hub devices` lists the devices in the database; `ONDAERO_HUB_BIND` picks one address to listen on.
- A device removed from the hub sees close code 4001 on every system; a device's name is no longer emptied in the
  database by a rename to nothing.
- The Docker image holds only the program; the systemd unit is stricter.

## 0.6.0

- Devices join with a one-time code shown as a QR code and the yes of a device already in; the shared setup token
  is gone (kept only while devices move from protocol 1).
- TLS with the hub's own certificate, pinned by every device; joining proves both sides saw the same one.
- Hubs are found on the local network.
- Owners and members; removing a device ends its access at once; renaming.
- Commands carry ids and reach only devices that run them; devices say what they are and which version they run.
- The hub's own notes are in English with a code, so each device words them in its language.
- A total limit on stored files and an hourly clean-up; a clock running ahead no longer locks a task.
- Docker Compose and a systemd unit that needs no user of its own.
