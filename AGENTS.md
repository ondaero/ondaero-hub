# Ondaero Hub: for AI agents

The hub (Rust, axum; SQLite or PostgreSQL): accounts, sync, the REST API and the MCP server. The only source of tasks.

**Tasks are in Ondaero.** Before any work read [docs/ai-collaboration.md](docs/ai-collaboration.md): take the task from
Ondaero, claim it, write the result back, and mark it done only when its acceptance criteria are met.

## Checks

```sh
cargo fmt --check
cargo clippy --all-targets
cargo test
# and once more on PostgreSQL 17, with a role that may make databases:
ONDAERO_TEST_POSTGRES=postgres://… cargo test
```

## Rules here

- Every query an outside token can reach reads through `actor.eyes` (the views `agent_access` and `agent_spaces`), so a
  forbidden space answers exactly as one that does not exist. A new operation needs a test for that in
  `tests/integrations.rs`.
- REST and MCP share `src/api/ops.rs`; do not write an operation twice.
- A migration that was released is never edited; add the next one. It must run on both databases.
- MCP never gets a tool that runs commands, SQL or administration.
- What changes on the wire goes into `docs/api.md`, `docs/mcp.md`, `src/api/openapi.json` and `CHANGELOG.md`.
- Keep what works: reuse what is there, change only what the task is about, follow the code around it.
- No tokens, codes or keys in Git, prompts, tasks or logs.
- Pushing, releasing and deploying need a person's yes.
