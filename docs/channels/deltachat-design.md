# Delta Chat channel

**Status:** First version implemented on `feat/deltachat-channel`; user guide in [Delta Chat](deltachat.md)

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

- trust bound to a pinned key fingerprint, not an address;
- outbound connections only (IMAP and SMTP), so the "opens no inbound port"
  rule holds;
- images, files and voice messages through real clients;
- a natural home for slow work such as A2A delegation, where a reply minutes
  later is normal.

## Invariants

- Push accepts a message only if it is encrypted, comes from a one-to-one
  chat, and its sender's key fingerprint is in the configured allowlist.
  Address alone never grants access.
- Rejected messages get no reply. They are logged with the reason and the
  fingerprint, never with content.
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
   `DC_ACCOUNTS_PATH=$PUSH_HOME/deltachat` (mode `0700`) and `kill_on_drop`.
   Requests and responses are one JSON object per line; responses can arrive
   out of order and are matched by id. If the server exits, the next poll or
   send starts a new one.
2. **Account.** `push deltachat setup` creates the single account and adds a
   transport with `add_transport_from_qr` (a `DCACCOUNT:` or `DCLOGIN:` code)
   or `add_or_update_transport` (address and password). The secret is read
   from the environment before anything is created. Push sets `bot=1`,
   `displayname` and `mdns_enabled=0`. With `bot=1` the core accepts chats
   from unknown senders instead of holding them as contact requests, so the
   trust check below is the only gate.
3. **Pairing.** `push deltachat pair` prints the SecureJoin link from
   `get_chat_securejoin_qr_code`, writes the QR code from `create_qr_svg` to
   `invite.svg`, and waits for `SecurejoinInviterProgress` with progress 1000.
   It then prints the contact's fingerprint and the config line to add.
   Pairing never changes config.
4. **Receive.** A background task reads `get_next_event` and wakes the poller
   on `IncomingMsg`, `IncomingMsgBunch` and `MsgsChanged`. The poller lists
   `get_fresh_msgs`, keeps ids above the gateway cursor (message ids only
   grow), and inspects each one. Ids at or below the cursor are marked seen,
   so they leave the fresh list only after the gateway has stored its cursor.
   Messages that arrive while Push is stopped are fresh on the next start.
5. **Sessions.** The thread key is `deltachat:dm:<fingerprint>`, and the reply
   target is the chat id. Groups are refused.
6. **Send.** Text goes through `misc_send_text_message`, split like Telegram
   replies. Voice replies are written to a temporary file and sent with
   `send_msg` as `Voice`. Before every send Push checks that the chat is
   one-to-one with an allowed key.

## Trust check

Core 2.73 no longer exposes "verified" or padlock flags in its JSON-RPC types.
It does separate *key-contacts*, bound to one OpenPGP key and looked up by the
signature on each message, from *address-contacts*, which have no key.
Push uses that:

| Check | Source |
|---|---|
| Chat is one-to-one | `get_basic_chat_info`: `chatType == "Single"` |
| Message was end-to-end encrypted | `get_message_info` contains `, Encrypted` (the core's `GuaranteeE2ee` flag) |
| Sender is a key-contact | `make_vcard` for the sender has a `KEY` |
| Key fingerprint is allowed | Push computes the RFC 9580 fingerprint of that key and compares it with `allowed_fingerprints` |

Push computes the fingerprint itself from the key bytes rather than parsing the
human-readable encryption info, which is a translated string. A test against a
real 2.73 server checks that both agree.

A key change creates a different key-contact with a different fingerprint, so
it is refused until the user adds the new fingerprint. Push sends nothing to a
chat that is not one-to-one with an allowed key.

## Configuration

See the [user guide](deltachat.md#configure). `allowed_fingerprints` may be
empty until pairing; the gateway refuses to start the channel without one.

## Commands

- `push deltachat setup`: create and configure the account.
- `push deltachat pair`: print the invitation and wait for a contact.
- `push deltachat contacts [--json]`: list contacts with fingerprint, chat id
  and whether each is allowed.
- `push doctor`: checks the RPC server binary and version, that an account
  exists, and how many fingerprints are allowed.

## A2A over Delta Chat

Delta Chat is a channel, not an A2A transport. Delegation uses the A2A client
from the `docs/a2a-design` branch as from any other channel, plus the
follow-ups shared with Telegram:

- detached delegation: `a2a run --detach` stores the remote task; the gateway
  polls it and posts the result to the originating chat;
- `input-required` from a remote agent is relayed as a question; the user's
  reply continues the same task;
- per-peer approval in the chat before data is sent to a remote agent.

These need the durable A2A task table described in the A2A design.

## Failure behavior

| Situation | Behavior |
|---|---|
| RPC server missing | `doctor` fails; the channel's poll fails and the gateway retries |
| RPC server exits | the next poll or send starts it again |
| Account missing or not configured | poll fails with a hint to run `push deltachat setup` |
| IMAP/SMTP down | the core retries in the background |
| Unencrypted, keyless or group message | refused, logged with reason, no reply |
| Fingerprint not allowed | refused, logged with fingerprint, no reply |
| Attachment over the image or voice limit | the gateway's normal size error |

## Phase 0 findings

Checked against `deltachat-rpc-server` 2.73.0 (`--openrpc`, the core source at
that tag, and offline accounts made with `add_pseudo_transport`):

- framing is one JSON message per line, responses out of order;
- `IncomingMsg` carries `chatId` and `msgId`; `get_next_msgs` is deprecated;
- there is no per-contact verified flag in the JSON-RPC types; trust comes
  from key-contacts and fingerprints as described above;
- bots get unblocked chats from unknown senders, so `get_fresh_msgs` sees them;
- the core is MPL-2.0. Push runs it as a separate program and does not link it;
- release binaries for Linux and macOS come with SHA-256 digests on GitHub;
  `scripts/install-deltachat-rpc-server.sh` pins 2.73.0 and checks them.

Still to confirm with a real relay: delivery timing, and behavior on a key
change from a real device.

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
