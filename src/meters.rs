//! Pure: provider responses -> meters, and the pace projections on top.

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Mutex;

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Meter {
    pub label: String,
    pub percent: i64,
    pub utilization: f64,
    pub resets_at: Option<i64>,
    pub projected_percent: Option<i64>,
    pub projected_recent: Option<i64>,
    pub limit_at: Option<i64>,
    pub hot: bool,
    /// On pace to pass 100% before the reset, by either projection.
    pub over_pace: bool,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct AccountUsage {
    pub available: bool,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub meters: IndexMap<String, Meter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<i64>,
    /// Why the newest fetch failed, in words for the panel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

// (response field, meter key, label); null fields (seven_day_opus on plans
// without an Opus meter) are skipped.
const PLAN_METERS: [(&str, &str, &str); 4] = [
    ("five_hour", "session", "Current session"),
    ("seven_day", "week_all", "Current week (all models)"),
    ("seven_day_opus", "week_opus", "Current week (Opus only)"),
    ("seven_day_sonnet", "week_sonnet", "Current week (Sonnet only)"),
];

static WARNED_FIELDS: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn epoch(v: Option<&Value>) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(v?.as_str()?).ok().map(|d| d.timestamp())
}

fn meter(label: String, utilization: f64, resets_at: Option<i64>) -> Meter {
    Meter { label, percent: utilization.round_ties_even() as i64, utilization, resets_at, ..Default::default() }
}

fn slug(name: &str) -> String {
    let s: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' }).collect();
    s.split_whitespace().collect::<Vec<_>>().join("_")
}

/// Anthropic's OAuth usage response -> meters.
pub fn parse_plan_usage(data: &Value) -> AccountUsage {
    // Unreleased meters arrive as null codename fields; say so once when one
    // goes live, or a new per-model meter is dropped without a trace.
    if let Some(obj) = data.as_object() {
        let mut warned = WARNED_FIELDS.lock().unwrap();
        let warned = warned.get_or_insert_with(HashSet::new);
        for (field, entry) in obj {
            let known = field == "extra_usage" || PLAN_METERS.iter().any(|(f, _, _)| f == field);
            if !known && entry.get("utilization").is_some_and(|u| !u.is_null()) && warned.insert(field.clone()) {
                eprintln!("headroom: usage endpoint has live unmapped meter {field:?}: {entry}");
            }
        }
    }
    let mut meters = IndexMap::new();
    for (field, key, label) in PLAN_METERS {
        let Some(util) = data.get(field).and_then(|e| e.get("utilization")).and_then(Value::as_f64) else { continue };
        meters.insert(key.to_string(), meter(label.to_string(), util, epoch(data[field].get("resets_at"))));
    }
    // Per-model weekly sub-limits live in `limits`, not as top-level fields.
    for lim in data.get("limits").and_then(Value::as_array).into_iter().flatten() {
        let Some(model) = lim.pointer("/scope/model/display_name").and_then(Value::as_str) else { continue };
        let pct = lim.get("percent").and_then(Value::as_f64).unwrap_or(0.0);
        // is_active means "currently binding", false while usage accumulates
        // under the cap: gating on it alone hides the meter exactly then.
        if !(lim.get("is_active").and_then(Value::as_bool).unwrap_or(false) || pct > 0.0) {
            continue;
        }
        meters.insert(
            format!("week_{}", slug(model)),
            meter(format!("Current week ({model} only)"), pct, epoch(lim.get("resets_at"))),
        );
    }
    AccountUsage { available: !meters.is_empty(), meters, ..Default::default() }
}

/// `agy usage --json` -> meters: remaining becomes used, session before week
/// within a group. A bucket never drawn from (full, 1970 reset) or one this
/// cannot read is left out; the rest still show.
pub fn parse_antigravity(data: &Value) -> AccountUsage {
    let groups = data.pointer("/command/data/groups").and_then(Value::as_array);
    let (Some("SUCCESS"), Some(groups)) = (data.get("status").and_then(Value::as_str), groups) else {
        return AccountUsage::default();
    };
    let mut meters = IndexMap::new();
    for group in groups {
        let (Some(name), Some(buckets)) =
            (group.get("name").and_then(Value::as_str), group.get("buckets").and_then(Value::as_array))
        else {
            return AccountUsage::default();
        };
        let name = match name.len().checked_sub(6).filter(|&i| name.is_char_boundary(i)) {
            Some(i) if name[i..].eq_ignore_ascii_case("models") && name[..i].ends_with(char::is_whitespace) => {
                name[..i].trim_end()
            }
            _ => name,
        };
        let mut rows = Vec::new();
        for b in buckets {
            let (order, word) = match b.get("window").and_then(Value::as_str) {
                Some("5h") => (0, "session"),
                Some("weekly") => (1, "week"),
                _ => continue,
            };
            let key = match b.get("id") {
                Some(Value::String(s)) => s.clone(),
                Some(v) if !v.is_null() => v.to_string(),
                _ => continue,
            };
            let (Some(resets_at), Some(remaining)) =
                (epoch(b.get("reset_time")), b.get("remaining_fraction").and_then(Value::as_f64))
            else {
                continue;
            };
            let used = (1.0 - remaining) * 100.0;
            if used <= 0.0 && resets_at <= 0 {
                continue;
            }
            rows.push((order, key, meter(format!("{name} {word}"), used, Some(resets_at).filter(|&r| r != 0))));
        }
        rows.sort_by_key(|r| r.0);
        meters.extend(rows.into_iter().map(|(_, k, m)| (k, m)));
    }
    AccountUsage { available: true, meters, ..Default::default() }
}

/// Annotate each meter with where it is heading.
///
/// projected_percent: whole-window average pace carried to reset; suppressed
/// in the first 5% of the window, where the ratio explodes.
/// projected_recent / limit_at: slope of the stored samples (last hour for the
/// session, last 24h for weeklies, so a sleep/work cycle is averaged in);
/// limit_at only when 100% lands before the reset. Needs samples spanning
/// 10 min (session) or 12h (weekly).
/// hot: recent rate >= 2x the rate that would use exactly 100% by reset.
pub fn attach_projections(
    meters: &mut IndexMap<String, Meter>,
    now: f64,
    samples_for: impl Fn(&str, i64) -> Vec<(i64, f64)>,
) {
    for (key, m) in meters.iter_mut() {
        let (window, slope_win, min_span) = match key.as_str() {
            "session" => (5.0 * 3600.0, 3600.0, 600.0),
            k if k.starts_with("week_") => (7.0 * 86400.0, 24.0 * 3600.0, 12.0 * 3600.0),
            _ => continue,
        };
        let Some(resets_at) = m.resets_at.map(|r| r as f64) else { continue };
        let window_start = resets_at - window;
        let elapsed = now - window_start;
        if elapsed <= window && elapsed >= window * 0.05 {
            m.projected_percent = Some((m.utilization * window / elapsed).round_ties_even() as i64);
            m.over_pace = m.projected_percent > Some(100);
        }
        let samples = samples_for(key, window_start.max(now - slope_win) as i64);
        let (Some(&(t0, p0)), Some(&(t1, p1))) = (samples.first(), samples.last()) else { continue };
        if ((t1 - t0) as f64) < min_span || p1 <= p0 {
            continue;
        }
        let rate = (p1 - p0) / (t1 - t0) as f64;
        m.projected_recent = Some((m.utilization + rate * (resets_at - now)).round_ties_even() as i64);
        m.hot = rate >= 2.0 * 100.0 / window;
        m.over_pace |= m.hot;
        let eta = now.max(now + (100.0 - m.utilization) / rate);
        if eta < resets_at {
            m.limit_at = Some(eta as i64);
        }
    }
}

/// One account's menu-bar text: its pinned meters ("id/meter" in `pins`), or
/// its highest when none is pinned. `always` is false for an account that
/// shows only when pinned.
pub fn tray_part(id: &str, label: &str, usage: Option<&AccountUsage>, pins: &[String], always: bool) -> Option<String> {
    let meters = usage.filter(|u| u.available).map(|u| &u.meters);
    let mut shown: Vec<&Meter> =
        meters.iter().flat_map(|m| m.iter()).filter(|(k, _)| pins.contains(&format!("{id}/{k}"))).map(|(_, m)| m).collect();
    if shown.is_empty() && always {
        shown.extend(meters.and_then(|m| m.values().max_by_key(|m| m.percent)));
    }
    if shown.is_empty() {
        return always.then(|| format!("{label} –"));
    }
    let nums: Vec<String> = shown.iter().map(|m| m.percent.to_string()).collect();
    let flame = if shown.iter().any(|m| m.over_pace) { "🔥" } else { "" };
    Some(format!("{label} {}%{flame}", nums.join("/")))
}

/// Meters that passed 90% or 100% between two readings, as notification text.
pub fn crossings(prev: &AccountUsage, new: &AccountUsage) -> Vec<String> {
    let crossed = |key: &String, m: &Meter| {
        let before = prev.meters.get(key)?.percent;
        [100, 90].into_iter().find(|&t| before < t && m.percent >= t)?;
        Some(format!("{} is at {}%", m.label, m.percent))
    };
    new.meters.iter().filter_map(|(k, m)| crossed(k, m)).collect()
}

#[derive(Serialize, Debug, PartialEq)]
pub struct NextUp {
    pub account: String,
    /// Set when every account is walled: when this one, the first back, returns.
    pub walled_until: Option<i64>,
    pub fable_walled: bool,
}

/// Which account to start new work on: the one whose week resets soonest
/// (its budget expires first), skipping walled accounts, and on a first pass
/// those whose session is on pace to wall within the hour. Everything walled:
/// the account that is back first. Accounts without a reading are no candidates.
pub fn next_up(readings: &[(&str, Option<&AccountUsage>)], now: i64) -> Option<NextUp> {
    // A reading can outlive its window (sign-in expired overnight): a meter
    // whose reset has passed walls nothing.
    fn walling(u: &AccountUsage, now: i64) -> Vec<&Meter> {
        let live = |m: &&Meter| m.percent >= 100 && m.resets_at.map_or(true, |r| r > now);
        ["session", "week_all"].into_iter().filter_map(|k| u.meters.get(k)).filter(live).collect()
    }
    let walled = |u: &AccountUsage| !walling(u, now).is_empty();
    let pressured = |u: &AccountUsage| u.meters.get("session").and_then(|m| m.limit_at).is_some_and(|t| t <= now + 3600);
    let mut ready: Vec<(&str, &AccountUsage)> =
        readings.iter().filter_map(|&(id, u)| Some((id, u.filter(|u| u.available)?))).collect();
    ready.sort_by_key(|(_, u)| u.meters.get("week_all").and_then(|m| m.resets_at).unwrap_or(i64::MAX));
    let pick = |id: &str, u: &AccountUsage, walled_until| NextUp {
        account: id.to_string(),
        walled_until,
        fable_walled: u.meters.iter().any(|(k, m)| k.starts_with("week_fable") && m.percent >= 100),
    };
    let open = ready.iter().find(|(_, u)| !walled(u) && !pressured(u)).or_else(|| ready.iter().find(|(_, u)| !walled(u)));
    if let Some((id, u)) = open {
        return Some(pick(id, u, None));
    }
    // Back when the last of its walling meters resets.
    let back = |u: &AccountUsage| walling(u, now).iter().map(|m| m.resets_at.unwrap_or(i64::MAX)).max().unwrap_or(i64::MAX);
    let (id, u) = ready.iter().min_by_key(|(_, u)| back(u))?;
    Some(pick(id, u, Some(back(u))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_780_000_000;

    fn session(util: f64, resets_at: Option<i64>) -> IndexMap<String, Meter> {
        IndexMap::from([("session".to_string(), meter("s".into(), util, resets_at))])
    }
    fn project(mut m: IndexMap<String, Meter>, samples: &[(i64, f64)]) -> Meter {
        attach_projections(&mut m, NOW as f64, |_, _| samples.to_vec());
        m.swap_remove_index(0).unwrap().1
    }

    #[test]
    fn plan_usage_maps_meters_skips_nulls_and_surfaces_sub_limits() {
        let u = parse_plan_usage(&json!({
            "five_hour": {"utilization": 41.6, "resets_at": "2026-06-11T18:00:00.123456+00:00"},
            "seven_day": {"utilization": 12.0, "resets_at": null},
            "seven_day_opus": null,
            "seven_day_sonnet": {"utilization": 3.0, "resets_at": "garbage"},
            "limits": [
                {"scope": {"model": {"display_name": "Fable 5.1"}}, "percent": 30, "is_active": false, "resets_at": "2026-06-14T10:00:00Z"},
                {"scope": {"model": {"display_name": "Dormant"}}, "percent": 0, "is_active": false},
                {"scope": null, "percent": 50, "is_active": true},
            ],
        }));
        assert!(u.available);
        assert_eq!(u.meters.keys().collect::<Vec<_>>(), ["session", "week_all", "week_sonnet", "week_fable_5_1"]);
        assert_eq!((u.meters["session"].percent, u.meters["session"].resets_at), (42, Some(1_781_200_800)));
        assert_eq!(u.meters["week_all"].resets_at, None);
        assert_eq!(u.meters["week_sonnet"].resets_at, None);
        assert_eq!(u.meters["week_fable_5_1"].label, "Current week (Fable 5.1 only)");
        assert!(!parse_plan_usage(&json!({})).available);
    }

    #[test]
    fn antigravity_turns_remaining_into_used_session_first_and_drops_the_unread() {
        let u = parse_antigravity(&json!({"status": "SUCCESS", "command": {"data": {"groups": [
            {"name": "Gemini Pro Models", "buckets": [
                {"id": "pro-w", "window": "weekly", "remaining_fraction": 0.75, "reset_time": "2026-06-14T10:00:00Z"},
                {"id": "pro-s", "window": "5h", "remaining_fraction": 0.5, "reset_time": "2026-06-11T18:00:00Z"},
                {"id": "pro-m", "window": "monthly", "remaining_fraction": 0.5, "reset_time": "2026-06-11T18:00:00Z"},
            ]},
            {"name": "Flash", "buckets": [
                {"id": "fl-s", "window": "5h", "remaining_fraction": 1.0, "reset_time": "1970-01-01T00:00:00Z"},
            ]},
        ]}}}));
        assert!(u.available);
        assert_eq!(u.meters.keys().collect::<Vec<_>>(), ["pro-s", "pro-w"]);
        assert_eq!((u.meters["pro-s"].label.as_str(), u.meters["pro-s"].percent), ("Gemini Pro session", 50));
        assert_eq!(u.meters["pro-w"].percent, 25);
        assert!(!parse_antigravity(&json!({"status": "ERROR"})).available);
        assert!(!parse_antigravity(&json!({"status": "SUCCESS", "command": {}})).available);
    }

    #[test]
    fn tray_shows_pins_else_the_highest_and_flames_on_what_it_shows() {
        let mut meters = IndexMap::from([
            ("week_all".to_string(), meter("a".into(), 42.0, None)),
            ("week_fable".to_string(), meter("f".into(), 80.0, None)),
        ]);
        meters["week_fable"].over_pace = true;
        let u = AccountUsage { available: true, meters, ..Default::default() };
        let pin = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(tray_part("a", "A", Some(&u), &[], true).unwrap(), "A 80%🔥");
        assert_eq!(tray_part("a", "A", Some(&u), &pin(&["a/week_all"]), true).unwrap(), "A 42%");
        assert_eq!(tray_part("a", "A", Some(&u), &pin(&["a/week_fable", "a/week_all", "b/x"]), true).unwrap(), "A 42/80%🔥");
        assert_eq!(tray_part("a", "A", None, &[], true).unwrap(), "A –");
        assert_eq!(tray_part("g", "G", Some(&u), &[], false), None);
        assert_eq!(tray_part("g", "G", Some(&u), &pin(&["g/week_all"]), false).unwrap(), "G 42%");
    }

    fn account(meters: &[(&str, f64, Option<i64>)]) -> AccountUsage {
        let meters = meters.iter().map(|&(k, util, resets)| (k.to_string(), meter(k.into(), util, resets))).collect();
        AccountUsage { available: true, meters, ..Default::default() }
    }

    #[test]
    fn crossings_fire_once_per_threshold_and_never_on_a_first_or_falling_reading() {
        let at = |pct: f64| account(&[("session", pct, None)]);
        assert_eq!(crossings(&at(85.0), &at(92.0)), ["session is at 92%"]);
        assert_eq!(crossings(&at(85.0), &at(100.0)), ["session is at 100%"]);
        assert!(crossings(&at(92.0), &at(95.0)).is_empty());
        assert!(crossings(&at(95.0), &at(3.0)).is_empty());
        assert!(crossings(&AccountUsage::default(), &at(95.0)).is_empty());
    }

    #[test]
    fn next_up_drains_the_soonest_reset_and_routes_around_walls() {
        let soon = account(&[("session", 10.0, None), ("week_all", 40.0, Some(NOW + 86400))]);
        let later = account(&[("week_all", 5.0, Some(NOW + 5 * 86400))]);
        let fresh = account(&[("week_all", 0.0, None)]);
        let next = |r: &[(&str, Option<&AccountUsage>)]| next_up(r, NOW).map(|n| (n.account, n.walled_until));
        assert_eq!(next(&[("fresh", Some(&fresh)), ("later", Some(&later)), ("soon", Some(&soon))]), Some(("soon".into(), None)));
        assert_eq!(next(&[("none", None), ("later", Some(&later))]), Some(("later".into(), None)));
        assert_eq!(next(&[("none", None)]), None);

        let walled = account(&[("session", 100.0, Some(NOW + 7200)), ("week_all", 40.0, Some(NOW + 86400))]);
        assert_eq!(next(&[("walled", Some(&walled)), ("later", Some(&later))]), Some(("later".into(), None)));

        let was_walled = account(&[("session", 100.0, Some(NOW - 60)), ("week_all", 40.0, Some(NOW + 86400))]);
        assert_eq!(next(&[("was", Some(&was_walled)), ("later", Some(&later))]), Some(("was".into(), None)));

        // Session on pace to wall within the hour: skipped while another is clear, used when none is.
        let mut hot = account(&[("session", 80.0, Some(NOW + 9000)), ("week_all", 40.0, Some(NOW + 86400))]);
        hot.meters["session"].limit_at = Some(NOW + 1800);
        assert_eq!(next(&[("hot", Some(&hot)), ("later", Some(&later))]), Some(("later".into(), None)));
        assert_eq!(next(&[("hot", Some(&hot)), ("walled", Some(&walled))]), Some(("hot".into(), None)));

        // Everything walled: the first one back, and when.
        let week_walled = account(&[("week_all", 100.0, Some(NOW + 86400)), ("week_fable", 100.0, None)]);
        let n = next_up(&[("week", Some(&week_walled)), ("walled", Some(&walled))], NOW).unwrap();
        assert_eq!((n.account.as_str(), n.walled_until, n.fable_walled), ("walled", Some(NOW + 7200), false));
        assert!(next_up(&[("week", Some(&week_walled))], NOW).unwrap().fable_walled);
    }

    #[test]
    fn average_pace() {
        // Halfway through the 5h window at 60% -> on pace for 120%.
        let m = project(session(60.0, Some(NOW + 9000)), &[]);
        assert_eq!((m.projected_percent, m.limit_at, m.over_pace), (Some(120), None, true));
        // 10 minutes in (3% elapsed) the ratio explodes.
        assert_eq!(project(session(2.0, Some(NOW + 5 * 3600 - 600)), &[]).projected_percent, None);
        assert_eq!(project(session(50.0, None), &[]).projected_percent, None);
        // 3.5 days into the week at 80% -> 160%.
        let mut week = IndexMap::from([("week_fable".to_string(), meter("w".into(), 80.0, Some(NOW + 302_400)))]);
        attach_projections(&mut week, NOW as f64, |_, _| vec![]);
        assert_eq!(week["week_fable"].projected_percent, Some(160));
    }

    #[test]
    fn recent_slope() {
        // 40% -> 70% over the last hour: 100% in 1h, reset 2.5h out.
        let m = project(session(70.0, Some(NOW + 9000)), &[(NOW - 3600, 40.0), (NOW, 70.0)]);
        assert_eq!((m.limit_at, m.projected_recent), (Some(NOW + 3600), Some(145)));
        // 100% would land after the reset.
        assert_eq!(project(session(52.0, Some(NOW + 9000)), &[(NOW - 3600, 40.0), (NOW, 52.0)]).limit_at, None);
        // Flat slope; samples spanning under 10 minutes.
        assert_eq!(project(session(50.0, Some(NOW + 14400)), &[(NOW - 3600, 50.0), (NOW, 50.0)]).limit_at, None);
        assert_eq!(project(session(50.0, Some(NOW + 14400)), &[(NOW - 300, 40.0), (NOW, 50.0)]).limit_at, None);
        // Already past 100: clamped to now.
        assert_eq!(project(session(101.0, Some(NOW + 3600)), &[(NOW - 3600, 80.0), (NOW, 101.0)]).limit_at, Some(NOW));
    }

    #[test]
    fn hot_at_twice_even_burn() {
        // Even burn for the 5h window is 20%/h: 30%/h is warm, 40%/h is hot.
        assert!(!project(session(50.0, Some(NOW + 3600)), &[(NOW - 3600, 20.0), (NOW, 50.0)]).hot);
        assert!(project(session(60.0, Some(NOW + 3600)), &[(NOW - 3600, 20.0), (NOW, 60.0)]).hot);
    }
}
