# llmedometer

[![CI](https://github.com/clothespin/llmedometer/actions/workflows/ci.yml/badge.svg)](https://github.com/clothespin/llmedometer/actions/workflows/ci.yml)

At-a-glance usage meter for subscription and prepaid LLM providers: how much of each rolling window you've used, how much balance is left, when it resets, and whether anything on this machine is talking to the provider **right now**. Console, one-line mini view, system-tray gauge, and a loopback web dashboard — all fed by one small daemon.

Providers: **Anthropic** (Claude Pro/Max), **OpenAI** (ChatGPT Plus/Pro via the Codex CLI login), **DeepSeek** (prepaid balance), **OpenRouter** (credits / per-key limit).

```
$ llmedomed
next reset  Anthropic (Claude Max) · 5-hour session in 4h 27m
Anthropic (Claude Max)
  5-hour session    #.......................   6%  resets 4h 27m
  7-day week        ############............  48%  resets 2d 19h *
  7-day week (scoped)#######.................  28%  resets 2d 19h
  note     extra-usage credits: disabled (out_of_credits)
  status   active
```

## Why

Subscription plans meter you against rolling windows (a 5-hour session, a 7-day week) or a prepaid balance. The numbers live in each vendor's web app, in undocumented endpoints, or in HTTP response headers; there is no side-by-side view, and the usage endpoints themselves rate-limit aggressively, so every tool that wants the number must not poll on its own. llmedometer polls once, writes one file, and everything else reads that file.

## Install

### Prebuilt binary

No Rust toolchain required. [Releases](https://github.com/clothespin/llmedometer/releases/latest) publish one tarball per platform:

| Asset | Platform | `--tray` |
| --- | --- | --- |
| `llmedomed-vX.Y.Z-x86_64-unknown-linux-gnu.tar.gz` | Linux x86-64 (glibc ≥ 2.35) | yes |
| `llmedomed-vX.Y.Z-aarch64-unknown-linux-gnu.tar.gz` | Linux ARM64 (glibc ≥ 2.39) | yes |

Each release carries a `.sha256` sidecar. The binary is self-contained — the web dashboard, waybar assets, and brand mark are embedded — so it runs from any path:

```sh
tar -xzf llmedomed-v0.1.0-x86_64-unknown-linux-gnu.tar.gz
install -m755 llmedomed-v0.1.0-x86_64-unknown-linux-gnu/llmedomed ~/.local/bin/
llmedomed --doctor
```

### Build from source

Rust toolchain (edition 2021). Linux is the primary target; the activity signal (below) is Linux-only.

```sh
git clone https://github.com/clothespin/llmedometer.git && cd llmedometer
cargo build --release                       # console, mini, serve, doctor, install
cargo build --release --features tray       # + system-tray gauge (StatusNotifierItem)
install -m755 target/release/llmedomed ~/.local/bin/
```

Then, optionally, run the watcher as a systemd user service:

```sh
llmedomed --install          # writes ~/.config/systemd/user/llmedomed.service, enable --now
llmedomed --serve            # dashboard on http://127.0.0.1:47842/ (reads what the service writes)
```

## Quick start

```sh
llmedomed --doctor     # which providers are detected, working, failing, and why
llmedomed              # one-shot console view of every detected provider
llmedomed --watch      # refresh in place every 30 s; also writes the state file
llmedomed --mini -w    # one line per provider, for a terminal you keep open
llmedomed --serve      # web dashboard (pure reader of the state file)
llmedomed --json       # raw snapshot as JSON, for scripts
```

With no config file, providers are **auto-detected** from credentials already on the machine:

| Provider | Detected from | Override |
|---|---|---|
| Anthropic | `~/.claude/.credentials.json` (Claude Code login) | `ANTHROPIC_OAUTH_TOKEN` |
| OpenAI / ChatGPT | `~/.codex/auth.json` (`codex login`) | `OPENAI_ACCESS_TOKEN` + `OPENAI_ACCOUNT_ID` |
| DeepSeek | `~/.pi/agent/auth.json`, `~/.local/share/opencode/auth.json`, `~/.config/opencode/auth.json` (`{"deepseek": {"type": "api_key", "key": "…"}}`) | `DEEPSEEK_API_KEY` |
| OpenRouter | same auth stores, keyed `openrouter` | `OPENROUTER_API_KEY` |
| Inco | same auth stores, keyed `inco` | `INCO_API_KEY` |

Any of those stores can be named explicitly instead of searched, with `credentials_path` in config (or `LLMEDOMED_AUTH_FILE` for the whole search): pointing at a file that has no usable entry is an error, not a silent fall back to the search. `--doctor` reports which sources were tried when nothing is found.

In long-running modes credentials are re-read every cycle, so a token refresh, login or logout is picked up without a restart. A provider whose auto-detected credential fails auth is dropped from the live view until the credential changes; an explicitly-configured provider stays visible as degraded.

## What a meter means

The core model never invents a number the provider didn't send. Each provider reports one or more of:

- **Window** — `used_fraction` (0–1) of a rolling window plus a reset time, e.g. Anthropic's 5-hour and 7-day windows, ChatGPT's primary/secondary windows, an OpenRouter key limit. One window may be flagged *binding* (the one that will stop you first).
- **Balance** — an amount and currency, e.g. DeepSeek's prepaid balance, OpenRouter credits, ChatGPT extra-usage credits. A balance renders as a fraction only if you give it a `budget_usd` denominator; otherwise it's shown as an amount.
- **Status** — `active` / `warning` / `rate_limited` / `unknown`. `unknown` means the fetch failed; the previous good reading is kept and marked degraded rather than flickering to empty.

## Next reset: how long until you get more usage

A subscription window is only half the story — the other half is *when the clock winds back*. Every display that has room shows the **next upcoming limit reset**: the soonest `reset_at` among windows the provider actually reported as future-dated.

- **Console** — the snapshot opens with `next reset  Anthropic (Claude Max) · 5-hour session in 4h 27m`, naming the provider and window that reset first, so one line answers the question across all accounts. Omitted when nothing is upcoming (prepaid-only setups, or a degraded snapshot).
- **Waybar** — the narrow version: an hourglass and hours+minutes appended to the bar for the provider being displayed — `S|███░░ 45% W|█░░░░ 13%  ⌛ 4h 27m`. Under an hour it drops the hours (`⌛ 27m`); a provider with no upcoming reset shows no segment, never a zero. The tooltip spells out the owner: `⌛ 3h 5m until anthropic 5-hour session resets`.
- **Dashboard** — the header carries the global next reset (`⌛ 4h 27m`, provider in the tooltip) and each card counts down `resets in 4h 27m` from its own soonest window.

Honesty applies as it does to every other number: a reset time comes from the provider, a reset already in the past is treated as stale rather than counted down, and a prepaid balance has no reset to show.

## Modes and flags

| Flag | Effect |
|---|---|
| `-o, --once` | Print once and exit (default). |
| `-w, --watch` | Refresh in place every `--interval` seconds; write the state file each cycle. |
| `-i, --interval <secs>` | Poll interval (default 30). Provider 429s add exponential backoff on top. |
| `--mini` | One line per provider, rewritten in place. Combine with `--watch`. |
| `--quiet` | `--watch` without the console view: state file only, plus a line when the active set changes. What `--install` runs, so the journal stays clean. |
| `--json` | Print the raw readings as JSON and exit. |
| `--doctor` | Diagnose every known provider (working / detected-but-failing / not detected, with fix hints) and show the activity-signal endpoints. |
| `--no-color` | Disable ANSI colour. Colour is also disabled when stdout is not a TTY or `NO_COLOR` is set. |
| `--state-file <path>` | Where the snapshot is written (default `~/.cache/llmedomed/latest.json`; env `LLMEDOMED_STATE_FILE`). |
| `--active-window <secs>` | Recency window for the activity signal (default 30). |
| `--exclude-process <name>` | Replace the process-exclusion list for the activity signal (repeatable). Default: browsers and webviews. `[activity] exclude_processes` in config does the same. |
| `--serve` | Serve the web dashboard; never touches providers. `--bind` (default `127.0.0.1`), `--port` (default `47842`). |
| `--tray` | System-tray gauge (needs the `tray` feature). Implies continuous watch. |
| `--install` | Write, enable and start a systemd *user* unit running `--watch`. `--no-start`, `--unit-name`. |
| `-c, --config <file>` | TOML config (see below). |

## The state file (the bus)

`--watch` is the only thing that talks to providers. After every fetch cycle it atomically writes `~/.cache/llmedomed/latest.json`:

```json
{
  "generated_at": "2026-09-17T07:56:03Z",
  "providers": [
    {
      "id": "anthropic",
      "name": "Anthropic (Claude Max)",
      "status": "active",
      "headline": { "kind": "percent", "value": 0.47, "label": "7-day week",
                    "reset_at": "2026-09-20T03:59:59Z", "is_binding": true },
      "windows": [ { "label": "5-hour session", "value": 0.05, "reset_at": "…", "is_binding": false }, "…" ],
      "balance": null,
      "next_reset_at": "2026-09-17T12:23:01Z",
      "notes": ["extra-usage credits: disabled (out_of_credits)"],
      "fetched_at": "2026-09-17T07:56:03Z"
    }
  ],
  "headline": "anthropic",
  "degraded": 0,
  "active": ["anthropic"],
  "active_window_secs": 30.0,
  "next_reset": { "provider": "anthropic", "label": "5-hour session",
                  "reset_at": "2026-09-17T12:23:01Z" }
}
```

- `headline` is the provider id in the worst state (rate-limited → warning → active), for single-slot displays.
- `degraded` counts providers whose latest fetch failed.
- `active` lists providers with traffic inside `active_window_secs` (next section).
- `next_reset` is the soonest upcoming limit reset across all providers (`provider` + window `label` + `reset_at`), and each provider's `next_reset_at` is its own soonest — both omitted when nothing is upcoming, so the schema is unchanged for balance-only setups. Readers compute a live countdown from the timestamp; the daemon never writes a string that goes stale between polls.

`--serve`, the tray, status-bar scripts — anything that wants the numbers — read this file and make **no API calls of their own**, so refreshing a bar every second costs nothing. `GET /api/state` on the dashboard returns the file verbatim (503 if it is missing or corrupt).

## "Active now": the socket-level activity signal

Each provider card shows whether that provider is **being used right now**. The signal comes from the transport layer, so it works for any client — Hermes, Claude Code, Codex, a `curl` loop in bash — with no cooperation from the client and no extra provider API calls.

Every request to a metered provider is a TCP connection from this machine to that provider's endpoint, and the kernel reports per socket how long ago data last moved (`TCP_INFO`). The watcher:

1. resolves each enabled provider's inference hosts every 5 minutes — `api.anthropic.com`; `chatgpt.com` and `api.openai.com`; `api.deepseek.com`; `openrouter.ai`; plus any configured `base_url`;
2. every 2 s dumps established TCP sockets via netlink `sock_diag` (unprivileged; its own polling sockets are excluded), keeps those that moved data within `--active-window`, then drops the ones held by a **browser or webview** — see below;
3. writes `active` to the state file whenever the set changes.

**Who counts as a client.** A TCP peer carries no hostname, so the join is by IP and port — and CDN edges are shared. `platform.deepseek.com` (the web console, which is not billed against your balance) and `api.deepseek.com` (the metered API) resolve to the *same* CloudFront address, and so can any other CloudFront customer. A browser tab is therefore the classic false positive: a few hundred bytes of keep-alive every tens of seconds is indistinguishable from an inference stream, and it pins the icon for the whole day. Sockets owned by a browser or webview are dropped — matched on `/proc/<pid>/comm` **and** the `/proc/<pid>/exe` basename, because Firefox's children rename themselves to `Isolated Web Co` while their executable stays `/usr/lib/firefox/firefox`. The list is `DEFAULT_EXCLUDED_PROCESSES` in `crates/llmedomed/src/activity.rs`; the `/proc` walk runs only when a socket already looks like provider traffic, and costs ~10 ms when it does. A socket owned by a process the meter cannot read (another user's) still counts, so a real client is never lost to the filter.

Replace the list with `[activity] exclude_processes` (config) or `--exclude-process` (repeatable). `exclude_processes = []` turns filtering off — what you want if you meter a *subscription* through the web app, where the browser genuinely is the metered client. `--doctor` shows what was dropped and by whom:

```
  deepseek    idle
    3.173.21.63:443
    filtered: firefox (pid 4031) → 3.173.21.63:443 — not metered API use
```

**Never counted:** loopback, RFC 1918 private, link-local, CGNAT (100.64/10), IPv6 ULA/link-local, and `localhost`/`*.local`/`*.lan` hostnames. A `base_url` pointing at a local proxy or a LAN inference box is silently ignored.

**Known blind spots:** traffic through an HTTP proxy or userspace VPN (the proxy is the peer); clients in another network namespace (containers); a CDN edge shared with a *non-browser* process — a Python script hitting a site on the same CloudFront address as an API host still counts. The signal cannot tell you *which model* is in use. Non-Linux builds always report `active: []`. `llmedomed --doctor` prints the resolved endpoints, what the filter dropped, and whether the socket dump works on your host.

## Security: the API guard

The meter reads your balances with your real credentials, so it is not permitted to ask those credentials for anything else. Every HTTP request it makes is checked against a closed allowlist (`llmedometer-core/src/guard.rs`) **before** it leaves the process, and anything that is not on the list **panics** instead of being sent, retried, or quietly downgraded. The panic is the point: a meter that could be coaxed into a write call stops rather than pretending it is only reading. (Nothing else in the meter carries a credential: DNS lookups and the `sock_diag` socket dump for the activity signal send no key, and the dashboard, bar, tray and alert readers make no provider calls at all.)

Three things must match, all of them, for a request to be sent:

- **method** — `GET`, always. `POST`/`PUT`/`PATCH`/`DELETE` cannot be built, even by a future code path.
- **path** — one of the metering endpoints in `guard::ENDPOINTS` (`/api/oauth/usage`, `/backend-api/wham/usage`, `/user/balance`, `/api/v1/auth/key`, `/api/v1/credits`, `/v1/models`). Query strings are ignored, so an allowlisted path cannot smuggle parameters past the check.
- **host** — the documented host for that endpoint, compared as a whole hostname (so `api.deepseek.com.evil.tld` is not a match), plus loopback for the local fakes the tests use. `http` is accepted only to loopback; anything else must be `https`.

A configured `base_url` widens the *host* set — a proxy or mirror is a supported setup — and never the paths or methods.

### Which key may go where

Enforcing the endpoint is not enough, because a `base_url` is also a place a key can be sent. So the source of the key decides:

- A key you **name** — `api_key` in config, an `*_API_KEY` env var, or a file given by `credentials_path` — goes to the endpoint you configured. You chose both sides of that pair.
- A key the meter **finds** in an agent login store (`~/.pi/agent/auth.json`, the OpenCode stores) is only ever carried to the metering host that key was issued for. A `base_url` copied from a snippet, mistyped, or planted in `~/.config/llmedometer/` therefore cannot turn automatic detection into a credential leak: resolution fails with `refusing to send the … credential found in <file> to the non-default host <url>` and tells you to state the key in config if you really do mean to use that endpoint.

### Credentials in systemd units

`llmedomed --install` forwards provider keys from the calling shell into the user unit (they were never forwarded before, which is why a shell-only `DEEPSEEK_API_KEY` left the installed daemon blind), and **preserves** the `Environment=` lines already in the unit when overwriting it, so re-running `--install` no longer deletes hand-added OpenRouter/Inco keys. A unit that ends up holding a credential is written `0600` — the template's own `HOME`/`PATH`/bus lines don't count as secrets, so a credential-free install keeps ordinary permissions. `LLMEDOMED_INSTALL_YES=1` answers the overwrite prompt.

## Configuration

Optional. Without a file, everything is auto-detected. With a file, only the listed providers are used and the file's `[general]` values apply.

```toml
[general]
refresh_secs = 30
no_color = false
serve = false
serve_port = 47842

[activity]
# Processes whose sockets are never metered API use. Replaces the built-in
# browser/webview list; an empty list disables filtering, so browser traffic
# counts again (right for a subscription metered through the web app).
# exclude_processes = ["firefox", "chrome", "chromium"]

[[providers]]
kind = "anthropic"
# token = "sk-ant-oat01-…"                      # overrides the credentials file
# credentials_path = "~/.claude/.credentials.json"
# base_url = "https://api.anthropic.com"

[[providers]]
kind = "open_ai"                                 # ChatGPT / Codex subscription
# access_token = "…"
# account_id = "…"
# base_url = "https://chatgpt.com"

[[providers]]
kind = "deep_seek"
# api_key = "sk-…"                               # or DEEPSEEK_API_KEY, or the auth stores above
# credentials_path = "~/.pi/agent/auth.json"      # read the key from this file only
budget_usd = 20.0                                # lets the balance render as a fraction

[[providers]]
kind = "open_router"
# api_key = "sk-or-…"                            # or OPENROUTER_API_KEY
budget_usd = 50.0                                # used when the key has no limit set
```

Note the config `kind` names (`open_ai`, `deep_seek`, `open_router`) differ from the runtime ids in the state file (`openai`, `deepseek`, `openrouter`). Keys in the file are read at startup and on every cycle; env vars are read every cycle too.

## Providers: what each one actually exposes

Every endpoint marked `~` is undocumented or reverse-engineered from a vendor's own client and may change without notice. `--doctor` is the first thing to run when a provider stops working.

| Provider | Endpoint | Auth | Reports |
|---|---|---|---|
| Anthropic `~` | `GET https://api.anthropic.com/api/oauth/usage` with `anthropic-beta: oauth-2025-04-20` | Claude Code OAuth access token | `limits[]` → windows (5-hour, 7-day, scoped 7-day) with `percent`, `severity`, `resets_at`, `is_active` (binding); extra-usage credit notes |
| OpenAI / ChatGPT `~` | `GET https://chatgpt.com/backend-api/wham/usage` + `ChatGPT-Account-Id` | Codex CLI OAuth access token | `rate_limit.primary_window` / `secondary_window` (`used_percent` or legacy `percent_left`), `additional_rate_limits[]`, optional `credits.balance` |
| DeepSeek | `GET https://api.deepseek.com/user/balance` (documented) | API key | `balance_infos[]` per currency (total / granted / topped-up); `is_available == false` → rate_limited |
| OpenRouter | `GET https://openrouter.ai/api/v1/auth/key`, fallback `GET /api/v1/credits` (documented) | API key | With a key limit: window (`limit`, `limit_remaining`, `limit_reset` as a note). Without: credit balance |

Platform API keys for Anthropic and OpenAI are **not** supported: those are metered per-call, not against a subscription window.

## Architecture

```
crates/
  llmedometer-core       pure model: MeterReading / Status / Provider trait, Config,
                         StateFile builder, activity join (no I/O)
  llmedometer-providers  one module per provider + registry (config → providers,
                         auto-detect, live credential re-resolution, activity hosts)
  llmedometer-console    full and --mini renderers (pure functions of readings)
  llmedometer-tray       gauge icon compositing; SNI tray runtime behind `tray`
  llmedomed              the binary: CLI, watch loop, activity sampler (netlink),
                         --serve (tiny_http + web/index.html), --doctor, --install
```

Data flows one way: providers → `MeterReading` → `MeterStore` → renderers and the state file. Displays know nothing about any provider; providers know nothing about any display. The activity sampler is the only host-specific code and lives in the binary; its pure half (`core::active`) is tested without a network.

Design rules the code follows:

- **Never fabricate.** No reset time, percentage or balance that the provider didn't send.
- **Degrade, don't crash.** Any provider error becomes a `status: unknown` reading; the loop continues; the last good reading is kept through 429s.
- **One poller, many readers.** Only `--watch` hits the network. Everything else reads `latest.json`.
- **Re-resolve credentials every cycle.** Claude Code and Codex rewrite their token files on refresh.
- **Blocking, no async runtime.** Fetches use `reqwest::blocking` with 5 s connect / 15 s request timeouts.

### Adding a provider

1. Add a `ProviderCfg` variant in `core/config.rs` (`#[serde(rename = "<id>")]`).
2. Write `providers/src/<name>.rs` implementing `Provider` (`id`, `name`, `capabilities`, `fetch`) with a pure `parse_*` function and unit tests on real response fixtures.
3. Add one row to the `KINDS` table in `registry.rs` (`build`/`resolve`/`material`/`base_url`/`default_cfg`/`detect`/`hosts`/hints) and one arm to `kind_for`. `from_config`, `auto_detect`, `probe`, the live cycles, the auth gate, and `--doctor` all read the table — no other dispatch site changes.

No display changes are needed.

## Tray

`--features tray` pulls in `tray-icon` with the `ksni` backend (StatusNotifierItem over D-Bus), which is what Wayland bars (waybar, sway, Hyprland), KDE and GNOME-with-extension expect. No GTK or libappindicator. The icon is a status-coloured vertical fill bar over the Anthropic brand mark (PNG from the MIT-licensed [thesvg](https://github.com/glincker/thesvg) collection, `assets/LICENCE-thesvg.txt`); the tooltip carries the primary provider's numbers. Currently single-provider and Anthropic-branded. `cargo run -p llmedometer-tray --features tray --bin llmedometer-render-icon` dumps the composite to `/tmp/tray_icon.png`.

## Development

```sh
cargo test --workspace                          # the suite is offline; only the sock_diag smoke test is #[ignore]
cargo test --workspace --features llmedomed/tray
cargo clippy --workspace --all-features
```

[`docs/PROVIDERS.md`](docs/PROVIDERS.md) documents each provider's endpoint, the exact JSON fields its parser reads, and what an absent field means.

## Status

Working and in daily use on Linux/Wayland: Anthropic verified live; OpenAI, DeepSeek and OpenRouter parsers unit-tested against captured responses; socket activity signal verified live. Endpoints researched September 2026.

## License

MIT (see [LICENSE](LICENSE)). The bundled provider brand marks come from the
MIT-licensed [theSVG](https://thesvg.org/) library and their trademarks belong
to their respective owners — see [assets/LICENCE-thesvg.txt](assets/LICENCE-thesvg.txt).

llmedometer reads your accounts with your own credentials and sends them only
to the endpoints listed in `llmedometer-core/src/guard.rs`; anything else
panics before it leaves the process. See [SECURITY.md](SECURITY.md) for the
threat model.
