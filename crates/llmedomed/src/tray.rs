//! Tray display loop. Each cycle re-resolves every provider's credential and
//! fetches it (so token refreshes and logins/logouts are picked up), pushes the
//! composite icon + tooltip to the system tray, and refreshes on the interval
//! — with the same per-provider rate-limit backoff as the console watch loop
//! (the usage endpoint 429s aggressively).

use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use llmedometer_core::config::Config;
use llmedometer_core::meter::MeterReading;
use llmedometer_core::provider::{FetchContext, ProviderError};
use llmedometer_providers::registry::{self, AuthGate, LiveReading};
use llmedometer_tray::TrayRuntime;

/// Run the tray loop. Returns when the tray can't attach or on Ctrl-C.
pub fn run(
    cfg: &Config,
    auto: bool,
    ctx: &FetchContext,
    refresh_secs: u64,
    gate: &mut AuthGate,
) -> Result<()> {
    let interval = Duration::from_secs(refresh_secs.max(1));
    let mut backoff: HashMap<String, u32> = HashMap::new();
    // D4: per-provider "don't fetch before" deadlines, armed by
    // `cycle_readings` from each provider's own counter.
    let mut next_due: HashMap<String, std::time::Instant> = HashMap::new();

    // Initial live cycle (re-resolves credentials + fetches).
    let mut last: HashMap<String, MeterReading> = HashMap::new();
    let readings = cycle_readings(
        cfg,
        interval,
        auto,
        ctx,
        &mut backoff,
        &mut next_due,
        &last,
        gate,
    );
    remember(&mut last, &readings);
    let primary = llmedometer_tray::primary(&readings)
        .ok_or_else(|| anyhow::anyhow!("no readings to show in the tray"))?;

    // Attach to the tray. This is the step that fails soft when there is no
    // tray display available.
    let runtime = TrayRuntime::new(primary).map_err(|e| {
        eprintln!("llmedomed: could not attach to the system tray: {e}");
        e
    })?;

    eprintln!(
        "llmedomed: tray active — refreshing every {}s (Ctrl-C to quit)",
        interval.as_secs()
    );

    loop {
        // D4: sleep only until the *earliest* provider is due. Taking the
        // maximum over every provider's backoff meant one 429 (the Anthropic
        // usage endpoint stays 429 for a long time — see the README note)
        // froze the gauge for every other provider.
        let wait = next_wait(interval, &next_due);
        std::thread::sleep(wait);

        let readings = cycle_readings(
            cfg,
            interval,
            auto,
            ctx,
            &mut backoff,
            &mut next_due,
            &last,
            gate,
        );
        remember(&mut last, &readings);
        if let Some(r) = llmedometer_tray::primary(&readings) {
            if let Err(e) = runtime.update(r) {
                // A transient tray glitch shouldn't kill the loop; log and continue.
                eprintln!("llmedomed: tray update failed: {e}");
            }
        }
    }
}

/// One live cycle: re-resolve credentials + fetch, returning a flat list of
/// readings (degraded entries included so the tray can show "offline"). Rate
/// limits still bump the backoff map for the loop's wait time.
fn cycle_readings(
    cfg: &Config,
    interval: Duration,
    auto: bool,
    ctx: &FetchContext,
    backoff: &mut HashMap<String, u32>,
    next_due: &mut HashMap<String, std::time::Instant>,
    last: &HashMap<String, MeterReading>,
    gate: &mut AuthGate,
) -> Vec<MeterReading> {
    let now = std::time::Instant::now();
    let due = |id: &str| next_due.get(id).map(|t| *t <= now).unwrap_or(true);
    let readings = if auto {
        registry::live_auto_readings(ctx, gate, due)
    } else {
        registry::live_readings(cfg, ctx, gate, due)
    };
    let mut out: Vec<MeterReading> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for (id, lr) in readings {
        match lr {
            LiveReading::Ok(r) => {
                backoff.insert(id.clone(), 0);
                seen.push(id);
                out.push(r);
            }
            LiveReading::Degraded { reading, error } => {
                if matches!(error, ProviderError::RateLimited(_)) {
                    let n = backoff.get(&id).copied().unwrap_or(0);
                    backoff.insert(id.clone(), (n + 1).min(6));
                }
                seen.push(id);
                out.push(reading);
            }
            LiveReading::Deferred => {
                // Inside this provider's own window: re-emit the previous
                // reading so the gauge keeps showing it, deadline unchanged.
                if let Some(prev) = last.get(&id) {
                    out.push(prev.clone());
                }
                seen.push(id);
            }
            LiveReading::AuthFailed { .. } => unreachable!(),
        }
    }
    // Arm each fetched provider's next deadline from its own counter (D4).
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
    out
}

/// Cache the cycle's readings so a deferred provider can re-emit its previous
/// value on the next cycle (D4).
fn remember(last: &mut HashMap<String, MeterReading>, readings: &[MeterReading]) {
    for r in readings {
        last.insert(r.provider.clone(), r.clone());
    }
}

/// When the next provider is due (the sleep between cycles).
fn next_wait(interval: Duration, next_due: &HashMap<String, std::time::Instant>) -> Duration {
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
