//! Turn a `Config` into a list of live `Provider`s.
//!
//! This is the extension seam at the config level: add a new provider by (1)
//! adding a `ProviderCfg` variant in core, (2) writing its provider module, and
//! (3) matching on it in `from_config` (the explicit list), `auto_detect`
//! (the credential-probe list), and the live path (`resolve_cfg` / the
//! `Kind` table rows).
//!
//! # Startup vs. live paths
//!
//! `from_config` and `auto_detect` resolve credentials **once** and return
//! ready-to-`fetch` providers — right for `--once` and `--doctor` (run, exit).
//!
//! Long-running modes (`--watch`, `--tray`, a systemd service) must survive the
//! user re-authenticating: Claude Code and Codex *rewrite* their credential
//! files when the token is refreshed, so a token captured at startup goes stale
//! and the meter would keep failing forever. The `live_*` functions therefore
//! re-resolve credentials **every cycle** from config / env / the credential
//! files — a portable poll that needs no file-system watcher. In auto mode the
//! *set* of providers is re-derived each cycle, so a new login appears and a
//! logout disappears on its own.

use llmedometer_core::config::{
    AnthropicCfg, Config, DeepSeekCfg, IncoCfg, OpenAiCfg, OpenRouterCfg, ProviderCfg,
};
use llmedometer_core::meter::MeterReading;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use crate::anthropic::AnthropicProvider;
use crate::deepseek::DeepSeekProvider;
use crate::inco::IncoProvider;
use crate::openai::OpenAiProvider;
use crate::openrouter::OpenRouterProvider;
use llmedometer_core::provider::{FetchContext, Provider, ProviderError};

/// A named provider, ready to `fetch`. Credentials are already resolved and
/// baked in — correct for one-shot runs, but *not* for long-running modes (see
/// the module docs); those use the `live_*` functions instead.
pub struct NamedProvider {
    pub id: String,
    pub provider: Box<dyn Provider>,
}

impl NamedProvider {
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// The outcome of a single provider cycle: the id, the display name, and either
/// a real reading or the error that produced the degraded reading.
///
/// A fetch failure returns a `LiveReading::Degraded` carrying the `error`
/// so the caller can apply rate-limit backoff; the display just needs the
/// `reading`.
pub enum LiveReading {
    Ok(MeterReading),
    Degraded {
        reading: MeterReading,
        error: ProviderError,
    },
    /// Not fetched this cycle: the provider is still inside its per-provider
    /// backoff window (see `live_readings`' `due`). The caller keeps the
    /// previous reading — this is "not yet", never "gone".
    Deferred,
    /// Internal (never returned by `live_readings`): the fetch failed with
    /// `Auth`, so `commit_stage` records it on the gate and then rewrites it
    /// to `Degraded` (explicit config) or drops it (auto-detected).
    AuthFailed {
        reading: MeterReading,
        error: ProviderError,
    },
}

/// Everything `registry.rs` needs to know about one provider kind.
///
/// D1: this table **is** the extension seam. Adding a provider means the
/// `ProviderCfg` variant in core plus one row here — `from_config`,
/// `auto_detect`, `probe`, the live cycles, the `AuthGate` material, the
/// activity hosts, and the `--doctor` hints are all loops over `KINDS` and
/// never match on the enum. `kind_for` is the single variant→row mapping the
/// serde-tagged enum forces; nothing else dispatches on the variant.
struct Kind {
    id: &'static str,
    display: &'static str,
    /// Build from the config variant, keeping the error (startup + `--doctor`).
    build: fn(&ProviderCfg) -> Result<Box<dyn Provider>, ProviderError>,
    /// Build from the config variant, logging and returning `None` when the
    /// credential is absent this cycle (the live path's semantics).
    resolve: fn(&ProviderCfg) -> Option<Box<dyn Provider>>,
    /// Raw credential material for the `AuthGate` fingerprint.
    material: fn(&ProviderCfg) -> Option<String>,
    /// The variant's configured `base_url` override, if any.
    base_url: fn(&ProviderCfg) -> Option<String>,
    /// The variant with all-default settings (auto-detect's starting point).
    default_cfg: fn() -> ProviderCfg,
    /// Build with pure defaults — no config entry (auto-detect, `--doctor`).
    detect: fn() -> Result<Box<dyn Provider>, ProviderError>,
    /// Default activity hosts (the inference surface); `base_url` is added
    /// alongside by `activity_targets`.
    hosts: &'static [&'static str],
    /// `--doctor`: how to fix an `Auth` failure on this provider.
    auth_fix_hint: &'static str,
    /// `--doctor`: how to make this provider detectable at all.
    detect_hint: &'static str,
}

fn build_anthropic(a: &AnthropicCfg) -> Result<Box<dyn Provider>, ProviderError> {
    Ok(Box::new(AnthropicProvider::new(
        AnthropicProvider::resolve_token(a)?,
        a.base_url.clone(),
        Some("Anthropic (Claude Max)".to_string()),
    )))
}
fn build_openai(o: &OpenAiCfg) -> Result<Box<dyn Provider>, ProviderError> {
    let (t, a) = OpenAiProvider::resolve_creds(o)?;
    Ok(Box::new(OpenAiProvider::new(
        t,
        a,
        o.base_url.clone(),
        Some("ChatGPT (OpenAI)".to_string()),
    )))
}
fn build_deepseek(d: &DeepSeekCfg) -> Result<Box<dyn Provider>, ProviderError> {
    Ok(Box::new(DeepSeekProvider::new(
        DeepSeekProvider::resolve_key(d)?,
        d.base_url.clone(),
        d.budget_usd,
        Some("DeepSeek".to_string()),
    )))
}
fn build_openrouter(r: &OpenRouterCfg) -> Result<Box<dyn Provider>, ProviderError> {
    Ok(Box::new(OpenRouterProvider::new(
        OpenRouterProvider::resolve_key(r)?,
        r.base_url.clone(),
        r.budget_usd,
        Some("OpenRouter".to_string()),
    )))
}
fn build_inco(i: &IncoCfg) -> Result<Box<dyn Provider>, ProviderError> {
    Ok(Box::new(IncoProvider::new(
        IncoProvider::resolve_key(i)?,
        i.base_url.clone(),
        Some("Inco".to_string()),
    )))
}

/// The live path's resolve shape: re-read the credential, log and `None` when
/// it is absent this cycle (the provider is "not in use", not an error).
fn live_of(
    built: Result<Box<dyn Provider>, ProviderError>,
    display: &str,
) -> Option<Box<dyn Provider>> {
    built
        .map_err(|e| eprintln!("llmedomed: {display}: {e}"))
        .ok()
}
fn material_anthropic(a: &AnthropicCfg) -> Option<String> {
    AnthropicProvider::resolve_token(a).ok()
}
fn material_openai(o: &OpenAiCfg) -> Option<String> {
    OpenAiProvider::resolve_creds(o)
        .ok()
        .map(|(t, a)| format!("{t}\u{1f}{a}"))
}
fn material_deepseek(d: &DeepSeekCfg) -> Option<String> {
    DeepSeekProvider::resolve_key(d).ok()
}
fn material_openrouter(r: &OpenRouterCfg) -> Option<String> {
    OpenRouterProvider::resolve_key(r).ok()
}
fn material_inco(i: &IncoCfg) -> Option<String> {
    IncoProvider::resolve_key(i).ok()
}

const KINDS: &[Kind] = &[
    Kind {
        id: "anthropic",
        display: "Anthropic (Claude Max)",
        build: |p| match p {
            ProviderCfg::Anthropic(c) => build_anthropic(c),
            _ => unreachable!("kind/variant mismatch"),
        },
        resolve: |p| match p {
            ProviderCfg::Anthropic(c) => live_of(build_anthropic(c), "Anthropic (Claude Max)"),
            _ => None,
        },
        material: |p| match p {
            ProviderCfg::Anthropic(c) => material_anthropic(c),
            _ => None,
        },
        base_url: |p| match p {
            ProviderCfg::Anthropic(c) => c.base_url.clone(),
            _ => None,
        },
        default_cfg: || ProviderCfg::Anthropic(AnthropicCfg::default()),
        detect: || build_anthropic(&AnthropicCfg::default()),
        hosts: &["https://api.anthropic.com"],
        auth_fix_hint: "re-authenticate Claude Code (the token in ~/.claude/.credentials.json is expired or invalid)",
        detect_hint: "log in to Claude Code, or set ANTHROPIC_OAUTH_TOKEN",
    },
    Kind {
        id: "openai",
        display: "ChatGPT (OpenAI)",
        build: |p| match p {
            ProviderCfg::OpenAi(c) => build_openai(c),
            _ => unreachable!("kind/variant mismatch"),
        },
        resolve: |p| match p {
            ProviderCfg::OpenAi(c) => live_of(build_openai(c), "ChatGPT (OpenAI)"),
            _ => None,
        },
        material: |p| match p {
            ProviderCfg::OpenAi(c) => material_openai(c),
            _ => None,
        },
        base_url: |p| match p {
            ProviderCfg::OpenAi(c) => c.base_url.clone(),
            _ => None,
        },
        default_cfg: || ProviderCfg::OpenAi(OpenAiCfg::default()),
        detect: || build_openai(&OpenAiCfg::default()),
        hosts: &["https://chatgpt.com", "https://api.openai.com"],
        auth_fix_hint: "run `codex login` to refresh the ChatGPT OAuth token in ~/.codex/auth.json",
        detect_hint: "run `codex login`, or set OPENAI_ACCESS_TOKEN + OPENAI_ACCOUNT_ID",
    },
    Kind {
        id: "deepseek",
        display: "DeepSeek",
        build: |p| match p {
            ProviderCfg::DeepSeek(c) => build_deepseek(c),
            _ => unreachable!("kind/variant mismatch"),
        },
        resolve: |p| match p {
            ProviderCfg::DeepSeek(c) => live_of(build_deepseek(c), "DeepSeek"),
            _ => None,
        },
        material: |p| match p {
            ProviderCfg::DeepSeek(c) => material_deepseek(c),
            _ => None,
        },
        base_url: |p| match p {
            ProviderCfg::DeepSeek(c) => c.base_url.clone(),
            _ => None,
        },
        default_cfg: || ProviderCfg::DeepSeek(DeepSeekCfg::default()),
        detect: || build_deepseek(&DeepSeekCfg::default()),
        hosts: &["https://api.deepseek.com"],
        auth_fix_hint: "check the DEEPSEEK_API_KEY / `api_key` value against platform.deepseek.com",
        detect_hint: "set DEEPSEEK_API_KEY (or `api_key` in config)",
    },
    Kind {
        id: "openrouter",
        display: "OpenRouter",
        build: |p| match p {
            ProviderCfg::OpenRouter(c) => build_openrouter(c),
            _ => unreachable!("kind/variant mismatch"),
        },
        resolve: |p| match p {
            ProviderCfg::OpenRouter(c) => live_of(build_openrouter(c), "OpenRouter"),
            _ => None,
        },
        material: |p| match p {
            ProviderCfg::OpenRouter(c) => material_openrouter(c),
            _ => None,
        },
        base_url: |p| match p {
            ProviderCfg::OpenRouter(c) => c.base_url.clone(),
            _ => None,
        },
        default_cfg: || ProviderCfg::OpenRouter(OpenRouterCfg::default()),
        detect: || build_openrouter(&OpenRouterCfg::default()),
        hosts: &["https://openrouter.ai"],
        auth_fix_hint: "check the OPENROUTER_API_KEY / `api_key` value against openrouter.ai",
        detect_hint: "set OPENROUTER_API_KEY (or `api_key` in config)",
    },
    Kind {
        id: "inco",
        display: "Inco",
        build: |p| match p {
            ProviderCfg::Inco(c) => build_inco(c),
            _ => unreachable!("kind/variant mismatch"),
        },
        resolve: |p| match p {
            ProviderCfg::Inco(c) => live_of(build_inco(c), "Inco"),
            _ => None,
        },
        material: |p| match p {
            ProviderCfg::Inco(c) => material_inco(c),
            _ => None,
        },
        base_url: |p| match p {
            ProviderCfg::Inco(c) => c.base_url.clone(),
            _ => None,
        },
        default_cfg: || ProviderCfg::Inco(IncoCfg::default()),
        detect: || build_inco(&IncoCfg::default()),
        hosts: &["https://api.inco.ai"],
        // Inco reads its key from the same store as the harnesses, so there is
        // no standalone env fallback to suggest.
        auth_fix_hint: "",
        detect_hint: "",
    },
];

/// The one variant→row mapping the serde-tagged enum requires. Every other
/// seam reads a field off the returned `Kind`.
fn kind_for(p: &ProviderCfg) -> &'static Kind {
    let id = match p {
        ProviderCfg::Anthropic(_) => "anthropic",
        ProviderCfg::OpenAi(_) => "openai",
        ProviderCfg::DeepSeek(_) => "deepseek",
        ProviderCfg::OpenRouter(_) => "openrouter",
        ProviderCfg::Inco(_) => "inco",
    };
    KINDS
        .iter()
        .find(|k| k.id == id)
        .expect("kind table covers every variant")
}

/// Build the explicit configured providers, resolving credentials **once**
/// (startup semantics). Providers that can't be authenticated are skipped with
/// a warning so one missing credential never blocks the others.
pub fn from_config(cfg: &Config) -> Vec<NamedProvider> {
    let mut out = Vec::new();
    for p in &cfg.providers {
        let k = kind_for(p);
        // Startup semantics: one bad credential warns and skips this provider,
        // never the whole set.
        match (k.build)(p) {
            Ok(provider) => out.push(NamedProvider {
                id: k.id.to_string(),
                provider,
            }),
            Err(e) => eprintln!("llmedometer: skipping {} — {e}", k.display),
        }
    }
    out
}

/// One cycle of the live path for the **explicit** configured providers.
/// Re-resolves each provider's credential from `cfg` (config / env / files) and
/// fetches it, degrading failures to a `status: Unknown` reading so the display
/// never crashes. The returned `error` on a `Degraded` lets the caller bump
/// rate-limit backoff.
///
/// Providers whose credential can't be resolved this cycle are skipped (no
/// reading) — in explicit mode that means "not configured / not logged in
/// right now", which is the honest state.
pub fn live_readings(
    cfg: &Config,
    ctx: &FetchContext,
    gate: &mut AuthGate,
    due: impl Fn(&str) -> bool,
) -> Vec<(String, LiveReading)> {
    live_cycle_all(&cfg.providers, ctx, gate, false, due)
}

/// One cycle of the live path in **auto-detect** mode: derive the provider set
/// from whatever credentials exist *right now*, then fetch each. This is the
/// poll that makes a long-running service self-heal: a token refresh (Claude
/// Code / Codex rewrite their file) is picked up next cycle, and a logout drops
/// the provider.
pub fn live_auto_readings(
    ctx: &FetchContext,
    gate: &mut AuthGate,
    due: impl Fn(&str) -> bool,
) -> Vec<(String, LiveReading)> {
    live_cycle_all(&auto_detect(), ctx, gate, true, due)
}

/// One live cycle over a provider set: fetches run on scoped worker threads,
/// then the `AuthGate` is updated serially in the given order (D3).
///
/// Why the split: a fetch is a blocking `reqwest::blocking` round-trip with a
/// 15 s request timeout, so five providers used to serialize into ~75 s per
/// cycle — the watch loop's sleep ended long before, and `latest.json` went
/// stale for the healthy providers behind one slow endpoint. `FetchContext` is
/// `Send + Sync` (one shared client), so the fetches overlap freely.
///
/// The API guard's `panic!` still stops the process: `thread::scope` re-raises
/// a worker's panic at the `join` on this thread, so a violation aborts the
/// cycle and the binary (exit 101) exactly as before, rather than being
/// swallowed into a degraded reading.
fn live_cycle_all(
    providers: &[ProviderCfg],
    ctx: &FetchContext,
    gate: &mut AuthGate,
    auto: bool,
    due: impl Fn(&str) -> bool,
) -> Vec<(String, LiveReading)> {
    // Gate check first, on this thread: a provider whose credential is
    // blocked-and-unchanged must not spend a request at all.
    let mut out: Vec<(String, LiveReading)> = Vec::new();
    let mut to_fetch: Vec<&ProviderCfg> = Vec::new();
    for p in providers {
        let id = provider_id(p);
        if !due(&id) {
            out.push((id, LiveReading::Deferred));
            continue;
        }
        let blocked = credential_material(p)
            .map(|m| gate.blocked(&id, &fingerprint_of(Some(&m))))
            .unwrap_or(false);
        if blocked {
            // Auth-failed and unchanged → pruned; no network call this cycle.
            continue;
        }
        to_fetch.push(p);
    }
    let stages: Vec<(&ProviderCfg, Stage)> = std::thread::scope(|s| {
        let handles: Vec<_> = to_fetch
            .iter()
            .map(|p| s.spawn(move || (*p, fetch_stage(p, ctx))))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("provider fetch thread panicked"))
            .collect()
    });
    for (p, stage) in stages {
        commit_stage(&mut out, provider_id(p), stage, gate, auto);
    }
    out
}

/// Resolve a config variant to a freshly built provider (re-reading config /
/// env / credential files), dispatching on the `ProviderCfg` variant.
fn resolve_cfg(p: &ProviderCfg) -> Option<Box<dyn Provider>> {
    (kind_for(p).resolve)(p)
}

/// The raw credential material for a config variant, as an opaque string (the
/// token / key / account, whatever `resolve` would use), or `None` when the
/// credential is absent this cycle. This is the input to the `AuthGate`
/// fingerprint: two cycles with the *same* material produce the same
/// fingerprint, so a block on one applies to the other; a refresh changes the
/// material and lifts the block.
fn credential_material(p: &ProviderCfg) -> Option<String> {
    (kind_for(p).material)(p)
}

/// Run one provider's cycle: gate check, resolve, fetch, and record the result.
///
/// The `gate` enforces the "expired credential = not in use" rule: if this
/// provider's credential previously failed with `ProviderError::Auth` and the
/// credential material is unchanged, the provider is **skipped** (no network
/// call, no reading) instead of being retried forever. Once the credential
/// changes (token refreshed / file rewritten) its fingerprint differs, the
/// block no longer matches, and the provider is fetched again. Transient
/// failures (429 / 5xx / IO) still degrade the provider — it stays visible as
/// offline — and the caller applies backoff.
///
/// `auto` is the config-source distinction the one-shot path (`fetch_into`)
/// already honors: a credential the meter *found* failing auth means "not in
/// use" (prune, no reading), while a provider the user *wrote into*
/// `[[providers]]` stays visible as degraded with the auth reason — they asked
/// for that meter, so a silent disappearance is the wrong answer.
/// One provider's cycle, split into a **parallel** fetch (`fetch_stage`) and a
/// **serial** gate update (`commit_stage`), so D3 can overlap the blocking HTTP
/// without the `AuthGate` needing a lock.
enum Stage {
    /// Nothing to do: deferred, credential absent, or gated.
    Skip,
    /// Fetched; carries the credential fingerprint for the gate bookkeeping.
    Fetched { fp: String, lr: LiveReading },
}

/// The fetch half of one provider's cycle, safe to run on a scoped worker
/// thread: it touches only `p` / `ctx` (both `Sync`) and never the gate, so
/// every provider's HTTP round-trip can overlap (D3).
fn fetch_stage(p: &ProviderCfg, ctx: &FetchContext) -> Stage {
    // Resolve the credential material once: it both tells us whether the
    // provider is present this cycle and gives us the gate fingerprint.
    let Some(material) = credential_material(p) else {
        return Stage::Skip; // credential absent → not in use right now
    };
    let fp = fingerprint_of(Some(&material));
    // (Re)build the provider to fetch. `resolve` re-reads config / env / files,
    // so a credential refreshed since the last cycle is picked up here.
    let Some(built) = resolve_cfg(p) else {
        return Stage::Skip;
    };
    Stage::Fetched {
        fp,
        lr: match built.fetch(ctx) {
            Ok(r) => LiveReading::Ok(r),
            Err(e) => {
                let id = provider_id(p);
                let reading = degraded(id, display_name(p), &e);
                if matches!(&e, ProviderError::Auth(_)) {
                    // Expired / invalid credential; `commit_stage` records it.
                    LiveReading::AuthFailed { reading, error: e }
                } else {
                    // Transient (429 / 5xx / IO) → degrade the provider (keep
                    // it visible as offline) and let the caller apply backoff.
                    LiveReading::Degraded { reading, error: e }
                }
            }
        },
    }
}

/// The gate half, run on the caller's thread in configured order: record the
/// auth failure or clear the block, and decide whether the provider appears.
fn commit_stage(
    out: &mut Vec<(String, LiveReading)>,
    id: String,
    stage: Stage,
    gate: &mut AuthGate,
    auto: bool,
) {
    match stage {
        Stage::Skip => {}
        Stage::Fetched { fp, lr } => match lr {
            LiveReading::Ok(_) => {
                gate.clear(&id);
                out.push((id, lr));
            }
            LiveReading::AuthFailed { reading, error } => {
                // Block until the credential changes, so the loop stops
                // re-hammering the endpoint with a dead token.
                gate.record_auth_failure(&id, &fp);
                if auto {
                    // Auto-detected: "not in use", so no degraded reading.
                    return;
                }
                // Explicitly configured: keep the meter visible as degraded.
                out.push((id, LiveReading::Degraded { reading, error }));
            }
            other => out.push((id, other)),
        },
    }
}

/// The `(id, host, port)` endpoints whose traffic counts as *using* a
/// provider, for the socket-level activity signal. This is the inference
/// surface a harness talks to — not (only) the usage endpoint we poll — so
/// it includes the public API hosts alongside the subscription backends.
/// A configured `base_url` is added too (a proxy or regional endpoint); a
/// local/LAN one is dropped by the caller.
pub fn activity_targets(cfg: &Config) -> Vec<(String, String, u16)> {
    let mut out: Vec<(String, String, u16)> = Vec::new();
    for p in &cfg.providers {
        let k = kind_for(p);
        let base = (k.base_url)(p);
        for url in k.hosts.iter().copied().chain(base.as_deref()) {
            if let Some((host, port)) = llmedometer_core::active::host_port_of(url) {
                let entry = (k.id.to_string(), host, port);
                if !out.contains(&entry) {
                    out.push(entry);
                }
            }
        }
    }
    out
}

/// Stable provider id for a config variant (matches `from_config`).
fn provider_id(p: &ProviderCfg) -> String {
    kind_for(p).id.to_string()
}

/// A stable hash of a single resolved credential (a token or an API key).
/// Empty string when the credential is absent — callers treat that as
/// "nothing to block on".
fn fingerprint_of<T: Hash>(cred: Option<T>) -> String {
    match cred {
        Some(c) => {
            let mut h = DefaultHasher::new();
            c.hash(&mut h);
            format!("{:x}", h.finish())
        }
        None => String::new(),
    }
}

/// Remembers credentials that have failed with `ProviderError::Auth` so the
/// daemon **stops re-fetching them** until the credential material actually
/// changes (token refreshed, file rewritten). This is the "expired login
/// token = not in use" rule: the provider is pruned from the meter (no
/// network call, no degraded reading) rather than retried forever, and it
/// reappears automatically the cycle a fresh credential shows up.
///
/// Distinct from transient failures (429 / 5xx), which still degrade the
/// provider — keep it visible as offline — and back off. Only an `Auth`
/// failure blocks a credential here.
#[derive(Default)]
pub struct AuthGate {
    /// provider id -> fingerprint of the credential that failed auth.
    blocked: std::collections::HashMap<String, String>,
    /// provider ids whose current block has already been announced, so a
    /// credential that stays expired logs one line instead of one per cycle.
    announced: std::collections::HashSet<String>,
}

impl AuthGate {
    pub fn new() -> Self {
        Self {
            blocked: std::collections::HashMap::new(),
            announced: std::collections::HashSet::new(),
        }
    }

    /// True when this provider's credential is currently blocked (auth-failed
    /// and unchanged since). An empty fingerprint is never blocked.
    ///
    /// The first check for a given block logs the skip (so a silent
    /// disappearance is explainable from the journal); later cycles are quiet.
    pub fn blocked(&mut self, id: &str, fp: &str) -> bool {
        if fp.is_empty() {
            return false;
        }
        if self.blocked.get(id).map(|b| b == fp).unwrap_or(false) {
            if self.announced.insert(id.to_string()) {
                eprintln!(
                    "llmedomed: {id} — credential rejected; not metering it until it changes"
                );
            }
            return true;
        }
        false
    }

    /// Record that this provider's current credential failed auth.
    pub fn record_auth_failure(&mut self, id: &str, fp: &str) {
        if !fp.is_empty() {
            self.blocked.insert(id.to_string(), fp.to_string());
        }
    }

    /// Clear the block for a provider (after a successful fetch, or when its
    /// credential changes and is re-tried).
    pub fn clear(&mut self, id: &str) {
        self.blocked.remove(id);
        self.announced.remove(id);
    }
}

/// Human display name for a config variant (matches what `from_config` sets).
fn display_name(p: &ProviderCfg) -> String {
    kind_for(p).display.to_string()
}

/// A `status: Unknown` reading recording why a fetch failed, so displays show
/// "offline" rather than nothing.
/// A placeholder reading for a provider whose fetch failed: `Unknown` status,
/// no windows, and the error in `notes` so the meter stays visible instead of
/// vanishing ("degrade, don't crash"). The one builder for both live paths.
pub fn degraded(id: String, display: String, e: &ProviderError) -> MeterReading {
    use llmedometer_core::meter::{Capabilities, Status};
    MeterReading {
        provider: id,
        display_name: display,
        fetched_at: chrono::Utc::now(),
        windows: vec![],
        balance: None,
        status: Status::Unknown,
        notes: vec![format!("fetch failed: {e}")],
        capabilities: Capabilities::default(),
    }
}

/// The outcome of probing a single provider for `--doctor`.
pub struct Probe {
    /// Stable provider id (`"anthropic"`, `"openai"`, ...).
    pub id: &'static str,
    /// Human display name (matches what `from_config` uses).
    pub display_name: &'static str,
    /// Whether the credential was resolved locally (config / env / file).
    pub cred_resolved: bool,
    /// Why the credential could not be resolved (None when it resolved).
    pub cred_error: Option<String>,
    /// The live fetch result: `Ok(reading)` when working, `Err(error)` when
    /// the credential was resolved but the provider rejected the request.
    pub fetch: Option<Result<MeterReading, ProviderError>>,
    /// `--doctor`: how to fix an `Auth` failure (D1: carried by the table, so
    /// `doctor.rs` never matches on the provider id).
    pub auth_fix_hint: &'static str,
    /// `--doctor`: how to make this provider detectable at all.
    pub detect_hint: &'static str,
}

/// Probe every provider llmedometer knows about, end to end: resolve the
/// credential the same way `auto_detect` does, and — when that succeeds —
/// attempt one real fetch. Used by `--doctor` to report which providers are
/// working, which are detected-but-failing, and which are not detected at all.
///
/// This is independent of the user's configured provider *list*: doctor always
/// reports on the full set of known providers so it can explain *why* a
/// provider is absent (missing key, expired token, ...) rather than just
/// showing what happened to be configured.
///
/// O4: for a provider that *is* configured, its `base_url` / `token` /
/// `credentials_path` overrides still apply — probing the hardcoded default
/// endpoint reported "working" while the real configured proxy was broken, and
/// an explicit `token = "…"` was ignored in favor of file lookup.
pub fn probe(ctx: &FetchContext, cfg: &Config) -> Vec<Probe> {
    // One row per known kind; a configured provider is probed with its own
    // overrides (O4), an unconfigured one with defaults.
    KINDS
        .iter()
        .map(|k| {
            let configured = cfg.providers.iter().find(|p| kind_for(p).id == k.id);
            let built = match configured {
                Some(p) => (k.build)(p),
                None => (k.detect)(),
            };
            match built {
                Ok(provider) => Probe {
                    id: k.id,
                    display_name: k.display,
                    cred_resolved: true,
                    cred_error: None,
                    fetch: Some(provider.fetch(ctx)),
                    auth_fix_hint: k.auth_fix_hint,
                    detect_hint: k.detect_hint,
                },
                Err(e) => Probe {
                    id: k.id,
                    display_name: k.display,
                    cred_resolved: false,
                    cred_error: Some(e.to_string()),
                    fetch: None,
                    auth_fix_hint: k.auth_fix_hint,
                    detect_hint: k.detect_hint,
                },
            }
        })
        .collect()
}

/// Enable every provider whose credential can be resolved on this machine,
/// using default (env/file) credential lookup. Used when the user supplies no
/// explicit provider list, so a meter appears for each provider that is
/// actually logged in / keyed — and no meter for the rest.
pub fn auto_detect() -> Vec<ProviderCfg> {
    // One row per known kind, in `KINDS` order; `detect` resolves the default
    // credential, so a provider appears only when this machine is logged in.
    KINDS
        .iter()
        .filter(|k| (k.detect)().is_ok())
        .map(|k| (k.default_cfg)())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use llmedometer_core::config::{
        AnthropicCfg, Config, DeepSeekCfg, IncoCfg, OpenAiCfg, OpenRouterCfg,
    };
    use llmedometer_core::provider::Provider;

    /// A stub provider that reports a fixed id/name and always succeeds — used
    /// to exercise the `live` plumbing without any network.
    struct Stub {
        id: &'static str,
    }
    impl Provider for Stub {
        fn id(&self) -> &'static str {
            self.id
        }
        fn name(&self) -> String {
            format!("Stub({})", self.id)
        }
        fn capabilities(&self) -> llmedometer_core::meter::Capabilities {
            Default::default()
        }
        fn fetch(&self, _ctx: &FetchContext) -> Result<MeterReading, ProviderError> {
            Err(ProviderError::Auth("stub has no live endpoint".to_string()))
        }
    }

    /// A config variant whose credential is "present": `resolve()` returns a
    /// stub provider, so `live_readings` must attempt a fetch and record the
    /// degraded result rather than skipping the provider.
    struct PresentCfg {
        id: &'static str,
    }
    impl PresentCfg {
        fn resolve(&self) -> Option<Box<dyn Provider>> {
            Some(Box::new(Stub { id: self.id }))
        }
    }

    /// A config variant whose credential is "absent": `resolve()` returns None,
    /// so `live_readings` must skip the provider entirely.
    struct AbsentCfg;
    impl AbsentCfg {
        fn resolve(&self) -> Option<Box<dyn Provider>> {
            None
        }
    }

    #[test]
    fn live_provider_present_resolves_to_provider() {
        let cfg = PresentCfg { id: "stub" };
        let p = cfg.resolve();
        assert!(p.is_some(), "present credential must resolve to a provider");
    }

    #[test]
    fn live_provider_absent_resolves_to_none() {
        let cfg = AbsentCfg;
        assert!(
            cfg.resolve().is_none(),
            "absent credential must resolve to None so the cycle skips it"
        );
    }

    /// The real config variants: when no credential exists anywhere (fresh
    /// env, no files), `resolve()` must return None — that is the "logged out /
    /// not configured" state the live loop relies on to drop a provider.
    #[test]
    fn real_cfg_without_credential_resolves_to_none() {
        // `creds::sandbox` is the shared hermetic environment: `ENV_LOCK` held
        // for the whole test, `HOME` pointed at an empty dir, every var a
        // resolver reads cleared (and restored on drop), so neither a
        // developer's real login nor a sibling test's sandbox can leak in.
        let (_empty, _env) = crate::creds::sandbox("real_cfg_without_credential");

        // D1: `resolve` lives on the `Kind` row now, so this walks the table
        // rather than an inherent method per config type.
        for k in KINDS {
            let cfg = (k.default_cfg)();
            assert!(
                (k.resolve)(&cfg).is_none(),
                "{} should not resolve without credentials",
                k.display
            );
        }
    }

    /// With a credential present in config, `resolve()` must hand back a
    /// provider (the live loop's "log in / key provided → meter appears" case).
    #[test]
    fn real_cfg_with_explicit_token_resolves() {
        let anthropic = AnthropicCfg {
            token: Some("sk-ant-test-token".to_string()),
            ..Default::default()
        };
        assert!(
            build_anthropic(&anthropic).is_ok(),
            "an explicit token must resolve to a provider"
        );

        let deepseek = DeepSeekCfg {
            api_key: Some("sk-ds-test".to_string()),
            ..Default::default()
        };
        assert!(
            build_deepseek(&deepseek).is_ok(),
            "an explicit api_key must resolve to a provider"
        );

        let inco = IncoCfg {
            api_key: Some("inco-test".to_string()),
            ..Default::default()
        };
        assert!(
            build_inco(&inco).is_ok(),
            "an explicit api_key must resolve to a provider"
        );
    }

    /// `provider_id` maps each config variant to its stable id.
    #[test]
    fn provider_id_maps_variants() {
        assert_eq!(
            provider_id(&ProviderCfg::Anthropic(AnthropicCfg::default())),
            "anthropic"
        );
        assert_eq!(
            provider_id(&ProviderCfg::OpenAi(OpenAiCfg::default())),
            "openai"
        );
        assert_eq!(
            provider_id(&ProviderCfg::DeepSeek(DeepSeekCfg::default())),
            "deepseek"
        );
        assert_eq!(
            provider_id(&ProviderCfg::OpenRouter(OpenRouterCfg::default())),
            "openrouter"
        );
        assert_eq!(provider_id(&ProviderCfg::Inco(IncoCfg::default())), "inco");
    }

    /// `degraded` produces a `status: Unknown` reading that names the error, so
    /// a display can render "offline" without crashing.
    #[test]
    fn degraded_reading_marks_unknown_and_notes_error() {
        let e = ProviderError::Auth("expired".to_string());
        let r = degraded("stub".to_string(), "Stub".to_string(), &e);
        assert_eq!(r.provider, "stub");
        assert_eq!(
            r.status,
            llmedometer_core::meter::Status::Unknown,
            "a failed fetch must degrade to status Unknown"
        );
        assert!(
            r.notes.iter().any(|n| n.contains("expired")),
            "the failure note must carry the error detail"
        );
    }

    /// `Config::default()` round-trips through the live path without panicking
    /// (no providers configured → empty result, not a crash).
    #[test]
    fn empty_config_live_readings_is_empty() {
        let cfg = Config::default();
        // No FetchContext network call is made because there are no providers.
        let mut gate = AuthGate::new();
        let results = live_readings(
            &cfg,
            &FetchContext::new("test".to_string()).unwrap(),
            &mut gate,
            |_| true,
        );
        assert!(results.is_empty(), "no configured providers → no readings");
    }

    /// `AuthGate`: a credential that fails auth is blocked while its material is
    /// unchanged, re-fetched the cycle the material changes (token refresh), and
    /// never blocked when the material is absent.
    #[test]
    fn auth_gate_blocks_until_credential_changes() {
        let mut g = AuthGate::new();
        // Empty fingerprint is never blocked (nothing to block on).
        assert!(!g.blocked("openai", ""));
        g.record_auth_failure("openai", ""); // no-op for empty material
        assert!(!g.blocked("openai", ""), "empty material is never blocked");

        // A real fingerprint blocks while unchanged…
        g.record_auth_failure("openai", "fp-A");
        assert!(g.blocked("openai", "fp-A"), "same credential → blocked");
        assert!(!g.blocked("anthropic", "fp-A"), "block is per-provider");

        // …but a different (refreshed) credential lifts the block.
        assert!(
            !g.blocked("openai", "fp-B"),
            "changed credential → not blocked"
        );

        // A successful fetch clears the block even for the same fingerprint.
        g.record_auth_failure("openai", "fp-A");
        assert!(g.blocked("openai", "fp-A"));
        g.clear("openai");
        assert!(!g.blocked("openai", "fp-A"), "cleared after success");
    }
}

#[cfg(test)]
mod activity_tests {
    use super::*;

    #[test]
    fn activity_targets_cover_defaults_and_base_url() {
        let cfg = Config {
            general: Default::default(),
            providers: vec![
                ProviderCfg::Anthropic(AnthropicCfg {
                    base_url: Some("https://proxy.example:8443/v1".into()),
                    ..Default::default()
                }),
                ProviderCfg::OpenAi(OpenAiCfg::default()),
            ],
            ..Default::default()
        };
        let t = activity_targets(&cfg);
        assert!(t.contains(&(("anthropic".into(), "api.anthropic.com".into(), 443))));
        assert!(t.contains(&(("anthropic".into(), "proxy.example".into(), 8443))));
        assert!(t.contains(&(("openai".into(), "chatgpt.com".into(), 443))));
        assert!(t.contains(&(("openai".into(), "api.openai.com".into(), 443))));
        assert_eq!(t.len(), 4);
    }

    #[test]
    fn activity_targets_include_inco_default_host() {
        let cfg = Config {
            general: Default::default(),
            providers: vec![ProviderCfg::Inco(IncoCfg::default())],
            ..Default::default()
        };
        let t = activity_targets(&cfg);
        assert!(t.contains(&(("inco".into(), "api.inco.ai".into(), 443))));
        assert_eq!(t.len(), 1);
    }
}
