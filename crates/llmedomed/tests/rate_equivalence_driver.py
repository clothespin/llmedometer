#!/usr/bin/env python3
"""Driver for rate_equivalence.rs.

Runs the same scripted active-set timeline through the Rust binary's
`--rate-step` mode and the original `llmedo_rate.py` compute(), and asserts
the sidecar fields match at every step. Both start from the same empty
sidecar lineage and advance with an explicit `now`, so the deterministic
fields (provider, active, blink_count, blink_until, watermark, fractions,
headline_fraction, intensity, ts, delta) must match exactly.
"""
import json, os, subprocess, sys, tempfile

BIN = os.environ["LLMEDOMED_BIN"]
PY_SRC = os.environ["LLMEDO_RATE_PY"]

STATE_TMPL = {
    "generated_at": "2026-09-20T12:00:00+00:00",
    "providers": [
        {
            "id": "anthropic", "name": "anthropic", "status": "active",
            "headline": None,
            "windows": [
                {"label": "5-hour session", "value": 0.45,
                 "reset_at": "2026-09-20T16:10:00+00:00", "is_binding": True},
                {"label": "7-day week", "value": 0.13,
                 "reset_at": "2026-09-27T04:00:00+00:00", "is_binding": False},
            ],
            "notes": [], "fetched_at": "2026-09-20T12:00:00+00:00",
        },
        {
            "id": "openrouter", "name": "openrouter", "status": "active",
            "headline": None, "windows": [],
            "notes": [], "fetched_at": "2026-09-20T12:00:00+00:00",
        },
    ],
    "headline": "anthropic", "degraded": 0,
    "active": [], "active_window_secs": 15.0,
}

# (label, active ids, now). Exercises: first arm, sustained episode (no
# re-arm), REARM_AFTER re-arm, provider-change re-arms both ways,
# empty->active re-arm, watermark pruning of an inactive provider.
STEPS = [
    ("idle",           [], 0.0),
    ("first_arm",      ["anthropic"], 0.1),
    ("sustained_1",    ["anthropic"], 0.6),
    ("sustained_2",    ["anthropic"], 1.0),
    ("sustained_3",    ["anthropic"], 2.0),
    ("sustained_4",    ["anthropic"], 4.0),
    ("no_rearm_edge",  ["anthropic"], 4.9),
    ("rearm",          ["anthropic"], 6.0),
    ("switch_to_or",   ["openrouter"], 7.0),
    ("switch_to_an",   ["anthropic"], 8.0),
    ("sustained_5",    ["anthropic"], 9.0),
    ("go_idle",        [], 10.0),
    ("idle_2",         [], 11.0),
    ("idle_3",         [], 11.1),
    ("reentry",        ["anthropic"], 12.0),
]

SKIP = {"state_mtime"}  # file mtime is not part of the compute contract

def state_with(active):
    st = json.loads(json.dumps(STATE_TMPL))
    st["active"] = active
    return st

def main():
    tmp = tempfile.mkdtemp(prefix="llmedo_rate_eq_")
    statef = os.path.join(tmp, "latest.json")
    rs_sidecar = os.path.join(tmp, "rs_rate.json")
    py_sidecar = os.path.join(tmp, "py_rate.json")

    # Seed the Python sidecar lineage by importing the bundled script.
    py_mod = os.path.join(tmp, "llmedo_rate.py")
    with open(py_mod, "w") as f:
        f.write(PY_SRC)
    # Mirrors the script's one-shot main(): compute from the sidecar, write
    # the sidecar back, print the result — so its lineage advances exactly
    # like Rust's --rate-step.
    code_tmpl = (
        "import sys, json, os\n"
        "sys.path.insert(0, {tmp!r})\n"
        "import llmedo_rate as R\n"
        "prev = R.load_sidecar()\n"
        "out = R.compute(prev, {now})\n"
        "R.write_sidecar(out)\n"
        "print(json.dumps(out))\n"
    )
    ok = True
    for label, active, now in STEPS:
        st = state_with(active)
        with open(statef, "w") as f:
            json.dump(st, f)

        # Rust step: --rate-step reads state + sidecar, writes sidecar, prints.
        r = subprocess.run(
            [BIN, "--rate-step"],
            env={**os.environ,
                 "LLMEDOMED_STATE_FILE": statef,
                 "LLMEDOMED_RATE_FILE": rs_sidecar,
                 "LLMEDOMED_ICON_FILE": os.path.join(tmp, "icon.png"),
                 "LLMEDOMED_NOW": repr(float(now))},
            capture_output=True, text=True, timeout=30,
        )
        if r.returncode != 0:
            print(f"FAIL {label}: rust exited {r.returncode}: {r.stderr[:300]}")
            ok = False
            continue
        rs_out = json.loads(r.stdout)

        # Python step: import the bundled script, compute with the same now.
        code = code_tmpl.format(tmp=tmp, now=now)
        p = subprocess.run(
            [sys.executable, "-c", code],
            env={**os.environ,
                 "LLMEDOMED_STATE_FILE": statef,
                 "LLMEDOMED_RATE_FILE": py_sidecar},
            capture_output=True, text=True, timeout=30,
        )
        if p.returncode != 0:
            print(f"FAIL {label}: python exited {p.returncode}: {p.stderr[:300]}")
            ok = False
            continue
        py_out = json.loads(p.stdout)

        # Keep the lineages in sync for the next step: both wrote their own
        # sidecar from the same (prev, now); if they diverged, stop.
        bad = []
        for k in sorted(rs_out):
            if k in SKIP:
                continue
            if rs_out[k] != py_out[k]:
                bad.append(k)
        if bad:
            ok = False
            print(f"FAIL {label} (now={now}, active={active}): fields {bad}")
            for k in bad:
                print(f"   rs {k}: {json.dumps(rs_out[k], sort_keys=True)}")
                print(f"   py {k}: {json.dumps(py_out[k], sort_keys=True)}")
        else:
            wm = {k: v for k, v in rs_out["watermark"].items()}
            print(f"OK   {label}: active={rs_out['active']} "
                  f"provider={rs_out['provider']} blink={rs_out['blink_count']} "
                  f"wm={wm}")
    print("\n=== ALL MATCH ===" if ok else "\n=== MISMATCHES FOUND ===")
    sys.exit(0 if ok else 1)

if __name__ == "__main__":
    main()
