# llmedometer

> A small, fast meter for your subscription LLM providers: how much capacity you've **used**, how much is **left**, and when it **resets** — at a glance, on the console or in your system tray.

llmedometer is a Rust library plus thin CLI/TUI and system-tray front-ends that answers one question about every provider you configure: *where am I against my limit right now?* It fetches live usage data from each provider's backend, normalizes it into a common "meter" model, and renders it through pluggable display modules.

> **Status: MVP implemented.** The Anthropic console meter (one-shot + 30s watch) is built, tested, and verified against the live endpoint; the tray gauge math is built and unit-tested (see the platform note in the tray section). OpenAI (ChatGPT WHAM), DeepSeek (balance), and OpenRouter (credit limit / balance) providers are implemented and unit-tested. Provider data surfaces were researched as of September 2026 and are marked with `~` where the provider's exposure is undocumented, reverse-engineered, or likely to change. Treat every endpoint and header below as a *design input to verify*, not a promise.

---

## Why this exists

Subscription LLM plans (Claude Pro/Max, ChatGPT Plus/Pro, and the like) do **not** quote a hard token ceiling the way a metered API bill does. Instead they meter you against a *rolling window* (a 5-hour session, a 7-day week) or a *prepaid balance* (DeepSeek). The provider's own UIs expose this, but:

- The numbers are buried in a web app, not your terminal or taskbar.
- There's no single place to see all of your providers side by side.
- The data is usually only available as **HTTP response headers** on a live API call — not a dedicated "check usage" endpoint.

llmedometer's job is to surface exactly those numbers, normalized, with the specific units each provider actually reports (a utilization fraction, a remaining-token count, a dollar balance, etc.).

---

## What a "meter" means here

Most subscription plans do not expose a fixed token limit. What they *do* expose is a **fraction of the window used**, a **remaining count in the provider's own unit**, or a **balance**. llmedometer captures whatever is available and expresses it as one of three shapes:

| Shape | Meaning | Example source |
|---|---|---|
| **Window fraction** | `used_fraction ∈ [0,1]` over a rolling window, with a reset timestamp | Claude 5h/7d utilization |
| **Remaining count** | absolute `remaining` and `limit` in a unit (tokens, requests) | OpenAI `x-ratelimit-remaining-*` |
| **Balance** | a monetary (or credit) balance that is *the* limit; nothing resets | DeepSeek prepaid balance |

The library reports the shape it actually got from the provider, and each display module renders whatever is available — never inventing a number the provider didn't send.

---

## Architecture at a glance

```
┌─────────────────────────────────────────────────────────────────────┐
│                            llmedometer (crate)                      │
│                                                                     │
│   ┌───────────────┐      ┌───────────────────────────┐              │
│   │   Providers   │      │        Core meter model   │             │
│   │  (families)   │      │  MeterReading, Window,     │             │
│   │               │      │  Balance, Reset, Unit      │             │
│   │  ┌──────────┐ │      └──────────────┬────────────┘             │
│   │  │ Anthropic│ │                     │                          │
│   │  ├──────────┤ │      ┌──────────────▼────────────┐             │
│   │  │  OpenAI  │ │─────▶│   Provider (trait)         │            │
│   │  ├──────────┤ │ fetch│   + fetch() -> MeterReading│            │
│   │  │ DeepSeek │ │      │   + capabilities()        │             │
│   │  └──────────┘ │      └──────────────┬────────────┘             │
│   └───────┬───────┘                     │                          │
│           │ auth/config                 │ normalized readings       │
│           ▼                             ▼                          │
│   ┌───────────────┐            ┌───────────────────────────┐       │
│   │  Config +      │            │      Display modules        │      │
│   │  credentials   │            │  ┌─────────┐ ┌──────────┐  │      │
│   └───────────────┘            │  │  tui /   │ │  tray    │  │      │
│                                │  │  console │ │  (gauge) │  │      │
│                                │  └─────────┘ └──────────┘  │      │
│                                └───────────────────────────┘       │
└─────────────────────────────────────────────────────────────────────┘
```

Three layers:

1. **Providers** — one module per provider. Owns auth, knows how to hit that provider's real data surface, and translates the response into the common meter model. This is the extension point.
2. **Core meter model** — provider-agnostic types: `MeterReading`, `Window`, `Balance`, `Reset`, `Unit`, and the `Provider` trait that every provider implements.
3. **Display modules** — stateless consumers of a `MeterReading`. They know nothing about any specific provider. Two ship first: a console/TUI module and a tray-gauge module.

The clean seam is the `Provider` trait + `MeterReading`. Add a provider, or add a display, and neither side changes the other.

---

## Crate layout

A single Cargo workspace, library-first:

```
llmedometer/
├── Cargo.toml                 # workspace
├── crates/
│   ├── llmedometer-core/      # meter model + Provider trait + config types (no I/O, no deps)
│   ├── llmedometer-providers/ # anthropic/, openai/, deepseek/ + a registry
│   ├── llmedometer-console/   # console + TUI display module
│   ├── llmedometer-tray/      # tray-gauge display module (feature-gated)
│   └── llmedomed/             # binary: config loading, polling loop, dispatches to modules
└── README.md
```

- **`llmedometer-core`** is dependency-light and I/O-free: types + the `Provider` trait + an in-memory `MeterStore`. Testable in isolation; no HTTP, no tokio.
- **`llmedometer-providers`** depends on `core` + `reqwest`. Each provider is its own file/module behind the `Provider` trait.
- **Display crates** depend on `core` only (a `MeterReading` is all they need).
- **`llmedomed`** wires it together: reads config, resolves credentials, runs the polling loop, and hands readings to whichever display modules are enabled.

The workspace split keeps the library consumable (`use llmedometer_core::Provider`) even if you never run the binary.

---

## The core model (speculative API)

```rust
// llmedometer-core

/// The single unit of output from any provider: "here's where you are now."
pub struct MeterReading {
    pub provider: ProviderId,
    pub fetched_at: SystemTime,
    /// One or more windows (Claude: 5h + 7d) OR one balance (DeepSeek).
    pub windows: Vec<WindowReading>,
    pub balance: Option<BalanceReading>,
    pub status: Status,          // Active | Warning | RateLimited | Unknown
    /// Which window is the binding constraint, if the provider says so.
    pub binding: Option<Binding>,
    /// Free-form provider notes ("fallback available", "overage disabled: ...").
    pub notes: Vec<String>,
}

pub struct WindowReading {
    pub label: String,           // "5-hour session", "7-day week"
    pub used_fraction: f64,      // 0.0..=1.0 (can exceed 1.0 if over limit)
    pub reset_at: Option<SystemTime>,
    /// Present when the provider reports absolute counts, not just a fraction.
    pub counts: Option<Counts>,
    pub unit: Unit,
}

pub struct Counts { pub limit: u64, pub remaining: u64 }

/// What the provider actually measures. Honesty about units is the point.
pub enum Unit {
    Tokens,
    Requests,
    Fraction,      // pure window fraction, no absolute unit
    Currency { amount: f64, symbol: String },  // DeepSeek balance
}

pub struct BalanceReading {
    pub total: f64,
    pub granted: Option<f64>,   // DeepSeek splits granted vs topped-up
    pub topped_up: Option<f64>,
    pub symbol: String,
}

pub trait Provider {
    fn id(&self) -> ProviderId;
    fn name(&self) -> &str;
    /// What this provider can report. Lets displays render only what exists.
    fn capabilities(&self) -> Capabilities;
    /// Hit the provider's real surface and translate to a reading.
    async fn fetch(&self, ctx: &FetchContext) -> Result<MeterReading, ProviderError>;
}
```

`FetchContext` carries the HTTP client, the resolved credential, and a timeout. `Capabilities` is a small struct (e.g. `can_report_fraction`, `can_report_counts`, `can_report_balance`, `reports_reset_time`) so a display never asks for a field the provider can't provide.

---

## Providers (what each one actually exposes)

Each provider module is defined by **which surface it reads** and **how it authenticates**. The details below are the research findings that will drive the implementation; each needs a live verification pass before we trust it in code.

### Anthropic — Claude Pro / Max (`~`)

Claude's subscription usage is reported **only as HTTP response headers on a live API call** — there is no "check usage" endpoint. Two distinct header families exist depending on auth:

- **API key** (`x-api-key`): per-minute token-bucket limits — `anthropic-ratelimit-{requests,tokens,input-tokens,output-tokens}-{limit,remaining,reset}`. This is the documented metered-API path.
- **OAuth subscription** (`Authorization: Bearer`, i.e. Claude Pro/Max): a `~` **undocumented** unified set, expressed as *utilization fractions*, not remaining counts:
  - `anthropic-ratelimit-unified-5h-utilization` — 0.0–1.0 of the rolling 5-hour session
  - `anthropic-ratelimit-unified-5h-reset` — epoch-seconds reset
  - `anthropic-ratelimit-unified-7d-utilization` / `-reset` — the 7-day weekly window
  - `anthropic-ratelimit-unified-status` — `active` / `warning` / `rate_limited`
  - `anthropic-ratelimit-unified-representative-claim` — which window is binding (`five_hour` | `seven_day`)

The headers appear to require the `anthropic-beta: oauth-2025-04-20` beta header on the OAuth path and a *minimal probe call* (1 max token, tiny prompt) to elicit a response. These facts are reverse-engineered from Claude Code / the CLI binary and community captures; **we will confirm each header name and the beta-header requirement with a live probe before implementing.**

- **Shape:** `WindowFraction` (two windows: 5h + 7d) + reset times + status.
- **Auth sources (in priority order):** a Claude Code OAuth token from `~/.claude/.credentials.json`, or a user-supplied OAuth bearer, or a plain API key (different header family).

### OpenAI — ChatGPT Plus / Pro + API (`~`)

OpenAI has **two different surfaces**, and which one applies depends on whether you mean the ChatGPT subscription or the metered API:

- **Metered API (API key):** documented rate-limit headers on every response —
  `x-ratelimit-limit-{requests,tokens}`, `x-ratelimit-remaining-{requests,tokens}`, `x-ratelimit-reset-{requests,tokens}`, plus optional project-scoped `x-ratelimit-{limit,remaining,reset}-project-tokens`. This is a **Remaining count** shape (absolute tokens + reset).
- **ChatGPT subscription (Plus/Pro/Codex):** the limits are *5-hour + weekly windows* but are managed in the ChatGPT web app (`Settings → Usage`) and are **not exposed as a clean public header** the way Anthropic's are. `~` The most reliable programmatic path is a probe request whose response headers, or the ChatGPT session's internal usage state, reveal the window. **This is the least certain surface of the three and will be validated early — if it turns out to be web-session-only, the OpenAI module may fall back to API-key rate limits and clearly label the subscription window as `Unknown`.**

- **Shape:** `Remaining count` (tokens/requests + reset) for the API path; `WindowFraction` (5h + weekly) for the subscription path, if it can be read.
- **Auth:** `OPENAI_API_KEY` for the API surface; a ChatGPT session cookie / `Authorization: Bearer` for the subscription surface (to be confirmed).

### DeepSeek — prepaid API balance

DeepSeek is the odd one out: **no window resets at all.** The API is billed from a **prepaid balance**, and that balance *is* the limit. When it hits zero, requests return HTTP `402 Insufficient Balance`.

- **Surface:** `GET https://api.deepseek.com/user/balance` with the ordinary API key as `Bearer`. `~` The response splits the wallet into `granted` and `topped_up` per currency; DeepSeek spends granted first and grants can expire. We will confirm the exact JSON shape.
- **Shape:** `Balance` (monetary). There is no `used_fraction` and no reset — the gauge for DeepSeek shows **remaining balance vs. a user-configured "budget" denominator**, or simply the balance + a "top up needed" state at zero. This is the honest representation; we will not fabricate a percentage the provider doesn't give.
- **Auth:** `DEEPSEEK_API_KEY` (plain bearer).

> **Design consequence:** the meter model must treat "balance" as a first-class shape, distinct from "window fraction" and "remaining count." A DeepSeek gauge is not the same kind of dial as a Claude gauge, and the UI should say so.

### Extending to a new provider

Add a provider by writing one module that (1) implements `Provider` for its real surface, (2) declares its `Capabilities`, and (3) registers itself. No display module changes, no core changes. The seam is the trait + `MeterReading`.

---

## Display modules

Both display modules are **pure consumers of `MeterReading`** and know nothing about any provider. Each renders only what `Capabilities` says is present.

### 1. Console / TUI (`llmedometer-console`)

The default, zero-GUI module. Two modes:

**One-shot (script-friendly):**

```
$ llmedomed console --once
Claude (Max)
  5-hour session  ████████░░░░░░░░░░  48%   resets in 2h 14m
  7-day week      ██████░░░░░░░░░░░░  31%   resets Fri 08:00
  status: active · binding: 5-hour

OpenAI (API)
  tokens    812,400 / 1,500,000 remaining   resets in 6m
  requests  1,190 / 2,000 remaining         resets in 6m

DeepSeek (API)
  balance   $14.20  (granted $8.00 · topped-up $6.20)  — top up when 0
```

**TUI (watch mode):** `ratatui`-based, one row per provider/window, live-updating, colored by status (green → amber → red). Keys: `r` refresh now, `p` pause, `q` quit. This is where the "at a glance" lives in a terminal.

### 2. Tray gauge (`llmedometer-tray`)

A system-tray module using the [`tray`](https://docs.rs/tray) crate (cross-platform `TrayIcon`, `Send+Sync`, async-friendly; native X11 / `NSStatusItem` / `Shell_NotifyIcon`). **One tray icon**, showing the primary provider's gauge; the tooltip summarizes all providers.

- **Icon design:** a status-colored donut ring (fill = the binding window's `used_fraction`) drawn around the **Anthropic brand mark**, so it's recognizable at a glance *and* shows consumption. The ring is dynamic (recomputed each refresh); the mark is a bundled PNG rendered from the MIT-licensed [thesvg](https://github.com/glincker/thesvg) collection (see `assets/LICENCE-thesvg.txt`).
- **Rendering:** `render_gauge` draws the arc (pure, unit-tested); `load_mark` decodes the PNG; `composite_mark` alpha-blends the mark onto the ring. For providers with **no** fraction (a balance-only provider), the ring renders faint and the tooltip carries the balance — no fake percentage.
- **Wiring:** `TrayRuntime` (feature-gated on `tray`) owns the `tray::TrayIcon` and pushes `set_icon`/`set_tooltip` each refresh. The `llmedomed` binary exposes `--tray` (or config `tray = true`), which implies continuous watch so the gauge keeps updating.
- **Refresh:** the same polling loop + per-provider rate-limit backoff as the console drives icon + tooltip updates on the configured interval.

> **Verified icon:** `cargo run -p llmedometer-tray --features tray --bin llmedometer-render-icon` dumps the composite to `/tmp/tray_icon.png`.

> **⚠ Platform reality (measured on this host):** the `tray` crate's Linux backend is **legacy XEmbed / X11** (`x11rb`, `_NET_SYSTEM_TRAY` / `MANAGER`). On a **Wayland** session whose tray is a **StatusNotifierItem** host (e.g. waybar, which runs an SNI watcher on D-Bus), the icon **will not appear** — verified: the process runs and "attaches" to the X socket without error, but never enters the watcher's `RegisteredStatusNotifierItems` (only libappindicator-based clients, e.g. Steam, do). So on this box the tray feature *builds and runs* but is invisible. To get a real tray icon on Wayland you need a StatusNotifierItem backend (e.g. `tray-icon` with its `gtk`/libappindicator feature) — noted as the next step if the tray is a priority here. On X11 desktops the current `tray` backend works as-is.

### 3. Web dashboard (`llmedomed --serve`) and the "active now" signal

`--serve` is a loopback HTTP dashboard (`http://127.0.0.1:47842/`) that renders the shared state file (`~/.cache/llmedomed/latest.json`, written by `--watch`). It makes no provider calls and needs no credentials.

Each provider card also shows whether that provider is **being used right now**. That signal is **socket-level and harness-agnostic**: every request to a metered provider is a TCP connection from this machine to that provider's endpoint, and the kernel reports per socket how long ago data last moved (`TCP_INFO`). The watcher:

1. resolves each enabled provider's inference hosts (`api.anthropic.com`, `chatgpt.com` + `api.openai.com`, `api.deepseek.com`, `openrouter.ai`, plus any configured `base_url`) every 5 minutes;
2. every 2 s dumps established TCP sockets via netlink `sock_diag` (unprivileged; its own polling sockets are excluded), and marks a provider active if any socket to one of its endpoints moved data within `--active-window` (default 15 s);
3. writes the result to the state file as `active: [...]` (plus `active_window_secs`) whenever it changes.

This works for any client — Hermes, Claude Code, Codex, a `curl` loop — with no cooperation from it and no extra provider API calls. Loopback, LAN, link-local, CGNAT and IPv6 ULA endpoints never count, so a `base_url` pointing at a local proxy or a LAN inference box is ignored. Known blind spots: traffic through an HTTP proxy / userspace VPN (the proxy is the peer), harnesses in another network namespace (containers), and CDN edges shared with unrelated sites (possible false positive for Cloudflare-fronted hosts). Linux only; on other platforms `active` is always empty. `llmedomed --doctor` prints the resolved endpoints and whether the dump works on your host.

---

## Configuration & credentials

**No config required.** Run `llmedomed` bare and it auto-enables every provider whose credential it can find on the machine — a Claude Code login, a Codex token, or an API key in the environment — and shows a meter for each, skipping the rest. Add a `config.toml` only to narrow the set, point a provider at a custom endpoint, or set a budget denominator.

When a config is given, credentials resolve in this order:

1. Explicit in `config.toml` (for local dev only).
2. Environment variables: `ANTHROPIC_OAUTH_TOKEN`, `OPENAI_ACCESS_TOKEN`, `DEEPSEEK_API_KEY`, `OPENROUTER_API_KEY` (plus `OPENAI_ACCOUNT_ID` for the ChatGPT path).
3. Provider credential files: Claude Code token at `~/.claude/.credentials.json`; ChatGPT token + account id at `~/.codex/auth.json`.

```toml
# config.toml — every section optional; only list the providers you want
[general]
refresh_secs = 30

# kind tags are snake_case: anthropic | open_ai | deep_seek | open_router
[[providers]]
kind = "anthropic"

[[providers]]
kind = "open_ai"        # ChatGPT / Codex subscription usage

[[providers]]
kind = "deep_seek"
# budget_usd = 50.0     # optional denominator for the balance gauge

[[providers]]
kind = "open_router"
# budget_usd = 100.0    # optional, when the key has no credit limit
```

---

## The polling loop

`llmedomed` owns one async loop (tokio). On each tick it `fetch()`es every enabled provider **concurrently** (each behind its own timeout), writes results into a shared `MeterStore` (a `tokio::sync::RwLock<HashMap<ProviderId, MeterReading>>`), and pushes to every active display module. A display that can't keep up simply reads the latest value — no coupling, no backpressure.

- **Concurrency:** `futures::future::join_all` over provider fetches.
- **Failure isolation:** one provider failing (429, 402, network) never blocks the others; the reading carries `status: Unknown` + a `note` and the display shows it as stale/offline.
- **Cost awareness:** every Anthropic probe is a *minimal* call (1 max token). The loop rate-limits probes and can be configured to fetch-on-demand only when a display is attached, to keep the ~$0.001/call probe cost negligible.

---

## Error handling philosophy

Providers are flaky surfaces, especially the undocumented ones. The rules:

- **Never fabricate.** If a provider can't report a value, the field is `None` / `Unknown`, and the UI renders an explicit "n/a" — not a guessed number.
- **Degrade, don't crash.** A 402/429/network error becomes a per-provider `ProviderError`, surfaced as `status: Unknown` + a human note.
- **Surface the why.** Errors carry the raw HTTP status and, where useful, the offending header, so a user can debug a provider-side change.
- **Recover automatically.** The loop retries on the next tick; transient failures self-clear.

---

## Extending: adding a provider (the contract)

To add provider **X**:

1. Create `crates/llmedometer-providers/src/x.rs`.
2. Implement `Provider`:
   - `id()` / `name()` / `capabilities()`.
   - `fetch()`: build the request with `FetchContext`, hit X's real surface, parse the response, map to `MeterReading` (windows and/or balance), set `status` and `binding`.
3. Add `x` to the provider registry and to `config.toml`'s known provider keys.
4. Done. No changes to `core`, `console`, or `tray`.

The whole design exists so this is a ~100-line file, not a refactor.

---

## Roadmap / implementation order

1. **Verify the surfaces** (the riskiest, least-certain work). Live probes for each provider's header/endpoint + auth. Document confirmed vs. `~` in `PROVIDERS.md`. *Nothing downstream is trustworthy until this lands.*
2. `llmedometer-core`: model + `Provider` trait + `MeterStore`. Unit-tested with fake providers.
3. `llmedometer-providers`: DeepSeek (simplest, documented), then OpenAI API path, then Anthropic OAuth path, then OpenAI subscription path.
4. `llmedometer-console`: one-shot, then TUI.
5. `llmedomed` binary: config, polling loop, module dispatch.
6. `llmedometer-tray`: gauge rendering + platform wiring.
7. Polish: status colors, stale-data handling, `--json` output for scripting.

---

## Open questions (to resolve during review)

- **OpenAI subscription surface** — can we read the ChatGPT 5h/weekly window programmatically at all, or is it web-session-only? (Determines whether the OpenAI module is "two honest shapes" or "API shape + `Unknown` subscription".)
- **Anthropic probe cost** — acceptable to poll every 30s, or should Anthropic be fetch-on-demand / longer interval?
- **DeepSeek gauge semantics** — balance-against-budget vs. just show the balance. (Leaning: show balance + "top up" state; budget is optional.)
- **`tray` vs. `tray-icon`** — confirm `tray` maturity on the target platforms before committing.
- **Scope** — is the Anthropic *API-key* header family (metered API) in scope for v1, or only the subscription OAuth path?

---

## Notes on sources

The provider data surfaces descrbed above were researched from public docs and community reverse-engineering as of September 2026. Items marked `~` are **not guaranteed stable** and are treated as design inputs to be verified with a live probe before implementation. This README is a *speculative design document*; the API shapes and endpoints will be finalized against real responses in step 1 of the roadmap.
