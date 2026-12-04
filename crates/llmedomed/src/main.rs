//! llmedomed — the llmedometer binary.
//!
//! Loads config, resolves provider credentials, polls each provider's real
//! usage surface, and renders the snapshot through the enabled display modules
//! (console, and tray when built with `--features tray`).

use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Parser;
use llmedometer_core::config::{Config, ProviderCfg};
use llmedometer_core::provider::{FetchContext, ProviderError};
use llmedometer_core::store::MeterStore;
use llmedometer_providers::registry;

// The tray display is feature-gated: `mod tray` is only present when built with
// `--features tray`, so the default build has zero GUI dependency.
#[cfg(feature = "tray")]
mod tray;

#[cfg(target_os = "linux")]
mod activity;
/// Non-Linux stub: no socket-level activity source; `active` is always empty.
#[cfg(not(target_os = "linux"))]
mod activity {
    pub const DEFAULT_WINDOW_MS: u64 = 30_000;
    pub struct Sampler {
        pub window_ms: u64,
    }
    impl Sampler {
        pub fn new(_targets: Vec<(String, String, u16)>, window_ms: u64) -> Self {
            Self { window_ms }
        }
        pub fn with_excluded(
            _targets: Vec<(String, String, u16)>,
            window_ms: u64,
            _excluded: Vec<String>,
        ) -> Self {
            Self { window_ms }
        }
        pub fn active_ids(&mut self) -> std::collections::BTreeSet<String> {
            Default::default()
        }
        pub fn active_order(&mut self) -> Vec<String> {
            Vec::new()
        }
        pub fn exclusions(&self) -> &[llmedometer_core::active::ExcludedHit] {
            &[]
        }
        // O7: kept in sync with the Linux sampler's surface (`--doctor` calls
        // it) so a non-Linux `cargo check` fails when a method is added to one
        // side and forgotten on the other.
        pub fn peer_ips(&self) -> Vec<(String, std::net::IpAddr, u16)> {
            Vec::new()
        }
    }
}
mod doctor;
mod install;
mod serve;
// Waybar assets: pure embedded data (icon frames and the two drop-in snippets).
// No GUI dependency, so it is built in every configuration — `--install --waybar`
// must work in the default (non-tray) build, not only when `--features tray`.
mod assets;
// The waybar integration's read-side, in Rust (no Python interpreter): the
// status-bar JSON module, the activity-light blink poller, and the mako alert
// oneshot. All are pure readers of the shared state file and make no provider
// API calls of their own, so they need no config or credentials.
mod state_load;
mod waybar_alert;
mod waybar_bar;
mod waybar_rate;

/// How often the watch loop samples socket activity between provider fetches.
/// Cheap (one netlink dump), so it can be far faster than the fetch interval.
const ACTIVITY_TICK: Duration = Duration::from_secs(2);

/// The default watch refresh, used when neither `-i` nor a config file says.
const DEFAULT_REFRESH_SECS: u64 = 30;

#[derive(Parser, Debug)]
#[command(
    name = "llmedomed",
    version,
    about = "At-a-glance usage meter for subscription LLM providers"
)]
struct Cli {
    /// Path to a TOML config file. If omitted, uses built-in defaults
    /// (Anthropic, auto-detected from `~/.claude/.credentials.json`).
    #[arg(short, long)]
    config: Option<std::path::PathBuf>,

    /// Print once and exit (default).
    #[arg(short, long, conflicts_with = "watch")]
    once: bool,

    /// Watch mode: refresh in place every `refresh_secs`.
    #[arg(short, long)]
    watch: bool,

    /// Show the system-tray gauge instead of the console (requires the `tray`
    /// build feature; implies continuous watch so the gauge keeps updating).
    #[arg(long, conflicts_with = "json")]
    tray: bool,

    /// Disable ANSI color (auto-disabled when stdout is not a TTY).
    #[arg(long)]
    no_color: bool,

    /// Print the raw snapshot as JSON and exit (useful for scripting).
    #[arg(long)]
    json: bool,

    /// One-line display: a single at-a-glance row per provider, updated in
    /// place with a carriage return. For a terminal you keep open. Writes the
    /// same state file as the full view. Combines with `--watch` to keep
    /// updating; alone, prints once and exits.
    #[arg(long, conflicts_with = "tray", conflicts_with = "json")]
    mini: bool,

    /// Run without printing anything: the state file is still written every
    /// cycle, but no console view or screen-clear goes to stdout. For a
    /// systemd unit (`--install` passes it), where a full re-render every 30 s
    /// — clear code and all — is journal spam nobody reads.
    #[arg(long, conflicts_with = "json")]
    quiet: bool,

    /// Diagnose all known providers: report working, detected-but-failing, and
    /// not-detected, with reasons and fix hints. Then exit.
    #[arg(long, conflicts_with = "watch")]
    doctor: bool,

    /// Refresh interval in seconds (watch mode). Default 30.
    ///
    /// Given with `-c config`, this *overrides* the file's `refresh_secs` for
    /// this run only; without the flag, the file's value stands.
    #[arg(short = 'i', long)]
    interval: Option<u64>,

    /// "Active" window in seconds: a provider is reported active when a TCP
    /// socket to one of its endpoints moved data within this long ago
    /// (Linux; sampled every 2 s in watch mode, written to the state file).
    #[arg(long, default_value_t = activity::DEFAULT_WINDOW_MS as f64 / 1000.0)]
    active_window: f64,

    /// Process names whose sockets never count as metered activity. Defaults
    /// to browsers and webviews (firefox, chrome, chromium, WebKit…, whose
    /// keep-alive pings to a CDN edge are otherwise indistinguishable from an
    /// inference stream — and a web console is not billed against an API
    /// balance). Repeatable: `--exclude-process surf --exclude-process opera`.
    /// Given at all, this *replaces* the default list; to count browser
    /// traffic again (a subscription metered through the web app), set
    /// `[activity] exclude_processes = []` in config.
    #[arg(long = "exclude-process")]
    exclude_processes: Vec<String>,

    /// Path to the shared state file written after every fetch cycle (default
    /// `~/.cache/llmedomed/latest.json`, overridable via `LLMEDOMED_STATE_FILE`).
    /// `--serve` and any script read this, so they make no API calls of their
    /// own.
    #[arg(long)]
    state_file: Option<std::path::PathBuf>,

    /// Serve the minimal web dashboard (a loopback HTTP server that renders
    /// the shared state file; makes no provider API calls itself). Implies a
    /// continuous process.
    #[arg(
        long,
        conflicts_with = "json",
        conflicts_with = "once",
        conflicts_with = "tray",
        conflicts_with = "doctor"
    )]
    serve: bool,

    /// Host the dashboard binds to (default `127.0.0.1`, loopback-only).
    #[arg(long, default_value = "127.0.0.1")]
    bind: String,

    /// Port the dashboard listens on (default `47842`, or the config's
    /// `general.serve_port`).
    #[arg(long)]
    port: Option<u16>,

    /// Install the systemd *user* service(s) so the meter survives a logout
    /// and starts back up without a hand-written unit. The watch daemon
    /// (`--watch`, which owns the shared state file) is always installed.
    /// Add `--waybar` for the waybar integration (activity-light poller, mako
    /// alert timer, bar scripts/icons) and/or `--tray` for the system-tray
    /// gauge unit (requires the `tray` build feature). Independent of provider
    /// config: the daemon auto-detects its providers at start.
    #[arg(
        long,
        conflicts_with = "once",
        conflicts_with = "json",
        conflicts_with = "serve",
        conflicts_with = "doctor"
    )]
    install: bool,

    /// Do not start the service(s) after installing them (create + enable only).
    #[arg(long, requires = "install")]
    no_start: bool,

    /// Unit file name for the watch daemon (default `llmedomed.service`).
    #[arg(long, default_value = "llmedomed.service", requires = "install")]
    unit_name: String,

    /// Also install the waybar integration: the `llmedo-rate` activity-light
    /// poller, the `llmedo-alert` mako oneshot + timer, and the waybar
    /// scripts/icons and bar snippets copied into `~/.config/waybar/`.
    #[arg(long, requires = "install")]
    waybar: bool,

    /// The waybar status-bar module: read the shared state file and print one
    /// line of waybar JSON (no provider calls). This is what waybar's
    /// `custom/llmedomed` module `exec`s on its interval. Pure reader; no
    /// config or credentials needed.
    #[arg(long, conflicts_with = "json", conflicts_with = "doctor")]
    bar: bool,

    /// The activity-light blink poller (a.k.a. the old `llmedo_rate.py --watch`):
    /// a resident loop that reads the daemon's `active` set, drives the
    /// blink, publishes `icon.png`, and signals waybar only when the frame
    /// changes. Continuous process; runs until killed.
    #[arg(
        long,
        conflicts_with = "once",
        conflicts_with = "json",
        conflicts_with = "doctor"
    )]
    rate: bool,

    /// One activity-light tick (a.k.a. the old `llmedo_rate.py` one-shot mode):
    /// read the state file and the sidecar, run exactly one `compute`, write
    /// the sidecar back, and print the result. No icon publishing, no
    /// waybar signal, no loop — for scripts and tests that want the blink
    /// state machine without the resident process.
    #[arg(long, conflicts_with = "watch", conflicts_with = "rate")]
    rate_step: bool,

    /// The mako alert oneshot (a.k.a. the old `llmedo_alert.py`): compare the
    /// state file against the alert sidecar, fire any edge notifications, and
    /// write the updated sidecar. Runs once and exits 0 (alerting is
    /// best-effort).
    #[arg(
        long,
        conflicts_with = "watch",
        conflicts_with = "json",
        conflicts_with = "doctor"
    )]
    alert: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    // Install mode: create + enable (+ start) the systemd user service(s). This
    // is independent of provider config (the daemon auto-detects its providers
    // at start), so it runs before any config/provider resolution and exits
    // here. `--waybar` adds the waybar units + assets; `--tray` adds the SNI
    // gauge unit (needs the `tray` build feature).
    if cli.install {
        let opts = install::InstallOpts {
            unit_name: cli.unit_name.clone(),
            no_start: cli.no_start,
            waybar: cli.waybar,
            tray: cli.tray,
        };
        return install::run(&opts);
    }

    // The waybar read-side modes. All are pure readers of the shared state
    // file (no config, no credentials, no provider calls), so they run before
    // any provider resolution. `--bar` prints one line of waybar JSON and
    // exits; `--rate` runs the blink loop until killed; `--alert` runs one
    // edge-check tick and exits 0.
    if cli.bar {
        println!("{}", waybar_bar::render());
        return Ok(());
    }
    if cli.rate {
        waybar_rate::watch();
        return Ok(());
    }
    if cli.rate_step {
        let prev = waybar_rate::load_sidecar();
        // `now` is the wall clock; the env override exists so the differential
        // test can drive a deterministic timeline.
        let now = std::env::var("LLMEDOMED_NOW")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0)
            });
        let out = waybar_rate::compute(prev.as_ref(), now);
        waybar_rate::write_sidecar(&out);
        println!("{}", out);
        return Ok(());
    }
    if cli.alert {
        return waybar_alert::check();
    }

    let (mut cfg, auto_detected) = load_config(cli.config.as_deref(), cli.interval)?;
    // C3: `--no-color` is an explicit request, so it sets the flag rather than
    // being gated behind its own negation (which meant the flag did nothing,
    // and the installed unit — which passes `--no-color` — painted the journal
    // with ANSI escapes). `NO_COLOR` is the conventional env equivalent.
    if cli.no_color || std::env::var("NO_COLOR").is_ok() {
        cfg.general.no_color = true;
    }

    // The HTTP client carries the API guard. A configured `base_url` override
    // widens the set of acceptable *hosts* only; paths and methods stay
    // allowlisted (see llmedometer_core::guard).
    let ctx = FetchContext::for_config(
        "llmedomed/0.1 (+https://github.com/clothespin/llmedometer)".to_string(),
        &cfg,
    )
    .unwrap();

    // Doctor mode: probe every known provider end-to-end and report what works,
    // what is detected-but-failing, and what is not detected, then exit.
    // Independent of the configured provider list so an absent provider is
    // explained rather than merely missing.
    if cli.doctor {
        let color = !cfg.general.no_color && std::io::IsTerminal::is_terminal(&std::io::stdout());
        let probes = registry::probe(&ctx, &cfg);
        println!("{}", doctor::render(&probes, color));
        // Activity signal: which endpoints resolved and whether the socket
        // dump works on this host, so a silent "never active" is explained.
        let mut sampler = make_sampler(&cli, &cfg);
        let peers = sampler.peer_ips();
        let active = sampler.active_ids();
        // Read after `active_ids`, which is what attributes the dropped
        // sockets: the report then explains a provider that looks idle despite
        // a live socket to one of its endpoints.
        let excluded: Vec<llmedometer_core::active::ExcludedHit> = sampler.exclusions().to_vec();
        println!();
        println!(
            "{}",
            doctor::render_activity(&peers, &active, &excluded, color)
        );
        // Exit non-zero when nothing is working, so scripts can detect it.
        let any_working = probes.iter().any(|p| matches!(p.fetch, Some(Ok(_))));
        return if any_working {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "no providers working — see the report above"
            ))
        };
    }

    // Resolve the state-file path once (CLI flag > env var > XDG default).
    // Written after every fetch cycle (and whenever the active set changes)
    // so lightweight readers (`--serve`, scripts) read one canonical file and
    // never hit the network themselves.
    let state_path = cli
        .state_file
        .clone()
        .unwrap_or_else(llmedometer_core::statefile::default_path);

    // Serve mode: a pure read-only dashboard. It never touches providers and
    // needs no credentials — it renders the shared state file written by
    // `--watch`. Runs until killed.
    if cli.serve || cfg.general.serve {
        let dash = serve::Dashboard {
            state_file: state_path,
        };
        // D5: the config's `serve_port` is the value; an explicit `--port`
        // overrides it for this run (the same rule as `-i`).
        let port = cli.port.unwrap_or(cfg.general.serve_port).max(1);
        let bind = format!("{}:{}", cli.bind, port);
        return serve::serve(&dash, &bind);
    }

    let providers = registry::from_config(&cfg);
    if providers.is_empty() {
        bail!(
            "no providers enabled (add one to config, set an API key, \
             or log in to Claude Code / Codex)"
        );
    }

    let store = MeterStore::new();

    // Socket-level activity sampler: which providers something on this machine
    // is talking to right now. Harness-agnostic; see `activity.rs`.
    let mut sampler = make_sampler(&cli, &cfg);

    // Tray display: requires the `tray` build feature. Implies continuous watch
    // so the gauge keeps updating. Falls back to console if the feature is off.
    let want_tray = cli.tray || cfg.general.tray;
    if want_tray {
        #[cfg(feature = "tray")]
        {
            let mut gate = registry::AuthGate::new();
            return tray::run(
                &cfg,
                auto_detected,
                &ctx,
                cfg.general.refresh_secs.max(1),
                &mut gate,
            );
        }
        // O5: a display mode the binary cannot provide is a usage error.
        // Warning and falling through printed one snapshot and exited 0, so a
        // systemd unit looked healthy while no gauge ever appeared.
        #[cfg(not(feature = "tray"))]
        {
            bail!(
                "this build has no tray support - rebuild with \
                 `cargo build --features tray` (or drop `--tray`)"
            );
        }
    }

    let opts = llmedometer_console::RenderOpts {
        color: !cfg.general.no_color && std::io::IsTerminal::is_terminal(&std::io::stdout()),
    };

    let mut backoff: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    // Per-provider "don't fetch before" deadlines (D4), armed by `live_cycle`
    // from each provider's own backoff counter.
    let mut next_due: std::collections::HashMap<String, std::time::Instant> =
        std::collections::HashMap::new();
    // Remembers credentials that failed auth (expired token / bad key) so the
    // live cycle stops re-fetching them until the credential on disk actually
    // changes — an expired login token means "not in use", so we prune rather
    // than retry forever.
    let mut gate = registry::AuthGate::new();

    // First render. One-shot (`--once`) uses the startup-resolved provider list;
    // auto-detected providers whose credential fails auth are pruned inline
    // (single fetch, no redundant probe). The watch loop below switches to the
    // live path so credentials re-resolve every cycle.
    // The store starts empty, so there is nothing to clear first: a provider
    // that disappears mid-session is dropped by `live_cycle`'s prune (`store
    // .remove`), not by wiping the map.
    fetch_into(&providers, &ctx, &store, &mut backoff, auto_detected);
    let mut active = sampler.active_order();
    // O1: remembered so `--quiet` logs only when the active set changes.
    let mut last_active = active.clone();
    write_state(&store, &active, sampler.window_ms, &state_path);
    // O3: `--json` serializes the *same* `StateFile` the state file holds —
    // the old path ran its own fetch loop, so it used the startup provider
    // list, dropped failed providers, skipped the auth gate, and printed raw
    // `MeterReading`s that no reader of `latest.json` could consume.
    if cli.json {
        let window_secs = sampler.window_ms as f64 / 1000.0;
        let snapshot = llmedometer_core::statefile::build(&store.snapshot(), &active, window_secs);
        println!("{}", serde_json::to_string_pretty(&snapshot)?);
        return Ok(());
    }
    print_view(&store, opts, cli.mini, false);

    if cli.once || !cli.watch {
        return Ok(());
    }

    // Watch loop.
    let interval = Duration::from_secs(cfg.general.refresh_secs.max(1));
    if !cli.mini {
        println!(
            "\n(watching — refresh every {}s; Ctrl-C to quit)\n",
            interval.as_secs()
        );
    }
    loop {
        // D4: sleep only until the *earliest* provider is due. The old rule
        // took the maximum over every provider's backoff, so one 429 (the
        // Anthropic usage endpoint stays 429 for a long time — see the README
        // note) stalled every other provider's poll and the store served stale
        // values for healthy ones until the slowest recovered.
        let wait = next_wait(interval, &next_due);
        // Between fetches, keep sampling activity so the state file's
        // `active` set tracks usage at ~2 s resolution while provider polls
        // stay slow. Only rewrite the file when the set actually changes.
        let deadline = std::time::Instant::now() + wait;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(ACTIVITY_TICK));
            let now_active = sampler.active_order();
            if now_active != active {
                active = now_active;
                write_state(&store, &active, sampler.window_ms, &state_path);
            }
        }
        // Live cycle: re-resolve credentials + fetch, so token refreshes and
        // logins/logouts are picked up every interval.
        live_cycle(
            &cfg,
            auto_detected,
            &ctx,
            &store,
            &mut backoff,
            &mut next_due,
            &mut gate,
        );
        active = sampler.active_order();
        // Publish the snapshot for the lightweight readers (`--serve`,
        // scripts) — they read this file, no network.
        write_state(&store, &active, sampler.window_ms, &state_path);
        // O1: nothing goes to stdout unless the view was asked for. Under
        // `--install` the state file is the output; a screen-clear plus ~10
        // lines every cycle is journal spam (and `journalctl` stores the
        // escape codes verbatim).
        if cli.quiet {
            // Transitions worth a log line, and nothing else.
            if active != last_active {
                eprintln!("llmedomed: active: [{}]", active.join(", "));
                last_active = active.clone();
            }
        } else if cli.mini {
            // Update the single line in place (carriage return, no newline).
            print_view(&store, opts, true, true);
        } else {
            // Clear the screen only when stdout is a terminal: the codes are
            // meaningless in a pipe or a journal.
            if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
                print!("\x1b[2J\x1b[H");
            }
            print_view(&store, opts, false, true);
        }
    }
}

/// One live cycle: clear the store, re-resolve every provider's credential
/// (config / env / credential files) and fetch it, writing readings into the
/// store. This is the poll that keeps a long-running service honest — a token
/// refresh (Claude Code / Codex rewriting their file) is picked up next cycle,
/// and a logout drops the provider. Rate-limited providers still get a backoff
/// bump so the loop's wait time grows.
///
/// `gate` enforces the "expired credential = not in use" rule: a credential
/// that failed auth is pruned (no network call, no reading) until its material
/// changes, while a transient 429/5xx still degrades the provider and backs off.
fn live_cycle(
    cfg: &Config,
    auto: bool,
    ctx: &FetchContext,
    store: &MeterStore,
    backoff: &mut std::collections::HashMap<String, u32>,
    next_due: &mut std::collections::HashMap<String, std::time::Instant>,
    gate: &mut registry::AuthGate,
) {
    use llmedometer_providers::registry::LiveReading;
    let now = std::time::Instant::now();
    let due = |id: &str| next_due.get(id).map(|t| *t <= now).unwrap_or(true);

    // Keep the last good reading for each provider that succeeds this cycle;
    // providers that are transiently rate-limited (429) keep their previous
    // reading instead of being blanked out. This is the community-standard
    // behaviour (claude-usage, ClaudeUsage, m13v): the Anthropic usage
    // endpoint 429s aggressively and stays 429'd for hours once its token
    // bucket is exhausted, and the data changes at most every few hours — so
    // clobbering a good reading with a placeholder on every 429 is exactly
    // what makes the bar flicker to "—". A genuinely-logged-out provider is
    // still dropped (its id is absent from `readings` and we `remove` it).
    let readings = if auto {
        registry::live_auto_readings(ctx, gate, due)
    } else {
        registry::live_readings(cfg, ctx, gate, due)
    };

    let mut good: std::collections::HashMap<String, llmedometer_core::meter::MeterReading> =
        std::collections::HashMap::new();
    let mut seen = std::collections::HashSet::new();
    for (id, lr) in readings {
        match lr {
            LiveReading::Ok(reading) => {
                backoff.insert(id.clone(), 0);
                good.insert(id.clone(), reading);
                seen.insert(id);
            }
            // Internal to one live cycle: `commit_stage` always rewrites it
            // to `Degraded` (or drops it), so it can never reach here.
            LiveReading::AuthFailed { .. } => unreachable!(),
            LiveReading::Deferred => {
                // Backoff is per provider (D4): keep the stored reading and
                // the existing deadline; nothing was fetched, so nothing
                // about this provider's state changed.
                if let Some(prev) = store.latest(&id) {
                    good.insert(id.clone(), prev);
                }
                seen.insert(id);
            }
            LiveReading::Degraded { reading, error } => {
                if matches!(error, ProviderError::RateLimited(_)) {
                    // Transient: keep the previous reading if we have one, and
                    // back off. Only fall back to the degraded placeholder if
                    // we've never had a good reading for this provider.
                    let n = backoff.get(&id).copied().unwrap_or(0);
                    backoff.insert(id.clone(), (n + 1).min(6));
                    match store.latest(&id) {
                        Some(prev) => good.insert(id.clone(), prev),
                        None => good.insert(id.clone(), reading),
                    };
                } else {
                    // Non-rate-limit failure (auth, network, parse): show the
                    // degraded placeholder so the user can see it's failing.
                    good.insert(id.clone(), reading);
                }
                seen.insert(id);
            }
        }
    }

    // Drop providers that have disappeared this cycle (logged out / pruned),
    // then publish the merged snapshot (good + kept-last-good + degraded).
    for id in store.snapshot().iter().map(|r| r.provider.clone()) {
        if !seen.contains(&id) {
            store.remove(&id);
        }
    }
    for (id, reading) in good {
        store.insert(&id, reading);
    }

    // Arm each fetched provider's next deadline: the plain interval when it is
    // healthy, or the exponential step the backoff counter just took. A
    // single 429 no longer delays the others (D4).
    let interval = Duration::from_secs(cfg.general.refresh_secs.max(1));
    for id in &seen {
        let n = backoff.get(id).copied().unwrap_or(0);
        let wait = if n == 0 {
            interval
        } else {
            Duration::from_secs(30u64.saturating_mul(1u64 << n.min(5)))
        };
        next_due.insert(id.clone(), now + wait);
    }
    next_due.retain(|id, _| seen.contains(id));
}

/// When the next provider is due, for the sleep between cycles. `None` means
/// "now" (an unknown provider, so fetch on the next tick).
fn next_wait(
    interval: Duration,
    next_due: &std::collections::HashMap<String, std::time::Instant>,
) -> Duration {
    let now = std::time::Instant::now();
    match next_due
        .values()
        .map(|t| t.saturating_duration_since(now))
        .min()
    {
        Some(d) if !d.is_zero() => d.min(interval),
        _ => Duration::from_millis(200),
    }
}

/// Fetch a fixed, already-resolved provider list (the `--once`/startup path)
/// into the store. Failures degrade to an offline reading; rate-limited
/// providers get a backoff bump.
fn fetch_into(
    providers: &[llmedometer_providers::registry::NamedProvider],
    ctx: &FetchContext,
    store: &MeterStore,
    backoff: &mut std::collections::HashMap<String, u32>,
    prune_auth: bool,
) {
    for np in providers {
        match np.provider.fetch(ctx) {
            Ok(reading) => {
                backoff.insert(np.id.clone(), 0);
                store.insert(np.id.as_str(), reading);
            }
            Err(e) => {
                // Auto-detected provider whose credential failed auth: it's
                // "not in use", so prune it (no degraded reading) rather than
                // retry forever. Explicitly-configured providers are always kept
                // visible as a degraded meter.
                if prune_auth && matches!(e, ProviderError::Auth(_)) {
                    eprintln!("llmedomed: skipping {} — {e}", np.provider.name());
                    continue;
                }
                if matches!(e, ProviderError::RateLimited(_)) {
                    let n = backoff.get(np.id.as_str()).copied().unwrap_or(0);
                    backoff.insert(np.id.clone(), (n + 1).min(6));
                }
                store.insert(np.id.as_str(), degraded_reading(np, e));
            }
        }
    }
}

fn degraded_reading(
    np: &llmedometer_providers::registry::NamedProvider,
    e: ProviderError,
) -> llmedometer_core::meter::MeterReading {
    // The same builder the live (watch) path uses — one definition of what a
    // failed fetch looks like in the store.
    llmedometer_providers::registry::degraded(np.id.clone(), np.provider.name(), &e)
}

/// Render the current snapshot in the requested display form.
///
/// `mini = false` prints the full multi-line console view. `mini = true`
/// prints the single at-a-glance line, truncated to the terminal width
/// (falling back to 80 columns when width can't be determined — e.g. when
/// stdout is piped). When `in_place` is set, the line is erased first so a
/// shortening value doesn't leave stale characters behind, and a carriage
/// return is left so the next update starts at column 0 without scrolling.
fn print_view(
    store: &MeterStore,
    opts: llmedometer_console::RenderOpts,
    mini: bool,
    in_place: bool,
) {
    let readings = store.snapshot();
    if !mini {
        let text = llmedometer_console::render(&readings, opts);
        println!("{text}");
        return;
    }
    let width = term_width();
    let line = llmedometer_console::render_mini(&readings, opts, Some(width));
    let mut out = String::new();
    if in_place {
        // Erase whatever the previous (possibly longer) line left behind.
        out.push_str("\r\x1b[2K");
    }
    out.push_str(&line);
    if in_place {
        // Leave the cursor at column 0 so the next update erases cleanly and
        // the terminal never scrolls an extra line.
        out.push('\r');
    } else {
        out.push('\n');
    }
    print!("{out}");
    use std::io::Write as _;
    std::io::stdout().flush().ok();
}

/// Visible terminal width in columns for truncation, or a sensible fallback.
///
/// Sources, in order: the `COLUMNS` environment variable (set by virtually
/// every terminal and by `stty`-aware tools), then a fixed 80-column default.
/// Deliberately dependency-free and non-unsafe: a slightly-off width is
/// harmless here, because the mini renderer simply keeps or drops providers
/// to fit the budget.
fn term_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|w| w.parse().ok())
        .filter(|w| *w >= 4)
        .unwrap_or(80)
}

/// Build the activity sampler with the process-exclusion list in effect:
/// `--exclude-process` beats `[activity] exclude_processes`, and with neither
/// set, `Sampler::new` applies the built-in browser/webview list.
fn make_sampler(cli: &Cli, cfg: &Config) -> activity::Sampler {
    let window_ms = (cli.active_window.max(0.0) * 1000.0) as u64;
    let targets = registry::activity_targets(cfg);
    let excluded = if !cli.exclude_processes.is_empty() {
        Some(cli.exclude_processes.clone())
    } else {
        cfg.activity.exclude_processes.clone()
    };
    match excluded {
        Some(names) => activity::Sampler::with_excluded(targets, window_ms, names),
        None => activity::Sampler::new(targets, window_ms),
    }
}

/// Persist the current store plus the active list to the shared state file.
/// `active` is already ordered by most-recent activity; that order is
/// preserved so readers' `active[0]` is the provider in use right now.
/// Non-fatal: a failed write (permissions, full disk) should never crash the
/// meter, so it degrades to a stderr warning. Readers will just see the
/// last-good file.
fn write_state(store: &MeterStore, active: &[String], window_ms: u64, path: &std::path::Path) {
    let window_secs = window_ms as f64 / 1000.0;
    if let Err(e) =
        llmedometer_core::statefile::write_atomic(&store.snapshot(), active, window_secs, path)
    {
        eprintln!("llmedomed: state file write failed: {e}");
    }
}

/// Load config from a TOML file if given, else sensible defaults.
///
/// Returns `(cfg, auto_detected)` where `auto_detected` is true when the
/// provider list was populated by credential probing rather than an explicit
/// `[[providers]]` section. In that case the caller should drop any provider
/// whose credential fails auth on first fetch (an expired token, a key with
/// no account, etc.) rather than showing a broken meter.
fn load_config(path: Option<&std::path::Path>, interval: Option<u64>) -> Result<(Config, bool)> {
    let mut cfg = Config {
        general: llmedometer_core::config::GeneralCfg {
            refresh_secs: interval.unwrap_or(DEFAULT_REFRESH_SECS),
            ..Default::default()
        },
        // Built-in activity defaults (browser exclusion list, window); a config
        // file replaces the whole struct when `[activity]` is present.
        activity: Default::default(),
        providers: Vec::new(),
    };

    if let Some(p) = path {
        let raw = std::fs::read_to_string(p).with_context(|| format!("reading config {p:?}"))?;
        let parsed: Config = toml::from_str(&raw).with_context(|| format!("parsing {p:?}"))?;
        cfg = parsed;
        // C4: an explicitly-passed `-i` beats the file's `refresh_secs` for
        // this run; omitting the flag leaves the file in charge. (Replaced the
        // old wholesale overwrite, which silently ignored `-i 7`.)
        if let Some(i) = interval {
            cfg.general.refresh_secs = i;
        }
    }

    // If no providers were explicitly requested, enable every provider whose
    // credential is resolvable on this machine (env var or credential file),
    // and fall back to Anthropic (the original default) if none are found.
    if cfg.providers.is_empty() {
        cfg.providers = registry::auto_detect();
        if cfg.providers.is_empty() {
            cfg.providers = vec![ProviderCfg::Anthropic(
                llmedometer_core::config::AnthropicCfg::default(),
            )];
        }
        return Ok((cfg, true));
    }

    Ok((cfg, false))
}
