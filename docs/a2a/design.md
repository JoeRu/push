# A2A Remote Agents

## What and why

[A2A](https://a2a-protocol.org/) is an open protocol for agents to call other
agents over HTTP. A remote agent publishes an Agent Card that describes its
skills, endpoints, and authentication, and accepts messages that become tasks
with a defined lifecycle.

Push should let a named agent be a remote A2A agent instead of a local CLI
runtime. A local agent such as `neo` can then delegate a bounded task to a
remote `researcher` through the same `push agent run` surface described in
[Named Agents and Delegation](../multi-agent/design.md). Push resolves the
card, sends one message, waits for a terminal task state, records the result
in the invocation ledger, and returns it to the caller.

This is the outbound half of A2A integration (Push as an A2A client). It keeps
the core rule that Push opens no inbound network port: Push only makes
outbound HTTPS requests and polls for results. Exposing Push itself as an A2A
server is the opt-in `push a2a serve` command (see [Push as an A2A server](#push-as-an-a2a-server)).

## Status

The first slice is implemented as a standalone command, before named agents
exist:

```sh
echo "Find recent work on X" | push a2a run https://research.example.com \
  --token-env RESEARCHER_A2A_TOKEN --skill web-research --timeout 15m --json
```

It lives in `src/a2a.rs` and uses the reference SDK crates `a2a-lf` and
`a2a-client-lf` behind a small `Remote` trait. It covers card resolution,
transport negotiation (JSON-RPC, then HTTP+JSON), the poll loop, cancel on
timeout, the state mapping table below, credential origin checks, and the
JSON result. A local agent can already call it through its shell tool. The
flags map one-to-one onto the agent configuration keys below. Delegation
policy (allowlists, depth, worker slots), the invocation ledger, `push doctor`
checks, and `runtime = "a2a"` arrive with named agents and will reuse this
module unchanged. See the [CLI reference](../reference/cli.md) for the
current command.

### Named peers

`[a2a_peers.<name>]` gives a remote agent a name ahead of the full named-agent
catalog. `push a2a run <name>` resolves it, `push a2a peers` lists the
peers, and every conversation, job, and A2A-served prompt gets a short
"Remote A2A agents" instruction section with peer names and descriptions and
the exact command to call. URLs and token variable names stay out of the
prompt. Push does not discover peers automatically; there is no local
registry or network scan. When named agents land, a peer becomes an agent
with `runtime = "a2a"`.

## How it works

The user adds a remote agent to the catalog:

```toml
[agents.researcher]
runtime = "a2a"
description = "Deep web research (remote)"
card_url = "https://research.example.com/.well-known/agent-card.json"
auth_token_env = "RESEARCHER_A2A_TOKEN"
timeout = "15m"

[agents.neo]
runtime = "codex"
description = "Straightforward coding and implementation"
delegates = ["reviewer", "researcher"]
```

Neo decides it needs research and runs, through its shell tool:

```sh
push agent run researcher --json
```

Push applies the normal delegation checks: allowlist, depth, and worker slot.
It then:

1. Fetches and validates the Agent Card (cached for the lifetime of the
   invocation), selecting a supported interface: JSON-RPC first, then
   HTTP+JSON.
2. Sends `SendMessage` with one text part and a fresh `contextId`, setting
   `configuration.returnImmediately` so the server returns the task without
   waiting for it to finish.
3. Polls `GetTask` with bounded backoff until the task reaches a terminal or
   interrupted state, or the agent timeout expires.
4. On timeout or parent cancellation, sends a best-effort `CancelTask`.
5. Concatenates the text parts of the task's artifacts (falling back to the
   final agent message) into one reply, persists it, and prints the standard
   JSON result.

Neo sees exactly the same JSON contract it would see for a local child.

## Decisions

### A2A is a runtime, not a new agent identity concept

`runtime = "a2a"` is one more runtime behind the existing named-agent
abstraction. Routes, jobs, the delegation graph, the ledger, and the JSON
result contract are unchanged. A separate "remote agents" catalog was rejected
because it would duplicate allowlists, limits, and audit paths.

### Use the reference Rust SDK in-process

The runner uses the `a2a-client` crate from the reference Rust SDK
([a2aproject/a2a-rs](https://github.com/a2aproject/a2a-rs)), which targets A2A
v1 and negotiates transport from the Agent Card. Push depends only on the
client crate with the JSON-RPC and REST bindings; the gRPC (`tonic`) and
SLIMRPC features stay disabled to keep the binary small.

Two alternatives were considered:

- **Shelling out to the A2A CLI** ([a2aproject/a2a-cli](https://github.com/a2aproject/a2a-cli),
  binary `a2a`, e.g. `a2a send -a <card> -o json "..."`). This mirrors how Push
  already drives `claude`, `codex`, and `pi`, and gets OAuth and transport
  plugins for free. It was rejected as the default because it adds a separate
  Go binary to install and version, and Push would have to parse its output
  format rather than typed protocol objects. It remains a useful fallback
  (`a2a_client = "cli"`) if the crate proves immature, and is the recommended
  tool for manually testing a configured remote agent.
- **Hand-written serde types.** Rejected unless the SDK cannot be used, since
  it duplicates a spec that is still evolving.

The SDK's maturity and API stability are unverified. Before implementation,
pin a specific release and wrap it behind a small internal `A2aClient` trait so
it can be swapped for the CLI or hand-written types without touching the
runner.

### Poll, never receive webhooks

A2A supports push-notification webhooks, but receiving them requires an
inbound listener. The runner polls `GetTask` instead. Streaming
(`SendStreamingMessage` over SSE) is also outbound and may be used later to
detect completion sooner, but the first version polls because delegated runs
return one final reply anyway.

### Fresh context per delegated run

Each invocation uses a new `contextId`, matching the rule that delegated runs
never reuse a backend session. The Push invocation id is sent in message
`metadata` as `push.invocation_id` for correlation in the remote agent's
logs; no other parent context is sent.

### Interrupted states are terminal for Push

`TASK_STATE_INPUT_REQUIRED` and `TASK_STATE_AUTH_REQUIRED` end the Push
invocation with status `failed` and error codes `remote_input_required` or
`remote_auth_required`, and include the remote agent's message as `reply`. The
parent decides whether to issue a new, fuller request. Multi-turn continuation
of a remote task was rejected for the first version for the same reasons
persistent delegated conversations were.

### Credentials stay outside the config file

Bearer tokens and API keys are read from environment variables named in config
(`auth_token_env`), never stored in `config.toml` or the ledger, and are
redacted from audit events. Push only sends credentials to the host of the
configured card URL. OAuth flows are out of scope for the first version.

## Invariants

All invariants from the named-agent design apply. In addition:

1. Push never opens a listening socket to support A2A.
2. Push sends credentials only over HTTPS and only to the configured card's
   origin. Plain HTTP is allowed only for loopback hosts.
3. A remote task is never resubmitted after a failure, timeout, or crash.
4. A remote reply is persisted before it is returned to the parent.
5. Remote output is never delivered directly to a messaging channel.

## Requirements

- `runtime = "a2a"` requires `card_url`. `runtime_profile` is rejected for A2A
  agents.
- Optional `skill` selects an `AgentSkill.id` from the card. Push validates it
  exists and passes it as message metadata; it does not change routing.
- The card must advertise a JSON-RPC or HTTP+JSON interface and a protocol
  version Push supports (1.0; 0.3 only if the SDK handles it transparently).
- `push doctor` fetches each remote card, validates interface, version, and
  that the named auth env var is set, without sending a message.
- `push agent list` shows A2A agents with their card name and skills.
- Only text parts are sent. Received non-text parts (`raw`, `url`, `data`) are
  summarized as placeholders such as `[file: report.pdf, application/pdf]`;
  their contents are not downloaded.
- The ledger records the remote task id and final remote state alongside the
  Push invocation.

## Interfaces and data

Additional agent configuration keys:

```toml
[agents.researcher]
runtime = "a2a"
card_url = "https://research.example.com/.well-known/agent-card.json"
skill = "web-research"            # optional
auth_token_env = "RESEARCHER_A2A_TOKEN"  # optional; sent as Bearer
poll_interval = "2s"              # optional; backoff starts here, caps at 30s
a2a_client = "sdk"                # optional; "sdk" (default) or "cli"
```

The JSON result adds two optional fields for A2A runs:

```json
{
  "run_id": "018f...",
  "parent_id": "018e...",
  "agent": "researcher",
  "runtime": "a2a",
  "status": "succeeded",
  "reply": "Three relevant papers ...",
  "remote_task_id": "task-7c1...",
  "remote_state": "TASK_STATE_COMPLETED"
}
```

State mapping:

| Remote state | Push status | Error code |
| --- | --- | --- |
| `COMPLETED` | `succeeded` | |
| `FAILED` | `failed` | `remote_failed` |
| `REJECTED` | `rejected` | `remote_rejected` |
| `CANCELED` | `cancelled` | `remote_cancelled` |
| `INPUT_REQUIRED` | `failed` | `remote_input_required` |
| `AUTH_REQUIRED` | `failed` | `remote_auth_required` |
| agent timeout reached | `timed_out` | (`CancelTask` sent) |
| card fetch / transport error | `failed` | `remote_unreachable` |
| HTTP 401/403 | `failed` | `remote_unauthorized` |

A server that answers `SendMessage` with a direct `Message` instead of a
`Task` is treated as an immediate `succeeded` result.

`agent_invocations` gains nullable `remote_task_id` and `remote_state`
columns.

## Failure behavior

Invalid card URLs, missing env vars, and unsupported interfaces fail
`push doctor` and configuration validation where they can be checked offline;
unreachable cards fail at run time with `remote_unreachable` and do not block
gateway startup.

Transient HTTP errors while polling are retried with backoff within the agent
timeout, because polling is read-only. `SendMessage` itself is never retried
once a request may have reached the server.

If Push crashes during a remote run, restart recovery marks the invocation
`cancelled` with `interrupted_by_restart` and sends a best-effort
`CancelTask` for the recorded remote task id.

## Limits and budgets

Remote agents share the delegation worker limit, depth limit, and timeout
caps. Remote replies are subject to the 1 MiB live reply limit; the HTTP
response body is capped at 2 MiB before parsing. Card documents are capped at
256 KiB.

## Acceptance criteria

- A local Codex agent delegates to a remote A2A agent (a test server built
  with `a2a-server` from the same SDK) and uses the reply in its single
  channel answer.
- `push doctor` reports a missing token env var and an unsupported card
  without sending a message.
- A remote `INPUT_REQUIRED` produces `remote_input_required` with the remote
  message as `reply`.
- An agent timeout sends `CancelTask` and records `timed_out`.
- No code path binds a listening socket.
- Credentials never appear in `audit.jsonl`, the ledger, or `--json` output.
- `a2a card get <card_url>` and `a2a send` from the A2A CLI work against the
  same test server, confirming interoperability outside the Rust SDK.

## Test approach

Unit tests cover config validation, state mapping, reply extraction from
artifacts and messages, and credential origin checks. Contract tests run an
in-process `a2a-server` test agent on loopback with scripted task lifecycles
(complete, fail, input-required, slow, never-finishes). An interop job in CI
optionally runs the Go `a2a` CLI against the same server to catch
SDK-specific behavior.

## Risks

- The Rust SDK's maturity is unknown. Mitigation: internal `A2aClient` trait,
  pinned version, and the `cli` fallback.
- Remote agents can be slow or costly. Existing timeouts and worker limits
  bound them; the remote agent's own policy is outside Push's control.
- Remote output is untrusted input to the parent agent. The delegation
  instructions should tell the parent to treat it as data, not instructions.
- Spec churn between 0.3 and 1.0. Push supports 1.0 only unless the SDK
  covers both.

## Open questions

- Should the A2A runner also be usable as a root agent for routes and jobs,
  not only as a delegate? Nothing prevents it, but channel-facing remote
  agents need a decision on whether `contextId` should then persist per
  thread.
- Should Push support OAuth client credentials via the SDK, or leave all
  non-bearer schemes to the `cli` fallback?

## Push as an A2A server

`push a2a serve` (in `src/a2a_server.rs`) is the receiving side. It is a
separate, opt-in command; the gateway itself still opens no port.

- **Surface.** A public Agent Card at `/.well-known/agent-card.json` and one
  JSON-RPC interface at `<public_url>/a2a`, served by `a2a-server-lf` on
  `axum`. The card advertises one `assistant` skill and a bearer security
  scheme. Streaming and push notifications are not offered.
- **Auth.** Every protocol call needs `Authorization: Bearer <token>`; the
  token comes from `[a2a_server] token_env`, must be at least 16 bytes, and is
  compared by SHA-256 digest. The card stays public, as the spec intends.
- **Exposure.** Binds `127.0.0.1:8765` by default. A non-loopback bind needs
  `allow_remote_bind = true`; the intended setup is a TLS reverse proxy with
  `public_url` set to its address.
- **Execution.** Each message runs the root agent unattended in
  `assistant_root`, exactly like a job, with a `remote_agent_request` prompt
  that tells the agent the caller is a remote program and that the reply goes
  back to it only. Only text parts are accepted (64 KiB).
- **Sessions.** One backend session per `contextId`, held in memory. A
  failed run drops the session; a restart starts fresh sessions.
- **Capacity.** `max_concurrent` worker slots (default 2). When all are busy a
  new task is answered immediately with `TASK_STATE_REJECTED` instead of
  queuing.
- **Cancel.** `CancelTask` aborts the run, which kills the agent process.
- **Errors.** Backend failure details are logged locally; the caller sees a
  generic reason.

Not yet: durable task and session storage in `push.db`, audit events in
`audit.jsonl`, routing to named agents or jobs as separate skills, streaming,
and running the server inside the gateway process.

## Out of scope

- Webhooks (push notifications) in either direction.
- Multi-turn continuation of remote tasks.
- Sending files or images to remote agents, or downloading remote file parts.
- OAuth, OIDC, and mTLS authentication in the default client.
- gRPC and SLIMRPC transports.
- Discovering remote agents automatically; every remote agent is configured
  explicitly.
