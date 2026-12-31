# Configuration

Push owns one runtime root. `PUSH_HOME` selects it and defaults to `~/.push`.
The default config is `$PUSH_HOME/config.toml`. Pass `--config <path>` to use a
different file for a gateway, doctor, init, or job command.

```sh
push doctor
push
```

Paths beginning with `~` are expanded. Invalid values, unknown fields inside
provider sections, unsafe path overlap, and removed gateway permission settings
fail configuration load with an actionable error.

The path precedence is:

1. `--config` selects the config file when present.
2. `PUSH_HOME` selects the runtime root, even when `--config` selects a file elsewhere.
3. Explicit `state_path`, `database_path`, `audit_log_path`, and
   `jobs_run_dir` settings override their matching derived locations.
4. Without `PUSH_HOME`, Push derives the root from `HOME` as `~/.push`.

If neither `PUSH_HOME` nor `HOME` is available, commands that need
configuration fail with an instruction to set `PUSH_HOME`. Help and version
commands still work. Use distinct `PUSH_HOME` values to run isolated Push
installations. `assistant_root` is never derived from `PUSH_HOME`; keep the
assistant repository outside the runtime root.

Create the one assistant repository and persist its root before editing the
rest of the config:

```sh
push init ~/Code/assistant
```

For a new file, init writes a private, owner-only Telegram and Codex starting
point with empty `telegram.bot_token` and `telegram.allow_user_ids` values.
Fill both in before running Push. Push derives `SOUL.md`, `context/`, `evals/`,
and `jobs/` from `assistant_root`. At run time it composes separate Push policy,
user-owned identity, and resolved-path system sections in memory. It does not
write machine paths into the repository.

Root configuration, route, and primary-delivery tables do not
yet reject every unknown key. Use the documented names, then run `push doctor`;
do not assume a silent key changed runtime behavior.

## Minimal configuration

```toml
channel = "telegram"
agent = "codex"
assistant_root = "~/Code/assistant"

[telegram]
bot_token = "token-from-BotFather"
allow_user_ids = [123456789]
```

`channel` is the easiest single-provider setup. `agent` is `claude`, `codex`,
or `pi`. Push preserves backend permission settings for chats. Codex and Claude
jobs bypass interactive permissions so unattended runs can complete.

### Pi setup

Install Pi from [pi.dev](https://pi.dev/) and configure a model provider or
complete its authentication as the same user that runs Push. Confirm `pi
--version` works in the service environment, then select it:

```toml
agent = "pi"
```

Push finds `pi` through `PATH`, runs `pi --print --mode json`, and stores the
session ID from Pi's JSON event stream. It resumes the session with `--session`.
Clearing a conversation discards that
mapping, so the next turn creates a fresh Pi session. Push passes the composed
policy, identity, and path sections as system instructions, separate from the
untrusted fresh message context. Pi is not required unless the default backend,
an enabled route, or `jobs_agent` selects it.

## Channels

### iMessage

```toml
[imessage]
db_path = "~/Library/Messages/chat.db"
self_handles = ["you@icloud.com"]
allow_from = ["+15551234567"]
```

At least one `self_handles` or `allow_from` value is required when iMessage is
enabled. See the [iMessage guide](channels/imessage.md).

### Telegram

```toml
[telegram]
bot_token = "token-from-BotFather"
allow_user_ids = [123456789]
allow_chat_ids = []
```

At least one stable numeric user or chat ID is required. Keep the config file
private. `push init` creates new config files with mode `0600` on Unix. Set
`TELEGRAM_BOT_TOKEN` when an environment variable is a better fit. See the
[Telegram guide](telegram.md).

### Slack

```toml
[slack]
allow_user_ids = ["U012ABCDEF"]
```

Slack requires both `SLACK_APP_TOKEN` and `SLACK_BOT_TOKEN`, or the matching
`slack.app_token` and `slack.bot_token` values in the private config. At least
one exact Slack member ID is required. See the [Slack guide](slack.md).

### Delta Chat

```toml
channel = "deltachat"

[deltachat]
account_qr_env = "PUSH_DELTACHAT_ACCOUNT_QR"
allowed_fingerprints = ["FD22 7D9F 66EB 37DF AADC A4D8 34BE F796 E97E 95D0"]
```

Delta Chat trusts the sender's OpenPGP key, not the mail address. At least one
key fingerprint is required to run the channel; `push deltachat pair` prints
it. See the [Delta Chat guide](channels/deltachat.md).

Telegram voice notes are optional. Configure the shared voice provider with:

```toml
[voice]
openai_api_key = "your-api-key"
name = "cedar"
```

`OPENAI_API_KEY` remains available as a higher-priority override for CI and
service secret injection. `voice.name` is optional and defaults to `cedar`.
Supported names are `alloy`, `ash`, `ballad`, `coral`, `echo`, `fable`, `nova`,
`onyx`, `sage`, `shimmer`, `verse`, `marin`, and `cedar`. Without either API
key value, text remains fully available and voice notes get a helpful fallback.
See [Voice Messages](telegram.md#voice-messages).

### Run both providers

Use `channels` instead of `channel`:

```toml
channels = ["imessage", "telegram", "slack"]
agent = "codex"

[imessage]
self_handles = ["you@icloud.com"]

[telegram]
bot_token = "token-from-BotFather"
allow_user_ids = [123456789]

[primary_delivery]
channel = "telegram"
target = "123456789"
```

Each provider polls independently, keeps its own cursor, and replies through
the channel and exact conversation that originated the message. Failure in one
provider does not stop the other.

`primary_delivery` is the destination for scheduled job results. The channel
must be enabled and the target must appear in that channel's allowlist.
Telegram topic targets use `"<chat-id>:<topic-id>"`.
Slack primary targets use an allowlisted member ID such as `U012ABCDEF`.

## Routing

Routes can override the backend for a channel or exact thread:

```toml
[[routes]]
channel = "telegram"
agent = "codex"

[[routes]]
thread = "telegram:dm:123456789"
agent = "claude"
```

Precedence is:

1. exact thread or topic route
2. parent Telegram private-chat route for a topic
3. channel route
4. root `agent`

Thread keys are:

- `imessage:self:<handle>`
- `imessage:dm:<handle>`
- `telegram:dm:<chat-id>`
- `telegram:dm:<chat-id>:topic:<topic-id>`
- `slack:dm:<workspace-id>:<dm-channel-id>`

## Agent permissions

For chats, Push invokes Claude Code, Codex, and Pi without overriding their
sandbox, approval mode, or tool lists. Codex and Claude jobs bypass interactive
permissions because scheduled work has no operator available to approve
requests. Review [permissions and security](security.md) before enabling jobs.

## Settings reference

### Core

| Setting | Default | Purpose |
| --- | --- | --- |
| `channel` | `"imessage"` | Single enabled provider when `channels` is empty |
| `channels` | `[]` | Concurrent enabled providers |
| `agent` | `"claude"` | Default backend |
| `poll_interval` | `"3s"` | Delay between channel polls |
| `run_timeout` | `"10m"` | Maximum chat backend run time |

### iMessage

| Setting | Default | Purpose |
| --- | --- | --- |
| `imessage.db_path` | `~/Library/Messages/chat.db` | Messages database read by the macOS channel |
| `imessage.self_handles` | `[]` | Own handles accepted in one-to-one self chats |
| `imessage.allow_from` | `[]` | Other trusted one-to-one sender handles |

### Telegram

| Setting | Default | Purpose |
| --- | --- | --- |
| `telegram.bot_token` | `TELEGRAM_BOT_TOKEN` fallback | Private Bot API token; the environment value is used when this is omitted |
| `telegram.allow_user_ids` | `[]` | Trusted numeric sender IDs |
| `telegram.allow_chat_ids` | `[]` | Trusted numeric private-chat IDs |

### Slack

| Setting | Default | Purpose |
| --- | --- | --- |
| `slack.app_token` | `SLACK_APP_TOKEN` fallback | App-level Socket Mode token with `connections:write` |
| `slack.bot_token` | `SLACK_BOT_TOKEN` fallback | Bot token used for `auth.test`, replies, and progress |
| `slack.allow_user_ids` | `[]` | Trusted stable Slack member IDs |

### Delta Chat settings

| Setting | Default | Purpose |
| --- | --- | --- |
| `deltachat.rpc_server` | `deltachat-rpc-server` | Path or `PATH` name of the Delta Chat RPC server |
| `deltachat.account_qr_env` | unset | Environment variable with a `DCACCOUNT:` or `DCLOGIN:` code for `push deltachat setup` |
| `deltachat.addr` | unset | Mail address of an existing mail account; needs `password_env` |
| `deltachat.password_env` | unset | Environment variable with that account's password |
| `deltachat.display_name` | `Push` | Name your contacts see |
| `deltachat.allowed_fingerprints` | `[]` | OpenPGP fingerprints allowed to talk to Push; spaces and case are ignored |
| `deltachat.data_dir` | `$PUSH_HOME/deltachat` | Account database and keys |

Set either `account_qr_env` or `addr` with `password_env`. The secrets are read
only by `push deltachat setup`; the gateway uses the stored account.

### Voice

| Setting | Default | Purpose |
| --- | --- | --- |
| `voice.openai_api_key` | `OPENAI_API_KEY` fallback | Optional key for Telegram transcription and spoken replies; the environment value has priority |
| `voice.name` | `"cedar"` | OpenAI voice used for spoken replies |

### Delivery and routes

| Setting | Default | Purpose |
| --- | --- | --- |
| `primary_delivery.channel` | none | Enabled channel used for scheduled job results |
| `primary_delivery.target` | none | Allowlisted destination on the primary channel |
| `routes[].thread` | none | Exact channel-qualified thread key to match |
| `routes[].channel` | none | Enabled provider to match when no exact thread route wins |
| `routes[].agent` | required per route | Backend selected by the matching route |

### Local state

| Setting | Default | Purpose |
| --- | --- | --- |
| `assistant_root` | required for new setups | Canonical root of the one assistant repository; `SOUL.md`, `context/`, `evals/`, and `jobs/` are derived |
| `state_path` | `$PUSH_HOME/state.json` | Legacy JSON source retained for one-time cursor and session migration |
| `database_path` | `$PUSH_HOME/push.db` | Canonical history, jobs, delivery, channel cursors, and backend sessions |
| `audit_log_path` | `$PUSH_HOME/audit.jsonl` | Structured local audit log |
| `audit_log_content` | `false` | Include message and reply content in audit events |

### Jobs

| Setting | Default | Purpose |
| --- | --- | --- |
| `jobs_agent` | root `agent` | Default jobs backend |
| `jobs_max_timeout` | `"30m"` | Maximum accepted job timeout |
| `jobs_run_dir` | `$PUSH_HOME/run` | Local advisory locks |
| `jobs_max_workers` | `2` | Concurrent scheduled job workers |

### A2A peers

Named remote A2A agents. `push a2a run <name>` uses them, and when any are
configured Push lists their names and descriptions (never URLs or token
variable names) in the agent's instructions, so your assistant knows it may
delegate to them.

```toml
[a2a_peers.reviewer]
url = "http://127.0.0.1:8766"           # another local Push, or https://...
description = "Independent code review"
token_env = "REVIEWER_A2A_TOKEN"
# skill = "assistant"   timeout = "15m"   poll_interval = "2s"
```

| Setting | Default | Purpose |
| --- | --- | --- |
| `url` | required | Agent base URL or full card URL; `https`, or `http` on loopback |
| `description` | required | One line, at most 200 bytes, telling your agent when to use this peer |
| `token_env` | none | Environment variable with the bearer token for this peer |
| `skill` | none | Skill id the card must advertise |
| `timeout` | `15m` | Per-call timeout |
| `poll_interval` | `2s` | First poll delay |

Peer names are lowercase letters, digits, and hyphens. Command-line flags
override peer settings. The token variable must be set in the environment of
the process that runs your agent, for example the service unit.

### A2A server

Optional. With the default `delivery = "caller"` it is used only by
`push a2a serve`, and nothing listens unless that command runs. See
[Serving the assistant over A2A](#serving-the-assistant-over-a2a). With
`delivery = "owner"` the gateway (`push`) listens itself; see
[Delegated A2A tasks](#delegated-a2a-tasks).

| Setting | Default | Purpose |
| --- | --- | --- |
| `[a2a_server] token_env` | required | Environment variable holding the bearer token callers must send (at least 16 bytes) |
| `[a2a_server] bind` | `"127.0.0.1:8765"` | Listen address; must be loopback unless `allow_remote_bind = true` |
| `[a2a_server] public_url` | `http://<bind>` | Base URL advertised in the Agent Card, normally your HTTPS reverse-proxy address |
| `[a2a_server] allow_remote_bind` | `false` | Permit a non-loopback `bind` |
| `[a2a_server] name` / `description` | `"Push assistant"` | Agent Card name and description |
| `[a2a_server] timeout` | `run_timeout` | Per-request agent timeout |
| `[a2a_server] max_concurrent` | `2` | Concurrent remote requests (1–32); extra requests are rejected, not queued. Must be unset or `1` with `delivery = "owner"` |
| `[a2a_server] delivery` | `"caller"` | `"caller"`: the reply goes back to the caller (`push a2a serve`). `"owner"`: the reply goes to your primary chat and the caller sees only the task state |
| `[a2a_server] pr_link_repos` | `[]` | `owner/repo` slugs on GitHub for which the server may report a pull request link |
| `[a2a_server] waiting_timeout` | `"24h"` | How long a delegated task may wait for your answer before it fails |
| `[a2a_server] requests` | `[]` | Actions the assistant may request from its dispatcher; empty turns the [outbox](#requests-to-the-dispatcher) off. Needs `delivery = "owner"` |

Push validates that runtime state, locks, external config files, and job work
directories do not overlap in unsafe ways.
Runtime state and secrets must stay outside the Git-versioned assistant
repository.

Push also derives the Slack recovery inbox as
`$PUSH_HOME/state.json.slack-inbox.db` and uses `$PUSH_HOME/cache` for
disposable agent handoff files. When `state_path` is explicitly set, the Slack
inbox stays beside it as `<state_path>.slack-inbox.db` to preserve existing
installations.

## Serving the assistant over A2A

`push a2a serve` exposes your assistant to other agents through the
[A2A protocol](https://a2a-protocol.org/). It runs the root `agent` unattended
in `assistant_root`, with the same permissions as a job, and returns its final
reply to the caller only. Nothing is delivered to your chat channels. Each A2A
`contextId` keeps one backend session for the life of the process, so a caller
can hold a multi-turn conversation; restarting the server starts new sessions.

```toml
[a2a_server]
token_env = "PUSH_A2A_TOKEN"
public_url = "https://push.example.com"
```

```sh
export PUSH_A2A_TOKEN="$(openssl rand -hex 32)"
push a2a serve
```

The Agent Card is public at `/.well-known/agent-card.json`; the JSON-RPC
endpoint at `/a2a` requires `Authorization: Bearer <token>`. Anyone with the
token can drive your agent with its configured tools, so treat it like a
password and give it only to agents you trust.

Keep the loopback bind and terminate HTTPS in a reverse proxy. With Caddy:

```caddy
push.example.com {
    reverse_proxy 127.0.0.1:8765
}
```

With Traefik (file provider; assumes a `websecure` entry point and a
`letsencrypt` resolver):

```yaml
http:
  routers:
    push-a2a:
      rule: "Host(`push.example.com`)"
      entryPoints: [websecure]
      tls:
        certResolver: letsencrypt
      service: push-a2a
  services:
    push-a2a:
      loadBalancer:
        servers:
          - url: "http://127.0.0.1:8765"
```

`public_url` must match the proxy's address, because callers use the URL
advertised in the card. Check the setup from another machine with
`echo hi | push a2a run https://push.example.com --token-env PUSH_A2A_TOKEN`.

## Delegated A2A tasks

With `delivery = "owner"`, a trusted caller hands a task to your assistant and
does not wait for it. The caller gets a task id at once and can later ask only
for its state. The reply goes to **you**, in your primary chat, never back to
the caller. Use this when the caller has more privileges than your chat, or
when the reply may contain instructions the caller must not act on.

```toml
[primary_delivery]
channel = "telegram"
target = "123456789"

[a2a_server]
token_env = "PUSH_A2A_TOKEN"
public_url = "https://push.example.com"
delivery = "owner"
pr_link_repos = ["owner/repo"]
```

Start `push` as usual; it listens on `bind` next to the chat channels.
`push a2a serve` refuses this mode. The bind rules are the same as for
`push a2a serve`: loopback by default, or a non-loopback bind (for example a
container behind a separate TLS proxy container) with `allow_remote_bind = true`
and an `https` `public_url`. If the listener cannot start (port in use, token
missing), the chat keeps working, Push logs one error line, and `push doctor`
fails its "A2A listener" check.

Send the bot one chat message before the first task, so Push knows which
conversation is yours. Until then tasks are rejected with reason `not_ready`.

How a task runs:

1. You get one chat message with the task text, marked as a delegated task.
2. The task runs in your conversation, through the same queue as your chat
   messages, first come first served. A chat message that arrives during a task
   waits, and a task that arrives during a chat turn starts after it.
   `run_timeout` counts from the start of the run.
3. The run uses the same permissions as a chat turn, not the unattended
   permissions of `push a2a serve`.
4. The reply arrives in your chat and becomes part of the conversation, so you
   can ask follow-up questions there.

Only one delegated task is active at a time; another request is rejected with
reason `busy`. A caller that resends the same A2A `messageId` (for example after
a lost answer) gets the same task back, and nothing runs twice.

What the caller sees is only the state, never any text:

| State | Meaning |
| --- | --- |
| `working` | Accepted and queued or running |
| `waiting` | The agent asked you something and marked the task with `push a2a task waiting` |
| `completed` | The reply was delivered to your chat. It means "answered in the chat", not "the work is done" |
| `failed` | With a reason: `agent_error`, `timeout`, `delivery_failed`, or `interrupted` |
| `rejected` | With a reason: `busy`, `invalid`, or `not_ready` |
| `canceled` | Canceled by the caller, or stopped with `/stop` in the chat |

The only extra field is a pull request link. The agent reports it with
`push a2a task pr <owner/repo> <number>`, and the server builds the URL itself,
only for repositories in `pr_link_repos`.

A `waiting` task keeps the slot until your next chat turn in that conversation
finishes; then it becomes `completed`, or `waiting` again if the agent marks it
again. After `waiting_timeout` it fails with `timeout` and you get one notice.

Canceling (`push a2a cancel`): a queued task never starts, a running one is
stopped, and a waiting one ends. You get one fixed notice in the chat. Stopping
a run sends the agent SIGTERM so it can end its own commands; whatever it
started is killed after 5 seconds, including commands in their own session. A
running task reports `canceled` only once those processes are gone, so right
after `push a2a cancel` it may still show `working` for a few seconds. The same
applies to `/stop`, `run_timeout`, and shutdown, also for chat turns and jobs.

A task counts as `completed` only once its reply reached your chat. If the
chat cannot be reached, Push keeps retrying the delivery like any chat reply,
and the task stays `working` until then.

Tasks are stored in `push.db`. A task that a restart interrupts becomes
`failed` with reason `interrupted`, you get one notice, and Push never starts it
again by itself. Finished tasks stay queryable for 30 days.

## Requests to the dispatcher

The outbox lets your assistant ask the agent that sends it delegated tasks
(the dispatcher) for something it may not do itself, such as a deploy. Push
only records the request and tells you; the dispatcher decides and acts.

```toml
[a2a_server]
delivery = "owner"
requests = ["deploy-app", "logs-app"]
```

The agent runs `push a2a request <action>` with optional fields:

| Field | Format |
|---|---|
| `--commit` | exactly 40 lower-case hex digits |
| `--source` | 1 to 20 lower-case letters |
| `--hours` | 1 to 168, a parameter passed to the dispatcher, for example "logs of the last N hours" |

There is no free text. At most one request per action is open at a time, so
a second action (for example one that ends the first) can be requested while
the first runs.

The dispatcher uses the same listener, path, and bearer token as for tasks,
with two JSON-RPC methods:

- `ListRequests {"include_final": false}` returns up to 50 requests, newest
  first: `id`, `action`, `commit`, `source`, `hours`, `state`, `reason`,
  `created`, `updated` (RFC 3339, UTC). By default only open ones; with
  `include_final: true` also those finished in the last 7 days.
- `AnswerRequest {"id", "state", "reason"}` sets the state. Setting the
  current state again succeeds; a final state never changes. Errors come back
  as a JSON-RPC error whose `message` is `request_not_found`,
  `invalid_state`, `invalid_reason`, `request_final`, or `invalid_transition`.

States: `pending` (new), `asked`, `running`, and the final `declined`,
`done`, `failed`, `expired`, `refused`. From `running` only `done`, `failed`,
`expired`, or `refused` are allowed. Reasons: `not_allowed`, `invalid`,
`limit`, `outdated`, `timeout`, `dropped`, `owner_declined`,
`dispatcher_error`, `action_failed`.

You get one chat notice for each new request and each final state. A final
state starts no agent run; if there is work for the assistant, the dispatcher
sends a normal delegated task. A request still `pending` after 24 hours
becomes `expired` (`timeout`). Push never expires `asked` or `running`
requests, because the action may really be running; if the dispatcher is gone
for good, end one with `push a2a request drop <id>`.

Every value is checked again before it is listed or shown, because the agent
can write to `push.db`. Rows that fail are left out, and the log records only
how many.

## Complete example

```toml
channels = ["imessage", "telegram"]
agent = "codex"
assistant_root = "~/Code/assistant"
poll_interval = "3s"
run_timeout = "10m"

[imessage]
self_handles = ["you@icloud.com"]
allow_from = []

[telegram]
bot_token = "token-from-BotFather"
allow_user_ids = [123456789]

[primary_delivery]
channel = "telegram"
target = "123456789"

[[routes]]
thread = "telegram:dm:123456789"
agent = "claude"
```

Legacy flat channel fields remain accepted for migration, but new
configurations should use `[imessage]` and `[telegram]`. JSON configuration and
gateway permission fields are no longer supported. Configure permissions in
the selected agent instead.

Push resolves `claude`, `codex`, and `pi` through the service `PATH`. Configure
the backend's model in that backend rather than in Push. Telegram environment
tokens always use `TELEGRAM_BOT_TOKEN`; the iMessage reply marker is internal.

Legacy `assistant_dir` and `jobs_dir` settings remain compatible only when the
jobs path is exactly `<assistant_dir>/jobs`. For separate legacy paths, move
`SOUL.md`, context, and jobs under one directory and replace both settings with
`assistant_root`.

### Runtime path compatibility

Explicit `state_path`, `database_path`, `audit_log_path`, and `jobs_run_dir`
settings remain supported for the rest of the 0.x release line. Push does not
move or rewrite data at the database, audit, or run-lock paths. On startup,
Push imports an existing JSON file at `state_path` into `database_path` once,
records the import in the same SQLite transaction, and leaves the JSON
untouched as a recovery copy. After that commit, Push reads and writes cursor
and backend-session state only in SQLite. Do not edit the retained JSON
expecting live state to change.

A future removal of these settings would require an announced major release
and migration instructions. New installations should omit them and let
`PUSH_HOME` own the whole runtime layout.
