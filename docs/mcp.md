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
