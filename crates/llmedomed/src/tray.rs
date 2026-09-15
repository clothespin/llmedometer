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

    // Initial live cycle (re-resolves credentials + fetches).
    let readings = cycle_readings(cfg, auto, ctx, &mut backoff, gate);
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
        // Per-provider backoff after a rate-limit (the usage endpoint 429s
        // aggressively and stays 429 for a long time — see the README note).
        let mut wait = interval;
        for n in backoff.values() {
            let n = *n;
            let extra = Duration::from_secs(30u64.saturating_mul(1u64 << (n.min(5))));
            if extra > wait {
                wait = extra;
            }
        }
        std::thread::sleep(wait);

        let readings = cycle_readings(cfg, auto, ctx, &mut backoff, gate);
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
    auto: bool,
    ctx: &FetchContext,
    backoff: &mut HashMap<String, u32>,
    gate: &mut AuthGate,
) -> Vec<MeterReading> {
    let readings = if auto {
        registry::live_auto_readings(ctx, gate)
    } else {
        registry::live_readings(cfg, ctx, gate)
    };
    readings
        .into_iter()
        .map(|(id, lr)| match lr {
            LiveReading::Ok(r) => {
                backoff.insert(id, 0);
                r
            }
            LiveReading::Degraded { reading, error } => {
                if matches!(error, ProviderError::RateLimited(_)) {
                    let n = backoff.get(&reading.provider).copied().unwrap_or(0);
                    backoff.insert(reading.provider.clone(), (n + 1).min(6));
                }
                reading
            }
        })
        .collect()
}
