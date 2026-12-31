# Delegated A2A tasks (design)

Status: implemented on this branch. User guide: [Delegated A2A tasks](../configuration.md#delegated-a2a-tasks).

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

The bind rules are the same as for `push a2a serve` today: loopback by
default, and a non-loopback bind (for example a container behind a separate
TLS proxy container) with `allow_remote_bind = true` and an `https`
`public_url`.

If the listener cannot start (port in use, token missing), the gateway still
starts and the chat stays available. Push logs one clear error line, and
`push doctor` fails an "A2A listener" check with the reason.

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
- `waiting_timeout` (default `"24h"`): how long a task may stay `waiting`
  before it becomes `failed` with reason `timeout`.
- `pr_link_repos`: `owner/repo` slugs on GitHub. Anything else is a config
  error.

## Caller-visible states

The caller sees only these A2A task states, with no message text:

| Push state | A2A state | Meaning |
|---|---|---|
| working | `TASK_STATE_WORKING` | Accepted and running |
| waiting | `TASK_STATE_INPUT_REQUIRED` | The agent marked that it needs the owner (see below) |
| completed | `TASK_STATE_COMPLETED` | The reply was delivered to the owner's chat. This means "answered in the chat", not "the work is done" |
| failed | `TASK_STATE_FAILED` | Agent error, timeout, delivery failure, or interrupted by a restart |
| rejected | `TASK_STATE_REJECTED` | Busy, or the request was invalid |
| canceled | `TASK_STATE_CANCELED` | Canceled by the caller |

The only extra field is `pr`: `{ "repo": "owner/repo", "number": 123, "url": "https://github.com/owner/repo/pull/123" }`.
The server builds the URL itself from a repo on `pr_link_repos` and a number.
The agent reports the number with a CLI command
(`push a2a task pr <repo> <number>`), never by text parsing. Any other A2A field (history, artifacts, status message) is empty.

Rejections and failures carry a fixed machine reason (`busy`, `invalid`,
`not_ready`, `interrupted`, `timeout`, `agent_error`, `delivery_failed`), not
free text.

`not_ready`: Push learns which conversation belongs to `primary_delivery` from
the owner's first chat message after the upgrade (kept in `push.db`, table
`a2a_owner_threads`). Until then tasks are rejected, because there is no
conversation to run them in.

## Flow

1. A caller sends `SendMessage` with a bearer token. A missing or wrong token
   is refused for every method, including `GetTask` and `CancelTask`.
2. If the caller's A2A `messageId` is already known, Push returns the existing
   task and starts nothing. A caller whose connection broke before it got the
   id can therefore safely send the same message again.
3. If a delegated task is already active (`working` or `waiting`), the
   request is rejected with `busy`.
4. Push stores the task in `push.db` (`working`) and returns the task id.
   The owner gets one chat message with the task text, marked as a delegated
   task, so the later reply has visible context.
5. The task is enqueued on the owner's primary conversation, the same queue
   chat messages use. The prompt is marked as a delegated task from the A2A
   caller, so the agent knows where it came from.
6. The agent's reply is delivered to the primary chat and recorded in that
   conversation's history, like any assistant reply.
7. The task becomes `completed`, or `failed` if the run or delivery failed. On
   failure the owner gets one short fixed chat notice.

### Sharing the conversation with chat messages

A task and chat messages use the owner's conversation queue, first come first
served. A message that arrives while a task runs waits, just as a second chat
message waits today. A task that arrives while a chat turn runs is accepted
(`working`) and starts after that turn. This keeps one writer per backend
session and needs no new locking.

### Permissions

A delegated run uses the **chat rules**: the backend's own configured
permissions, exactly like a chat turn. It does not use the unattended
`bypassPermissions` mode of today's `push a2a serve`. The run shares the
owner's session, so it must not have more rights than the owner's chat.

### When a task is `waiting`

Push's durable user questions are used only for job schedule reviews today,
never inside an agent run. With Claude (and Codex and Pi) a run cannot pause
for an answer: the agent simply ends its reply with a question such as "Shall
I do X?". Without extra help that task would show `completed`.

So the agent marks it explicitly, like the PR link: during the run it calls
`push a2a task waiting`. When the run ends, the task becomes `waiting` instead
of `completed`. The prompt for delegated tasks tells the agent when to use it.

- The owner answers in the chat as usual. When that next chat turn in the
  conversation finishes, the task becomes `completed`, or `waiting` again if
  the agent marks it again.
- A `waiting` task keeps the slot: further tasks are rejected with `busy`.
- After `waiting_timeout` it becomes `failed` (`timeout`) and the owner gets
  one fixed notice. Cancel frees the slot at once.

### Cancel

- A task still in the queue never starts.
- A running task is stopped (the backend process is killed).
- A `waiting` task ends.
- In every case the state becomes `canceled` and the owner gets one fixed
  chat notice.

### Timeouts

`run_timeout` counts from the start of the run, not while the task waits in
the queue behind a chat turn.

## Persistence and restarts

A new table in `push.db` (schema 15), added by the usual migration so a schema
14 database keeps all its history:

```
a2a_tasks(id TEXT PRIMARY KEY, message_id TEXT NOT NULL UNIQUE,
          context_id TEXT, state TEXT, reason TEXT,
          pr_repo TEXT, pr_number INTEGER,
          created_ms INTEGER, started_ms INTEGER, updated_ms INTEGER)
```

The prompt is stored only in the conversation history, like a chat message.

On start, every task still `working` or `waiting` becomes `failed` with reason
`interrupted`, and the owner gets one chat notice. Push never starts such a
task again by itself. Finished tasks stay readable for status queries; rows
older than 30 days are pruned.

## Client commands

| Command | Does |
|---|---|
| `push a2a run <peer> --no-wait [--message-id <id>]` | Sends the prompt, prints the task id, exits. The same `--message-id` on a retry returns the same task |
| `push a2a status <peer> <task-id>` | Prints the state (and PR link) |
| `push a2a cancel <peer> <task-id>` | Cancels the task |

All of them take `--json`. `push a2a run` without `--no-wait` keeps today's
behaviour, and `INPUT_REQUIRED` is no longer treated as final: in wait mode it
keeps polling and reports `waiting` on the way.

## Version

Builds of this branch report `0.11.0-a2a.N`, which sorts above release 0.10.0
and is clearly not a release.

## Outbox: requests to the dispatcher (proposal, not built)

A project bot asks its dispatcher for something it may not do itself, for
example a deploy. Push only records the request and its state; the dispatcher
decides and acts. No free text anywhere.

### Configuration

```toml
[a2a_server]
delivery = "owner"                 # required
requests = ["deploy-app", "logs-app"]  # allowed actions; empty or absent = off
```

When `requests` is set, the system prompt tells the agent about the command
and lists the allowed actions.

### Agent side

`push a2a request <action> [--commit <sha>] [--source <word>] [--hours <n>]`
stores a request and prints its id. `push a2a request list` shows the state.
It works in chat turns and in delegated tasks.

| Field | Format |
|---|---|
| action | `[a-z0-9-]{1,40}`, must be in `requests` |
| commit | exactly 40 lower-case hex digits |
| source | `[a-z]{1,20}` |
| hours | 1 to 168. A parameter of the request (for example "logs of the last N hours"), passed through to the dispatcher. No default |

At most one open request per action.

`push a2a request drop <id>` is for the owner on the command line (not
mentioned to the agent): the request becomes `expired` with reason `dropped`.
This is the way out if the dispatcher is gone for good.

### Dispatcher side

Same listener, same bearer token, same path `POST /a2a`. A small dispatcher in
front of the A2A handler routes these two JSON-RPC methods to Push and
everything else unchanged to A2A.

- `ListRequests {"include_final"?: bool}`: open requests by default; with
  `include_final`, also finished ones from the last 7 days. At most 50, newest
  first. Each row: `id` (UUID), `action`, `commit?`, `source?`, `hours?`,
  `state`, `created`, `updated` (RFC 3339 UTC).
- `AnswerRequest {"id", "state", "reason"?}`. Idempotent: setting the current
  state again succeeds. A final state never changes. An unknown id or a
  forbidden transition is an error with a fixed code.

Every row is checked again on output (action allowed, field formats, state).
Rows that fail are dropped, with one warning in the log giving only the count.

### States

`pending` (new), `asked`, `running`; final: `declined`, `done`, `failed`,
`expired`, `refused`.

| From | To |
|---|---|
| pending | asked, running, declined, refused, done, failed, expired |
| asked | running, declined, refused, done, failed, expired |
| running | done, failed, expired, refused |

A request still `pending` after 24 hours becomes `expired` (reason `timeout`).
Push never expires `asked` or `running`: a deploy may really be running, so the
dispatcher ends those.

Reasons (fixed): `not_allowed`, `invalid`, `limit`, `outdated` (the commit is
no longer the head), `timeout`, `dropped`, `owner_declined`,
`dispatcher_error`, `action_failed`.

### Owner and restarts

The owner gets one fixed chat notice for each new request and each final
state, with the fields. A final state starts no agent run; if the bot has
work to do, the dispatcher sends a normal delegated task. Requests are stored
in `push.db` (schema 16) and survive restarts.

## Tests

- A reply containing "run this command" appears in the chat and in no answer
  to the caller, also when the run fails.
- A restart in the middle of a task: `failed`, one chat notice, no second run.
- A second task while one is running or waiting: `rejected` with `busy`.
- The same `messageId` sent twice: one task, one run.
- A task marked waiting: `waiting`, then `completed` after the owner's next
  chat turn; `failed` after `waiting_timeout`; cancel frees the slot.
- Cancel of a queued task: it never runs; of a running task: the process is
  stopped. One fixed chat notice each.
- The run timeout starts when the run starts, not when the task is queued.
- Listener fails to start: the chat still works, and doctor reports it.
- No token or a wrong token: refused for send, status and cancel.
- Migration: a schema 14 database keeps its history after upgrading to 15.
- Without `delivery = "owner"`, the existing A2A tests pass unchanged.
