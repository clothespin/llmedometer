//! `llmedomed --alert` — mako threshold alerts for llmedomed.
//!
//! Edge-triggered: fires a mako notification only when something *changes*,
//! not on every state-file write. Four kinds of edge:
//!
//!   1. Threshold crossing (upward only): binding window goes from below
//!      THRESHOLD to >= THRESHOLD in one cycle.
//!   2. Provider goes offline: was active, now degraded (present but not active).
//!   3. Provider recovers:    was degraded, now active again.
//!   4. Provider reappears:   was pruned (absent from the state file), now
//!      back. This is the logout -> re-login signal.
//!
//! Edges 2 and 3 are DEBOUNCED: the new state must be observed for DEBOUNCE
//! consecutive cycles before the alert fires. This matters because the usage
//! endpoint is aggressively throttled (429), so a single failed poll flips a
//! provider to degraded for one cycle then recovers — without the debounce
//! that would spam "offline" / "back online" pairs on every blip. At a 30s
//! poll interval, "two consecutive cycles" means ~60s of stability.
//!
//! Edge 1 is NOT debounced: a single real reading that crosses the line is
//! meaningful, and the "upward only" guard already prevents re-firing while
//! the window stays above the threshold.
//!
//! Edge 4 fires immediately when a previously pruned provider shows up active
//! again — the user just re-logged in, which is worth telling them about, and
//! it's a strong signal (the credential actually resolved again) rather than
//! a transient blip.
//!
//! State sidecar: `~/.cache/llmedomed/alert_state.json`
//!   { provider_id: {
//!         present: bool,          # was the provider in the state file last cycle
//!         stable: bool,           # last confirmed active-state (alerts fire from this)
//!         obs_active: bool,       # most recent observed active
//!         consec: int,            # consecutive cycles obs_active has held
//!         binding_value: float|null,
//!         name: str,
//!         ts: float } }
//!
//! Env overrides (same names the old Python script used):
//!   LLMEDOMED_STATE_FILE      — path to latest.json
//!   LLMEDOMED_ALERT_STATE     — path to sidecar
//!   LLMEDOMED_ALERT_THRESHOLD — percent 0-100 (default 80)
//!   LLMEDOMED_ALERT_DEBOUNCE  — cycles of stability before a degraded<->active
//!                               edge fires (default 2)
//!
//! Always exits 0 — alerting is best-effort and must never block the meter.

use std::collections::HashMap;
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::state_load::read_state;

/// The mako app name used in notifications.
pub const APP: &str = "llmedomed";

/// Path to the alert sidecar.
pub fn alert_state_path() -> PathBuf {
    std::env::var("LLMEDOMED_ALERT_STATE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| crate::waybar_rate::cache_dir().join("alert_state.json"))
}

/// The threshold as a fraction (0.8 for the default 80%).
pub fn threshold() -> f64 {
    std::env::var("LLMEDOMED_ALERT_THRESHOLD")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(80.0)
        / 100.0
}

/// The number of consecutive cycles a new state must hold before an
/// offline/online edge fires.
pub fn debounce() -> i64 {
    std::env::var("LLMEDOMED_ALERT_DEBOUNCE")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(2)
}

fn load_json(path: &std::path::Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn atomic_write(path: &PathBuf, obj: &Value) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    if std::fs::write(&tmp, obj.to_string()).is_err() {
        return;
    }
    let _ = std::fs::rename(&tmp, path);
}

/// Send a mako notification via `notify-send` (freedesktop interface).
///
/// The hint string `llmedo-<provider>-<edge>` doubles as a replacement id:
/// a new notification with the same key replaces the previous one, so we
/// never stack duplicates. Best-effort: a missing notification daemon is a
/// silent no-op.
pub fn notify(title: &str, body: &str, hint: &str) {
    let _ = std::process::Command::new("notify-send")
        .args([
            "--app-name",
            APP,
            "--hint",
            &format!("string:replace={hint}"),
            title,
            body,
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// `', resets in 3h 12m'` from an ISO-8601 `reset_at`; `''` when unparseable.
pub fn reset_phrase(iso_ts: Option<&str>) -> String {
    let Some(iso_ts) = iso_ts else {
        return String::new();
    };
    let Ok(dt) = chrono::DateTime::parse_from_rfc3339(iso_ts) else {
        return String::new();
    };
    let dt = dt.with_timezone(&chrono::Utc);
    let diff = dt - chrono::Utc::now();
    let total_min = diff.num_seconds().max(0) / 60;
    let days = total_min / 1440;
    let rem = total_min % 1440;
    let hours = rem / 60;
    let mins = rem % 60;
    if days > 0 {
        format!(", resets in {days}d {hours}h")
    } else if hours > 0 {
        format!(", resets in {hours}h {mins}m")
    } else {
        format!(", resets in {mins}m")
    }
}

/// `(value, reset_at)` of the binding window, else the largest window.
pub fn binding_window(windows: &[crate::state_load::WindowView]) -> (Option<f64>, Option<String>) {
    if windows.is_empty() {
        return (None, None);
    }
    let binding: Vec<&crate::state_load::WindowView> =
        windows.iter().filter(|w| w.is_binding).collect();
    let chosen = if !binding.is_empty() {
        Some(binding[0])
    } else {
        windows
            .iter()
            .filter(|w| w.fraction().is_some())
            .max_by(|a, b| {
                a.fraction()
                    .unwrap_or(0.0)
                    .partial_cmp(&b.fraction().unwrap_or(0.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    };
    let Some(chosen) = chosen else {
        return (None, None);
    };
    (chosen.fraction(), chosen.reset_at.clone())
}

/// One alerting tick: compare the current state file against the sidecar,
/// fire any edge alerts, and write the updated sidecar. Always returns
/// `Ok(())` — alerting is best-effort.
pub fn check() -> anyhow::Result<()> {
    let prev: Vec<(String, Value)> = load_json(&alert_state_path())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
        .into_iter()
        .collect();

    let (state, _mtime) = read_state();
    let Some(state) = state else {
        // Meter hasn't written anything yet.
        return Ok(());
    };

    let threshold = threshold();
    let debounce = debounce();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    let mut cur_ids: Vec<String> = Vec::new();
    let mut new_state: HashMap<String, Value> = HashMap::new();
    let mut alerts: Vec<(String, String, String)> = Vec::new();

    for p in &state.providers {
        let pid = p.id.clone();
        if pid.is_empty() {
            continue;
        }
        let name = p.name.clone().unwrap_or_else(|| pid.clone());
        let observed_active = p.status.as_deref() == Some("active");
        let (val, reset_at) = binding_window(&p.windows);
        cur_ids.push(pid.clone());

        let Some(old) = prev.iter().find(|(k, _)| k == &pid).map(|(_, v)| v) else {
            // First sighting: seed the stable state, no edge to fire.
            new_state.insert(
                pid,
                json!({
                    "present": true,
                    "stable": observed_active,
                    "obs_active": observed_active,
                    "consec": 1,
                    "binding_value": val,
                    "name": name,
                    "ts": now,
                }),
            );
            continue;
        };

        let old_present = old.get("present").and_then(|v| v.as_bool()).unwrap_or(true);
        if !old_present {
            // Edge 4: was pruned last cycle, now back. Fire immediately —
            // this is the re-login signal and a strong one.
            if observed_active {
                let pct = val.map(|v| format!(" at {}%", pct0(v))).unwrap_or_default();
                alerts.push((
                    format!("{name} back online"),
                    format!("provider reappeared{pct}"),
                    format!("llmedo-{pid}-state"),
                ));
            }
            new_state.insert(
                pid,
                json!({
                    "present": true,
                    "stable": observed_active,
                    "obs_active": observed_active,
                    "consec": 1,
                    "binding_value": val,
                    "name": name,
                    "ts": now,
                }),
            );
            continue;
        }

        // Edge 2/3: present last cycle, present now — debounce the
        // degraded<->active transition.
        let mut stable = old
            .get("stable")
            .and_then(|v| v.as_bool())
            .unwrap_or(observed_active);
        let mut obs_active = old
            .get("obs_active")
            .and_then(|v| v.as_bool())
            .unwrap_or(observed_active);
        let mut consec = old.get("consec").and_then(|v| v.as_i64()).unwrap_or(0);

        if observed_active == obs_active {
            consec += 1;
        } else {
            obs_active = observed_active;
            consec = 1;
        }

        if consec >= debounce && obs_active != stable {
            if stable && !obs_active {
                alerts.push((
                    format!("{name} offline"),
                    "dropped from the meter — auth expired or fetch failing; \
                     run `llmedomed --doctor` to see why"
                        .to_string(),
                    format!("llmedo-{pid}-state"),
                ));
            } else {
                let pct = val.map(|v| format!(" at {}%", pct0(v))).unwrap_or_default();
                alerts.push((
                    format!("{name} back online"),
                    format!("provider recovered{pct}"),
                    format!("llmedo-{pid}-state"),
                ));
            }
            stable = obs_active;
        }

        // Edge 1: threshold crossing (upward only, not debounced).
        let prev_val = old.get("binding_value").and_then(|v| v.as_f64());
        let crossed = match (val, prev_val) {
            (Some(v), Some(pv)) => observed_active && v >= threshold && threshold > pv,
            _ => false,
        };
        if crossed {
            alerts.push((
                format!("{name} at {}%", pct0(val.unwrap())),
                format!(
                    "binding window crossed {}%{}",
                    pct0(threshold),
                    reset_phrase(reset_at.as_deref())
                ),
                format!("llmedo-{pid}-threshold"),
            ));
        }

        new_state.insert(
            pid,
            json!({
                "present": true,
                "stable": stable,
                "obs_active": obs_active,
                "consec": consec,
                "binding_value": val,
                "name": name,
                "ts": now,
            }),
        );
    }

    // Providers present last cycle but absent from the snapshot (pruned).
    for (pid, old) in prev {
        if cur_ids.contains(&pid) || !old.get("present").and_then(|v| v.as_bool()).unwrap_or(true) {
            continue; // handled above / already marked pruned
        }
        if old.get("stable").and_then(|v| v.as_bool()).unwrap_or(false) {
            let name = old
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(&pid)
                .to_string();
            alerts.push((
                format!("{name} offline"),
                "pruned from the meter — credential no longer resolves".to_string(),
                format!("llmedo-{pid}-state"),
            ));
        }
        // Retain the entry marked pruned so the reappear edge can fire.
        let mut entry = old;
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("present".into(), json!(false));
            obj.insert("stable".into(), json!(false));
            obj.insert("obs_active".into(), json!(false));
            obj.insert("consec".into(), json!(0));
            obj.insert("binding_value".into(), json!(null));
        }
        new_state.insert(pid, entry);
    }

    for (title, body, hint) in &alerts {
        notify(title, body, hint);
    }

    let out: Value = Value::Object(
        new_state
            .into_iter()
            .collect::<serde_json::Map<String, Value>>(),
    );
    atomic_write(&alert_state_path(), &out);
    Ok(())
}

/// `85` for a 0..=1 fraction — the numeric half of Python's
/// `f"{val:.0%}"` (the call sites append the literal `%` where Python's
/// format string had it).
pub fn pct0(v: f64) -> String {
    format!("{}", (v * 100.0).round() as i64)
}
