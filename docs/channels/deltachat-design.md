# Delta Chat channel

**Status:** Draft design, not implemented

## What and why

Push needs a mail-based channel whose trust rests on cryptography, not on
mail headers. Plain IMAP/SMTP trusts `From`, which anyone can forge. SSH-signed
mail works but is fragile (clients rewrite bodies) and unusable from phones.

[Delta Chat](https://delta.chat/) is a messenger built on email. Messages are
end-to-end encrypted with OpenPGP (Autocrypt), contacts are verified by
scanning a QR code (SecureJoin), and there are apps for Android, iOS and
desktop. Its Rust core ships `deltachat-rpc-server`, a JSON-RPC 2.0 server on
stdio intended for bots.

A `deltachat` channel gives Push:

- trust bound to a verified key fingerprint, not an address;
- outbound connections only (IMAP and SMTP), so the "opens no inbound port"
  rule holds;
- images, files and voice messages through real clients;
- a natural home for slow work such as A2A delegation, where a reply minutes
  later is normal.

## Invariants

- Push accepts a message only if it is encrypted, its sender is a verified
  contact, and the sender's fingerprint is in the configured allowlist.
  Address alone never grants access.
- Rejected messages get no reply. They are logged to audit with the sender
  address and fingerprint, never with content.
- Push opens no listening socket. The RPC server is a child process on stdio.
- Account keys and the account database stay in a Push-owned directory with
  `0700` permissions.

## How it works

```
Delta Chat app ──(encrypted mail)──> relay / mail server
                                          ▲  IMAP/SMTP (outbound)
                                          │
Push gateway ──stdio JSON-RPC──> deltachat-rpc-server (child process)
```

1. **Process.** Push starts `deltachat-rpc-server` with
   `DC_ACCOUNTS_PATH=<state_dir>/deltachat` and `kill_on_drop`, like the agent
   runners. A restart backs off on crash.
2. **Account.** On first start Push uses the single configured account:
   `add_account`, then either `add_transport_from_qr` with a chatmail
   `DCACCOUNT:` code or `add_or_update_transport` with IMAP/SMTP login values.
   It sets `bot=1` (no sync messages, no read receipts by default) and
   `displayname`, then calls `start_io`.
3. **Pairing.** `push deltachat pair` prints the account's SecureJoin code from
   `get_chat_securejoin_qr_code` as a terminal QR code and as a link. The user
   scans it in the app; after SecureJoin the contact is verified. Push prints
   the contact's fingerprint, and the user adds it to `allowed_fingerprints`.
   Pairing does not change config by itself.
4. **Receive.** A loop calls `get_next_event` and acts on `IncomingMsg`. For
   each message it loads the message and the sender contact, applies the trust
   check, then hands text, images and voice to the gateway as a normal
   `ChannelContract` message.
5. **Sessions.** One Delta Chat chat id maps to one Push conversation, as a
   Telegram chat id does today. Groups are refused in the first version.
6. **Send.** Replies go to the same chat as text; markdown is rendered as
   plain text. Files the agent produces are sent as attachments within the
   existing size limits.

## Trust check

For every incoming message, all must hold:

| Check | Source |
|---|---|
| Message was end-to-end encrypted | message padlock / encryption flag |
| Sender contact is verified | contact verification state |
| Sender fingerprint is in `allowed_fingerprints` | contact encryption info |
| Chat is a 1:1 chat | chat type |

If a verified contact's key changes, the fingerprint no longer matches and the
contact is refused until the user re-pairs and updates config. Push then sends
nothing to that chat, so a takeover of the address learns nothing.

## Configuration

```toml
[deltachat]
# Either a chatmail relay invitation code...
account_qr_env = "PUSH_DELTACHAT_ACCOUNT_QR"
# ...or a normal mail account (password from the environment).
# addr = "assistant@example.org"
# password_env = "PUSH_DELTACHAT_PASSWORD"
display_name = "Push"
allowed_fingerprints = ["1234 5678 9ABC DEF0 ..."]
rpc_server = "deltachat-rpc-server"   # path or name on PATH
```

Validation follows the other channels: unknown keys rejected, at least one
fingerprint, normalised fingerprints (spaces and case ignored), secrets only via
`*_env`.

## Commands

- `push deltachat pair`: print the SecureJoin QR code and link, wait for a
  verified contact, print its fingerprint.
- `push deltachat contacts [--json]`: list verified contacts and whether each
  is allowed.
- `push doctor`: checks that the RPC server binary exists and reports its
  version, that the account is configured, that IMAP works, and that at least
  one allowed fingerprint is a verified contact.

## A2A over Delta Chat

Delta Chat is a channel, not an A2A transport. Delegation uses the
[A2A client](../a2a/design.md) as from any other channel, plus the follow-ups
shared with Telegram:

- detached delegation: `a2a run --detach` stores the remote task; the gateway
  polls it and posts the result to the originating chat;
- `input-required` from a remote agent is relayed as a question; the user's
  reply continues the same task;
- per-peer approval in the chat before data is sent to a remote agent.

These need the durable A2A task table described in the A2A design.

## Failure behavior

| Situation | Behavior |
|---|---|
| RPC server missing | `doctor` fails; gateway refuses to start the channel |
| RPC server crashes | restart with backoff; audit event |
| IMAP/SMTP down | the core retries; `doctor` reports it |
| Unencrypted or unverified message | dropped, audit event, no reply |
| Fingerprint not allowed | dropped, audit event, no reply |
| Attachment too large | refused with a short reply to the allowed sender |

## Phase 0: verify before building

The research so far confirmed the binary, `DC_ACCOUNTS_PATH`, positional
JSON-RPC methods (`add_account`, `set_config`, `batch_set_config`,
`add_transport_from_qr`, `add_or_update_transport`, `start_io`,
`get_next_event`, `get_chat_securejoin_qr_code`, `secure_join`), the `bot`
config key and the deprecation of `get_next_msgs` in favour of `IncomingMsg`.
Before writing code, confirm against `deltachat-rpc-server --openrpc` and a
real account:

- stdio framing (one JSON message per line or not);
- the `IncomingMsg` payload and the methods to load a message, send text and
  send files;
- how to read per-message encryption, contact verification and the contact
  fingerprint;
- behavior when a verified contact's key changes;
- licence of the core (MPL-2.0 expected) and of the prebuilt binaries;
- packaging: GitHub release binaries, the PyPI wheel, or `cargo install`.

## Out of scope

- Groups and multi-user chats.
- Webxdc apps.
- Plain IMAP/SMTP or SSH-signed mail as a separate channel.
- Linking the core as a Rust library instead of a subprocess.

## Risks

- The JSON-RPC API changes between core releases. Mitigation: pin a minimum
  version and check it in `doctor`.
- Mail delivery is slower than Telegram. Acceptable for an assistant; long
  agent runs are slow anyway.
- Loss of the account directory loses the keys, and users must re-pair. Back
  it up like the Push store.
