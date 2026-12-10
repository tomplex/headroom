# Headroom

Claude and Gemini plan usage in the macOS menu bar. One Tauri app: it fetches
each account's meters every 5 minutes, keeps 14 days of samples for pace
projections, and serves the readings on `127.0.0.1:17380`.

## The menu bar and the panel

- The menu bar shows each Claude account's highest meter, the one closest to
  walling. Click a meter in the panel to pin it instead; click again to unpin.
  Gemini appears only when one of its meters is pinned.
- 🔥 marks a meter on pace to pass 100% before its reset. 💤 marks a Fable
  budget on pace to go unused with the reset under 48h out.
- "Start new work on …" names the account whose week resets soonest, skipping
  walled accounts and, while another is clear, one whose session is on pace
  to wall within the hour.
- A notification fires when a meter passes 90% and 100%. The menu-bar
  item's right-click menu sends a test one.
- Opening the panel refreshes any reading not attempted in the last minute.
- An account whose sign-in expired says so. Headroom never refreshes a token:
  a running Claude Code session on that account does.

## Install

```sh
./install.sh   # release build -> ~/Applications/Headroom.app, started now and at login
```

Accounts: `~/.config/headroom/accounts.json`, `[{"id", "label", "config_dir"}]`
(`config_dir` is the account's `CLAUDE_CONFIG_DIR`, `""` for the default).
Absent, the default account alone. Gemini is whatever `agy` is logged into.

## Develop

```sh
cargo test
cargo tauri build --debug && open target/debug/bundle/macos/Headroom.app
```

Launch the `.app`, never the raw binary: on macOS the raw binary dies in the
PNG decoder while Tauri loads the app icon (tauri-apps/tauri#7351, #11912).

## HTTP

- `GET /usage` — `{accounts, claude: {id: AccountUsage}, antigravity: AccountUsage, pins, next}`
- `POST /refresh?account=<id>` — fetch one Claude account now; returns its newest reading
- `POST /pin?account=<id>&meter=<key>` — toggle a meter in the menu bar
- `GET /` — the panel
