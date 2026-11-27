# Real-number checklist for v0.1.0

Run this on your own Mac with the spare number before tagging a preview release. It takes about 30 minutes. It covers what the automated tests can't: real WhatsApp, real launchd, real Touch ID, and a real Claude Code session.

Record pass or fail and any notes in `docs/superpowers/acceptance-2026-v1.md`, under a new dated heading. Don't record message text, phone numbers, or tokens.

You need:
- the spare number's phone, with WhatsApp open
- a second phone (or a friend) to send and receive test messages
- a throwaway project folder for the agent checks, for example `~/tmp/plugboard-check`

## 1. Back up, then take over the old install (5 min)

The first `plugboard install` moves your data folder and rewrites entries in `~/.claude.json`. Back both up first:

```bash
mkdir -p ~/plugboard-backup
```

```bash
cp -Rp "$HOME/Library/Application Support/wa-mcp.noindex" ~/plugboard-backup/
```

```bash
cp -p ~/.claude.json ~/plugboard-backup/
```

Build and install from the release branch:

```bash
cargo install --path crates/wa-mcp --locked
```

```bash
plugboard install
```

- [ ] The install prints the known limits (unofficial library, ban risk, macOS only, shell access)
- [ ] `plugboard doctor` passes every check
- [ ] `plugboard status` lists your existing accounts, with the same counts as before
- [ ] `~/Library/Application Support/plugboard.noindex` exists and `wa-mcp.noindex` is gone
- [ ] A project that was connected before still works in Claude Code (ask it to call `list_accounts`)
- [ ] Running `plugboard install` a second time changes nothing

## 2. Link from the dashboard (5 min)

If the spare number is already linked, run `plugboard logout <label>` first (Touch ID), then remove it from the phone's Linked devices.

```bash
plugboard dashboard
```

- [ ] The browser opens, and the address bar shows no token after the first load
- [ ] "Add number" with label `spare` and a description shows a QR code
- [ ] Waiting about 20 seconds shows a new QR code
- [ ] Scanning it in WhatsApp > Linked devices turns the card "Connected" within 5 seconds
- [ ] The card shows the right masked number. "Show" reveals the full number, and it matches the phone
- [ ] Optional: repeat with the pairing-code option on another spare number

## 3. Counts and live updates (5 min)

Leave the dashboard open.

- [ ] After history sync settles, the chat count is close to the number of chats on the phone
- [ ] Send the spare number a message from the second phone. "Messages" and "Received today" go up within about 2 seconds, without reloading
- [ ] `plugboard status` shows the same counts as the card

## 4. Descriptions, aliases, and rename (5 min)

Do these on the dashboard once dashboard editing has merged, otherwise in the terminal:

```bash
plugboard chats --account spare
```

```bash
plugboard alias add spare/check-chat <chat ID from the list>
```

```bash
plugboard account rename spare spare2
```

- [ ] Editing the description updates the card
- [ ] Adding alias `check-chat` to the second phone's chat works, and a second alias for the same chat is refused
- [ ] The rename shows a Touch ID prompt that names both labels. Cancelling it leaves the label unchanged
- [ ] Approving it renames the account. The card reconnects under `spare2` within a few seconds, with no relinking
- [ ] A new message to the number still arrives and is counted after the rename

## 5. An agent sends through an alias (10 min)

In the throwaway project folder:

```bash
plugboard connect --accounts spare2 --allow-send
```

Start Claude Code there and ask it to:

1. Call `list_chats`. Check that the second phone's chat shows `"alias": "check-chat"`.
2. Send "plugboard check 1" to `check-chat`.

- [ ] The send is held. `plugboard outbox` lists it, and the second phone receives nothing yet
- [ ] `plugboard outbox approve <id>` asks for Touch ID, then the message arrives

Now allow the chat and send again:

```bash
plugboard allowlist add spare2 check-chat
```

- [ ] Asking the agent to send "plugboard check 2" to `check-chat` delivers it at once
- [ ] Asking it to send to `nobody-here` returns a clear unknown-alias error
- [ ] Removing the allowlist entry (`plugboard allowlist remove spare2 check-chat`) makes the next send held again

## 6. Clean up

```bash
plugboard disconnect
```

- [ ] Stopping `plugboard dashboard` with Ctrl-C makes the page stop working, and nothing is left listening (`lsof -iTCP -sTCP:LISTEN | grep plugboard` prints nothing)

If everything passes, the preview can be tagged (see `docs/RELEASING.md`). If anything fails, note it in the acceptance file and hold the tag.
