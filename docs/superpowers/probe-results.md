# wa-mcp platform probe results

All four probes are built and compile. None has been run against a real prompt, notification, or Claude Code session yet. The controller runs each with the owner present and replaces `PENDING` with `PASS` or `FAIL` plus what the owner saw.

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

## 1. Touch ID prompt from a launchd agent: PENDING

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

Result: PENDING

## 2. Notification from the unbundled binary, terminal and launchd: PENDING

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

Result: PENDING (terminal: PENDING, launchd: PENDING)

## 3. Channel notification reaches Claude Code: PENDING

Expected: in the interactive session, Claude responds to the `<channel>` event within about 5 seconds of startup.

```sh
cd /Users/anukkrit/Desktop/Codes/personal/whatsapp-browser
claude mcp add --scope local wa-probe -e WA_MCP_GRANT=probe-token -- \
  /Users/anukkrit/Desktop/Codes/personal/whatsapp-browser/probes/channel/target/debug/probe-channel
claude --dangerously-load-development-channels server:wa-probe
```

Result: PENDING (handshake note: the probe was smoke-tested over raw stdio with protocol versions 2025-06-18, 2025-11-25 and 2026-07-28; on_initialized fired and the notification was emitted each time, so a FAIL here is Claude Code behaviour, not the probe.)

## 4. `local` scope keeps the grant out of the project tree: PENDING

Expected: the grep finds nothing.

```sh
cd /Users/anukkrit/Desktop/Codes/personal/whatsapp-browser
grep -r probe-token . --exclude-dir=target --exclude-dir=.git --exclude-dir=docs --exclude-dir=.superpowers
# cleanup (after probes 3 and 4)
claude mcp remove --scope local wa-probe
```

Note: `docs/` (this file and the plan) contain the literal string `probe-token`, so the grep excludes it. The brief's bare `grep -r probe-token .` would always match there and give a false FAIL.

Result: PENDING
