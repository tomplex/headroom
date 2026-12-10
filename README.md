# Gauge

Claude and Gemini plan usage in the macOS menu bar. One Tauri app: it fetches
each account's meters every 5 minutes, keeps 14 days of samples for pace
projections, and serves the readings on `127.0.0.1:17380`.

- `GET /usage` — `{accounts, claude: {id: AccountUsage}, antigravity: AccountUsage}`
- `POST /refresh?account=<id>` — fetch one Claude account now; returns its newest reading
- `GET /` — the dropdown panel

Accounts: `~/.config/gauge/accounts.json`, `[{"id", "label", "config_dir"}]`
(`config_dir` is the account's `CLAUDE_CONFIG_DIR`, `""` for the default).
Absent, the default account alone. Gemini is whatever `agy` is logged into.

```sh
cargo test
cargo tauri build --debug && open target/debug/bundle/macos/Gauge.app
```

Launch the `.app`, never the raw binary: on macOS the raw binary dies in the
PNG decoder while Tauri loads the app icon (tauri-apps/tauri#7351, #11912).
