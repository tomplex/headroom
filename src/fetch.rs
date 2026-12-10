//! Impure: credentials, the two provider fetches, the sample store, and the
//! Hub that holds the last reading per account.

use crate::meters::{attach_projections, parse_antigravity, parse_plan_usage, tray_part, AccountUsage};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const REFRESH_S: f64 = 300.0;
// Failed fetches retry sooner: after a wake the network is often not up for
// the first attempt, and a full backoff pins the numbers to yesterday's.
const RETRY_S: f64 = 60.0;
const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

#[derive(Serialize, Deserialize, Clone)]
pub struct Account {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub config_dir: String,
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").expect("HOME"))
}

/// A .app started from Finder gets a PATH without the user's bin dirs.
fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain([home().join(".local/bin"), "/opt/homebrew/bin".into(), "/usr/local/bin".into()])
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// stdout of a child that exits 0 within `secs`; the child is killed past it.
fn run(mut cmd: Command, secs: u64) -> Result<String, String> {
    let mut child =
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + Duration::from_secs(secs);
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None if Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("timeout".into());
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let out = reader.join().unwrap_or_default();
    if status.success() { Ok(out) } else { Err(format!("{status}")) }
}

/// Claude Code namespaces its keychain item by config dir: the default dir
/// uses the bare name, any other appends sha256(CLAUDE_CONFIG_DIR)[:8].
pub fn keychain_item(config_dir: &str) -> String {
    if config_dir.is_empty() {
        return "Claude Code-credentials".into();
    }
    let hex: String = Sha256::digest(config_dir).iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("Claude Code-credentials-{hex}")
}

/// None when missing or expired: never refreshed here, any running Claude
/// Code session keeps it fresh.
fn oauth_token(config_dir: &str) -> Option<String> {
    let mut cmd = Command::new("security");
    cmd.args(["find-generic-password", "-s", &keychain_item(config_dir), "-w"]);
    let creds: Value = serde_json::from_str(&run(cmd, 5).ok()?).ok()?;
    let oauth = creds.get("claudeAiOauth")?;
    if oauth.get("expiresAt")?.as_f64()? / 1000.0 <= now() {
        return None;
    }
    Some(oauth.get("accessToken")?.as_str()?.to_string())
}

fn user_agent() -> &'static str {
    static UA: OnceLock<String> = OnceLock::new();
    UA.get_or_init(|| {
        let version = which("claude")
            .and_then(|p| {
                let mut cmd = Command::new(p);
                cmd.arg("--version");
                run(cmd, 10).ok()
            })
            .and_then(|out| {
                out.split(|c: char| !(c.is_ascii_digit() || c == '.'))
                    .find(|t| t.split('.').count() == 3 && t.split('.').all(|n| !n.is_empty()))
                    .map(str::to_string)
            })
            // A plausible version still lands in the friendly rate-limit bucket.
            .unwrap_or_else(|| "2.0.0".into());
        format!("claude-code/{version}")
    })
}

fn fetch_claude(config_dir: &str) -> Option<AccountUsage> {
    let Some(token) = oauth_token(config_dir) else {
        eprintln!("gauge: no valid OAuth token in keychain ({})", keychain_item(config_dir));
        return None;
    };
    let resp = ureq::get(USAGE_URL)
        .set("Authorization", &format!("Bearer {token}"))
        .set("anthropic-beta", "oauth-2025-04-20")
        .set("User-Agent", user_agent())
        .timeout(Duration::from_secs(10))
        .call();
    match resp.map_err(|e| e.to_string()).and_then(|r| r.into_json::<Value>().map_err(|e| e.to_string())) {
        Ok(data) => Some(parse_plan_usage(&data)),
        Err(e) => {
            eprintln!("gauge: plan usage fetch failed: {e}");
            None
        }
    }
}

/// The meters, unavailable when agy is not installed (nothing to show), or
/// None when the call fails or answers in a shape parse_antigravity does not know.
fn fetch_antigravity() -> Option<AccountUsage> {
    let Some(agy) = which("agy") else { return Some(AccountUsage::default()) };
    let mut cmd = Command::new(agy);
    // Not argv0 `agy`: periscope takes a process of that name under a pane for
    // an Antigravity agent. --log-file before the subcommand (agy rejects it
    // after) keeps each call from leaving a log file in agy's state dir.
    cmd.arg0("gauge-agy-usage").args(["--log-file", "/dev/null", "usage", "--json"]);
    let parsed = run(cmd, 20).and_then(|out| serde_json::from_str::<Value>(&out).map_err(|e| e.to_string()));
    match parsed.map(|data| parse_antigravity(&data)) {
        Ok(usage) if usage.available => Some(usage),
        Ok(_) => {
            eprintln!("gauge: antigravity usage: unrecognised output");
            None
        }
        Err(e) => {
            eprintln!("gauge: antigravity usage fetch failed: {e}");
            None
        }
    }
}

#[derive(Default)]
struct Slot {
    next_at: f64,
    data: Option<AccountUsage>,
}

pub struct Hub {
    pub accounts: Vec<Account>,
    db: Mutex<Connection>,
    claude: Mutex<HashMap<String, Slot>>,
    antigravity: Mutex<Slot>,
    // "account/meter" keys shown in the menu bar; pins.json beside the db.
    pins: Mutex<Vec<String>>,
    // One provider call at a time: the ticker and POST /refresh never race a
    // duplicate into an endpoint that 429s readily.
    fetching: Mutex<()>,
}

impl Hub {
    pub fn open() -> Hub {
        let dir = home().join(".config/gauge");
        std::fs::create_dir_all(&dir).expect("create ~/.config/gauge");
        let accounts = match std::fs::read_to_string(dir.join("accounts.json")) {
            Ok(text) => serde_json::from_str(&text).expect("~/.config/gauge/accounts.json: [{id, label, config_dir}]"),
            Err(_) => vec![Account { id: "default".into(), label: "A".into(), config_dir: String::new() }],
        };
        let db = Connection::open(dir.join("gauge.db")).expect("open gauge.db");
        // Unrounded utilization per meter per fetch, so slopes are not
        // quantized; account is in the key or two subscriptions' series
        // interleave into one slope.
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS usage_samples (
               at INTEGER NOT NULL, account TEXT NOT NULL, meter TEXT NOT NULL,
               percent REAL NOT NULL, resets_at INTEGER,
               PRIMARY KEY (account, meter, at));",
        )
        .expect("create usage_samples");
        db.execute("DELETE FROM usage_samples WHERE at < ?", [now() as i64 - 14 * 86400]).expect("prune");
        let pins = std::fs::read_to_string(dir.join("pins.json")).ok().and_then(|t| serde_json::from_str(&t).ok());
        Hub {
            accounts,
            pins: Mutex::new(pins.unwrap_or_default()),
            db: Mutex::new(db),
            claude: Mutex::default(),
            antigravity: Mutex::default(),
            fetching: Mutex::new(()),
        }
    }

    /// Fetch one Claude account now. Returns its newest reading, which is the
    /// previous one when the fetch failed: compare fetched_at.
    pub fn refresh(&self, acct: &Account) -> Option<AccountUsage> {
        let _one = self.fetching.lock().unwrap();
        let fetched = fetch_claude(&acct.config_dir).map(|mut usage| {
            let at = now();
            usage.fetched_at = Some(at as i64);
            let db = self.db.lock().unwrap();
            for (key, m) in &usage.meters {
                let _ = db.execute(
                    "INSERT OR IGNORE INTO usage_samples (at, account, meter, percent, resets_at) VALUES (?,?,?,?,?)",
                    params![at as i64, acct.id, key, m.utilization, m.resets_at],
                );
            }
            attach_projections(&mut usage.meters, at, |meter, since| {
                db.prepare("SELECT at, percent FROM usage_samples WHERE account=? AND meter=? AND at>=? ORDER BY at")
                    .and_then(|mut q| {
                        q.query_map(params![acct.id, meter, since], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
                    })
                    .unwrap_or_default()
            });
            usage
        });
        let mut cache = self.claude.lock().unwrap();
        let slot = cache.entry(acct.id.clone()).or_default();
        slot.next_at = now() + if fetched.is_some() { REFRESH_S } else { RETRY_S };
        if fetched.is_some() {
            slot.data = fetched;
        }
        slot.data.clone()
    }

    /// Refresh whatever is due.
    pub fn tick(&self) {
        for acct in &self.accounts {
            let due = self.claude.lock().unwrap().get(&acct.id).map_or(true, |s| now() >= s.next_at);
            if due {
                self.refresh(acct);
            }
        }
        if now() >= self.antigravity.lock().unwrap().next_at {
            let _one = self.fetching.lock().unwrap();
            let fetched = fetch_antigravity();
            let mut slot = self.antigravity.lock().unwrap();
            slot.next_at = now() + if fetched.is_some() { REFRESH_S } else { RETRY_S };
            if let Some(mut usage) = fetched {
                usage.fetched_at = usage.available.then(|| now() as i64);
                slot.data = Some(usage);
            }
        }
    }

    /// Every account gets an entry, so one dead credential reads as
    /// unavailable instead of dropping its key.
    pub fn snapshot(&self) -> Value {
        let cache = self.claude.lock().unwrap();
        let claude: serde_json::Map<String, Value> = self
            .accounts
            .iter()
            .map(|a| (a.id.clone(), json!(cache.get(&a.id).and_then(|s| s.data.clone()).unwrap_or_default())))
            .collect();
        json!({
            "accounts": self.accounts,
            "claude": claude,
            "antigravity": self.antigravity.lock().unwrap().data.clone().unwrap_or_default(),
            "pins": *self.pins.lock().unwrap(),
        })
    }

    /// Pin a meter to the menu bar, or unpin it.
    pub fn toggle_pin(&self, account: &str, meter: &str) {
        let key = format!("{account}/{meter}");
        let mut pins = self.pins.lock().unwrap();
        match pins.iter().position(|p| *p == key) {
            Some(i) => drop(pins.remove(i)),
            None => pins.push(key),
        }
        let _ = std::fs::write(home().join(".config/gauge/pins.json"), serde_json::to_string(&*pins).unwrap());
    }

    /// Menu-bar text: each Claude account's pinned meters, else its highest
    /// (the one closest to walling); Gemini only when pinned.
    pub fn title(&self) -> String {
        let pins = self.pins.lock().unwrap();
        let cache = self.claude.lock().unwrap();
        let agy = self.antigravity.lock().unwrap();
        let claude = self
            .accounts
            .iter()
            .filter_map(|a| tray_part(&a.id, &a.label, cache.get(&a.id).and_then(|s| s.data.as_ref()), &pins, true));
        claude.chain(tray_part("antigravity", "G", agy.data.as_ref(), &pins, false)).collect::<Vec<_>>().join("  ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keychain_item_is_bare_for_the_default_dir_and_hashed_otherwise() {
        assert_eq!(keychain_item(""), "Claude Code-credentials");
        assert_eq!(keychain_item("/Users/tom/.claude-b"), "Claude Code-credentials-f79ff3dd");
    }
}
