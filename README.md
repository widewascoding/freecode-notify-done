# Freecode Done → Phone Notifier

A small Windows tray app (Rust) that watches Freecode's local SQLite database
and sends a push notification to your phone via [ntfy.sh](https://ntfy.sh) when
a chat turn finishes — plus a Windows toast as a desk fallback.

No account, no API key, no Python needed.

## How it works

- Freecode records each turn in `~/.freecode/native/data/opencode/opencode.db`.
- When a turn finishes, a `session_message` row with `type='idle'` appears
  (with an `outcome` such as `succeeded`).
- The watcher polls that table (default every 2s) and pings for each new idle
  row in a chat whose turn it actually saw start (a user message), after a
  short confirmation window. If a new message is sent in that chat during the
  confirmation window, the ping is cancelled.
- Every chat is tracked separately and the ping names the chat. Finishes that
  happen close together are queued behind a cooldown so you never get
  duplicate pings.
- A single-instance mutex stops a second copy from running and double-pinging.

### What the ping says

Each ping names the chat and includes a short extractive summary of the final
answer, so you can tell at a glance whether to come back now:

| Title | ntfy priority | Meaning |
|---|---|---|
| `NEEDS YOU — <chat>` | `urgent` (may bypass DND) | The turn errored/failed, or the final sentences ask you something / say it's blocked. |
| `DONE — <chat>` | `high` (normal buzz) | Finished, nothing asked. The default for most turns. |
| `LOW · no rush — <chat>` | `low` (silent) | Succeeded cleanly (verified / tests pass / committed…). Safe to ignore until you're back. |

Example body:

```
Chat: New chat. Turn took ~400s.
Fixed the parser and committed the change.
```

Set `include_summary` to `false` for the old plain ping. `summary_max_chars`
(default 200) caps the summary length.

## Download (no build needed)

Grab the latest `freecode-notify-done-vX.Y.Z-windows-x64.zip` from
[Releases](../../releases/latest). Unzip it anywhere and run
`freecode-notify-done.exe` — no installer, no Rust, and no runtime DLLs
needed (Windows 10/11, x64).

The rest of this section is only for building from source.

## Setup

1. Build the release binary:

   ```
   cargo build --release
   ```

   Copy `target\release\freecode-notify-done.exe` next to where you want
   `config.json` to live.

2. Run `freecode-notify-done.exe` once. On first start it creates a
   `config.json` with a randomly generated private ntfy topic (or set
   `"topic"` yourself beforehand). `--show-topic` prints your subscribe URL.

3. Install the free **ntfy** app on your phone (Play Store / F-Droid / App
   Store), tap **+ → Subscribe to topic**, and enter the topic from your
   `config.json`. Or open your topic URL
   (`https://ntfy.sh/<your-topic>`) in a phone browser and allow
   notifications.

4. Allow the notification permission. Done.

> Anyone who knows your topic can subscribe to it, so keep it private —
> `config.json` is git-ignored for that reason. To rotate it, change `topic`
> and re-subscribe.

## Running

`freecode-notify-done.exe` with no arguments opens the tray app (no console
window). Right-click the bell icon:

- **Start watcher** — checked means watching; uncheck to pause pings.
- **Send test notification** — sends a phone ping + toast immediately.
- **Check for updates** — asks GitHub for the latest release; tells you if
  you're up to date or offers to open the download page when a newer version
  exists.
- **Exit program** — stops watching and quits.

CLI flags:

```
freecode-notify-done.exe                 # tray app (default)
freecode-notify-done.exe --tray          # tray app
freecode-notify-done.exe --foreground    # console watch (see live log)
freecode-notify-done.exe --background    # hidden background watch
freecode-notify-done.exe --test          # send a test ping
freecode-notify-done.exe --dry-run       # watch, log what would be sent
freecode-notify-done.exe --show-topic    # print your subscribe URL
freecode-notify-done.exe --check-updates # check GitHub for a newer release
```

To start at login, create a shortcut to `freecode-notify-done.exe` in your
Startup folder (`Win+R` → `shell:startup`).

## Configuration (`config.json`)

Created automatically next to the exe on first run. Copy
`config.example.json` as a starting point if you prefer.

| Key | Default | Meaning |
|---|---|---|
| `topic` | auto-generated | Private ntfy topic. Keep secret. |
| `server` | `https://ntfy.sh` | ntfy server base URL. |
| `db_path` | Freecode's default DB | Path to `opencode.db`. |
| `poll_seconds` | `2.0` | How often the database is checked. |
| `confirm_seconds` | `3.0` | Grace window before a finish is pinged. |
| `cooldown_seconds` | `20.0` | Minimum gap between pings. |
| `require_busy_seen` | `true` | Only ping turns that were seen start. |
| `include_summary` | `true` | Add chat summary + importance to pings. |
| `summary_max_chars` | `200` | Cap on summary length. |
| `notify_on_start` | `false` | Send a ping when watching begins. |
| `title` / `message` | generic | Used when summaries are disabled. |

Legacy keys `min_user_age_seconds` and `cpu_sanity_check` are accepted but
ignored.

## Files

- `src/main.rs` — watcher, summariser, tray UI and notifier.
- `Cargo.toml` / `Cargo.lock` — Rust package and pinned dependencies.
- `config.example.json` — sanitised config template.
- `config.json`, `watcher.log`, `watcher.pid`, `*.exe` — created at runtime,
  git-ignored.

## Logging and troubleshooting

`watcher.log` records every busy/done/ping event, a heartbeat about once a
minute, and any errors or panics.

- **No ping?** Check `watcher.log`. Use **Send test notification**; if the
  test arrives, re-check your subscription in the ntfy app and that
  notifications aren't silenced. If the log says
  "ignored (never saw this turn start)", set `require_busy_seen` to `false`.
- **Pings too early / duplicates?** Raise `confirm_seconds` or
  `cooldown_seconds`.
- **DB path wrong?** Set `db_path` in `config.json`.

## Requirements

- Windows 10/11 (tray app uses Win32; notifications use PowerShell/.NET).
- [Rust](https://rustup.rs) to build. With the GNU toolchain, a MinGW-w64
  linker must be available; the MSVC toolchain works out of the box with
  Visual Studio Build Tools.
