# wa-mcp platform probe results

All four mechanisms were tested with the owner present on 2026-11-23. All pass, with one implementation change: notifications must use `/usr/bin/osascript`, because `mac-notification-sys` reported success without showing anything.

Root: `/Users/anukkrit/Desktop/Codes/personal/whatsapp-browser`

Binaries (debug builds):

- `$ROOT/probes/touchid/target/debug/probe-touchid`
- `$ROOT/probes/notify/target/debug/probe-notify`
- `$ROOT/probes/channel/target/debug/probe-channel`

Rebuild if needed: `cargo build --manifest-path $ROOT/probes/<name>/Cargo.toml`

If Touch ID or notifications FAIL, stop and ask the owner: the approval or alerting design must change. A channel FAIL is recorded and does not block v1.

## Temporary LaunchAgent plists (do not install until the owner is at the Mac)

Touch ID, `~/Library/LaunchAgents/com.wa-mcp.probe-touchid.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.wa-mcp.probe-touchid</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Users/anukkrit/Desktop/Codes/personal/whatsapp-browser/probes/touchid/target/debug/probe-touchid</string>
    <string>/tmp/wa-mcp-touchid.log</string>
  </array>
  <key>RunAtLoad</key><false/>
  <key>StandardErrorPath</key><string>/tmp/wa-mcp-touchid.err</string>
</dict>
</plist>
```

Notification, `~/Library/LaunchAgents/com.wa-mcp.probe-notify.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.wa-mcp.probe-notify</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Users/anukkrit/Desktop/Codes/personal/whatsapp-browser/probes/notify/target/debug/probe-notify</string>
  </array>
  <key>RunAtLoad</key><false/>
  <key>StandardOutPath</key><string>/tmp/wa-mcp-notify.out</string>
  <key>StandardErrorPath</key><string>/tmp/wa-mcp-notify.err</string>
</dict>
</plist>
```

## 1. Touch ID prompt from a launchd agent: PASS

Write the plists first (heredoc text per the blocks above), e.g.:

```sh
mkdir -p ~/Library/LaunchAgents
cat > ~/Library/LaunchAgents/com.wa-mcp.probe-touchid.plist <<'PLIST'
...touchid plist from above...
PLIST
```

Run the kickstart twice: approve once, cancel once. Expect `approved` then `denied` in the log.

Expected: the owner sees the macOS prompt. Approve logs `approved`, cancel logs `denied`.

```sh
UID_=$(id -u)
rm -f /tmp/wa-mcp-touchid.log
launchctl bootstrap gui/$UID_ ~/Library/LaunchAgents/com.wa-mcp.probe-touchid.plist
launchctl kickstart gui/$UID_/com.wa-mcp.probe-touchid
# owner approves the prompt; then repeat the kickstart and cancels it
launchctl kickstart -k gui/$UID_/com.wa-mcp.probe-touchid
# then:
cat /tmp/wa-mcp-touchid.log /tmp/wa-mcp-touchid.err
# cleanup
launchctl bootout gui/$UID_/com.wa-mcp.probe-touchid
rm ~/Library/LaunchAgents/com.wa-mcp.probe-touchid.plist /tmp/wa-mcp-touchid.log /tmp/wa-mcp-touchid.err
```

Result: PASS. The owner saw the prompt. Three authenticated runs logged `approved`, and a canceled run logged `denied`.

## 2. Notification from the unbundled binary, terminal and launchd: PASS WITH CHANGE

Write the notify plist to `~/Library/LaunchAgents/com.wa-mcp.probe-notify.plist` from the block above before step b.

Expected: the owner sees a notification titled `wa-mcp probe` in both cases.

```sh
# a) from a terminal
/Users/anukkrit/Desktop/Codes/personal/whatsapp-browser/probes/notify/target/debug/probe-notify

# b) from a launchd agent
UID_=$(id -u)
launchctl bootstrap gui/$UID_ ~/Library/LaunchAgents/com.wa-mcp.probe-notify.plist
launchctl kickstart gui/$UID_/com.wa-mcp.probe-notify
cat /tmp/wa-mcp-notify.out /tmp/wa-mcp-notify.err
# cleanup
launchctl bootout gui/$UID_/com.wa-mcp.probe-notify
rm ~/Library/LaunchAgents/com.wa-mcp.probe-notify.plist /tmp/wa-mcp-notify.out /tmp/wa-mcp-notify.err
```

Result: `mac-notification-sys` FAILED from both contexts. It reported `sent`, but the owner saw nothing.

`/usr/bin/osascript` PASSED from a terminal and from a LaunchAgent, and the owner saw both. The daemon must use this form, passing values only as arguments:

```sh
/usr/bin/osascript -e 'on run argv' -e 'display notification (item 2 of argv) with title (item 1 of argv)' -e 'end run' "<title>" "<body>"
```

## 3. Channel notification reaches Claude Code: PASS

Expected: in the interactive session, Claude responds to the `<channel>` event within about 5 seconds of startup.

```sh
cd /Users/anukkrit/Desktop/Codes/personal/whatsapp-browser
claude mcp add --scope local wa-probe -e WA_MCP_GRANT=probe-token -- \
  /Users/anukkrit/Desktop/Codes/personal/whatsapp-browser/probes/channel/target/debug/probe-channel
claude --dangerously-load-development-channels server:wa-probe
```

Result: PASS. The owner confirmed the interactive Claude Code session reacted to the channel event. The probe also emitted the notification over raw stdio with protocol versions 2025-06-18, 2025-11-25, and 2026-07-28.

## 4. `local` scope keeps the grant out of the project tree: PASS

Expected: the grep finds nothing.

```sh
cd /Users/anukkrit/Desktop/Codes/personal/whatsapp-browser
grep -r probe-token . --exclude-dir=target --exclude-dir=.git --exclude-dir=docs --exclude-dir=.superpowers
# cleanup (after probes 3 and 4)
claude mcp remove --scope local wa-probe
```

Note: `docs/` (this file and the plan) contain the literal string `probe-token`, so the grep excludes it. The brief's bare `grep -r probe-token .` would always match there and give a false FAIL.

Result: PASS. The grep found no matches. Claude Code stored the local-scope entry in the user-level `~/.claude.json`, outside the repository.
