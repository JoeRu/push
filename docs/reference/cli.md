# CLI reference

Push has one gateway command, diagnostic and service commands, and a small set
of job commands. All commands accept `--config <path>` anywhere in the argument
list. The default is `$PUSH_HOME/config.toml`; `PUSH_HOME` defaults to
`~/.push`. `--config` changes only the selected config file, not the runtime
root.

| Command | Purpose |
| --- | --- |
| `push help`, `push --help` | Print command and option help without loading config or changing files |
| `push version`, `push --version`, `push -V` | Print the installed Push version without starting the gateway |
| `push init [path]` | Create and Git-initialize the one assistant repository; defaults to `./assistant` |
| `push` | Start the configured channel gateway and scheduler |
| `push doctor` | Validate config, paths, channel requirements, and required backend binaries |
| `push status` | Show whether the installed launchd or systemd gateway service is running |
| `push paths` | Show the resolved config, assistant, job, and runtime storage paths |
| `push reload`, `push restart` | Restart the managed gateway to load updated config |
| `push job validate` | Validate every installed job; exits non-zero if any are invalid |
| `push job list` | List valid and invalid jobs with backend or error |
| `push job show <name>` | Print the parsed installed job |
| `push job run <name>` | Claim and run one job in the CLI process |
| `push job runs [<name>]` | Print run and delivery history, optionally for one job |
| `push job reviews [<name>]` | Print schedule activation review state and exact revision metadata |
| `push deltachat setup` | Create and configure the Delta Chat account from `[deltachat]` |
| `push deltachat pair` | Print a Delta Chat invitation and wait for a contact to join; prints its key fingerprint |
| `push deltachat contacts` | List Delta Chat contacts, their key fingerprints, chat ids, and whether each is allowed |
| `push a2a serve` | Serve the assistant to other agents over A2A (opt-in, listens on `[a2a_server] bind`) |
| `push a2a run <peer\|card-url>` | Send a prompt from standard input to a remote A2A agent and print its final reply |
| `push a2a peers` | List the remote A2A agents configured under `[a2a_peers]` |
| `push a2a status <peer\|card-url> <task-id>` | Show the state of a remote A2A task |
| `push a2a cancel <peer\|card-url> <task-id>` | Cancel a remote A2A task |
| `push a2a task waiting` | Run by the agent: mark the running delegated task as waiting for the owner |
| `push a2a task pr <owner/repo> <number>` | Run by the agent: attach a pull request to the delegated task |
| `push a2a request <action> [--commit <sha>] [--source <word>] [--hours <n>]` | Run by the agent: ask the dispatcher for an allowed action |
| `push a2a request list` | Show open requests and those finished in the last 7 days |
| `push a2a request drop <id>` | End an open request yourself (state `expired`, reason `dropped`) |

Examples:

```sh
push init ~/Code/assistant
push help
push version
push doctor
push status
push paths
push
push reload
push job validate
push job run repo-review
push job runs repo-review
push job reviews repo-review
push deltachat setup
push deltachat pair
push deltachat contacts
echo "Summarize today's arXiv cs.AI papers" | push a2a run https://agent.example.com --json
```

Unknown commands and missing values fail with the accepted command forms. The
CLI does not currently provide shell completion or separate help pages for
subcommands. A `--help` flag anywhere in the argument list prints the global
help shown by `push --help`.

`push job validate`, `list`, and `show` never activate a schedule. Use
`push job reviews [<name>]` to inspect proposed, approved, rejected,
invalidated, and activated revisions, including their schedules, effective
backend, timeout, work directory, and delivery target. Activation decisions
are made by replying to the durable review question from the exact persisted
allowlisted channel identity that received it.

`push a2a run <peer|card-url>` sends one prompt to a remote
[A2A](https://a2a-protocol.org/) agent and waits for its final reply. The
target is either a peer name from
[`[a2a_peers]`](../configuration.md#a2a-peers), whose settings act as defaults
for the options below, or a URL. A URL may be the agent's base URL (Push
appends `/.well-known/agent-card.json`) or the full card URL. It must use `https`; plain `http` is accepted only for
loopback hosts. Push makes outbound requests only: it polls the remote task
and never opens a listening port. A URL target needs no Push configuration; a peer name loads it.

| Option | Default | Description |
| --- | --- | --- |
| `--token-env <VAR>` | none | Send the value of environment variable `VAR` as a bearer token, only to interfaces on the card's own origin |
| `--skill <id>` | none | Require this skill on the card and pass it as `push.skill` message metadata |
| `--timeout <duration>` | `15m` | Give up after this long and send a best-effort `CancelTask` |
| `--poll-interval <duration>` | `2s` | First poll delay; doubles up to 30 seconds |
| `--no-wait` | off | Return as soon as the remote accepted the task and print its task id |
| `--message-id <id>` | random | A2A `messageId` to send; resending the same id returns the same task instead of starting a second one |

The prompt is read from standard input and limited to 64 KiB. The process
exits zero only when the remote task completed. With `--json`, success and
failure both print one object on standard output:

```json
{
  "run_id": "6f1c...",
  "agent": "Research Agent",
  "runtime": "a2a",
  "status": "succeeded",
  "reply": "Three relevant papers ...",
  "remote_task_id": "task-7c1...",
  "remote_state": "TASK_STATE_COMPLETED"
}
```

`status` is one of `succeeded`, `accepted` (only with `--no-wait`), `rejected`,
`failed`, `timed_out`, or `cancelled`. A remote task that waits for input
(`TASK_STATE_INPUT_REQUIRED`) is not final: Push keeps polling until it ends or
the timeout expires. Non-success results add a stable `error` code
(`invalid_prompt`, `prompt_too_large`, `missing_credential`,
`invalid_card_url`, `unknown_skill`, `insecure_endpoint`, `unsupported_card`,
`remote_unreachable`, `remote_unauthorized`, `remote_error`, `remote_failed`,
`remote_rejected`, `remote_cancelled`, `remote_auth_required`, `output_too_large`, or `timed_out`) and a `message`.
Non-text remote parts are shown as placeholders such as
`[file: report.pdf, application/pdf, 1024 bytes]` and are not downloaded. See
the [A2A design](../a2a/design.md) for the full contract.

`push a2a status <peer|card-url> <task-id>` and `push a2a cancel <peer|card-url> <task-id>` take the same
target and `--token-env` as `push a2a run`. They print the task id, its state
(`working`, `waiting`, `completed`, `failed`, `rejected`, or `canceled`), the
machine reason, and a pull request link when the remote sets one. With
`--json`:

```json
{
  "task_id": "9b2e...",
  "state": "completed",
  "pr": {"repo": "owner/repo", "number": 42, "url": "https://github.com/owner/repo/pull/42"}
}
```

On error the object has `error` (`task_not_found`, `task_not_cancelable`,
`remote_unauthorized`, `remote_error`, or a connection code from `push a2a run`)
and `message`, and the process exits non-zero.

`push a2a task waiting` and `push a2a task pr <owner/repo> <number>` are for the
agent during a [delegated task](../configuration.md#delegated-a2a-tasks). They
apply to the task that is running or waiting and print its id. `pr` accepts only
repositories listed in `[a2a_server] pr_link_repos`.

`push a2a request action [--commit sha] [--source word] [--hours n]`,
`push a2a request list`, and `push a2a request drop id` use the
[outbox](../configuration.md#requests-to-the-dispatcher). The request command
prints the new request id; with `--json` it prints `{"id", "state"}`. It fails
if the action is not in `[a2a_server] requests` or a request for it is still
open. `drop` is meant for you, not the agent, when the dispatcher will not
answer any more.

`push a2a serve` is the only command that opens a listening port. It requires
an `[a2a_server]` section and runs until interrupted. See
[Serving the assistant over A2A](../configuration.md#serving-the-assistant-over-a2a).

`push reload` and its `push restart` alias target the service definitions documented by Push:
`com.owainlewis.push` under launchd on macOS and the `push.service` user unit
under systemd on Linux. The service definition controls its config path,
environment, and executable; `--config` does not override the service definition
for this command. `push status` reads the same service definition and also
ignores `--config`. Run `push doctor` separately when you want to validate those
settings from the current shell.

`push init` accepts an empty target, the selected config by itself, or a
complete existing assistant layout. It can also safely complete a partial
layout when the selected config already names that exact `assistant_root`.
It refuses unrelated partial non-empty directories, preserves user-owned
`SOUL.md` and `AGENTS.md`, persists one canonical `assistant_root`, and
initializes Git when needed.

Initialization also installs the versioned Push capability skill at
`skills/push/` and exposes that one directory through relative links under
`.agents/skills/` for Codex and Pi and `.claude/skills/` for Claude Code.
Repeating `push init` is safe. An unmodified managed copy is refreshed after a
Push upgrade; if the skill or an exposure link has diverged, Push leaves it
unchanged and reports how to move or restore the conflicting content.
User-created skills and global agent skills are not copied or managed.

## JSON contract

Pass the global `--json` option anywhere in the argument list to select the
version 1 JSON contract. Human-readable output remains the default. JSON mode is
available for:

- `help` and `version`
- `doctor`, `status`, and `paths`
- `job validate`, `job list`, `job show`, `job runs`, and `job reviews`
- `deltachat contacts`

Commands that start the gateway, change service state, scaffold files, or run a
job reject `--json`. This includes the gateway, `init`, `reload`, `restart`,
`job run`, `deltachat setup`, and `deltachat pair`. Config-loading inspection commands can still migrate the database
schema and capture the one-time upgraded schedule baseline. They do not start a
job or decide a schedule review, but they are not filesystem-state-free. Push
does not claim that an interrupted mutation is safe to retry when its outcome
is unknown.

A successful command writes exactly one JSON document and a trailing newline to
stdout. It writes nothing to stderr:

```json
{
  "schema_version": 1,
  "ok": true,
  "command": "paths",
  "data": {}
}
```

A failed command writes exactly one JSON document and a trailing newline to
stderr. It writes nothing to stdout:

```json
{
  "schema_version": 1,
  "ok": false,
  "error": {
    "category": "configuration",
    "message": "configuration not found at ~/.push/config.toml",
    "exit_code": 3,
    "retryable": false
  }
}
```

`error.details` is optional and contains command-specific structured evidence,
such as failed doctor checks or invalid jobs. `retryable` is optional. Push
omits it for unexpected failures where it cannot make an honest retry claim.
Diagnostic payloads report whether credentials are configured, never their
values. `job runs` reports content-presence booleans and omits stored result,
evaluation, and error text.

### Exit codes

The category strings and process exit codes are stable within schema version 1:

| Exit code | Category | Meaning |
| --- | --- | --- |
| `0` | success | The command completed |
| `2` | `invalid_input` | Arguments, names, or validated input are invalid |
| `3` | `configuration` | Config or configured local state is missing or invalid |
| `4` | `unavailable_dependency` | A required backend, service manager, or dependency is unavailable |
| `5` | `transient_transport` | A transport failed in a way Push knows is safe to retry |
| `6` | `conflict` | Current state conflicts with the requested operation |
| `70` | `unexpected` | Push cannot classify the failure safely |

### Command data

Every listed field is required unless marked optional. `integer` values are JSON
integers. Path fields are UTF-8 strings; Push replaces invalid filesystem bytes
rather than emitting invalid JSON.

`help` data contains `text` as a string. `version` data contains `name` and
`version` as strings.

`doctor` data:

| Field | Type | Values |
| --- | --- | --- |
| `checks` | array of check objects | All checks in execution order |
| `checks[].name` | string | Stable human-readable check name |
| `checks[].status` | string enum | `pass` or `fail` |
| `checks[].message` | string | Secret-safe explanation |

Failed doctor output places the same object under `error.details`.

`status` data:

| Field | Type | Values |
| --- | --- | --- |
| `manager` | string enum | `launchd` or `systemd` |
| `unit` | string | `com.owainlewis.push` or `push.service` |
| `running` | boolean | `true` only when the normalized state is `active` |
| `state` | string | Normalized service state. Common values are `active`, `inactive`, `not_loaded`, `failed`, `activating`, `deactivating`, or `unknown` |

An operational service-manager failure is an `unavailable_dependency` error,
not a successful inactive status. This command observes the managed process. It
does not open or migrate the configured SQLite database.

`paths` data contains these required string paths:

| Field | Meaning |
| --- | --- |
| `push_home` | Resolved Push runtime root |
| `config` | Actually loaded config file, including a `--config` selection |
| `default_config` | Config path derived from `push_home` |
| `assistant_root` | User-owned assistant repository |
| `assistant_context` | Assistant `context` directory |
| `assistant_evals` | Assistant `evals` directory |
| `jobs` | Installed Markdown jobs |
| `jobs_run` | Local run-lock directory |
| `state` | Legacy JSON migration source and retained recovery copy |
| `audit_log` | Structured audit log |
| `database` | Canonical SQLite database for conversations, jobs, delivery, channel cursors, and backend sessions |
| `slack_inbox` | Durable Slack acknowledgement inbox |
| `cache` | Push-owned cache directory |
| `imessage_database` | Configured Messages database |

All Push-owned fields in this object come from the loaded `PushPaths` owner.
Setting `PUSH_HOME` relocates its derived fields together. Explicit compatibility
overrides for state, database, audit, and job-run paths appear in their
respective fields without changing `push_home`. The `state` path is not live
runtime state after its one-time import. Live cursors and backend sessions share
the `database` path.

`job validate` and `job list` share catalog data:

| Field | Type | Values |
| --- | --- | --- |
| `valid_count` | integer | Number of entries in `valid` |
| `invalid_count` | integer | Number of entries in `invalid` |
| `valid` | array of valid entry objects | Valid installed jobs |
| `valid[].name` | string | Job slug |
| `valid[].status` | string constant | `valid` |
| `valid[].path` | string | Installed Markdown path |
| `valid[].backend` | string enum | `claude`, `codex`, or `pi` |
| `invalid` | array of invalid entry objects | Invalid installed entries |
| `invalid[].name` | string | Best available filename or job slug |
| `invalid[].status` | string constant | `invalid` |
| `invalid[].path` | string | Rejected entry path |
| `invalid[].message` | string | Validation reason |

`job validate` puts catalog data under `error.details` and exits with
`invalid_input` when `invalid_count` is nonzero. `job list` returns the catalog
successfully so callers can inspect valid and invalid entries together.

`job show` data:

| Field | Type | Values |
| --- | --- | --- |
| `name` | string | Job slug |
| `path` | string | Installed Markdown path |
| `backend` | string enum | `claude`, `codex`, or `pi` |
| `timeout_ms` | integer | Validated timeout in milliseconds |
| `workdir` | string | Resolved backend working directory |
| `snapshot_hash` | string | Validated job snapshot SHA-256 |
| `evals` | array of strings | Assigned eval names |
| `triggers` | array of trigger objects | Validated triggers |
| `triggers[].id` | string | Trigger slug |
| `triggers[].kind` | string constant | `cron` |
| `triggers[].schedule` | string | Five-field cron expression |
| `triggers[].timezone` | string | IANA timezone name |
| `triggers[].enabled` | boolean | Whether the scheduler may enqueue it |
| `body` | string | Runbook instruction body |

`job runs` data:

| Field | Type | Values |
| --- | --- | --- |
| `job_name` | string or null | Requested job filter, or null for all jobs |
| `runs` | array of run objects | Up to 100 newest rows |
| `runs[].id` | string | Run UUID |
| `runs[].job_name` | string | Job slug |
| `runs[].state` | string | Persisted execution state |
| `runs[].backend` | string enum | `claude`, `codex`, or `pi` |
| `runs[].queued_at_ms` | integer | Unix epoch milliseconds |
| `runs[].trigger.kind` | string | `manual` or `cron` |
| `runs[].trigger.id` | string or null | Trigger ID for a scheduled run |
| `runs[].trigger.scheduled_at_ms` | integer or null | Scheduled Unix epoch milliseconds |
| `runs[].execution.has_result` | boolean | Whether stored result text exists |
| `runs[].execution.has_error` | boolean | Whether stored execution error text exists |
| `runs[].evaluation.state` | string | Persisted evaluation state |
| `runs[].evaluation.has_result` | boolean | Whether stored evaluation result text exists |
| `runs[].evaluation.has_error` | boolean | Whether stored evaluation error text exists |
| `runs[].delivery.state` | string | Persisted delivery state |
| `runs[].delivery.attempts` | integer | Delivery attempt count |
| `runs[].delivery.has_error` | boolean | Whether stored delivery error text exists |
| `runs[].delivery.channel` | string or null | Delivery channel |
| `runs[].delivery.target` | string or null | Delivery target |

The run projection queries only `job_runs` from the shared SQLite database. It
does not include co-located channel cursors, backend session IDs, conversation
messages, stored job output, evaluation text, or error text.

`job reviews` data:

| Field | Type | Values |
| --- | --- | --- |
| `job_name` | string or null | Requested job filter, or null for all jobs |
| `reviews` | array of review objects | Up to 100 newest stored schedule review revisions |
| `reviews[].review_id` | string | Exact activation fingerprint |
| `reviews[].job_name` | string | Job slug |
| `reviews[].status` | string enum | `proposed`, `approved`, `rejected`, `invalidated`, or `activated` |
| `reviews[].content_hash` | string | Authored Markdown SHA-256 |
| `reviews[].schedules` | array of trigger objects | Enabled triggers bound to the review |
| `reviews[].schedules[].id` | string | Trigger slug |
| `reviews[].schedules[].kind` | string constant | `cron` |
| `reviews[].schedules[].schedule` | string | Five-field cron expression |
| `reviews[].schedules[].timezone` | string | IANA timezone name |
| `reviews[].schedules[].enabled` | boolean | Always `true` for a reviewed trigger |
| `reviews[].backend` | string enum | Effective `claude`, `codex`, or `pi` backend |
| `reviews[].timeout_ms` | integer | Effective timeout in milliseconds |
| `reviews[].workdir` | string | Resolved backend working directory |
| `reviews[].delivery.channel` | string | Bound delivery channel |
| `reviews[].delivery.target` | string | Bound delivery target |
| `reviews[].reviewed_by` | string or null | Bound actor for a decided revision |
| `reviews[].reason` | string or null | Invalidation or migration reason |

`deltachat contacts` data:

| Field | Type | Values |
| --- | --- | --- |
| `contacts` | array of contact objects | Known, unblocked Delta Chat contacts |
| `contacts[].address` | string | Contact mail address; never used for trust |
| `contacts[].name` | string | Display name |
| `contacts[].fingerprint` | string or null | OpenPGP key fingerprint, upper-case hex; null for address-only contacts |
| `contacts[].allowed` | boolean | Whether the fingerprint is in `deltachat.allowed_fingerprints` |
| `contacts[].chat_id` | integer or null | One-to-one chat id, usable as a `primary_delivery.target` |

The command fails with `unavailable_dependency` when the RPC server or the
account is not available.

Fields may be added compatibly within version 1. Existing fields, meanings,
category names, and types will not change without a schema-version change.

Shell examples:

```sh
# Read one path.
push paths --json | jq -r '.data.database'

# Fail unless doctor passes, then list failed checks if it does not.
if ! report=$(push doctor --json 2>doctor.json); then
  jq '.error.details.checks[] | select(.status == "fail")' doctor.json
fi

# List valid job names.
push --json job list | jq -r '.data.valid[].name'

# Inspect recent failed run metadata without exposing stored output.
push job runs --json | jq '.data.runs[] | select(.state == "failed")'
```

## Commands sent in chat

These messages are handled by the gateway before backend dispatch:

| Message | Effect |
| --- | --- |
| `/clear`, `/new`, `/reset` | Start a fresh backend session for that conversation |
| `/stop` | Stop the active request; already queued messages continue in order |
| `/help` | Return the available chat commands |

Starting a fresh session preserves canonical history. Push can seed the new
backend session with bounded recent turns from the exact channel-qualified
conversation.
