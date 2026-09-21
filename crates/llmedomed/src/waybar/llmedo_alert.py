#!/usr/bin/env python3
"""llmedo_alert.py — mako threshold alerts for llmedomed.

Edge-triggered: fires a mako notification only when something *changes*,
not on every state-file write.  Four kinds of edge:

  1. Threshold crossing (upward only): binding window goes from below
     THRESHOLD to >= THRESHOLD in one cycle.
  2. Provider goes offline: was active, now degraded (present but not active).
  3. Provider recovers:    was degraded, now active again.
  4. Provider reappears:   was pruned (absent from the state file), now
     back.  This is the logout -> re-login signal.

Edges 2 and 3 are DEBOUNCED: the new state must be observed for DEBOUNCE
consecutive cycles before the alert fires.  This matters because the usage
endpoint is aggressively throttled (429), so a single failed poll flips a
provider to degraded for one cycle then recovers — without the debounce
that would spam "offline" / "back online" pairs on every blip.  At a 30s
poll interval, "two consecutive cycles" means ~60s of stability.

Edge 4 fires immediately when a previously pruned provider shows up active
again — the user just re-logged in, which is worth telling them about, and
it's a strong signal (the credential actually resolved again) rather than
a transient blip.

Edge 1 is NOT debounced: a single real reading that crosses the line is
meaningful, and the "upward only" guard already prevents re-firing while
the window stays above the threshold.

State sidecar: ~/.cache/llmedomed/alert_state.json
  { provider_id: {
        "present": bool,          # was the provider in the state file last cycle
        "stable": bool,           # last confirmed active-state (alerts fire from this)
        "obs_active": bool,       # most recent observed active
        "consec": int,            # consecutive cycles obs_active has held
        "binding_value": float|null,
        "name": str,
        "ts": float } }

Env overrides:
  LLMEDOMED_STATE_FILE      — path to latest.json (default ~/.cache/llmedomed/latest.json)
  LLMEDOMED_ALERT_STATE     — path to sidecar   (default ~/.cache/llmedomed/alert_state.json)
  LLMEDOMED_ALERT_THRESHOLD — percent 0-100     (default 80)
  LLMEDOMED_ALERT_DEBOUNCE  — cycles of stability required before a
                              degraded<->active edge fires (default 2)

Run via the llmedo-alert systemd user timer (30s).  Always exits 0 —
alerting is best-effort and must never block the meter.
"""

import json
import os
import subprocess
import sys
import time
from datetime import datetime, timezone

STATE_FILE = os.environ.get(
    "LLMEDOMED_STATE_FILE",
    os.path.expanduser("~/.cache/llmedomed/latest.json"),
)
ALERT_STATE = os.environ.get(
    "LLMEDOMED_ALERT_STATE",
    os.path.expanduser("~/.cache/llmedomed/alert_state.json"),
)
THRESHOLD = float(os.environ.get("LLMEDOMED_ALERT_THRESHOLD", "80")) / 100.0
DEBOUNCE = int(os.environ.get("LLMEDOMED_ALERT_DEBOUNCE", "2"))

APP = "llmedomed"


def load_json(path):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


def atomic_write(path, obj):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(obj, f)
    os.replace(tmp, path)


def notify(title, body, hint):
    """Send a mako notification via notify-send (freedesktop interface).

    The hint string 'llmedo-<provider>-<edge>' doubles as a replacement id:
    a new notification with the same key replaces the previous one, so we
    never stack duplicates.
    """
    try:
        subprocess.run(
            ["notify-send", "--app-name", APP,
             "--hint", f"string:replace={hint}",
             title, body],
            timeout=5, check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        pass  # best-effort: no notification daemon, no problem


def reset_phrase(iso_ts):
    """', resets in 3h 12m' from an ISO-8601 reset_at; '' when unparseable."""
    if not iso_ts:
        return ""
    try:
        dt = datetime.fromisoformat(iso_ts.replace("Z", "+00:00"))
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=timezone.utc)
        total_min = max(0, int((dt - datetime.now(timezone.utc)).total_seconds() // 60))
        days, rem = divmod(total_min, 1440)
        hours, mins = divmod(rem, 60)
        if days:
            return f", resets in {days}d {hours}h"
        if hours:
            return f", resets in {hours}h {mins}m"
        return f", resets in {mins}m"
    except ValueError:
        return ""


def binding_window(provider):
    """(value, reset_at) of the binding window, else the largest window."""
    wins = provider.get("windows") or []
    if not wins:
        return None, None
    binding = [w for w in wins if w.get("is_binding")]
    w = binding[0] if binding else max(
        (w for w in wins if w.get("value") is not None),
        key=lambda w: w["value"], default=None,
    )
    if not w or w.get("value") is None:
        return None, None
    return float(w["value"]), w.get("reset_at")


def main():
    prev = load_json(ALERT_STATE) or {}
    state = load_json(STATE_FILE)
    if state is None:
        return 0  # meter hasn't written anything yet

    cur_ids = set()
    new_state = {}
    alerts = []  # (title, body, replace-hint)

    for p in state.get("providers") or []:
        pid = p.get("id") or ""
        if not pid:
            continue
        name = p.get("name") or pid
        observed_active = p.get("status") == "active"
        val, reset_at = binding_window(p)
        cur_ids.add(pid)

        old = prev.get(pid)
        if old is None:
            # First sighting: seed the stable state, no edge to fire.
            new_state[pid] = {
                "present": True,
                "stable": observed_active,
                "obs_active": observed_active,
                "consec": 1,
                "binding_value": val,
                "name": name,
                "ts": time.time(),
            }
            continue

        if not old.get("present", True):
            # Edge 4: was pruned last cycle, now back.  Fire immediately —
            # this is the re-login signal and a strong one.
            if observed_active:
                pct = f" at {val:.0%}" if val is not None else ""
                alerts.append((
                    f"{name} back online",
                    f"provider reappeared{pct}",
                    f"llmedo-{pid}-state",
                ))
            new_state[pid] = {
                "present": True,
                "stable": observed_active,
                "obs_active": observed_active,
                "consec": 1,
                "binding_value": val,
                "name": name,
                "ts": time.time(),
            }
            continue

        # Edge 2/3: present last cycle, present now — debounce the
        # degraded<->active transition.
        stable = old.get("stable", observed_active)
        obs_active = old.get("obs_active", observed_active)
        consec = old.get("consec", 0)

        if observed_active == obs_active:
            consec += 1
        else:
            obs_active = observed_active
            consec = 1

        if consec >= DEBOUNCE and obs_active != stable:
            if stable is True and obs_active is False:
                alerts.append((
                    f"{name} offline",
                    "dropped from the meter — auth expired or fetch failing; "
                    "run `llmedomed --doctor` to see why",
                    f"llmedo-{pid}-state",
                ))
            else:  # stable False -> obs True
                pct = f" at {val:.0%}" if val is not None else ""
                alerts.append((
                    f"{name} back online",
                    f"provider recovered{pct}",
                    f"llmedo-{pid}-state",
                ))
            stable = obs_active

        new_state[pid] = {
            "present": True,
            "stable": stable,
            "obs_active": obs_active,
            "consec": consec,
            "binding_value": val,
            "name": name,
            "ts": time.time(),
        }

        # Edge 1: threshold crossing (upward only, not debounced).
        prev_val = old.get("binding_value")
        if (observed_active and val is not None and prev_val is not None
                and val >= THRESHOLD > prev_val):
            alerts.append((
                f"{name} at {val:.0%}",
                f"binding window crossed {THRESHOLD:.0%}{reset_phrase(reset_at)}",
                f"llmedo-{pid}-threshold",
            ))

    # Providers present last cycle but absent from the snapshot (pruned).
    for pid, old in prev.items():
        if pid in cur_ids or not old.get("present", True):
            continue  # handled above / already marked pruned
        if old.get("stable") is True:
            name = old.get("name") or pid
            alerts.append((
                f"{name} offline",
                "pruned from the meter — credential no longer resolves",
                f"llmedo-{pid}-state",
            ))
        # Retain the entry marked pruned so the reappear edge can fire.
        old = dict(old)
        old["present"] = False
        old["stable"] = False
        old["obs_active"] = False
        old["consec"] = 0
        old["binding_value"] = None
        new_state[pid] = old

    for title, body, hint in alerts:
        notify(title, body, hint)

    atomic_write(ALERT_STATE, new_state)
    return 0


if __name__ == "__main__":
    sys.exit(main())
