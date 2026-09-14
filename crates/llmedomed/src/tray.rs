//! Tray display loop. Fetches every provider, pushes the composite icon +
//! tooltip to the system tray, and refreshes on the interval — with the same
//! per-provider rate-limit backoff as the console watch loop (the usage
//! endpoint 429s aggressively).

use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use llmedometer_core::meter::{Capabilities, MeterReading, Status};
use llmedometer_core::provider::{FetchContext, ProviderError};
use llmedometer_providers::registry::NamedProvider;
use llmedometer_tray::TrayRuntime;

/// Run the tray loop. Returns when the tray can't attach or on Ctrl-C.
pub fn run(
    providers: &[NamedProvider],
    ctx: &FetchContext,
    refresh_secs: u64,
) -> Result<()> {
    let interval = Duration::from_secs(refresh_secs.max(1));
    let mut backoff: HashMap<String, u32> = HashMap::new();

    // Initial fetch.
    let readings = fetch_all(providers, ctx, &mut backoff);
    let primary = llmedometer_tray::primary(&readings)
        .ok_or_else(|| anyhow::anyhow!("no readings to show in the tray"))?;

    // Attach to the tray. This is the step that fails soft when there is no
    // tray display available.
    let runtime = TrayRuntime::new(primary)
        .map_err(|e| {
            eprintln!("llmedomed: could not attach to the system tray: {e}");
            e
        })?;

    eprintln!(
        "llmedomed: tray active — refreshing every {}s (Ctrl-C to quit)",
        interval.as_secs()
    );

    loop {
        let mut wait = interval;
        for np in providers {
            if let Some(n) = backoff.get(np.id.as_str()).copied() {
                let extra = Duration::from_secs(30u64.saturating_mul(1u64 << (n.min(5))));
                if extra > wait {
                    wait = extra;
                }
            }
        }
        std::thread::sleep(wait);

        let readings = fetch_all(providers, ctx, &mut backoff);
        if let Some(r) = llmedometer_tray::primary(&readings) {
            if let Err(e) = runtime.update(r) {
                // A transient tray glitch shouldn't kill the loop; log and continue.
                eprintln!("llmedomed: tray update failed: {e}");
            }
        }
    }
}

/// Fetch every provider into a flat list of readings. Failures degrade to a
/// `status: Unknown` reading (so the tray can show "offline") rather than
/// aborting. Rate-limited providers get a backoff bump.
fn fetch_all(
    providers: &[NamedProvider],
    ctx: &FetchContext,
    backoff: &mut HashMap<String, u32>,
) -> Vec<MeterReading> {
    let mut out = Vec::with_capacity(providers.len());
    for np in providers {
        match np.provider.fetch(ctx) {
            Ok(r) => {
                backoff.insert(np.id.clone(), 0);
                out.push(r);
            }
            Err(e) => {
                if matches!(e, ProviderError::RateLimited(_)) {
                    let n = backoff.get(np.id.as_str()).copied().unwrap_or(0);
                    backoff.insert(np.id.clone(), (n + 1).min(6));
                }
                out.push(degraded_reading(np, e));
            }
        }
    }
    out
}

fn degraded_reading(
    np: &NamedProvider,
    e: ProviderError,
) -> MeterReading {
    MeterReading {
        provider: np.id.clone(),
        display_name: np.provider.name(),
        fetched_at: chrono::Utc::now(),
        windows: vec![],
        balance: None,
        status: Status::Unknown,
        notes: vec![format!("fetch failed: {e}")],
        capabilities: Capabilities::default(),
    }
}
