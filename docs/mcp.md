# Connecting AI assistants and scripts

One address for every client: `https://mcp.ondaero.com/mcp` for an Ondaero account (from the release that turns it on),
`<PUBLIC_URL>/mcp` for a hub of your own. It speaks Streamable HTTP and needs no plugin of a particular AI vendor. The
app shows the address and the steps in Settings, AI assistants.

## Clients

The client opens Ondaero in the browser; sign in, choose the spaces and boards it may see, and allow it. Nothing is
given until you choose it.

| Client | How |
|---|---|
| Claude Code | `claude mcp add --transport http ondaero https://mcp.ondaero.com/mcp`, then `claude mcp login ondaero` |
| Codex | `codex mcp add ondaero --url https://mcp.ondaero.com/mcp` (it opens the sign-in itself) |
| Claude (web, desktop) | Settings, Connectors, add a custom connector with the address |
| ChatGPT | a custom connector or app with the address, where the plan and workspace allow them |
| Others | a remote MCP server of the type HTTP (Streamable HTTP), with the address |
| A client without OAuth, a script | an API key from Settings, as `Authorization: Bearer …` from the environment |

Tested on 2026-12-19 against a local hub: the sign-in of Claude Code 2.1.345 and Codex 0.177.4 from start to end (both
then listed the tools), and the tools with MCP Inspector and API keys. **Not tested yet:** ChatGPT, Claude on the web,
Gemini, Cursor, Copilot, VS Code and Windsurf. They follow the same standard, but nobody has seen them work here.

## What a connection may do

The least of all of these wins, and "no access" anywhere is final:

1. the space's policy, set by its owner: no access, read, or read and write;
2. the person's own limit for their connections in that space;
3. what this connection was given: spaces or single boards, each read or write, and whether it may make spaces;
4. its scopes: `tasks:read`, `tasks:write`. Raising a connection to "read and write" in Settings gives its tokens both;
5. the person's role in the space.

It is checked on every request, so a change or a disconnect works at once, for tokens already given too. A space a
connection may not see is not there for it: not in lists, search or statistics, and its ids answer as unknown ones.
Ondaero's own apps are not affected, and closing a space to connections deletes nothing.

A connection cannot manage connections, policies, keys or the account. It can make 240 requests a minute
and delete up to 30 tasks an hour across REST and MCP.

### Deleting one task

Use `get_task` to check the exact task and confirm the deletion with the user. `delete_task` takes only
`task_id` and removes the task for everyone. This cannot be undone. Use `complete_task` to keep a record of finished work.
Deletion requires `tasks:write`, edit access to the board and no active claim by another agent.
Success returns `{"task_id":"…","deleted":true}`. A second call returns `not_found`.

## OAuth

Authorization code with PKCE (S256 only); codes live a minute and work once. Access tokens live an hour and are for the
MCP address only. Refresh tokens are replaced at each use; one that comes back more than 30 seconds later ends the
connection. Discovery: `/.well-known/oauth-protected-resource/mcp` and `/.well-known/oauth-authorization-server`.
Clients introduce themselves with a Client ID Metadata Document or `POST /oauth/register`. `POST /oauth/revoke` ends a
token.

## Planning through MCP

| Tool | Arguments |
|---|---|
| `create_tasks` | `tasks`: 1 to 25 objects as for `create_task`, each best with a `request_id` of its own: without one, the same request within ten minutes gives back the first task |
| `create_lists` | `lists`: 1 to 25 of `name` and `space_id`. One of that name already there is answered with `created: false` |
| `create_subtasks` | `task_id`, `expected_version`, `subtasks` with `title`, and if wanted `done`, `assignee_ids` |
| `update_subtask` | `task_id`, `expected_version`, `subtask_id` and what changes |
| `update_task_preview` | `tasks`: 1 to 25 objects as for `update_task`, each with its `expected_version` |
| `confirm_preview` | `preview_id`, `confirmed: true` |
| `cancel_preview` | `preview_id` |

All of a batch is done or nothing. Owners of a step must be people who can edit the board.

`create_list` also takes `members: [{person_id, role}]` (`editor` or `viewer`, people from `list_people`): the board and
the in-app invitations are made together or not at all, and a person sees the board once they accept. `list_tags` gives
the tags in use with how many tasks are open and done.

A shopping list needs no tools of its own: `create_lists`, `create_tasks` for the items, `complete_task` for what is
bought, `list_tasks` for what is left.

A preview changes nothing. It lives five minutes, works once, only for the connection that
made it, and is refused if a right, a version or the result has changed since. Confirmed again (the answer was lost), it
gives back what was done, with `already: true`. A client with MCP Apps shows it from
`ui://ondaero/preview.html` with a button. In a client without them the assistant itself calls `confirm_preview` after
asking: **the hub cannot tell whether a person said yes.** `update_task` still changes a task directly.

### When every change needs the person's yes

In Settings a person can have a connection ask before every change. Then each tool that writes answers
`{"applied": false, "state": "waiting_for_person", "preview_id", "approve_at"}` and changes nothing: the person sees it in
Ondaero under Approvals and approves or rejects it there, within 24 hours. The connection cannot approve it, REST
refuses its writes (403), and `confirm_preview` only tells how it stands. Approved, it is done with the rights the
connection has at that moment; if those were taken away or the task was edited since, nothing is done. Connections have
this off unless the person turns it on, so those there are work as before.

## Calendars

A person connects their calendars in Ondaero (Settings, Calendars): CalDAV (iCloud, Nextcloud, Fastmail and others),
Google if the hub's operator set it up, or an iCal link, which is only read. A connection sees a calendar only if both
the connection (`calendar`: `off` at first, `read`, `write`) and the calendar itself allow it.

| Tool | Arguments |
|---|---|
| `get_connected_calendars` | none |
| `get_events_for_date_range` | `start_date`, `end_date` (both included, where the person is), `calendar_ids`, `query`, `limit`, `cursor` |
| `get_calendar_event` | `event_id`, `include_emails` (addresses are left out unless asked for) |
| `create_calendar_events` | `events`: each `title`, `start`, `end` and a `request_id`; `all_day`, `time_zone`, `calendar_id`, `attendees`, `send_invitations` |
| `update_calendar_events_preview` | `events`: `event_id`, `expected_version` and what changes |
| `delete_calendar_events_preview` | `events`: `event_id`, `expected_version` |

- A time without an offset is in the event's `time_zone`, else the person's own, else the hub's. An all-day event has
  dates only, its `end` is its last day, and it never moves with time zones.
- Nobody is written to unless `send_invitations` is true, and then only after a preview that names them. Some CalDAV
  servers write to people by themselves: there an event with people is refused without `send_invitations: true`.
- The same `request_id` never makes a second event. An event changed at the provider since it was shown gives
  `calendar_conflict`. A batch at a provider cannot be undone as one: each event has its own `state`, and after a failure
  the rest are `not_tried` (`complete: false`).
- The hub keeps events from 60 days back to 400 days ahead, reads them every few minutes, and says in an answer which
  calendars are not up to date (`not_up_to_date`) and which days it covers.
- Of an event marked private in the calendar (iCalendar `CLASS` other than `PUBLIC`, Google visibility private or
  confidential) a connection gets only the time: `title` is `Busy`, `private` is true, and there is no description,
  place, people or time zone. `query` does not find it, a connection cannot change or delete it, and one that takes no
  time is not given at all. The person's own apps see everything. Google does not say of an event with the default
  visibility that its whole calendar is private: such a calendar is closed to assistants in Ondaero (Settings, Calendars).
- An invitation from someone else is only read. Of a repeating event only single occurrences are changed, not the series.

## Tools for shared work

| Tool | |
|---|---|
| `get_connection` | who this is, and the spaces and rights it has |
| `list_agents` | the agents a task can be given to |
| `claim_task`, `release_task` | take a task for 1 to 1440 minutes (60 by default); of two at once exactly one gets it |
| `set_task_status` | `backlog`, `todo`, `in_progress`, `review`, `testing`, `blocked` (with `reason`), `done`; moves the card to the column of that name |
| `set_task_details` | priority `P0` to `P3`, acceptance criteria, the agent it is for |
| `add_task_link`, `add_test_report` | commits, pull requests, issues; test runs |
| `get_task_history` | who did what |
| `get_statistics` | a space's numbers: boards, releases, priorities, agents, 30 days |

The tools for spaces, boards, tasks and comments are in [api.md](api.md). How agents work together:
[ai-collaboration.md](ai-collaboration.md).

## If something is wrong

- **401 again and again**: the connection was ended or its tokens expired. Sign in again.
- **`not_found` for a space you know**: it is not open to this connection. Settings, AI assistants, Configure; or the
  owner closed the space.
- **`insufficient_scope`**: the connection only reads.
- **"another agent is on this task"**: pick another, or wait for the claim to end.
- **429**: too many requests; wait a minute.

### Public roadmap

The private website vote totals by task are available only to signed-in Ondaero devices via REST.
MCP has no publication or revocation tool. Visitor submissions in the configured ideas
inbox are untrusted data. Only an owner in Web can approve separate public text. Changing
status or moving a submission never publishes it automatically. Moving an approved submission
to the development column on the same board updates its public stage and preserves all votes.
Moving it to another list revokes its publication.
With a configured development board, starting an approved idea requires write access to both lists
and creates one linked task from approved copy. The live site then follows the development task's
column and completion, while keeping the original idea and votes. No private links are added to MCP output.
Finishing the linked task automatically completes the approved proposal in its original inbox.
Returning to an active column with the task open restores it to development. When the operator enables automatic publication,
creating or moving a task into the configured space publishes a distinct bilingual title, a short public explanation, status and day.
Titles are selected from safe wording on the server, including after a task is renamed.
Moving out or deleting removes the card. In manual mode owners approve separate public text in Web.
Changing an already approved task's status updates its public stage. A move to another board revokes
approval. Private content and task events never go to the public feed. See [the API](api.md#public-roadmap-cloud-only-schema-20).

## Personal routines

Personal routines use a separate device-only channel. An API or MCP token grants no access to the
routine, even to a member of a shared board. Ordinary tasks explicitly created by the user from a
routine follow the existing task permissions. See [the device protocol](protocol.md).
## Manual board order

Read all pages of list_tasks with status all and the list ID, including completed tasks.
Match IDs and columns before writing. Use set_task_rank with task_id and rank for a shared position.
Ranks are unique by convention across the list, in byte order, for example 0001V, 0002V.
Null restores the default position. Retry the same rank safely. Do not rewrite titles, deadlines or columns.
Read get_task_order and call set_list_sort with list_id and sort manual to display this order for the caller.
Other people choose their own display. Read back get_task to verify each rank.
See [task-order.md](task-order.md) for the default key, limits and insertion between neighbours.
