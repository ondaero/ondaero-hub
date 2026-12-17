# Changelog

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
