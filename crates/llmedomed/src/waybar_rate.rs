//! `llmedomed --rate` — activity-light blink for the waybar icon.
//!
//! Signal source: the llmedomed daemon state file (`latest.json`), field
//! `active` — the set of provider ids whose endpoint sockets moved data
//! within `active_window_secs` of `generated_at` (socket-level,
//! harness-agnostic: any client counts). The meter never reads the agent
//! harness and makes zero provider API calls.
//!
//! Activity-light model (like an Ethernet link light):
//!   - `active` non-empty in the state file  ->  that provider's logo blinks
//!   - `active` empty                        ->  icon settles dim, section hides
//!   - blink edge-triggered: armed on the empty->active transition; re-armed
//!     when a *different* provider becomes active (never re-counted for the
//!     same provider within one active episode, so re-runs don't double-blink).
//!
//! Blink duration is fixed (no token count exists on this signal):
//! `BLINK_COUNT` blinks at `BLINK_PERIOD`.
//!
//! Sidecar: `~/.cache/llmedomed/rate.json`
//!   { provider, ts, delta, active, blink_until, blink_count,
//!     watermark: {pid: last_arm_ts}, state_mtime, intensity,
//!     fractions, headline_fraction }
//!
//! Pre-rendered blink frames live under `~/.config/waybar/llmedo-icons/frames/`
//! (one directory per provider, `30.png` dim and `100.png` bright); waybar's
//! `image` module reads the single published file
//! `~/.cache/llmedomed/icon.png` and is signalled (RTMIN+8) only when the
//! frame actually changes, so an idle desktop costs the bar nothing.
//!
//! Env overrides (for testing, same names the old Python script used):
//!   LLMEDOMED_STATE_FILE — state file
//!   LLMEDOMED_RATE_FILE  — sidecar
//!   LLMEDOMED_ICON_FILE  — icon target

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::state_load::read_state;

/// Seconds per blink (10 Hz).
pub const BLINK_PERIOD: f64 = 0.1;
/// Watch-loop poll period; half `BLINK_PERIOD` so the square wave is clean.
pub const POLL_PERIOD: Duration = Duration::from_millis(50);
/// Fixed blink length for socket-driven activity (~0.8 s).
pub const BLINK_COUNT: i64 = 8;
/// Re-arm the same provider only after this long, so a sustained active
/// episode blinks once per episode, not once per poll.
pub const REARM_AFTER: f64 = 5.0;

/// The single file waybar's image module reads.
pub fn icon_path() -> PathBuf {
    std::env::var("LLMEDOMED_ICON_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| cache_dir().join("icon.png"))
}

/// The sidecar path.
pub fn sidecar_path() -> PathBuf {
    std::env::var("LLMEDOMED_RATE_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| cache_dir().join("rate.json"))
}

/// Pre-rendered blink frames, one directory per provider.
pub fn frames_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("waybar")
        .join("llmedo-icons")
        .join("frames")
}

/// The XDG cache dir **for llmedomed** (`~/.cache/llmedomed`, fallback `.`).
/// All llmedomed artifacts — the daemon state file, the rate sidecar, the
/// published blink icon, and the alert sidecar — live in this subdir. Waybar's
/// `image#llmedo` module reads `icon.png` here, so the path must match; the
/// bare `~/.cache` root would publish the blink to a file waybar never reads.
pub fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("llmedomed")
}

pub fn load_sidecar() -> Option<Value> {
    let raw = std::fs::read_to_string(sidecar_path()).ok()?;
    serde_json::from_str(&raw).ok()
}

/// One accounting tick from the daemon state file.
///
/// Thin wrapper over [`compute_from`]: reads the state file, then delegates.
/// Returns the sidecar dict.
///
/// `now` is the current time in seconds (for testability).
pub fn compute(prev: Option<&Value>, now: f64) -> Value {
    let (state, state_mtime) = read_state();
    compute_from(state.as_ref(), state_mtime, prev, now)
}

/// The pure core of one accounting tick: given an already-read snapshot
/// (or `None` when the file was missing/unreadable), its mtime, the previous
/// sidecar, and the current time, produce the next sidecar dict. Pure — no
/// I/O — so the watch loop and the equivalence test can drive it directly.
pub fn compute_from(
    state: Option<&crate::state_load::StateView>,
    state_mtime: i64,
    prev: Option<&Value>,
    now: f64,
) -> Value {
    let active: Vec<String> = state
        .map(|s| {
            s.active
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let active_flag = !active.is_empty();

    let mut watermark: Value = json!({});
    if let Some(w) = prev.and_then(|p| p.get("watermark")) {
        if w.is_object() {
            watermark = w.clone();
        }
    }

    // Pick the provider to blink: the first active id (daemon-sorted).
    // Edge-trigger: arm a blink when the active set goes empty -> non-empty,
    // or when the active provider changes; never re-arm the same provider
    // within REARM_AFTER, so a sustained episode blinks exactly once.
    let provider = active.first().cloned();
    let mut blink_until = 0.0f64;
    let mut blink_count = 0i64;
    if let Some(provider) = &provider {
        let last_arm = watermark.get(provider).and_then(|v| v.as_f64());
        let prev_provider = prev
            .and_then(|p| p.get("provider"))
            .and_then(|v| v.as_str());
        let prev_active = prev
            .and_then(|p| p.get("active"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !prev_active
            || prev_provider != Some(provider.as_str())
            || last_arm.is_none()
            || now - last_arm.unwrap_or(0.0) >= REARM_AFTER
        {
            watermark[provider] = json!(now);
            blink_count = BLINK_COUNT;
            blink_until = now + BLINK_COUNT as f64 * BLINK_PERIOD;
        }
    }

    // Keep watermark entries for providers that are no longer active, so a
    // later episode can re-arm; drop entries older than REARM_AFTER.
    if let Some(obj) = watermark.as_object_mut() {
        for pid in obj.keys().cloned().collect::<Vec<_>>() {
            if !active.iter().any(|a| a == &pid) {
                if let Some(ts) = obj.get(&pid).and_then(|v| v.as_f64()) {
                    if now - ts > REARM_AFTER {
                        obj.remove(&pid);
                    }
                }
            }
        }
    }

    // Legacy fields (best-effort) for any existing consumer.
    let providers: &[crate::state_load::ProviderView] = state
        .as_ref()
        .map(|s| s.providers.as_slice())
        .unwrap_or(&[]);
    let headline_id = state
        .as_ref()
        .and_then(|s| s.headline.clone())
        .or_else(|| providers.first().map(|p| p.id.clone()));
    let mut fractions = serde_json::Map::new();
    for p in providers {
        let mut wins = serde_json::Map::new();
        for w in &p.windows {
            if let Some(v) = w.fraction() {
                wins.insert(w.label.clone(), json!(v));
            }
        }
        if !wins.is_empty() {
            fractions.insert(p.id.clone(), Value::Object(wins));
        }
    }
    let mut headline_fraction: Option<f64> = None;
    for p in providers {
        if headline_id.as_deref() != Some(p.id.as_str()) {
            continue;
        }
        let with_val: Vec<&crate::state_load::WindowView> = p
            .windows
            .iter()
            .filter(|w| w.fraction().is_some())
            .collect();
        if !with_val.is_empty() {
            let binding: Vec<&crate::state_load::WindowView> =
                with_val.iter().filter(|w| w.is_binding).copied().collect();
            let chosen = if !binding.is_empty() {
                binding[0]
            } else {
                with_val
                    .iter()
                    .max_by(|a, b| {
                        a.fraction()
                            .unwrap_or(0.0)
                            .partial_cmp(&b.fraction().unwrap_or(0.0))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .copied()
                    .unwrap()
            };
            headline_fraction = chosen.fraction();
        }
        break;
    }

    let out = json!({
        "provider": provider.or(headline_id),
        "ts": now,
        "delta": 0.0,
        "active": active_flag,
        "blink_until": blink_until,
        "blink_count": blink_count,
        "watermark": watermark,
        "state_mtime": state_mtime,
        "intensity": if active_flag { blink_count as f64 / BLINK_COUNT as f64 } else { 0.0 },
        "fractions": Value::Object(fractions),
        "headline_fraction": headline_fraction,
    });
    out
}

/// Atomically write the sidecar (temp file + rename).
pub fn write_sidecar(out: &Value) {
    let path = sidecar_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, out.to_string()) {
        eprintln!("llmedo_rate: writing sidecar failed: {e}");
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        eprintln!("llmedo_rate: renaming sidecar failed: {e}");
    }
}

/// Path of the PNG frame for this instant (the activity-light waveform).
pub fn frame_for(provider: &str, blink_start: f64, blink_until: f64, now: f64) -> PathBuf {
    let mut provider = provider.to_string();
    if !frames_dir().join(&provider).is_dir() {
        provider = "anthropic".to_string();
    }
    let level = if now < blink_until {
        let phase = ((now - blink_start) / BLINK_PERIOD) as i64 % 2;
        if phase == 0 {
            100
        } else {
            30
        }
    } else {
        30 // dim (idle / outside the blink window)
    };
    frames_dir().join(&provider).join(format!("{level}.png"))
}

/// Atomically place `src` at the icon path. Returns `true` if it changed.
pub fn publish_frame(src: &Path) -> bool {
    let data = match std::fs::read(src) {
        Ok(d) => d,
        Err(_) => return false,
    };
    let icon = icon_path();
    if let Ok(cur) = std::fs::read(&icon) {
        if cur == data {
            return false;
        }
    }
    if let Some(parent) = icon.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = PathBuf::from(format!("{}.tmp", icon.display()));
    if std::fs::write(&tmp, &data).is_err() {
        return false;
    }
    std::fs::rename(&tmp, &icon).is_ok()
}

fn hide_icon() -> bool {
    let icon = icon_path();
    if !icon.is_file() {
        return false;
    }
    std::fs::remove_file(&icon).is_ok()
}

/// Nudge waybar's image module to re-read the icon file. No-op when waybar is
/// not running (pkill exits non-zero and we ignore it).
pub fn signal_waybar() {
    let _ = std::process::Command::new("pkill")
        .args(["-RTMIN+8", "-x", "waybar"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Persistent poller: single process, drives the blink at `BLINK_PERIOD`.
///
/// One writer for the watermark, and waybar is only woken when the rendered
/// frame actually changes, so an idle desktop costs it nothing.
pub fn watch() {
    let mut state = load_sidecar();
    let mut blink_start = 0.0f64;
    let mut blink_until = 0.0f64;
    let mut provider = state
        .as_ref()
        .and_then(|s| s.get("provider"))
        .and_then(|v| v.as_str())
        .unwrap_or("anthropic")
        .to_string();
    let mut last_frame: Option<PathBuf> = None;
    loop {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let prev = state.clone();
        let out = compute(prev.as_ref(), now);
        state = Some(out.clone());
        let active_flag = out.get("active").and_then(|v| v.as_bool()).unwrap_or(false);
        let blink_count = out.get("blink_count").and_then(|v| v.as_i64()).unwrap_or(0);
        if active_flag {
            if blink_count != 0 {
                // (Re)armed a blink this tick.
                blink_start = out.get("ts").and_then(|v| v.as_f64()).unwrap_or(now);
                blink_until = out
                    .get("blink_until")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                if let Some(p) = out.get("provider").and_then(|v| v.as_str()) {
                    let _ = std::mem::replace(&mut provider, p.to_string());
                }
                write_sidecar(&out);
                eprintln!("llmedo_rate: {provider} active -> {blink_count} blinks");
            } else if blink_until > 0.0 && now >= blink_until {
                // Window just expired: settle to idle and let consumers see it.
                blink_until = 0.0;
                write_sidecar(&out);
            }
        } else if blink_until > 0.0 && now >= blink_until {
            blink_until = 0.0;
            write_sidecar(&out);
        }

        if !active_flag {
            // No socket activity: hide the section entirely.
            if hide_icon() {
                signal_waybar();
                last_frame = None;
            }
            std::thread::sleep(POLL_PERIOD);
            continue;
        }

        // Socket activity is live: show the (blinking or dim) logo.
        let frame = frame_for(&provider, blink_start, blink_until, now);
        if last_frame.as_ref() != Some(&frame) {
            if publish_frame(&frame) {
                signal_waybar();
            }
            last_frame = Some(frame);
        }
        std::thread::sleep(POLL_PERIOD);
    }
}
