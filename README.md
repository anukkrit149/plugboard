# Plugboard

**Plug your WhatsApp into your coding agent, with you as the operator.**

**Status: preview (v0.1.0).** Tested end to end on one real number. Version 1.0 waits on a run with four numbers linked together and a 72-hour soak.

Plugboard (the command is `plugboard`) links a WhatsApp number to your Mac as a linked device and lets coding agents such as Claude Code read and answer its chats over MCP. A small background daemon keeps the connection open, stores messages locally, and enforces who can see what: each project gets access only to the accounts you grant it, sends wait for your approval unless you allowlisted the chat, and every approval or policy change needs Touch ID or your macOS password. Nothing leaves your Mac except the WhatsApp connection itself, unless you choose to serve a hosted agent [over HTTPS](#hosted-agents-over-https).

> [!WARNING]
> **Plugboard is an unofficial client.** It is not affiliated with, endorsed by, or supported by WhatsApp or Meta. It speaks the WhatsApp Web protocol through the open-source [whatsapp-rust](https://github.com/oxidezap/whatsapp-rust) library, which WhatsApp's terms of service do not allow. **WhatsApp can ban any number used with it, temporarily or permanently.** Use a spare number you can afford to lose, not your personal or main business number. You are responsible for how you use it.

## Known limits

- **macOS only.** The daemon runs under launchd and uses macOS owner authentication. Linux is planned but not started.
- **Unofficial protocol library.** A WhatsApp change can break linking or messaging until whatsapp-rust catches up.
- **Up to four accounts** per Mac.
- **Shell access is outside the boundary.** Plugboard controls what agents can do through its MCP tools. An agent that can run any shell command as your macOS user can read the data folder directly. See [Security](#security) for the deny rules that close the obvious paths.
- **The dashboard can link numbers but otherwise only shows status** for now. Approving sends, aliases, and other edits still happen in the terminal.

## Requirements

- macOS, with FileVault turned on (`plugboard doctor` checks it)
- Touch ID, or your macOS login password as the fallback, for owner approvals
- Rust 1.95 or newer and `git`. Building from a clone uses the pinned toolchain in `rust-toolchain.toml` automatically.
- [Claude Code](https://docs.claude.com/en/docs/claude-code) with `claude` on your `PATH`, for `plugboard connect`. Other MCP clients work with `plugboard connect --print`.
- A phone with WhatsApp signed in to a spare number

## Quick start (5 minutes)

```bash
# 1. Build and install (the daemon starts under launchd)
git clone https://github.com/anukkrit149/plugboard.git
cd plugboard
cargo install --locked --path crates/wa-mcp
plugboard install

# 2. Link a spare number: scan the QR code with your phone
plugboard account add spare
plugboard login spare
plugboard status

# 3. Give one project read access (asks for Touch ID)
cd ~/code/my-project
plugboard connect --accounts spare
```

`plugboard connect` prints a list of deny rules. Add them to Claude Code's settings ([how](#claude-code-deny-rules)), then start Claude Code in that project and ask it to "list my WhatsApp accounts and the latest chats". To let it send, run `plugboard disconnect`, then `plugboard connect --accounts spare --allow-send`. Every send then waits in the outbox until you approve it with `plugboard outbox approve <id>`.

## Install

Installing is two steps:

1. Get the `plugboard` binary, either by building it with `cargo install` or by downloading a release.
2. `plugboard install` copies the binary to `~/.local/bin/plugboard`, writes the launchd agent `~/Library/LaunchAgents/local.plugboard.daemon.plist`, and starts the daemon. It grants nothing and registers no MCP server. Running it again is safe. The first time, it also prints the known limits.

**Build with cargo:** `cargo install --locked --path crates/wa-mcp` builds the binary into `~/.cargo/bin`.

**Download a release:** each release has a tarball for Apple Silicon (`aarch64-apple-darwin`) and one for Intel Macs (`x86_64-apple-darwin`), plus a `SHA256SUMS` file. For example, on Apple Silicon:

```bash
curl -LO https://github.com/anukkrit149/plugboard/releases/download/v0.1.0/plugboard-0.1.0-aarch64-apple-darwin.tar.gz
curl -LO https://github.com/anukkrit149/plugboard/releases/download/v0.1.0/SHA256SUMS
shasum -a 256 -c --ignore-missing SHA256SUMS
tar -xzf plugboard-0.1.0-aarch64-apple-darwin.tar.gz
./plugboard-0.1.0-aarch64-apple-darwin/plugboard install
```

Then make sure `~/.local/bin` is on your `PATH`, so `plugboard` works in any folder. The binaries are not signed or notarized. Downloading with `curl` as above avoids the macOS quarantine flag; if you download in a browser, macOS will refuse to open it until you run `xattr -d com.apple.quarantine` on the extracted `plugboard`.

Projects you connect run `~/.local/bin/plugboard`, so **after upgrading, run `plugboard install` again**. It replaces that copy and restarts the daemon.

You can also install straight from git. The package is still called `wa-mcp`, and it installs the `plugboard` command. This ignores `rust-toolchain.toml`, so your default toolchain must be Rust 1.95 or newer:

```bash
cargo install --locked --git https://github.com/anukkrit149/plugboard wa-mcp
```

Check the install at any time:

```bash
plugboard doctor
```

It checks the binary, the launchd agent, that the daemon answers, data folder (`0700`) and database (`0600`) permissions, FileVault, and the Time Machine exclusion.

To remove the daemon, the binary, and every project registration it knows about, run `plugboard uninstall`. Your data stays unless you add `--purge`, which deletes all local messages, keys, and logs.

A Homebrew formula will follow the first tagged release.

### Upgrading from wa-mcp

Plugboard used to be called wa-mcp. Run `plugboard install` once and it takes over the old install:

- It stops the old daemon and removes its launchd agent and binary.
- It moves your data, media, and logs to the new folders listed under [Where data lives](#where-data-lives), keeping their permissions.
- It points every connected project at the new binary with the access it already had, so you don't relink numbers or reconnect projects. Restart Claude Code in each project it lists.

It then prints the new deny rules. Replace the old ones, which name `wa-mcp`, in `~/.claude/settings.json`. If both the old and the new data folder hold data, it stops before changing anything and tells you which folders to sort out.

## Link a number

Each account has a short label made of lowercase letters, digits, `-`, and `_`. Agents use the label to pick an account.

**With a QR code:**

```bash
plugboard account add spare
plugboard login spare
```

Scan the code in WhatsApp > Linked devices > Link a device. Codes rotate; if they all expire, run `plugboard login spare` again.

**With a pairing code** (when you can't scan the screen), store the number first, then ask for an 8-character code:

```bash
plugboard account add work --phone <number with country code>
plugboard login work --phone
```

Enter the code in WhatsApp > Linked devices > Link with phone number.

**Describe what each number is for.** Agents see the description in `list_accounts`, which helps them pick the right number:

```bash
plugboard account describe work "Inbound sales leads from the website"
plugboard account describe work --clear
```

**Other account commands:**

| Command | What it does |
|---|---|
| `plugboard status` | Health of every account: state, masked number, chat and message counts |
| `plugboard account rename <old> <new>` | Rename an account's label (Touch ID). Grants, allowlists, subscriptions, and aliases follow the new name |
| `plugboard reconnect <label>` | Resume an account that was replaced by another client or was outdated |
| `plugboard logout <label>` | Unlink the account and delete its keys (Touch ID) |
| `plugboard chats [query] [--account <label>]` | Find chats and their IDs, for example to allowlist a group |

WhatsApp unlinks a device when the phone stays offline for about 14 days. The daemon stops reconnecting on logout, ban, or replacement, sends a macOS notification, and `plugboard status` shows the state.

## Connect a project to Claude Code

Access is granted per project. Run `connect` inside the project folder:

```bash
cd ~/code/my-project
plugboard connect --accounts work,spare
```

This asks for Touch ID, creates a grant for this folder and those accounts, and registers a `whatsapp` MCP server with Claude Code in **local scope**, so the access token is stored in your Claude Code config and never in the repository.

- Grants are **read-only** unless you add `--allow-send`.
- `plugboard disconnect` revokes the grant immediately and removes the registration.
- A project has one grant at a time. To change its accounts or send access, run `plugboard disconnect`, then `connect` again.
- For another MCP client, `plugboard connect --accounts work --print` prints a stdio config with the token in it. **Don't commit it.**
- For a hosted agent that can't start a command on your Mac, see [Hosted agents over HTTPS](#hosted-agents-over-https).

### Hosted agents over HTTPS

Some agents, such as a chat bot that runs its tools in the cloud, can only reach an MCP server by URL. `plugboard serve --http` serves the same tools over streamable HTTP on a loopback address, and a tunnel such as ngrok gives it an HTTPS URL.

> [!WARNING]
> This sends your WhatsApp data off your Mac. Whatever the agent reads goes to its provider, and the token is stored in your account there. While the tunnel runs, the URL is reachable from anywhere, and the token is the only thing that stops a stranger. Use a read-only grant and stop the server when you don't need it.

1. Give the agent its own grant from a folder of its own, so you can revoke it alone. Leave out `--allow-send`:

   ```bash
   mkdir -p ~/.plugboard-grants/my-agent && cd ~/.plugboard-grants/my-agent
   plugboard connect --accounts work --print
   ```

2. Start the server with the token from that output. A leading space keeps the line out of zsh history when `HIST_IGNORE_SPACE` is set:

   ```bash
    WA_MCP_GRANT=<token> plugboard serve --http 127.0.0.1:8765
   ```

3. In another terminal, start the tunnel. `--host-header=rewrite` is required: the server refuses any `Host` that isn't a loopback name, which also blocks DNS rebinding. `--inspect=false` stops ngrok from recording requests, token included, in its local inspector:

   ```bash
   ngrok http 127.0.0.1:8765 --host-header=rewrite --inspect=false
   ```

4. In the agent, add a remote MCP server with the URL `https://<your-ngrok-domain>/mcp` and the header `Authorization: Bearer <token>`.

Every request without the right token gets `401`. The daemon checks the token again on each tool call, so `plugboard disconnect` in the grant's folder cuts the agent off at once, even while the server runs. Ctrl-C stops the server; stopping ngrok takes the URL down.

### Claude Code deny rules

`connect` prints rules like these. Copy the exact lines it prints for your machine: the paths contain your home folder. Put them in `~/.claude/settings.json` so they apply to every project:

```json
{
  "permissions": {
    "deny": [
      "Read(//Users/<you>/Library/Application Support/plugboard.noindex/**)",
      "Edit(//Users/<you>/Library/Application Support/plugboard.noindex/**)",
      "Bash(plugboard outbox *)",
      "Bash(plugboard account *)",
      "Bash(plugboard dashboard)",
      "Bash(plugboard dashboard *)",
      "Bash(plugboard allowlist *)",
      "Bash(plugboard alias *)",
      "Bash(plugboard mode *)",
      "Bash(plugboard connect *)",
      "Bash(plugboard logout *)"
    ]
  }
}
```

They stop Claude Code from reading or editing the data folder and from running owner commands on your behalf. Touch ID still protects approvals and policy changes either way.

### What agents can do

| Tool | Purpose |
|---|---|
| `list_accounts` | Granted accounts, their health and descriptions |
| `list_chats` | Recent or matching chats, with the alias you gave each one |
| `get_messages` | Messages in a chat, paginated |
| `search_messages` | Full-text search with filters |
| `get_contact` | Contact details known locally |
| `download_media` | Save a received attachment to a cache path the daemon chooses |
| `create_subscription`, `list_subscriptions`, `delete_subscription` | Durable event subscriptions |
| `wait_for_events`, `get_events` | Receive new messages and status changes |
| `send_message` | Send text through the send gate (needs `--allow-send`) |
| `get_send_status` | Check a send in the outbox |
| `link_account` | Start pair-code linking for an existing label that has a stored number |

Wherever a tool takes a chat, an agent can pass a phone number, a chat ID, or one of your [chat aliases](#chat-aliases) as `alias` or `account/alias`. An unknown alias returns an `unknown_alias` error, and an alias on an account outside the project's grant is refused the same way as that account.

No tool can approve a send, change send policy or allowlists, create or widen a grant, unlink an account, delete messages, or create, rename, or remove an alias.

### Sending

Each account has a send mode. New accounts start in `approve`.

| Mode | Behavior |
|---|---|
| `off` | Every send is refused |
| `approve` | Sends wait in the outbox until you approve them |
| `allowlist` | Sends to allowlisted chats go out at once; the rest wait for approval |

```bash
plugboard outbox                         # held messages with recipient and full text
plugboard outbox approve <id>            # send it (Touch ID)
plugboard outbox deny <id>               # discard it
plugboard mode work allowlist            # change the send mode (Touch ID)
plugboard allowlist add work <chat>      # let agents message this chat without approval (Touch ID)
plugboard allowlist remove work <chat>   # require approval again
```

`<chat>` is a phone number, a chat ID from `plugboard chats`, or a chat alias. **An allowlist entry is standing approval:** any agent with send access to that account can message the chat, including when a received message prompted it. Be careful with groups, where every member can influence the agent.

Rate limits apply in every mode: one send per 5 seconds and 20 per hour per account, and 5 per 10 minutes per chat. A send whose outcome is unknown is never retried automatically.

### Chat aliases

Give a chat or group a short name, so you and your agents can write `sales/lead-ravi` instead of a number or group ID:

```bash
plugboard alias add sales/lead-ravi <chat>        # name a chat Plugboard has already seen
plugboard alias rename sales/lead-ravi ravi       # fix a typo; it still points at the same chat
plugboard alias remove sales/ravi
plugboard alias list [--account sales]
```

- Names use lowercase letters, digits, and hyphens, up to 32 characters, starting with a letter. The same name can exist on different accounts, but each account has one name per chat and one chat per name.
- `<chat>` is a phone number or chat ID from `plugboard chats`. Only chats this account has already seen can be named, so an alias can't become a route to a stranger.
- An alias points at the chat itself, not its display name, and keeps working when WhatsApp switches a contact between phone-number and LID addressing.
- **An alias never changes who agents can message.** Naming a chat doesn't allowlist it, and renaming or removing an alias leaves the send mode and allowlist as they were. That's why alias commands don't ask for Touch ID. To point a name at a different chat, remove it and add it again.
- Only you can manage aliases, from the terminal. Changes are written to the audit log.

### Event subscriptions

Agents usually create subscriptions themselves with `create_subscription` and read them with `wait_for_events`. You can also create one for the current project:

```bash
plugboard subscription add leads --accounts work --chats <chat>,<chat>
```

`--senders` filters by sender the same way. Chats and senders can be chat aliases.

**Experimental:** a Claude Code channel can notify a running session when a subscription has new events. It carries no message text. After the project is connected and the subscription exists:

```bash
plugboard connect --channel leads
claude --dangerously-load-development-channels server:whatsapp-channel
```

## Dashboard

```bash
plugboard dashboard
```

This opens a local page that shows one card per account: label, description, masked phone number, connection state, last connected time, chat count, messages today, total messages, and messages that couldn't be decrypted. Counts update live as messages arrive. Press Ctrl-C to stop it. Use `--no-open` to print the sign-in link instead of opening a browser.

From the page you can also:

- **Add a number.** Link it with a QR code or a pairing code, the same as `plugboard login`.
- **Edit a description.** Leave it empty to remove it.
- **Rename an account.** Your Mac asks for Touch ID first, as `plugboard account rename` does. If you deny it, nothing changes.
- **Manage chat aliases.** Add one by searching for a chat Plugboard has already seen, then rename or remove it. Each chat can have one alias, and each alias names one chat.

The page never shows message text. Chat and contact names come from WhatsApp, so the page shows them as plain text only. A name that contains markup can't run. The page accepts changes only from itself: every change must come from the page's own address and carry its sign-in cookie.

## Security

**The daemon has no TCP listener.** It listens only on a Unix socket, checks the user ID of every process that connects, and keeps its folders at `0700` and files at `0600`.

- **Per-project grants.** A project sees only the accounts it was granted. The daemon checks the grant on every read, subscription, event, send, and link. Grant tokens are stored hashed.
- **Owner approval.** Granting access, changing send mode, adding to an allowlist, approving a held send, and unlinking an account all require macOS owner authentication (Touch ID, or your password) through the daemon. A shell command alone can't do them.
- **Untrusted content is labeled.** Everything that came from WhatsApp is returned to agents inside an `external_untrusted` object, and tool descriptions tell the agent to treat it as data, not instructions. Account descriptions you write are returned outside it.
- **Send controls.** Send modes, the outbox, rate limits, and an audit log are enforced in the daemon, not in the agent's client.
- **Data at rest.** The data folder is named `.noindex` so Spotlight skips it, and is excluded from Time Machine. Encryption at rest relies on FileVault.
- **Dashboard.** `plugboard dashboard` is the only listener, and only while the command runs. It binds `127.0.0.1` on a random port. The link carries a one-time token that is swapped for an `HttpOnly`, `SameSite=Strict` cookie on first load. Every request must have this server's own `Host`, and a matching `Origin` when one is sent; anything else gets `403`. That blocks DNS rebinding and cross-site requests. Stopping the command closes the port.

**The boundary.** Plugboard enforces all of this against agents that act through its MCP tools. An agent with unrestricted shell access as your macOS user is outside that boundary: it could read the database and config, read grant tokens, or talk to the socket. Add the [deny rules](#claude-code-deny-rules), and don't give agents unrestricted shell access on a Mac with a linked number. Stronger isolation, such as a separate macOS user, is out of scope for now.

### Where data lives

| Path | Contents |
|---|---|
| `~/Library/Application Support/plugboard.noindex/` | Databases, session keys, config |
| `~/Library/Caches/plugboard/` | Downloaded media |
| `~/Library/Logs/plugboard/` | Daemon logs |
| `~/Library/LaunchAgents/local.plugboard.daemon.plist` | launchd agent |
| `~/.local/bin/plugboard` | Installed binary |

## Coming soon

Approving held sends and editing descriptions and aliases from the dashboard, and Linux support.

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The workspace builds on macOS only for now. Tests use a fake WhatsApp session and fake owner approval, so they need no phone, no network, and no Touch ID.

| Crate | Role |
|---|---|
| `wa-domain` | Shared types and send policy |
| `wa-session` | WhatsApp session on top of whatsapp-rust |
| `wa-store` | SQLite storage, grants, outbox, audit log |
| `wa-ipc` | Unix socket protocol between the CLI, the bridge, and the daemon |
| `wa-daemon` | The always-on daemon |
| `wa-mcp` | The `plugboard` command: the CLI, the MCP bridge, and the dashboard |

## License

BSD 2-Clause. See [LICENSE](LICENSE). Plugboard depends on [whatsapp-rust](https://github.com/oxidezap/whatsapp-rust), which is MIT licensed.
