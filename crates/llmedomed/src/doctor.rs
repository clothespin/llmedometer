//! `--doctor` — enumerate every provider llmedometer knows about and report,
//! for each, whether it is working, detected-but-failing, or not detected at
//! all, with the concrete reason and a hint for how to fix it.
//!
//! This is a diagnostic: it probes the full known-provider set (not just what
//! is configured) so an absent provider is explained rather than merely
//! missing.

use llmedometer_core::meter::Status;
use llmedometer_core::provider::ProviderError;
use llmedometer_providers::registry::Probe;

/// Pull the human detail out of a provider error. `ProviderError` variants all
/// carry their message as a single `String` (the `Http` variant formats its
/// status into that string too), so matching each variant and returning its
/// inner string strips the redundant "authentication failed or credential
/// missing:" / "transport/IO error:" wrappers while keeping the specific
/// detail.
fn err_detail(e: &ProviderError) -> String {
    match e {
        ProviderError::Auth(m) => m.clone(),
        ProviderError::RateLimited(m) => m.clone(),
        ProviderError::Parse(m) => m.clone(),
        ProviderError::Http { status, detail } => format!("HTTP {status}: {detail}"),
        ProviderError::Io(e) => e.to_string(),
    }
}

/// `cred_error` is stored via `ProviderError::to_string()`, which prepends a
/// variant wrapper like "authentication failed or credential missing:". When
/// rendering the not-detected line we already say "no credential", so strip
/// those redundant wrappers and keep only the specific detail.
fn strip_cred_wrapper(s: &str) -> &str {
    for prefix in [
        "authentication failed or credential missing: ",
        "rate limited by provider: ",
        "could not parse provider response: ",
        "transport/IO error: ",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return rest;
        }
    }
    s
}

/// Render the full doctor report to a string.
pub fn render(probes: &[Probe], color: bool) -> String {
    let mut working: Vec<&Probe> = Vec::new();
    let mut failing: Vec<&Probe> = Vec::new();
    let mut missing: Vec<&Probe> = Vec::new();

    for p in probes {
        match &p.fetch {
            Some(Ok(_)) => working.push(p),
            Some(Err(_)) => failing.push(p),
            None => missing.push(p),
        }
    }

    let mut out = String::new();
    out.push_str(&style(color, "bold", "llmedomed doctor\n\n"));

    if !working.is_empty() {
        out.push_str(&style(
            color,
            "green",
            &format!("WORKING ({})\n", working.len()),
        ));
        for p in &working {
            out.push_str(&working_line(p, color));
        }
        out.push('\n');
    }
    if !failing.is_empty() {
        out.push_str(&style(
            color,
            "yellow",
            &format!("DETECTED BUT FAILING ({})\n", failing.len()),
        ));
        for p in &failing {
            out.push_str(&failing_line(p, color));
        }
        out.push('\n');
    }
    if !missing.is_empty() {
        out.push_str(&style(
            color,
            "dim",
            &format!("NOT DETECTED ({})\n", missing.len()),
        ));
        for p in &missing {
            out.push_str(&missing_line(p, color));
        }
        out.push('\n');
    }

    if working.is_empty() && failing.is_empty() {
        out.push_str(&style(
            color,
            "red",
            "no providers could be reached — see the fix hints above\n",
        ));
    }

    out.pop(); // trailing newline
    out
}

/// A working provider: show the resolved status and a one-line data summary.
fn working_line(p: &Probe, color: bool) -> String {
    let reading = match &p.fetch {
        Some(Ok(r)) => r,
        _ => return String::new(),
    };
    let (scolor, slabel) = status_label(reading.status);
    let data = data_summary(reading);
    let mut s = format!("  {}\n", p.display_name);
    s.push_str(&format!(
        "    {}\n",
        style(color, scolor, &format!("status: {slabel}"))
    ));
    if !data.is_empty() {
        s.push_str(&format!("    {}\n", style(color, "dim", &data)));
    }
    s
}

/// A detected-but-failing provider: the credential resolved, but the live
/// fetch was rejected. Show the reason and, for auth failures, a fix hint.
fn failing_line(p: &Probe, color: bool) -> String {
    let err = match &p.fetch {
        Some(Err(e)) => e,
        _ => return String::new(),
    };
    let mut s = format!("  {}\n", p.display_name);
    let detail = err_detail(err);
    s.push_str(&format!(
        "    {}\n",
        style(color, "red", &format!("fetch failed: {detail}"))
    ));
    if let Some(hint) = fix_hint(p, err) {
        s.push_str(&format!(
            "    {}\n",
            style(color, "yellow", &format!("fix: {hint}"))
        ));
    }
    s
}

/// A not-detected provider: no credential could be resolved locally. Show why
/// and how to provide one.
fn missing_line(p: &Probe, color: bool) -> String {
    let reason = p
        .cred_error
        .clone()
        .unwrap_or_else(|| "no credential found".to_string());
    let reason = strip_cred_wrapper(&reason);
    let mut s = format!("  {}\n", p.display_name);
    s.push_str(&format!(
        "    {}",
        style(color, "dim", &format!("no credential: {reason}"))
    ));
    if let Some(hint) = detect_hint(p) {
        s.push_str(&format!(
            "\n    {}\n",
            style(color, "yellow", &format!("fix: {hint}"))
        ));
    }
    s
}

/// Human fix hint for a provider whose credential resolved but whose live fetch
/// failed. Only auth-style failures get a concrete remedy; others are
/// already self-explanatory.
fn fix_hint(p: &Probe, err: &llmedometer_core::provider::ProviderError) -> Option<String> {
    use llmedometer_core::provider::ProviderError as E;
    match err {
        E::Auth(_) => match p.id {
            "anthropic" => Some("re-authenticate Claude Code (the token in ~/.claude/.credentials.json is expired or invalid)".into()),
            "openai" => Some("run `codex login` to refresh the ChatGPT OAuth token in ~/.codex/auth.json".into()),
            "deepseek" => Some("check the DEEPSEEK_API_KEY / `api_key` value against platform.deepseek.com".into()),
            "openrouter" => Some("check the OPENROUTER_API_KEY / `api_key` value against openrouter.ai".into()),
            _ => None,
        },
        _ => None,
    }
}

/// Human hint for a provider with no resolvable credential.
fn detect_hint(p: &Probe) -> Option<String> {
    Some(match p.id {
        "anthropic" => "log in to Claude Code, or set ANTHROPIC_OAUTH_TOKEN".into(),
        "openai" => "run `codex login`, or set OPENAI_ACCESS_TOKEN + OPENAI_ACCOUNT_ID".into(),
        "deepseek" => "set DEEPSEEK_API_KEY (or `api_key` in config)".into(),
        "openrouter" => "set OPENROUTER_API_KEY (or `api_key` in config)".into(),
        _ => return None,
    })
}

/// One line summarizing what a working provider reported.
fn data_summary(r: &llmedometer_core::meter::MeterReading) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(w) = r.headline_window() {
        let pct = (w.used_fraction * 100.0).round();
        let reset = match w.reset_at {
            Some(rt) => format!(", resets {}", human_reset(rt)),
            None => String::new(),
        };
        parts.push(format!("{} {}%{}", w.label, pct, reset));
    }
    if let Some(b) = &r.balance {
        let budget = b
            .budget
            .map(|bud| format!(" (of ${bud:.2} budget)"))
            .unwrap_or_default();
        parts.push(format!("balance ${:.2}{}", b.total, budget));
    }
    if let Some(n) = r.notes.first() {
        parts.push(format!("note: {n}"));
    }
    parts.join("  ·  ")
}

/// Render the activity-signal section: resolved provider endpoints (grouped
/// by provider), which are active right now, and which candidate sockets were
/// filtered out because their owning process is not a metered API client.
pub fn render_activity(
    peers: &[(String, std::net::IpAddr, u16)],
    active: &std::collections::BTreeSet<String>,
    excluded: &[llmedometer_core::active::ExcludedHit],
    color: bool,
) -> String {
    let mut out = String::new();
    out.push_str(&style(color, "bold", "ACTIVITY SIGNAL (socket-level)\n"));
    // D10.5: the netlink sampler is Linux-only, so on macOS/BSD the `active`
    // set is always empty. Say so, rather than letting "no provider endpoints
    // resolved (offline…)" read as a network problem.
    #[cfg(not(target_os = "linux"))]
    out.push_str(&style(
        color,
        "yellow",
        "  not supported on this platform: the socket-level activity signal\n\
         requires Linux netlink, so `active` is always empty here.\n",
    ));
    if peers.is_empty() {
        out.push_str(&style(
            color,
            "dim",
            "  no provider endpoints resolved (offline, or only local endpoints configured)",
        ));
        return out;
    }
    let mut ids: Vec<&str> = peers.iter().map(|(id, _, _)| id.as_str()).collect();
    ids.sort();
    ids.dedup();
    for id in ids {
        let addrs: Vec<String> = peers
            .iter()
            .filter(|(pid, _, _)| pid == id)
            .map(|(_, ip, port)| format!("{ip}:{port}"))
            .collect();
        let mark = if active.contains(id) {
            style(color, "green", "active now")
        } else {
            style(color, "dim", "idle")
        };
        out.push_str(&format!("  {id:<12}{mark}\n"));
        out.push_str(&style(color, "dim", &format!("    {}\n", addrs.join(", "))));
        // Sockets to these endpoints that were *not* counted, and who owned
        // them — the difference between "idle" and "idle, but something here
        // is talking to you".
        let mut seen: Vec<String> = Vec::new();
        for h in excluded.iter().filter(|h| h.provider == id) {
            let line = format!(
                "    filtered: {} (pid {}) → {ip}:{port} — not metered API use\n",
                h.process,
                h.pid,
                ip = h.ip,
                port = h.port
            );
            if !seen.contains(&line) {
                seen.push(line.clone());
                out.push_str(&style(color, "dim", &line));
            }
        }
    }
    out.pop();
    out
}

fn status_label(s: Status) -> (&'static str, &'static str) {
    match s {
        Status::Active => ("green", "active"),
        Status::Warning => ("yellow", "near limit"),
        Status::RateLimited => ("red", "rate limited"),
        Status::Unknown => ("red", "unknown"),
    }
}

fn human_reset(reset: chrono::DateTime<chrono::Utc>) -> String {
    let delta = reset.signed_duration_since(chrono::Utc::now());
    if delta.num_seconds() <= 0 {
        return "now".to_string();
    }
    let secs = delta.num_seconds() as i64;
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    if days > 0 {
        format!("{}d {}h", days, hours)
    } else if hours > 0 {
        format!("{}h {}m", hours, mins)
    } else {
        format!("{}m", mins)
    }
}

fn style(color: bool, _what: &str, text: &str) -> String {
    if !color {
        return text.to_string();
    }
    let code = match _what {
        "bold" => "1",
        "dim" => "2",
        "red" => "31",
        "yellow" => "33",
        "green" => "32",
        _ => "0",
    };
    format!("\x1b[{code}m{text}\x1b[0m")
}
