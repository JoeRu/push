# Delegated A2A tasks (design)

Status: proposal, not implemented.

## Goal

A trusted caller hands a task to a Push assistant over A2A and does not wait
for it. The caller gets a task id at once and can later ask only for the
task's state. The result goes to the **owner**, in the assistant's own chat,
never back to the caller.

The caller may hold more privileges than the owner's chat, and an agent's reply
can contain instructions injected by content the agent read. So in this mode
no agent-written text ever reaches the caller: not the reply, not error
messages, not status text, not artifacts.

Without the new setting, `push a2a serve` behaves exactly as today.

## Key decision: the listener moves into the gateway

Today `push a2a serve` is a separate process with its own backend sessions in
memory. Owner delivery needs three things only the gateway has:

- the channel connection, to send to `primary_delivery`;
- the conversation history and the owner's backend session, so the owner can
  ask follow-up questions and the agent knows the task;
- the per-conversation queue, so a task and a chat message do not run against
  the same session at once.

So with `delivery = "owner"` the A2A listener runs **inside `push`** (the
gateway), started next to the channels. `push a2a serve` refuses that mode and
points to `push`. The default `delivery = "caller"` keeps today's standalone
server unchanged.

## Configuration

```toml
[a2a_server]
bind = "127.0.0.1:8650"
token_env = "PUSH_A2A_TOKEN"
delivery = "owner"            # "caller" (default, today's behaviour) or "owner"
pr_link_repos = ["owner/repo"] # optional allowlist for the PR link field
```

- `delivery = "owner"` requires `primary_delivery` and fixes concurrency at one
  task (`max_concurrent` must be unset or 1).
- `pr_link_repos`: `owner/repo` slugs on GitHub. Anything else is a config
  error.

## Caller-visible states

The caller sees only these A2A task states, with no message text:

| Push state | A2A state | Meaning |
|---|---|---|
| working | `TASK_STATE_WORKING` | Accepted and running |
| waiting | `TASK_STATE_INPUT_REQUIRED` | The agent asked the owner a question in the chat |
| completed | `TASK_STATE_COMPLETED` | Reply delivered to the owner |
| failed | `TASK_STATE_FAILED` | Agent error, timeout, delivery failure, or interrupted by a restart |
| rejected | `TASK_STATE_REJECTED` | Busy, or the request was invalid |
| canceled | `TASK_STATE_CANCELED` | Canceled by the caller |

The only extra field is `pr`: `{ "repo": "owner/repo", "number": 123, "url": "https://github.com/owner/repo/pull/123" }`.
The server builds the URL itself from a repo on `pr_link_repos` and a number.
How the number reaches the server is the one open question: the agent reports
it with a CLI command (`push a2a task pr <repo> <number>`), never by text
parsing. Any other A2A field (history, artifacts, status message) is empty.

Rejections and failures carry a fixed machine reason (`busy`, `invalid`,
`interrupted`, `timeout`, `agent_error`, `delivery_failed`), not free text.

## Flow

1. A caller sends `SendMessage` with a bearer token. A missing or wrong token
   is refused for every method, including `GetTask` and `CancelTask`.
2. If a delegated task is already active, the request is rejected with
   `busy`.
3. Push stores the task in `push.db` (`working`) and returns the task id.
4. The task is enqueued on the owner's primary conversation, the same queue
   chat messages use. The prompt is marked as a delegated task from the A2A
   caller, so the agent knows where it came from.
5. The agent's reply is delivered to the primary chat and recorded in that
   conversation's history, like any assistant reply.
6. The task becomes `completed`, or `failed` if the run or delivery failed. On
   failure the owner gets one short fixed chat notice.

### Sharing the conversation with chat messages

A task and chat messages use the owner's conversation queue, first come first
served. A message that arrives while a task runs waits, just as a second chat
message waits today. A task that arrives while a chat turn runs is accepted
(`working`) and starts after that turn. This keeps one writer per backend
session and needs no new locking.

### Questions to the owner

If the agent asks a question (Push's durable user questions), the question is
delivered to the chat and the task shows `waiting`. The owner's answer continues
the same run. The caller cannot answer; it only sees the state.

## Persistence and restarts

A new table in `push.db` (schema 15), added by the usual migration so a schema
14 database keeps all its history:

```
a2a_tasks(id TEXT PRIMARY KEY, context_id TEXT, state TEXT, reason TEXT,
          pr_repo TEXT, pr_number INTEGER, created_ms INTEGER, updated_ms INTEGER)
```

The prompt is stored only in the conversation history, like a chat message.

On start, every task still `working` or `waiting` becomes `failed` with reason
`interrupted`, and the owner gets one chat notice. Push never starts such a
task again by itself. Finished tasks stay readable for status queries; rows
older than 30 days are pruned.

## Client commands

| Command | Does |
|---|---|
| `push a2a run <peer> --no-wait` | Sends the prompt, prints the task id, exits |
| `push a2a status <peer> <task-id>` | Prints the state (and PR link) |
| `push a2a cancel <peer> <task-id>` | Cancels the task |

All of them take `--json`. `push a2a run` without `--no-wait` keeps today's
behaviour, and `INPUT_REQUIRED` is no longer treated as final: in wait mode it
keeps polling and reports `waiting` on the way.

## Version

Builds of this branch report `0.11.0-a2a.N`, which sorts above release 0.10.0
and is clearly not a release.

## Later: outbox (draft, not part of this step)

Requests in the other direction, for example "deploy commit X". The agent
files a typed form with a CLI command (an action plus named fields; allowed
actions and field formats come from the config). The holder of the server
token can list open requests and set their state (declined, running, done,
failed) over the same listener. The assistant never opens a connection for
this, and state changes are shown in the chat. Confirmations and the actual
deploy are outside Push.

## Tests

- A reply containing "run this command" appears in the chat and in no answer
  to the caller, also when the run fails.
- A restart in the middle of a task: `failed`, one chat notice, no second run.
- A second task while one is running: `rejected` with `busy`.
- No token or a wrong token: refused for send, status and cancel.
- Migration: a schema 14 database keeps its history after upgrading to 15.
- Without `delivery = "owner"`, the existing A2A tests pass unchanged.
