# llmedometer — design & code review

**Reviewed:** commit `48147f2`; updated at `67501c5` after the activity-signal rework (workspace of 5 crates, ~6.8 kLOC incl. README/HTML)
**Scope:** architecture, correctness, API-surface fidelity, operability, tests, docs.
**Method:** full read of every `.rs`/`.html`/`.toml`; `cargo build`, `cargo test --workspace` (default and `--features llmedomed/tray`), `cargo clippy`, `cargo fmt --check`; live `--doctor`, `--watch` and `--serve` against the credentials on this machine; OpenRouter behaviour checked against the current OpenRouter docs.

**Changes since the first pass** (commit `873c905`): the Hermes `state.db` activity source is gone, replaced by a harness-agnostic socket-level source (netlink `sock_diag` + `TCP_INFO`); `rusqlite` removed; `--serve` is a pure reader; the state file carries `active`; README rewritten against the code. Findings C5, D6 and the whole of the old §7 are closed; D10 adds findings on the new code.

**Changes since the second pass** (commit `9747810`): the activity source now attributes each candidate socket to its owning process and drops browsers/webviews (mitigation (a) of D10.2, implemented as a deny-list), with `[activity] exclude_processes` / `--exclude-process` to override and a `--doctor` line explaining every drop. Motivated by a live false positive — see D10.2. `Sampler::exclusions`, `active::candidates` and `ExcludedHit` are new; `SocketObs` gained `inode`.

---

## 1. Verdict

The bones are good. The three-layer split (providers → core model → displays), the "never fabricate a number" rule, the state-file-as-bus pattern, and the credential re-resolution in long-running modes are all sound decisions, and the code is readable and well commented. **The project is a solid MVP, not a complete one.** The gap between "complete" and "solid" is mostly:

1. A handful of **real correctness bugs**, two of which are in the shared status logic and the OpenRouter balance path, that unit tests currently pass *around* rather than catch.
2. **CLI flags that are silently ignored** (`--no-color`, `-i` with a config file, `--serve` without credentials).
3. ~~The README describes a different program.~~ Rewritten at `67501c5`; it now documents every flag, the state-file schema, the activity signal and the real provider surfaces.
4. **The extension seam is wider than it should be.** Adding a provider touches ~9 match arms across `registry.rs` (now including `activity_targets`), not one file.

Verified state: all 69 tests pass (59 original + 10 for the activity source); 20 clippy warnings in pre-existing code, none in the new modules; `cargo fmt --check` still reports diffs in older files; `--doctor` reports Anthropic working (7-day 47%) or 429ing, ChatGPT 401, DeepSeek/OpenRouter not detected, and lists the resolved activity endpoints; `--watch` wrote `active: ["anthropic"]` while a Claude session was running and `--serve` served it without credentials.

Re-verified after the owner filter (D10.2): 140 unit tests pass (`cargo test --workspace --lib --bins`), `rustfmt --check` is clean on every file this change touches, and clippy reports nothing new (the two hits it does report in touched files — `config.rs` `impl Default for Config`, `doctor.rs` `human_reset` cast — predate it). The `rate_equivalence` integration test fails in this environment for an unrelated reason: it reads `CARGO_BIN_EXE_llmedomed`, which the harness does not propagate — it fails identically at `HEAD` with this work stashed.

---

## 2. Strengths to preserve

- **Honest meter model.** Three shapes (fraction / count / balance) with `raw` kept for transparency, and displays that refuse to invent a percentage for a balance without a budget. Keep this; it is the product's identity.
- **Core stays pure.** `active.rs`, `statefile::build`, `meter.rs`, and the tray pixel math are pure functions with headless tests. Good discipline.
- **Degrade, don't crash.** Every provider error becomes a `ProviderError`; the loop survives.
- **Live credential re-resolution + `AuthGate`.** Correctly identifies that Claude Code / Codex rewrite their token files, and avoids hammering a dead credential. The fingerprint-until-changed idea is right.
- **Keep-last-good on 429.** `live_cycle` keeps the previous reading for a rate-limited provider instead of flickering to "—". Correct call for Anthropic's aggressive 429s.
- **Atomic state-file writes; loopback-only dashboard; no in-memory cache on `/api/state`.** All correct defaults.
- **Harness-agnostic activity signal.** Reading `TCP_INFO` idle times via `sock_diag` gives sub-second "in use" detection with zero provider calls and zero cooperation from the client. The pure join (`core::active`) is tested without a network; the Linux half fails soft; own sockets are excluded so the poller never counts as usage.
- **`--doctor`** is genuinely useful and its output is clear.
- **`--install` records real systemd state** rather than assuming success.

---

## 3. Findings — correctness (fix first)

Each is tagged with a stable ID so you can reference it without this file.

### C1. `worst()` returns the *least* severe status (anthropic.rs:299, openai.rs:338)

```rust
if rank(a) <= rank(b) { a } else { b }   // returns the LOWER rank = less severe
```

Ranks are `Active=0 … Unknown=3`. The function is documented "Return the more severe of two statuses" and does the opposite. It only appears to work because the initial value is `Unknown` (rank 3), so `worst(Unknown, X)` yields `X`.

**Consequences:**
- Anthropic: two active limits `[warning, rate_limited]` → `Warning`.
- OpenAI: `credits.overage_limit_reached == true` sets `RateLimited`, then the window-derived pass does `worst(RateLimited, Active)` → **`Active`**. The overage-limit signal is discarded.

The existing test `limit_reached_maps_to_ratelimited` passes only because that path is the first assignment. **Fix:** `if rank(a) >= rank(b) { a } else { b }`, hoist to core (`Status::max`), and add a test with two conflicting inputs.

### C2. OpenRouter reports *total credits ever purchased* as the remaining balance (openrouter.rs:83–116)

The `/credits` fallback reads `remaining_credits`, then falls back to `total_credits`. Per the current OpenRouter docs, `/api/v1/credits` returns `{ "data": { "total_credits", "total_usage" } }` — there is no `remaining_credits`. So the code always takes `total_credits`.

This is the **common path**, not an edge case: an OpenRouter key with no per-key limit returns `limit: null, limit_remaining: null` from `/auth/key`, `parse_key` returns `Parse` error, and `fetch_inner` silently falls through to `/credits`. A user who has bought $100 and spent $95 sees "$100.00 left".

**Fix:** balance = `total_credits − total_usage`; treat `limit == null && limit_remaining == null` as "unlimited key, use account credits" explicitly rather than via a swallowed parse error. Also note the docs now name the endpoint `/api/v1/key`; `/auth/key` still resolves today but is the legacy path.

### C3. `--no-color` does nothing (main.rs:137)

```rust
if !cli.no_color && std::env::var("NO_COLOR").is_ok() { cfg.general.no_color = true; }
```

`cli.no_color` never reaches `cfg.general.no_color`. Verified under a pty: `llmedomed --doctor --no-color` emits `ESC[1m…`. The systemd unit passes `--watch --no-color`, so **the journal receives ANSI escapes every cycle** (see O2). Fix: `cfg.general.no_color |= cli.no_color || NO_COLOR-is-set`.

### C4. `-i/--interval` and other CLI flags are ignored when `-c config` is given (main.rs:498–516)

`load_config` builds a default `Config` from the CLI interval, then **replaces it wholesale** with the parsed file. Verified: `-c cfg.toml --watch -i 7` prints "refresh every 30s". The same overwrite drops nothing else today only because `general.console`, `general.watch`, and `general.serve_port` are never read anywhere (see D5). Fix: parse the file, then overlay explicitly-passed CLI flags (clap's `ArgMatches::value_source` or `Option<u64>` for `--interval`).

### C5. `--serve` refused to start unless a provider credential existed — **resolved** (`873c905`)

The serve branch now runs before provider resolution and needs no credentials. Verified: `--serve --state-file <f>` serves `/api/state` on a box with no working provider.

### C6. `render_gauge` angle math is wrong (llmedometer-tray/src/lib.rs:79)

```rust
let mut ang = (-dy).atan2(dx).to_radians();
```

`atan2` already returns radians; `.to_radians()` multiplies by π/180, so `ang ∈ [−0.055, 0.055]`. After the `+= TAU` fix-up, the upper half-ring is always filled (for any fraction > ~0.9 %) and the lower half never is. The gauge is a fixed semicircle. The function is now dead (`render_icon` uses `render_bar`) but it is `pub`, documented, and has a test whose assertion (`colored > 100`) cannot detect this. Either delete it or fix it and assert on the filled/unfilled ratio.

### C7. Explicitly-configured providers vanish after one auth failure in watch mode (registry.rs:328–333)

`fetch_into` (first render) honors "explicit providers stay visible as degraded" via `prune_auth = auto_detected`. `push_live` (every subsequent cycle) prunes on `Auth` unconditionally and **prints nothing**. Net effect: `--watch` with `kind = "open_ai"` in config shows ChatGPT as degraded on the first screen, then it silently disappears on the second. (The README currently describes the observed behaviour and points here.) `live_cycle` then `remove`s it from the store and the state file. Decide one policy (I'd suggest: auto-detected → prune; explicit → keep degraded with the auth note) and apply it in both paths, and log once when a provider is gated.

### C8. `render_icon` loads the brand mark from `CARGO_MANIFEST_DIR` at runtime (tray/lib.rs:121)

`env!("CARGO_MANIFEST_DIR")` bakes the *build-machine source path* into the binary. A copied or `--install`ed binary breaks if the source tree moves. Use `include_bytes!("../assets/anthropic_mark.png")`.

### C9. `parse_money` drops the sign (openai.rs:333)

`"-$4.20"` → `4.20`. Keep `-`.

### C10. State-file headline ranking compares fractions with dollars (statefile.rs:144–153)

Tie-break within the same status rank is `headline_value()`, which is `0.0–1.0` for `Percent` but the raw amount for `Balance`. A `$12` OpenRouter balance always out-ranks a 99 % Anthropic window. Compare only within kind, or rank `Balance` by `value / budget` when a budget exists and otherwise below any percent.

---

## 4. Findings — design

### D1. The provider extension seam is 8 match statements, not 1 file

README §"Extending" promises "~100-line file, no refactor". Today, adding provider X requires edits to: `ProviderCfg` enum (core), `from_config`, a `LiveProvider` impl, `resolve_cfg`, `credential_material`, `provider_id`, `display_name`, `probe`, `auto_detect`, `activity_targets`, plus `doctor::fix_hint`/`detect_hint`. The `LiveProvider` trait adds nothing because `resolve_cfg` dispatches on the enum anyway.

**Suggested shape:** one `ProviderKind` trait per provider that owns everything registry.rs currently matches on:

```rust
pub trait ProviderKind {
    const ID: &'static str;
    const DISPLAY: &'static str;
    fn resolve(cfg: &Self::Cfg) -> Result<Resolved, ProviderError>;   // credential material + built Provider
    fn detect_hint() -> &'static str;
    fn auth_fix_hint() -> &'static str;
    fn activity_hosts() -> &'static [&'static str];   // inference endpoints for the socket signal
}
```

with `registry.rs` reduced to a `static KINDS: &[&dyn ErasedKind]` table it iterates. Then `from_config`, `auto_detect`, `probe`, `live_*`, and doctor hints are all loops.

### D2. Credentials are resolved twice per provider per cycle

`push_live` calls `credential_material(p)` (reads the file) and then `resolve_cfg(p)` (reads it again). For OpenAI that is four file reads per cycle (token + account, twice). Return the material *from* `resolve` (see D1's `Resolved`).

### D3. Fetches are serial; one slow provider stalls the cycle

`FetchContext` is a blocking client with a 15 s timeout; four providers fetched in sequence can take 60 s on a bad network, longer than the 30 s interval. The README promises `join_all` concurrency. You do not need tokio: `std::thread::scope` over the provider list gives you parallel fetches with the current blocking client, and `MeterStore` is already `RwLock`-guarded for exactly this.

### D4. Backoff is global, not per-provider (main.rs:270–278, tray.rs:48–55)

The loop sleeps for the *max* backoff across all providers. An Anthropic 429 (which you note "stays 429 for hours") slows DeepSeek/OpenRouter polling to 16 minutes too. Track a `next_due: Instant` per provider and skip providers that aren't due; sleep until the earliest.

### D5. `Capabilities`, `Unit`, and several config fields are dead

- `Capabilities` is copied into every `MeterReading` but **no display reads it**; every renderer inspects `windows`/`balance` directly. OpenAI declares `reports_counts: true` and never reports counts. OpenRouter declares `reports_reset_time: false` and `reports_binding: true`.
- `Unit` is unused except for a `_unit_ref()` hack to silence a warning; `from_limit` mislabels OpenRouter's dollar window as `Unit::Balance`. The README's `Counts { limit, remaining }` never landed.
- `GeneralCfg.console`, `.watch`, `.serve_port` are parsed and never read; `--port` always wins.

Either wire them (displays branch on capabilities; `Counts` becomes real for the OpenRouter limit window) or delete them. Dead contract is worse than no contract.

### D6. Hermes-specific coupling in a "generic" tool — **resolved** (`873c905`)

`active.rs`/`serve.rs` hard-wired `~/.hermes/state.db` / `session_model_usage`, so "active" only ever saw one harness and pulled bundled SQLite into every build. Replaced by the socket-level source (D10 below). `rusqlite` is gone; the watcher writes `active` into the state file; `--serve` is a pure reader. Harness-specific enrichments (exact model, disambiguating CDN hits) can return later as optional sources layered on top.

### D7. Stale readings carry no age

When a 429 keeps the previous reading, `fetched_at` is old but nothing in the console, mini line, tray, or dashboard says so. The dashboard shows `generated_at` (always fresh) rather than per-provider age. Add `age`/`stale: bool` to `StateProvider` and render it (dim the card, "3 m ago" in the tooltip).

### D8. Tray is single-provider and Anthropic-branded

`primary()` is `readings.first()` on an id-sorted list, so it is always Anthropic when present; the icon hardcodes the Anthropic mark; the tooltip covers only the primary, contrary to the README ("tooltip summarizes all providers"). Acceptable for an MVP, but say so in the docs, and pick the primary by `StateFile.headline` (worst status) rather than alphabetical order.

### D9. `MeterStore::clear()` at startup and the `LiveProvider` trait are vestigial

`store.clear()` on a freshly constructed store is a no-op; `clear()` is otherwise unused. Remove both to reduce surface.

### D10. The socket activity source — what to watch (new code: `llmedomed/src/activity.rs`, `core/src/active.rs`)

The design is right for the stated scope (any harness, no provider cost, local/LAN excluded). Residual issues, none blocking:

- **D10.1 DNS resolution runs on the watch thread.** `Sampler::refresh_peers_if_due` calls `to_socket_addrs` synchronously inside `active_ids`, every 5 min. `getaddrinfo` can block for the resolver timeout (typically 5–30 s) on a flaky network, stalling both the 2 s activity tick and the fetch cycle. Resolve on a helper thread and swap the table atomically, or use a resolver with a timeout.
- **D10.2 CDN false positives — owner filter landed; one residual case.** *Original finding:* `chatgpt.com` and `openrouter.ai` resolve to Cloudflare anycast, so any other Cloudflare-fronted site on the same edge IP:443 counts as activity; suggested mitigations were (a) inode → PID via `/proc/*/fd` with user-configurable process names, (b) require a second signal, (c) TLS SNI sniffing (out of scope).
  **Landed (a), as a deny-list.** The motivating bug was real and is not limited to Cloudflare-fronted *sites*: `platform.deepseek.com` (web console, not billed against the balance) and `api.deepseek.com` (the metered API) resolve to the **same** CloudFront address — `3.173.21.63` on this machine — so one open console tab pinned "deepseek active" indefinitely. Measured side by side over 78 one-second samples: unfiltered, `deepseek` was active in **66**; with the filter, **0**. The only socket to that IP belonged to `firefox` (pid 4031, exe `/usr/lib/firefox/firefox`).
  `excluded_owners` maps candidate inodes to `(pid, comm)`, matching on `/proc/<pid>/comm` **and** the `/proc/<pid>/exe` basename — Firefox's children rename their main thread (`Isolated Web Co`, `WebExtensions`, `Socket Process`; only the parent keeps `firefox`), and the exe is what stays honest. Choices worth keeping in mind: a **deny**-list rather than the suggested allow-list, because an allow-list silently loses every unusual-but-real client (`curl` loop, new harness, container bridge); a process whose fds we cannot read (another user's) still counts, so the filter cannot swallow a real client it cannot see; and the `/proc` walk runs only when a socket already matches a provider peer (~10 ms, and nothing on an idle desktop).
  **Still open:** attribution for *display* ("active: claude, codex" in the dashboard — the machinery now exists in `Sampler::exclusions`/`owners`), and a CDN hit from a **non**-browser process, which no deny-list can see; (b) and (c) remain the answers to that one.
- **D10.3 Peer table drops entries that DNS stops returning.** Rotating CDN answers mean a long-lived socket opened to an IP that has since aged out of DNS is no longer matched. Keep resolved IPs for a grace period (e.g. 2× the refresh interval) instead of replacing the table wholesale.
- **D10.4 `dump_sockets` allocates a 64 KiB buffer and opens two netlink sockets per tick.** Fine at 0.5 Hz; reuse them if the tick ever gets faster.
- **D10.5 Non-Linux is a silent stub.** `active` is always `[]` on macOS/Windows with no warning; `--doctor` should say so. A macOS source could use `proc_pidinfo`/`PROC_PIDLISTFDS`, Windows `GetExtendedTcpTable` — both give peers but not idle times, so the window would have to come from connection age.
- **D10.6 `own_socket_inodes` excludes only this process.** A second `llmedomed` (say `--once` from a script while the service runs) sees the service's polling sockets as activity for up to 15 s. Usage-endpoint traffic can't be told apart at L4, so the clean fix is for the service to record its own socket inodes in the state file and for other instances to subtract them.
- **D10.7 Tests touch the live kernel.** `dump_sockets_runs_unprivileged` and `own_sockets_are_excluded` do a real `sock_diag` dump. They pass on any normal Linux user session but fail in a sandbox that blocks `AF_NETLINK` (some CI containers, seccomp). Gate on an env var or `#[ignore]` with a message, and add an offline test that feeds a canned netlink reply through the decode path. The owner-filter tests added later (`socket_inode_only_accepts_socket_fds`, both `excluded_owners_*`) need `/proc` but **not** netlink, so they survive the sandboxes that break those two; `excluded_owners_attributes_the_matching_process` reads its own live socket inode, so it must keep that socket alive — an inode plucked from `own_socket_inodes()` raced with other tests' sockets and failed intermittently.

---

## 5. Findings — operability

### O1. `--watch` under systemd spams the journal

Each cycle prints `ESC[2J ESC[H` plus the full multi-line render to stdout, regardless of whether stdout is a TTY. With `--install`, that is a screen-clear and ~10 lines into `journalctl` every 30 s, forever (and with ANSI, per C3). Add a daemon mode (`--daemon`/`--quiet`: write the state file, log only transitions) and gate the screen-clear on `IsTerminal`.

### O2. `--install` unit details

- `After=network-online.target` is a *system* target; the user manager has no such unit and will warn. Drop it or use `After=default.target`.
- Pinning `DBUS_SESSION_BUS_ADDRESS` is unnecessary in a user unit (systemd --user sets it) and the daemon doesn't use D-Bus in `--watch`.
- `ExecStart={bin}` is unquoted; a path with spaces breaks the unit.
- The unit runs the *canonicalized* path to `target/debug/llmedomed` if that's what you ran; a `cargo clean` kills the service. Worth a printed warning when the path is under `target/`.

### O3. `--json` is the odd one out

It fetches with the startup-resolved list, omits failed providers entirely (others produce degraded entries), does not write the state file, and bypasses the auth gate. Route it through the same cycle and emit the `StateFile` JSON instead of `Vec<MeterReading>` so scripts consume one schema.

### O4. `--doctor` ignores the user's config

`probe()` uses `*Cfg::default()`, so a custom `base_url`, an explicit `token`, or `budget_usd` in `config.toml` is not what gets diagnosed. Pass the loaded config's per-provider cfg when present, defaults otherwise.

### O5. `--tray` on a non-tray build falls through to a one-shot console print

The warning is printed, then `cli.watch` is false so the program prints once and exits. Either `bail!` or imply `--watch`.

### O6. Two id schemes

Provider ids are `openai`/`deepseek`/`openrouter`; config kinds are `open_ai`/`deep_seek`/`open_router` (serde `snake_case` on the enum). The `statefile.rs` docs/tests now use the runtime ids; the config/runtime split remains and is called out in the README. Pick one (I'd rename the enum variants with `#[serde(rename = "openai")]`) so the state file, config and `--doctor` agree.

### O7. Dependency hygiene

- ~~`Cargo.lock` is gitignored but the workspace ships a binary. Commit it.~~
  Done — `Cargo.lock` is tracked and CI builds `--locked`.
- `tokio`, `zbus`, `ksni`, `futures-*` are in the lock via `tray-icon` and `reqwest`; fine — the README now says "no async runtime of our own", which is accurate.
- The netlink crates are declared under `[target.'cfg(target_os = "linux")'.dependencies]` with a stub module elsewhere. Correct, but the stub has never been compiled; add a `cargo check --target aarch64-apple-darwin` once there is CI.
- ~~`repository = "https://example.invalid/llmedometer"` and the UA `+https://github.com/llmedomed` are placeholders.~~ Done — both point at `github.com/clothespin/llmedometer`.

---

## 6. Findings — tests

Coverage is real where it exists, but it clusters around the easy parts. Gaps, in priority order:

| Gap | Why it matters |
|---|---|
| **`anthropic::parse_usage` has zero tests** | The flagship provider's parser (limits[] path, fallback path, `is_active` → binding, severity → status, `spend` notes) is untested. C1 lives here. |
| **`live_cycle` / `push_live` / `fetch_into` untested** | The keep-last-good, prune-on-auth, remove-unseen, and backoff logic is the most stateful code in the repo and has no test. A stub `Provider` returning scripted `Ok/RateLimited/Auth` sequences would cover C7 and D4 directly. |
| `worst()` never tested with two non-`Unknown` inputs | Would have caught C1. |
| `render_gauge` test asserts only `colored > 100` | Would not catch C6. Assert filled-pixel fraction ≈ input fraction. |
| `console::render` (the full view), `human_reset`, `bar()` untested | Only `render_mini` is covered. |
| `registry` tests mutate process env (`HOME`, `OPENROUTER_API_KEY`) | Tests run in parallel threads; `real_cfg_without_credential_resolves_to_none` and `resolve_key_missing_errors` race with each other and with any test that reads a credential file. Inject paths/env through `Cfg` instead of globals (and note `std::env::set_var` becomes `unsafe` in edition 2024). |
| No test for the OpenRouter `/credits` fallback shape | Would have caught C2. Fixture from the docs. |
| No end-to-end test of the state-file schema | The dashboard JS and any status-bar reader depend on it; a golden JSON test pins it (`active`/`active_window_secs` are now part of that contract). |
| `core::active` has 18 offline tests; `activity.rs` has 9, five of them needing `/proc` or a live kernel | See D10.7. |

Consider `httpmock`/`wiremock` for provider tests: fixtures for 200/401/429/5xx per provider, run offline.

---

## 7. Findings — documentation

The README was rewritten against the code at `67501c5` (flags, config schema, state-file schema, provider surfaces, activity signal, architecture, tray). Remaining gaps:

- No `docs/PROVIDERS.md` yet: per-provider response fixtures, the exact fields relied on, and a "verified on" date. The README table is a summary; the fixtures in the provider tests are the real record and should be pointed at.
- The README notes C3 and C7 as known behaviour. Remove those notes when the bugs are fixed.
- `Cargo.toml` `repository` and the User-Agent URL are still placeholders (O7).
- The README's "Adding a provider" list is honest about the ~9 touch points; it should shrink to one when D1 lands.
- `--doctor` does not explain the non-Linux stub (D10.5).

---

## 8. Smaller items

- `truncate()` duplicated in 4 files, `worst()` in 2, `human_reset()` in 2 (console, doctor), `status_label` in 2, the `degraded()` reading builder in 2 (registry, main). Move to core.
- `main.rs` builds the `Sampler` twice (once for `--doctor`, once for the live path) with the same expression; a `Sampler::from(&cfg, &cli)` would do.
- `write_state` takes `(store, active, window_ms, path)` — positional args growing with each field. Build the `StateFile` in the caller or pass a struct.
- `AuthGate` fingerprints with `DefaultHasher` — fine, but `format!("{t}\u{1f}{a}")` for OpenAI could just hash a tuple.
- `Status::from_severity` maps unknown strings to `Active`; `Unknown` would be more honest and matches the README's rule.
- `DeepSeek` 402 path builds a reading with no `balance` and `RateLimited`; the console then prints "(no usage windows reported)" in dim, not the red no-data line, because `status != Unknown`. Consider a zero balance.
- `OpenAiProvider` labels are "primary window"/"secondary window"; the payload carries `limit_window_seconds` (18000 / 604800) from which you can derive "5-hour"/"7-day" labels like Anthropic's.
- `serve.rs`: tiny_http single-threaded loop — a client that opens and stalls blocks the dashboard. `Server::http` + `recv_timeout` or a tiny thread pool is enough.
- `web/index.html`: `esc()` is defined but unused (you correctly use `textContent`). Reset time shows clock time only; a countdown that ticks between polls (you already store `data-reset-at`) would match the console.
- `install.rs` tests call `run("", true)` etc. — these hit `current_exe()` and, for the non-rejected path, would execute `systemctl`. They pass only because validation fails first; make the validator a separate pure fn and test that.
- Run `cargo fmt` and `cargo clippy --fix` once; both are clean deltas.

---

## 9. Suggested order of work

1. **Fix C1–C5** (status `worst`, OpenRouter balance, `--no-color`, config-vs-CLI precedence, `--serve` gating). Each is < 20 lines and each has a user-visible wrong answer.
2. **Add the missing tests** for `anthropic::parse_usage`, the live cycle with a scripted stub provider, and an OpenRouter `/credits` fixture — before refactoring, so the refactor is safe.
3. **Collapse the registry** (D1/D2) into a per-provider descriptor; this also lets `--doctor` respect config (O4) for free.
4. **Daemon mode + per-provider backoff + stale age** (O1, D4, D7) — these are what make the systemd install pleasant to live with.
5. ~~Rewrite the README; replace the Hermes activity source (D6).~~ Done.
6. **Harden the activity source** (D10.1 DNS off the watch thread, D10.3 grace period, D10.7 test gating) — small changes that remove the ways the new code can misbehave in practice.
7. Then decide whether `Capabilities`/`Unit`/`Counts` get used or removed (D5), whether the tray grows beyond one Anthropic icon (D8), and whether to surface *which* process is active, not just whether any non-browser one is (D10.2 — the deny-list half is done).

Nothing here argues against the architecture. It argues for finishing the contract the architecture promises.
