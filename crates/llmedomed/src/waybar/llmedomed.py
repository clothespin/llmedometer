#!/usr/bin/env python3
"""waybar module for llmedomed.

Reads the shared state file (written by `llmedomed --watch`/`--tray`) and
emits waybar JSON. Pure consumer: makes zero provider API calls of its own.
The on-click handler in the waybar config triggers a background `llmedomed
--once` to force a fresh fetch; this script just re-renders what's on disk,
which waybar re-runs on its `interval`.

Hide logic: the section collapses when the daemon's `active` set (socket-level,
harness-agnostic activity) is empty — no traffic to a tracked provider's
endpoint within `active_window_secs`. A purely local desktop reads as hidden.

The bar renders the provider being used *right now* (the first id in the
daemon's `active` set). A provider with several usage windows — e.g. Anthropic's
5-hour session, 7-day week, and scoped (Fable) week — shows one compact labelled
segment per window, so all limits are visible at a glance:

    S|██░░░░ 4%  W|█░░░░░ 2%  F|░░░░░░ 0%

A single-window provider keeps the plain bar (no tag), and a balance provider
shows the bare amount. Honesty: only values the provider actually reported are
rendered; missing fields degrade to an omitted segment or "—".

Schema consumed (llmedometer_core::statefile::StateFile):
  {
    "generated_at": "...",
    "providers": [ { "id", "name", "status", "headline": {...},
                     "windows": [ { "label", "value", "reset_at?", "is_binding" } ] } ],
    "headline": "<provider id the glance should land on>",
    "degraded": <int>,
    "active": [<provider ids with socket activity>],
    "active_window_secs": <float>
  }
headline is one of:
  Percent { value: 0..=1, label, reset_at?, is_binding }
  Balance { value, symbol, budget?, status }
"""

import json
import os
import sys

BAR_WIDTH = max(2, int(os.environ.get("LLMEDOMED_WAYBAR_BAR", "8")))
# Per-segment bar width for multi-window providers. Shorter than BAR_WIDTH so
# several windows stay compact on the bar.
SEG_WIDTH = max(2, int(os.environ.get("LLMEDOMED_WAYBAR_SEG", "5")))


def state_path() -> str:
    env = os.environ.get("LLMEDOMED_STATE_FILE", "").strip()
    if env:
        return env
    cache = os.environ.get("XDG_CACHE_HOME", "").strip() or os.path.expanduser("~/.cache")
    return os.path.join(cache, "llmedomed", "latest.json")


def read_state():
    """Read the daemon state file. Returns (state, mtime) or (None, 0)."""
    path = state_path()
    try:
        with open(path, encoding="utf-8") as f:
            s = json.load(f)
        mtime = int(os.path.getmtime(path))
        return s, mtime
    except (OSError, ValueError):
        return None, 0


def active_recent(state) -> bool:
    """True when the daemon's `active` set is non-empty (socket activity live).

    The `active` field is the set of provider ids whose endpoint sockets moved
    data within `active_window_secs` of `generated_at`. Empty means no traffic
    to a tracked provider — hide the section. On any read failure fall back to
    showing (a transient hiccup shouldn't blank the meter).
    """
    if state is None:
        return True  # no state file yet -> show (don't blank on startup)
    a = state.get("active")
    if not isinstance(a, list):
        return True
    return len(a) > 0


def bar(fraction: float, width: int | None = None) -> str:
    """A compact filled/unfilled bar for a 0..=1 used fraction."""
    if width is None:
        width = BAR_WIDTH
    frac = max(0.0, min(1.0, fraction))
    filled = int(round(width * frac))
    return "█" * filled + "░" * (width - filled)


def window_tag(label: str) -> str:
    """A short, stable tag for a usage window.

    Anthropic windows map to the Claude Code abbreviations: session → S,
    week → W, scoped (Fable) → F. Other providers fall back to a leading-letter
    tag. Tags are only used to disambiguate several windows of one provider.
    """
    l = label.lower()
    if "session" in l:
        return "S"
    if "scoped" in l:
        return "F"
    if "week" in l:
        return "W"
    if "primary" in l:
        return "P"
    if "secondary" in l:
        return "S"
    for tok in label.replace("-", " ").replace("/", " ").replace("(", " ").replace(")", " ").split():
        alpha = "".join(ch for ch in tok if ch.isalpha())
        if alpha:
            return alpha[0].upper()
    return "?"


def windows_text(focus) -> str:
    """Compact, labelled segments for a provider's windows.

    A single window renders as a plain bar (no tag); several windows render as
    `<TAG>|<bar> <PCT>%` segments so each limit is visible at a glance. Only
    values the provider reported are shown; a window without a value is omitted.
    """
    wins = [w for w in (focus.get("windows") or []) if isinstance(w, dict)]
    if not wins:
        return ""
    if len(wins) == 1:
        w = wins[0]
        if "value" not in w:
            return ""
        val = float(w["value"])
        return f"{bar(val)} {int(round(val * 100.0))}%"
    tags = []
    segs = []
    for w in wins:
        if "value" not in w:
            continue
        base = window_tag(w.get("label", ""))
        tag = base
        n = 2
        while tag in tags:
            tag = f"{base}{n}"
            n += 1
        tags.append(tag)
        val = float(w["value"])
        segs.append(f"{tag}|{bar(val, SEG_WIDTH)} {int(round(val * 100.0))}%")
    return "  ".join(segs)


def human_reset(reset_at):
    if not reset_at:
        return ""
    # reset_at is RFC3339; strip the date + Z for a compact "HH:MM:SS" read.
    ts = reset_at.replace("T", " ").rstrip("Z")
    if " " in ts:
        hhmm = ts.split(" ")[1]
        return hhmm[:5]
    return reset_at


def provider_by_id(providers, pid):
    """The provider entry with this id, or None when absent."""
    return next((p for p in providers if p.get("id") == pid), None)


def provider_line(p) -> str:
    """One compact line for a provider (used in the tooltip).

    Multi-window providers list every window with its label, used %, and reset
    time; single-window and balance providers keep the headline readout.
    """
    wins = [w for w in (p.get("windows") or []) if isinstance(w, dict)]
    if wins:
        parts = []
        for w in wins:
            if "value" not in w:
                continue
            val = float(w["value"])
            pct = int(round(val * 100.0))
            reset = human_reset(w.get("reset_at"))
            tail = f"  (resets {reset})" if reset else ""
            parts.append(f"{w.get('label', 'window')}: {pct}%{tail}")
        if parts:
            return f"{p['name']}  " + "   ".join(parts)
    h = p.get("headline")
    if h is None:
        return f"{p['name']}  —"
    kind = h.get("kind")
    if kind == "percent":
        pct = int(round(h["value"] * 100.0))
        reset = human_reset(h.get("reset_at"))
        tail = f"  (resets {reset})" if reset else ""
        return f"{p['name']}  {pct}%{tail}"
    if kind == "balance":
        sym = h.get("symbol", "")
        val = h["value"]
        return f"{p['name']}  {sym}{val:.2f}"
    return f"{p['name']}  —"


def main() -> int:
    state, _ = read_state()

    # Hide the whole section when the daemon's `active` set is empty — no
    # socket-level activity to a tracked provider within the recency window.
    # With `hide-empty-text` in the waybar config, an empty `text` collapses
    # the module (and the sibling image module hides via .empty once
    # icon.png is removed).
    if not active_recent(state):
        print(json.dumps({"text": "", "class": ["llmedomed", "idle"]}))
        return 0

    if state is None:
        print(json.dumps({"text": "…", "tooltip": "llmedomed: no state file yet",
                          "class": ["llmedomed", "unknown"]}))
        return 0

    providers = state.get("providers", [])
    if not providers:
        print(json.dumps({"text": "…", "tooltip": "llmedomed: no providers",
                          "class": ["llmedomed", "unknown"]}))
        return 0

    # The bar follows the provider that is being used *right now* — the first
    # id in the daemon's `active` set (the same one the icon blinks). It shows
    # only what that provider reports: a percent bar, a balance amount, or
    # nothing for a status-only provider.
    active = [p for p in state.get("active") or [] if isinstance(p, str)]
    focus_id = active[0] if active else state.get("headline")
    focus = provider_by_id(providers, focus_id)
    if focus is None:
        # The active provider is not in the snapshot (pruned/degraded): don't
        # render a stale bar from another provider — just the icon.
        print(json.dumps({"text": "", "class": ["llmedomed", "unknown"]}))
        return 0
    status = focus.get("status", "unknown")

    h = focus.get("headline")
    if h is None:
        # No numeric headline: status-only provider (or a degraded fetch). No
        # bar, no display — the blinking icon activity gauge is the whole
        # story. Empty text collapses this module (hide-empty-text), leaving
        # just the icon.
        text = "" if focus_id in active else "—"
    else:
        kind = h.get("kind")
        if kind == "percent":
            multi = windows_text(focus)
            if multi:
                text = multi
            else:
                # No window list to render: fall back to the single headline.
                text = f"{bar(h['value'])} {int(round(h['value'] * 100.0))}%"
        elif kind == "balance":
            sym = h.get("symbol", "")
            text = f"{sym}{h['value']:.2f}"
        else:
            text = "—"

    tooltip = "\n".join(provider_line(p) for p in providers)
    gen = state.get("generated_at", "")
    degraded = state.get("degraded", 0)
    if gen:
        tooltip += f"\n\nupdated {gen}"
    if degraded:
        tooltip += f"\n{degraded} provider(s) degraded"

    print(json.dumps({
        "text": text,
        "tooltip": tooltip,
        "class": ["llmedomed", status],
    }))
    return 0


if __name__ == "__main__":
    sys.exit(main())
