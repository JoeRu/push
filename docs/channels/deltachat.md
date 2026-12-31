# Delta Chat

!!! note "Preview"

    The Delta Chat channel is new. Test it with a throwaway account before you
    rely on it.

[Delta Chat](https://delta.chat/) is a messenger that sends end-to-end
encrypted messages over email. Push talks to it through
`deltachat-rpc-server`, a small program from the Delta Chat project that Push
starts as a child process. Push only makes outgoing IMAP and SMTP connections,
so it still opens no inbound port.

## How trust works

Push trusts keys, not addresses. A message reaches your agent only when all of
these hold:

- it was end-to-end encrypted
- it came from a one-to-one chat (groups are refused)
- the sender's OpenPGP key fingerprint is in `deltachat.allowed_fingerprints`

Delta Chat ties each contact to the key that signed its messages. Plain,
unencrypted mail comes from an address-only contact without a key and is
always refused, whatever its `From` header says. If someone gets hold of your
mail address but not your key, Push ignores them. If your key changes, for
example after reinstalling the app without a backup, Push refuses the new key
until you add its fingerprint.

Refused messages get no reply. Push logs the reason and the fingerprint, never
the text.

Push also checks before every reply that the target chat is a one-to-one chat
with an allowed key.

## Install the RPC server

```sh
scripts/install-deltachat-rpc-server.sh
```

The script downloads `deltachat-rpc-server` 2.73.0 for Linux or macOS from the
Delta Chat GitHub release, checks its SHA-256 digest, and installs it into
`$PUSH_HOME/bin`. You can also use `pip install deltachat-rpc-server`. Point
`deltachat.rpc_server` at the binary, or put it on the service `PATH`.

Push needs `deltachat-rpc-server` 2.73 or newer, and `push doctor` fails on
older versions. Distribution packages often lag behind (nixpkgs shipped 2.69,
which breaks `push deltachat pair`).

`push deltachat setup`, `pair` and `contacts` work while
`allowed_fingerprints` is still empty. Only `push doctor` and the gateway
require at least one fingerprint.

## Get an account for Push

Push needs its own Delta Chat account, separate from yours. Either:

- **A chatmail relay (easiest).** Chatmail relays create accounts on demand.
  The relay's web page shows an account-creation QR code; its text starts with
  `DCACCOUNT:`, for example `DCACCOUNT:https://nine.testrun.org/new`. Put that
  text in an environment variable.
- **A normal mail account.** Give its address and the name of an environment
  variable that holds the password.

## Configure

```toml
channel = "deltachat"

[deltachat]
rpc_server = "/home/you/.push/bin/deltachat-rpc-server"
account_qr_env = "PUSH_DELTACHAT_ACCOUNT_QR"
# or: addr = "assistant@example.org" with password_env = "PUSH_DELTACHAT_PASSWORD"
display_name = "Push"
allowed_fingerprints = []
```

The account secrets are only read by `push deltachat setup`. After setup, the
account lives in `$PUSH_HOME/deltachat` (or `deltachat.data_dir`). Treat that
directory like a password: it holds Push's private key. Back it up if you want
to keep the same identity.

## Set up and pair

1. Create the account:

    ```sh
    export PUSH_DELTACHAT_ACCOUNT_QR='DCACCOUNT:https://...'
    push deltachat setup
    ```

2. Pair your phone:

    ```sh
    push deltachat pair
    ```

    Push prints an invitation link and writes a QR code image to
    `$PUSH_HOME/deltachat/invite.svg`. Scan it in Delta Chat, or paste the
    link into the app. When you join, Push prints your key fingerprint and the
    line to add to the config.

3. Compare the fingerprint with the one your app shows for the Push contact
   under its encryption info, then add it:

    ```toml
    allowed_fingerprints = ["FD22 7D9F 66EB 37DF AADC A4D8 34BE F796 E97E 95D0"]
    ```

4. Check and start:

    ```sh
    push deltachat contacts
    push doctor
    push
    ```

`push deltachat contacts` lists each contact's fingerprint, its chat id, and
whether it is allowed. The chat id is the `primary_delivery.target` for
scheduled jobs:

```toml
[primary_delivery]
channel = "deltachat"
target = "12"
```

## What works

- Text messages, in both directions. Long replies are split into several
  messages.
- Images, handled like images on the other channels.
- Voice messages, when voice is configured; spoken replies go back as voice
  messages.
- Delivery of scheduled job results to the primary chat.

Stickers, files, videos, locations, webxdc apps and group chats are refused.

## Copy blocks

A closed, top-level fenced code block with the info string `copy` is sent as its
own message that holds only the block content. The rules are the same as for
[Telegram copy blocks](../telegram.md#copy-blocks).

## Test before you rely on it

A short end-to-end check with a throwaway relay account:

1. Run setup and pair as above, then start `push` in a terminal.
2. Send "hello" from your phone. Expect an agent reply in the same chat.
3. Send a photo with a question. Expect an answer about the photo.
4. From a second Delta Chat profile that is not allowed, send a message.
   Expect no reply, and a "Delta Chat message refused" log line with
   `fingerprint_not_allowed`.
5. From a normal mail client, send a plain mail to Push's address. Expect no
   reply. Usually nothing is logged either: Delta Chat itself drops plain
   mail that is not a chat message before Push sees it. Push's own
   `not_encrypted` refusal only shows up for unencrypted Delta Chat
   messages.
6. Add Push to a group and write there. Expect no reply (`group_chat`).
7. Stop `push`, send a message, start `push` again. Expect the message to be
   answered after the restart.
8. Restart `push` while it is idle. Expect old messages not to be answered
   twice.

## Mailbox growth

Delta Chat no longer deletes messages from the mail server. The "Delete
Messages from Server" setting (`delete_server_after`) was removed in Delta
Chat 2.x, so Push cannot offer it either. Push's mailbox grows over time:

- On a chatmail relay this is handled for you: the relay deletes messages
  after a few days by itself.
- On your own mail server (for example mailcow), set up a retention rule
  there, such as a Sieve or cron job that expunges messages older than a few
  days from Push's mailbox. Push reads each message once, as soon as it
  arrives, and does not need the server copy afterwards.

Plain mails that Delta Chat drops also stay in the mailbox, so the same
retention rule cleans them up.

## Troubleshooting

- `push doctor` fails on "Delta Chat RPC server": install it, or fix
  `deltachat.rpc_server`.
- `push doctor` fails on "Delta Chat account": run `push deltachat setup`.
- Messages are refused with `fingerprint_not_allowed`: run
  `push deltachat contacts` and compare fingerprints.
- Nothing arrives: Delta Chat delivers over mail, so a first message can take a
  few seconds. Check the relay or mail server is reachable from the machine.
