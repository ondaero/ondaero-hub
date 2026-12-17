# Private Hub assistant chat

Hub binds chat to the authenticated device's internal person ID. Paired devices of that person share history. Workspace membership does not grant access and clients cannot supply a person ID, provider URL, credential or command. History is volatile, up to 20 messages; process restart clears it. No task or file is added automatically.

## Operator provisioning (Linux systemd)

Disabled unless the Hub service environment explicitly includes `ONDAERO_HUB_ASSISTANT_OPENAI_PERSON=<internal-person-id>` (the earlier name `ONDAERO_ASSISTANT_OPENAI_PERSON` still works). One mapped person per Hub process in this release. Set an encrypted systemd credential named `ondaero-openai` for the service through your existing secret-store workflow (`LoadCredentialEncrypted=`); never put the secret directly in environment, source, client settings or chat. Hub only looks for the exact regular file `ondaero-openai` in systemd's absolute `CREDENTIALS_DIRECTORY`; a symlink, missing file, group/world permissions or invalid contents fail startup when explicitly enabled. Linux provisioning is intentional. The legacy plain device listener must be disabled or startup refuses the opted-in config. Deploy and restart only with operator approval; remove mapping or revoke the provider key to disable it.

The provider is fixed to [OpenAI Chat Completions](https://developers.openai.com/api/reference/resources/chat) at `https://api.openai.com/v1/chat/completions` using [GPT-4.1 mini](https://developers.openai.com/api/docs/models/gpt-4.1-mini). Requests use verified TLS, no redirect handling, 15-second deadline, limits on payload/output, and generic errors without upstream bodies or keys. `store:false` avoids opting in to API response storage; this is not a statement of zero retention. Only prompts and bounded history deliberately sent from this chat are sent upstream. The real provider was not called in local tests.

## Device WS

- `{"t":"assistant_chat","op":"capabilities","request_id":"r1"}` returns `assistant_chat_result` with `ok:true, configured:true, provider:"openai"` for the configured person. Treat `not_configured` as off and avoid presenting an online/chat-ready status from device discovery.
- `{"t":"assistant_chat","op":"send","request_id":"r2","text":"question"}` submits a chat turn. On success the result echoes the ID and contains `messages` as `[{role,text}]`. Do not automatically resend on timeout: request IDs are for correlation, not durable idempotency.
- `{"t":"assistant_chat","op":"history","request_id":"r3"}` reads that person's bounded history. Results go to the requesting device only; other paired devices refetch when opened. Generic errors: `invalid`, `not_configured`, `busy` or `provider_unavailable`. A failed provider request does not append a turn.
- The client UI must disclose the provider and send only when the user takes an explicit action. Adding task context needs a preview and original Hub ACLs. Task mutations require a separate confirmation plus current task ID/version and ACL check. File-working Codex and Claude Code stay on the local origin. The Hub adapter does not execute providers' shell/file calls or run coding agents.

## Review build with workspace email

The SMTP invitation and hosted chat switches are independent and off by default, and neither is usable over legacy plaintext device connections. SMTP provisioning follows [workspace email](workspace-email.md); chat uses the systemd credential and person mapping above. Test each with synthetic data before enabling either in an existing Hub.

Task assistance is a separate feature: accept only a task explicitly selected by the authenticated caller, check existing task ACLs, preview the exact fields before provider submission, and return a structured draft. Apply a draft only after explicit confirmation, checking the exact task ID, version and current write permissions again. Model output must never be treated as authorization or an executable command. This review build does not implement that workflow.
