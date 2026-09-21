#!/usr/bin/env python3
"""llmedo_rate.py — activity-light blink for the waybar icon.

Signal source: the llmedomed daemon state file (~/.cache/llmedomed/latest.json),
field `active` — the set of provider ids whose endpoint sockets moved data
within `active_window_secs` of `generated_at` (socket-level, harness-agnostic:
Hermes, Claude Code, Codex, a curl loop — any client counts). This replaces
the old Hermes state.db / session_model_usage token counter; the meter never
reads the agent harness and makes zero provider API calls.

Activity-light model (like an Ethernet link light):
  - `active` non-empty in the state file  ->  that provider's logo blinks
  - `active` empty                        ->  icon settles dim, section hides
  - blink edge-triggered: armed on the empty->active transition; re-armed when
    a *different* provider becomes active (never re-counted for the same
    provider within one active episode, so re-runs don't double-blink).

Blink duration is fixed (no token count exists on this signal): BLINK_COUNT
blinks at BLINK_PERIOD.

Sidecar: ~/.cache/llmedomed/rate.json
  { provider, ts, delta, active, blink_until, blink_count,
    watermark: {pid: last_arm_ts}, state_mtime, intensity,
    fractions, headline_fraction }

Env overrides (for testing): LLMEDOMED_RATE_FILE (sidecar),
LLMEDOMED_STATE_FILE (state file), LLMEDOMED_ICON_FILE (icon target).
"""

import json
import os
import sys
import time

STATE = os.environ.get(
    "LLMEDOMED_STATE_FILE",
    os.path.expanduser("~/.cache/llmedomed/latest.json"),
)
# Honor the same override the icon script uses, so tests can redirect the
# sidecar; defaults to the standard cache location.
SIDECAR = os.environ.get(
    "LLMEDOMED_RATE_FILE",
    os.path.expanduser("~/.cache/llmedomed/rate.json"),
)

# Pre-rendered blink frames, and the single file waybar's image module reads.
# waybar re-reads ICON_PATH on SIGRTMIN+WAYBAR_SIGNAL, so there is no per-frame
# process spawn: the `image` module's `exec` is only used when `path` is unset.
FRAMES = os.path.join(
    os.path.expanduser("~/.config/waybar"), "llmedo-icons", "frames"
)
ICON_PATH = os.environ.get(
    "LLMEDOMED_ICON_FILE", os.path.expanduser("~/.cache/llmedomed/icon.png")
)
WAYBAR_SIGNAL = 8      # waybar module config: "signal": 8

# Blink tuning constants
BLINK_PERIOD = 0.1     # seconds per blink (10 Hz)
POLL_PERIOD = 0.05     # --watch poll; half BLINK_PERIOD so the square wave is clean
BLINK_COUNT = 8        # fixed blink length for socket-driven activity (~0.8s)
# Re-arm the same provider only after this long, so a sustained active
# episode blinks once per episode, not once per poll.
REARM_AFTER = 5.0


def read_state():
    """Read the llmedomed state file. Returns (state, mtime) or (None, 0)."""
    try:
        with open(STATE) as f:
            s = json.load(f)
        mtime = int(os.path.getmtime(STATE))
        return s, mtime
    except (OSError, ValueError):
        return None, 0


def load_sidecar():
    try:
        with open(SIDECAR) as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


def active_ids(state):
    """The daemon's socket-activity set, as a list of provider ids."""
    if not isinstance(state, dict):
        return []
    a = state.get("active")
    if not isinstance(a, list):
        return []
    return [p for p in a if isinstance(p, str)]


def provider_windows(providers, provider_id):
    for p in providers:
        if p.get("id") != provider_id:
            continue
        wins = {}
        for w in p.get("windows") or []:
            v = w.get("value")
            if v is None:
                continue
            wins[w.get("label") or "win"] = float(v)
        return wins
    return {}


def compute(prev, now):
    """One accounting tick from the daemon state file.

    Returns the sidecar dict. Pure apart from the state-file read, so
    --watch can call it in a loop without re-reading the sidecar each time.
    """
    state, state_mtime = read_state()
    active = active_ids(state)

    watermark = {}
    if prev:
        w = prev.get("watermark")
        if isinstance(w, dict):
            watermark = w

    # Pick the provider to blink: the first active id (daemon-sorted).
    # Edge-trigger: arm a blink when the active set goes empty -> non-empty,
    # or when the active provider changes; never re-arm the same provider
    # within REARM_AFTER, so a sustained episode blinks exactly once.
    provider = active[0] if active else None
    blink_until = 0.0
    blink_count = 0
    active_flag = bool(active)
    if provider is not None:
        last_arm = watermark.get(provider)
        prev_provider = prev.get("provider") if prev else None
        prev_active = bool(prev.get("active")) if prev else False
        if not prev_active or prev_provider != provider or last_arm is None or now - last_arm >= REARM_AFTER:
            watermark[provider] = now
            blink_count = BLINK_COUNT
            blink_until = now + BLINK_COUNT * BLINK_PERIOD

    # Keep watermark entries for providers that are no longer active, so a
    # later episode can re-arm; drop entries older than REARM_AFTER.
    for pid in list(watermark):
        if pid not in active and now - watermark[pid] > REARM_AFTER:
            del watermark[pid]

    # Legacy fields (best-effort) for any existing consumer.
    providers = (state or {}).get("providers") or []
    headline_id = (state or {}).get("headline") or (providers[0]["id"] if providers else None)
    fractions = {}
    for p in providers:
        pid = p.get("id")
        if pid:
            wins = provider_windows(providers, pid)
            if wins:
                fractions[pid] = wins
    headline_fraction = None
    for p in providers:
        if p.get("id") != headline_id:
            continue
        wins = p.get("windows") or []
        if wins:
            binding = [w for w in wins if w.get("is_binding")]
            w = binding[0] if binding else max(wins, key=lambda x: x.get("value", 0) or 0)
            headline_fraction = float(w["value"]) if w.get("value") is not None else None

    out = {
        "provider": provider or headline_id,
        "ts": now,
        "delta": 0.0,
        "active": active_flag,
        "blink_until": blink_until,
        "blink_count": blink_count,
        "watermark": watermark,
        "state_mtime": state_mtime,
        "intensity": blink_count / BLINK_COUNT if active_flag else 0.0,
        "fractions": fractions,
        "headline_fraction": headline_fraction,
    }
    return out


def write_sidecar(out):
    tmp = SIDECAR + ".tmp"
    with open(tmp, "w") as f:
        json.dump(out, f)
    os.replace(tmp, SIDECAR)


def frame_for(provider, blink_start, blink_until, now):
    """Path of the PNG frame for this instant (the activity-light waveform)."""
    if not os.path.isdir(os.path.join(FRAMES, provider)):
        provider = "anthropic"
    level = 30  # dim (idle / outside the blink window)
    if now < blink_until:
        phase = int((now - blink_start) / BLINK_PERIOD) % 2
        level = 100 if phase == 0 else 30
    return os.path.join(FRAMES, provider, f"{level}.png")


def publish_frame(src):
    """Atomically place `src` at ICON_PATH. Returns True if it changed."""
    try:
        with open(src, "rb") as f:
            data = f.read()
    except OSError:
        return False
    try:
        with open(ICON_PATH, "rb") as f:
            if f.read() == data:
                return False
    except OSError:
        pass  # missing/unreadable -> write it
    os.makedirs(os.path.dirname(ICON_PATH), exist_ok=True)
    tmp = ICON_PATH + ".tmp"
    with open(tmp, "wb") as f:
        f.write(data)
    os.replace(tmp, ICON_PATH)
    return True


def icon_present():
    return os.path.isfile(ICON_PATH)


def hide_icon():
    """Remove the published icon so waybar's image module collapses (.empty).

    Returns True if the file was actually removed (state changed)."""
    if not os.path.isfile(ICON_PATH):
        return False
    try:
        os.remove(ICON_PATH)
        return True
    except OSError:
        return False


def signal_waybar():
    """Nudge waybar's image module. No-op when waybar is not running."""
    import subprocess
    try:
        subprocess.run(["pkill", f"-RTMIN+{WAYBAR_SIGNAL}", "-x", "waybar"],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    except (OSError, subprocess.SubprocessError):
        pass


def watch():
    """Persistent poller: single interpreter, drives the blink at BLINK_PERIOD.

    One writer for the watermark, and waybar is only woken when the rendered
    frame actually changes, so an idle desktop costs it nothing.

    Section visibility: the icon is shown only while the daemon's `active` set
    is non-empty — socket-level, harness-agnostic recency. A purely local
    desktop (no traffic to a tracked provider's endpoint) hides the whole
    section (icon removed -> waybar image module collapses via .empty).
    """
    state = load_sidecar() or {}
    blink_start = 0.0
    blink_until = 0.0
    provider = state.get("provider") or "anthropic"
    last_frame = None
    while True:
        now = time.time()
        out = compute(state, now)
        state = out
        if out["active"]:
            if out["blink_count"]:
                # (Re)armed a blink this tick.
                blink_start = out["ts"]
                blink_until = out["blink_until"]
                provider = out["provider"]
                write_sidecar(out)
                print(
                    f"llmedo_rate: {provider} active -> "
                    f"{out['blink_count']} blinks",
                    file=sys.stderr, flush=True,
                )
            elif blink_until and now >= blink_until:
                # Window just expired: settle to idle and let consumers see it.
                blink_until = 0.0
                write_sidecar(out)
        elif blink_until and now >= blink_until:
            blink_until = 0.0
            write_sidecar(out)

        if not out["active"]:
            # No socket activity: hide the section entirely.
            if icon_present() and hide_icon():
                signal_waybar()
                last_frame = None
            time.sleep(POLL_PERIOD)
            continue

        # Socket activity is live: show the (blinking or dim) logo.
        frame = frame_for(provider, blink_start, blink_until, now)
        if frame != last_frame:
            if publish_frame(frame):
                signal_waybar()
            last_frame = frame
        time.sleep(POLL_PERIOD)


def main():
    if "--watch" in sys.argv[1:]:
        try:
            watch()
        except KeyboardInterrupt:
            pass
        return 0

    now = time.time()
    out = compute(load_sidecar(), now)
    write_sidecar(out)
    if out["active"]:
        print(
            f"llmedo_rate: {out['provider']} active -> "
            f"{out['blink_count']} blinks "
            f"({out['blink_count'] * BLINK_PERIOD:.1f}s)",
            file=sys.stderr,
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
