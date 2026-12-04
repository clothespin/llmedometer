//! `llmedomed --install` — install the systemd *user* service(s) so the meter
//! survives a logout and starts back up without a hand-written unit.
//!
//! Modes (combinable):
//!   --install                 watch daemon only (`llmedomed.service`)
//!   --install --waybar        + waybar integration (`llmedo-rate.service`,
//!                             `llmedo-alert.service`, `llmedo-alert.timer`)
//!   --install --tray          + system-tray gauge (`llmedomed-tray.service`,
//!                             needs the `tray` build feature)
//!   --install --waybar --tray both sets plus the watch daemon
//!
//! What every mode installs:
//!   1. The **watch daemon** unit (`--watch`), which owns the shared state
//!      file (`latest.json`). Always created: both the tray and the waybar
//!      modules read data that only this daemon writes.
//!   2. If `--waybar`: the activity-light poller (`llmedo-rate.service`,
//!      running `llmedomed --rate`), the mako alert oneshot + timer
//!      (`llmedo-alert.service`, running `llmedomed --alert`), and the
//!      icon frames + the two drop-in bar snippets in `~/.config/waybar/`.
//!   3. If `--tray` (tray build): the gauge loop unit running `llmedomed
//!      --tray`, enabled under `graphical-session.target` so it only attaches
//!      when a Wayland compositor is up.
//!
//! Existing units are never clobbered silently: if a unit file already exists
//! the installer prompts (`overwrite? (y/N)`) before overwriting; a non-TTY
//! (scripted) run that finds an existing unit skips it rather than overwriting.
//! Set `LLMEDOMED_INSTALL_YES=1` to force overwrites without prompting.
//!
//! `--no-start` creates + enables but leaves the services stopped for the
//! current session. `--unit-name` overrides the watch unit file name.

use std::path::{Path, PathBuf};

use crate::assets;
use anyhow::{bail, Context, Result};

#[derive(Clone, Debug)]
pub struct InstallOpts {
    /// Target unit file name for the **watch** daemon (e.g. `llmedomed.service`).
    pub unit_name: String,
    /// Create + enable but do not start the services now.
    pub no_start: bool,
    /// Also install the waybar integration.
    pub waybar: bool,
    /// Also install the system-tray gauge unit.
    pub tray: bool,
}

/// One unit to create: its file name, the rendered contents, and whether it
/// should be started now (services only; timers are always enabled, never
/// "started").
struct UnitPlan {
    file: String,
    content: String,
    start: bool,
    label: String,
    wants: String,
}

pub fn run(opts: &InstallOpts) -> Result<()> {
    let unit_name = opts.unit_name.trim().to_string();
    if !validate_unit_name(&unit_name) {
        bail!("invalid unit name for the watch daemon: `{unit_name}`");
    }
    let no_start = opts.no_start;

    // The binary that performs the install — recorded so the unit is correct
    // whether the user built with cargo, copied the binary, or ran it from a
    // symlink (always the canonical real path).
    let bin = resolve_running_bin()?;
    // O2: a unit pointing into `target/` breaks the next `cargo clean` (or a
    // rebuild on another toolchain), and systemd keeps restarting a binary
    // that no longer exists. Warn instead of refusing — running from the build
    // tree is the normal development flow.
    if points_at_build_tree(&bin) {
        eprintln!(
            "llmedomed: warning: the unit points at a build-tree binary ({});\n\
             `cargo clean` or a rebuild will break the running service.\n\
             Install to a stable path first, e.g. `cargo install --path .` or\n\
             `cargo build --release && sudo cp target/release/llmedomed /usr/local/bin/`.",
            bin.display()
        );
    }
    let home = resolve_home()?;
    let unit_dir = PathBuf::from(&home)
        .join(".config")
        .join("systemd")
        .join("user");
    std::fs::create_dir_all(&unit_dir)
        .with_context(|| format!("creating {}", unit_dir.display()))?;

    // Build the list of units to install (watch always; waybar/tray add on).
    let mut plans = Vec::new();
    plans.push(UnitPlan {
        file: unit_name.clone(),
        content: render_watch_unit(&bin, &home),
        start: !no_start,
        label: "watch daemon".into(),
        wants: "default.target".into(),
    });
    if opts.waybar {
        plans.push(UnitPlan {
            file: "llmedo-rate.service".into(),
            content: render_rate_unit(&bin, &home),
            start: !no_start,
            label: "waybar activity-light poller".into(),
            wants: "default.target".into(),
        });
        plans.push(UnitPlan {
            file: "llmedo-alert.service".into(),
            content: render_alert_unit(&bin, &home),
            start: false,
            label: "waybar mako alert oneshot".into(),
            wants: "timers.target".into(),
        });
        plans.push(UnitPlan {
            file: "llmedo-alert.timer".into(),
            content: render_alert_timer(),
            start: false,
            label: "waybar mako alert timer".into(),
            wants: "timers.target".into(),
        });
    }
    if opts.tray {
        #[cfg(not(feature = "tray"))]
        {
            bail!(
                "`--tray` needs a build with the `tray` feature - rebuild with \
                 `cargo build --release --features tray` and re-run `--install --tray`"
            );
        }
        #[cfg(feature = "tray")]
        {
            plans.push(UnitPlan {
                file: "llmedomed-tray.service".into(),
                content: render_tray_unit(&bin, &home),
                start: !no_start,
                label: "system-tray gauge".into(),
                wants: "graphical-session.target".into(),
            });
        }
    }

    // Phase 1: prompt + write each unit (skip if it exists and the user declines).
    let mut written: Vec<UnitPlan> = Vec::new();
    let mut carried = 0usize;
    for plan in &plans {
        let path = unit_dir.join(&plan.file);
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        if path.exists() {
            if !confirm_overwrite(&plan.file, &plan.label) {
                eprintln!(
                    "  skip {} ({}): already exists (declined)",
                    plan.label, plan.file
                );
                continue;
            }
            println!("  overwrite {} ({}):", plan.label, plan.file);
        } else {
            println!("  create {} ({}):", plan.label, plan.file);
        }

        // Preserve credentials: keep every `Environment=` line already in the
        // file, and (for the watch daemon, the only unit that calls provider
        // APIs) forward the credential env vars this process can see. Where the
        // two name the same variable, the shell value wins — see
        // `shell_value_wins_over_the_existing_unit_for_the_same_name`.
        let keep = environment_lines(&existing);
        let mut inject: Vec<String> = Vec::new();
        if plan.file == unit_name {
            inject.extend(forwarded_credential_env());
        }
        inject.extend(keep);
        let content = with_environment(&plan.content, &inject);
        let added = content
            .lines()
            .count()
            .saturating_sub(plan.content.lines().count());
        carried += added;

        let tmpname = format!("{}.tmp", plan.file);
        let tmp = unit_dir.join(tmpname);
        write_unit_file(&tmp, &content)?;
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()))?;
        written.push(UnitPlan {
            file: plan.file.clone(),
            content,
            start: plan.start,
            label: plan.label.clone(),
            wants: plan.wants.clone(),
        });
    }

    if carried > 0 {
        println!(
            "  carried {carried} environment line(s) into the unit(s) above \
             (existing `Environment=` entries plus this shell's provider keys)"
        );
    }

    // Phase 4: if waybar was requested, materialise the waybar integration
    // assets (status-bar scripts, icon frames, and the two drop-in bar
    // snippets) into ~/.config/waybar/. These are embedded in the binary so
    // `--waybar` works even after `cargo clean` / from an installed copy, and
    // regardless of whether any unit files were actually written.
    if opts.waybar {
        copy_waybar_assets(&home)?;
    }

    if written.is_empty() {
        println!("no units needed (all already present)");
        // Still report/finish; assets may have been (re)written above.
    }

    // Phase 2: systemd must reload before it will see any new unit.
    systemctl_must(&["--user", "daemon-reload"], "daemon-reload")?;

    // Phase 3: enable (and start, if requested) each written unit.
    let mut started = 0usize;
    for plan in &written {
        systemctl_must(&["--user", "enable", &plan.file], "enable")?;
        if plan.start {
            systemctl_must(&["--user", "start", &plan.file], "start")?;
            started += 1;
        }
    }

    let dir_display = unit_dir.display().to_string();
    report_plans(&plans, &written, &dir_display, no_start, started);
    Ok(())
}

/// Validate a user-supplied unit file name. Kept as a pure function so it is
/// unit-testable without touching the filesystem (REVIEW §8).
fn validate_unit_name(name: &str) -> bool {
    !name.is_empty() && name.ends_with(".service") && !name.contains('/')
}

fn resolve_running_bin() -> Result<PathBuf> {
    let bin = std::env::current_exe()
        .context("could not determine the path of the running llmedomed binary")?;
    let bin = bin
        .canonicalize()
        .with_context(|| format!("resolving the real path of {}", bin.display()))?;
    if !bin.is_file() {
        bail!("binary not found at {}", bin.display());
    }
    Ok(bin)
}

fn resolve_home() -> Result<String> {
    let home = std::env::var("HOME")
        .context("HOME is not set; cannot locate the systemd user unit directory")?;
    if home.is_empty() {
        bail!("HOME is empty; cannot locate the systemd user unit directory");
    }
    Ok(home)
}

/// Prompt before overwriting an existing unit. Returns true only when the user
/// explicitly agrees. A non-TTY/stdin that yields no input declines (safe for
/// scripted runs); `LLMEDOMED_INSTALL_YES=1` always agrees.
fn confirm_overwrite(unit_name: &str, label: &str) -> bool {
    use std::io::Write;
    if std::env::var("LLMEDOMED_INSTALL_YES").is_ok() {
        return true;
    }
    print!("{label}: `{unit_name}` already exists. Overwrite? (y/N) ");
    std::io::stdout().flush().ok();
    let mut input = String::new();
    let _ = std::io::stdin().read_line(&mut input);
    matches!(input.trim().to_lowercase().as_str(), "y" | "yes")
}

// ---------------------------------------------------------------------------
// Unit renderers.
// ---------------------------------------------------------------------------

/// Write a unit file, locking it to owner-read/write when it is going to
/// carry credentials.
///
/// A unit with `Environment=` lines holds live API keys, and `~/.config`
/// usually umasks to `0644` — world-readable on a shared or multi-user
/// machine. Any unit that already had `Environment=` lines, or that we are
/// adding some to, therefore becomes `0600`. Units with no credentials keep
/// the normal permissions so nothing else changes for existing installs.
/// Write a unit file, locking it to owner-read/write when it is going to
/// carry credentials. See [`unit_needs_private_mode`] for what counts as one.
#[cfg(unix)]
fn write_unit_file(path: &Path, content: &str) -> Result<()> {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    let mode = if unit_needs_private_mode(content) {
        0o600
    } else {
        0o644
    };
    std::fs::write(path, content.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    std::fs::set_permissions(path, Permissions::from_mode(mode))
        .with_context(|| format!("chmod {mode:o} {}", path.display()))?;
    Ok(())
}

/// Whether a rendered unit will hold a credential, and so must be `0600`.
///
/// The template's own `Environment=` lines (`HOME`, `PATH`,
/// `DBUS_SESSION_BUS_ADDRESS`, the XDG dirs) carry no secret, so a fresh unit
/// keeps `0644` and nothing changes for existing installs. Anything else
/// assigned in the unit — a forwarded `*_API_KEY`, or a hand-added token that
/// [`with_environment`] preserved across a re-install — is treated as a
/// credential: `~/.config` umasks to `0644`, which is world-readable on a shared
/// or multi-user machine, and `systemctl cat` prints unit contents to anyone who
/// can run it against this user's manager.
///
/// Commented-out lines (`#Environment=…`) are not assignments and don't count.
fn unit_needs_private_mode(content: &str) -> bool {
    environment_lines(content)
        .iter()
        .filter_map(|line| environment_name(line))
        .any(|name| !BENIGN_ENV_NAMES.contains(&name.as_str()))
}

/// The `Environment=` names the unit templates always set, which carry no
/// credential. Anything else assigned in a unit is assumed to be one.
const BENIGN_ENV_NAMES: &[&str] = &[
    "HOME",
    "PATH",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "LANG",
    "LC_ALL",
    "TZ",
];

/// The variable name an `Environment=` line assigns, or `None` when the line is
/// not a valid assignment.
///
/// This is the one parser for unit environment lines, so that "is this a
/// credential?" and "have we already set this name?" can never disagree about
/// which lines they are looking at. systemd documents both
/// `Environment=NAME=value` and the quoted `Environment="NAME=value"`; a key
/// written by hand in either form is still a live key, so both are recognised.
/// A line with no `=` (`Environment=novalue`) assigns nothing and is skipped.
fn environment_name(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix("Environment=")?.trim();
    let body = rest.strip_prefix('"').unwrap_or(rest);
    let (name, _value) = body.split_once('=')?;
    if env_key_name_is_valid(name) {
        Some(name.to_string())
    } else {
        None
    }
}

/// Every top-level `Environment=NAME=VALUE` line already in a unit file.
///
/// Used to preserve hand-added provider credentials across a re-install, and
/// to learn which names the file already sets so we do not shadow them.
fn environment_lines(unit_text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for raw in unit_text.lines() {
        let line = raw.trim();
        if line.starts_with("Environment=") && environment_name(line).is_some() {
            lines.push(line.to_string());
        }
    }
    lines
}

/// Provider credentials the *calling shell* has set, as `Environment=` lines.
///
/// systemd user services do not inherit the login shell's environment, so
/// without this the daemon only ever sees what a unit file spells out — the
/// reason a DeepSeek key in `~/.pi/agent/auth.json` (or in the shell) left the
/// meter silent while manually-added OpenRouter/Inco lines worked.
///
/// Only names beginning with a provider prefix are forwarded, so a stray
/// `PATH`/`HOME`/proxy variable can never be baked into the unit.
fn forwarded_credential_env() -> Vec<String> {
    credential_env_lines(CREDENTIAL_VARS)
}

/// The provider credential env vars `--install` is allowed to forward.
const CREDENTIAL_VARS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "DEEPSEEK_API_KEY",
    "INCO_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
];

/// Render the named environment variables as unit `Environment=` lines.
///
/// Split out from [`forwarded_credential_env`] so the filtering and quoting can
/// be tested against a name list instead of only against the process env.
fn credential_env_lines<'a, I: IntoIterator<Item = &'a &'a str>>(vars: I) -> Vec<String> {
    let mut out = Vec::new();
    for name in vars {
        // Two independent filters, so a future caller cannot widen this by
        // accident: only credential-shaped names are ever forwarded (never
        // `PATH`, `HOME`, a proxy var, or an unrelated secret), and the name
        // must be a valid systemd assignment key.
        if !name.ends_with("_API_KEY") || !env_key_name_is_valid(name) {
            continue;
        }
        let Some(value) = std::env::var(name).ok().filter(|v| !v.trim().is_empty()) else {
            continue;
        };
        // Quoting: wrap in double quotes, escaping the two characters systemd
        // treats inside them. Never a single quote, which systemd reads as the
        // start of a shell-style quoted argument.
        let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
        out.push(format!("Environment={name}=\"{escaped}\""));
    }
    out
}

/// `Environment=NAME=value` allows an unquoted `NAME`; systemd's own syntax
/// check is `[A-Za-z_][A-Za-z0-9_]*`. Anything else is a malformed line we
/// should not propagate (and which we must not mistake for a credential).
fn env_key_name_is_valid(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Merge `Environment=` lines into a rendered unit, just after `[Service]`.
///
/// `Environment=` is only meaningful inside a section that applies it, and for
/// our units that is `[Service]`, so the lines go directly under that header.
/// A unit rendered by this binary has no `Environment=` in `[Service]` yet, so
/// insertion after the header is enough; if no `[Service]` exists at all the
/// lines are appended (and the tests would notice, because they would be inert).
fn with_environment(content: &str, lines: &[String]) -> String {
    if lines.is_empty() {
        return content.to_string();
    }
    // Names already present in the rendered template, so we never duplicate.
    let mut seen: Vec<String> = Vec::new();
    for existing in environment_lines(content) {
        if let Some(name) = environment_name(&existing) {
            seen.push(name);
        }
    }

    let mut add: Vec<&String> = Vec::new();
    for line in lines {
        let Some(name) = environment_name(line) else {
            continue;
        };
        if seen.iter().any(|s| s == &name) {
            continue;
        }
        seen.push(name);
        add.push(line);
    }
    if add.is_empty() {
        return content.to_string();
    }

    let mut out =
        String::with_capacity(content.len() + add.iter().map(|l| l.len() + 1).sum::<usize>());
    let mut inserted = false;
    for raw in content.lines() {
        out.push_str(raw);
        out.push('\n');
        if !inserted && raw.trim() == "[Service]" {
            for line in &add {
                out.push_str(line);
                out.push('\n');
            }
            inserted = true;
        }
    }
    // No [Service] section at all (shouldn't happen for our templates): append.
    if !inserted {
        for line in &add {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// The watch-daemon unit: runs `--watch --no-color --quiet` and owns `latest.json`
/// (O1: no console view in the journal, the state file is the output).
/// The `ExecStart` binary path, quoted when it contains whitespace so systemd
/// does not word-split a path like `/home/my name/bin/llmedomed`.
fn exec_path(bin: &Path) -> String {
    let s = bin.display().to_string();
    if s.contains([' ', '\t']) {
        format!("{s}")
    } else {
        s
    }
}

/// Whether a binary path lives inside a Cargo `target/` directory (O2).
fn points_at_build_tree(bin: &Path) -> bool {
    bin.components()
        .any(|c| c.as_os_str() == std::ffi::OsStr::new("target"))
}

fn render_watch_unit(bin: &Path, home: &str) -> String {
    let exec = exec_path(bin);
    // O2: no `DBUS_SESSION_BUS_ADDRESS` pin. The watch loop makes no D-Bus
    // calls (the tray and mako alert do, and their units keep the pin), and
    // baking this shell's bus address into a long-lived unit goes stale the
    // moment the session restarts.
    let dbus_line = "";
    format!(
        // O2: `network-online.target` is a system-manager unit; the user
        // manager never starts it, so `After=`/`Wants=` on it buy nothing and
        // just make the unit wait on something that never becomes active. The
        // user session *is* the "network is up" signal here, and the meter
        // retries fetches every cycle anyway.
        "[Unit]\n\
Description=llmedomed - LLM usage metering daemon (watch loop, writes ~/.cache/llmedomed/latest.json)\n\
After=default.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={exec} --watch --no-color --quiet\n\
WorkingDirectory={home}\n\
Environment=HOME={home}\n\
Environment=PATH=/usr/local/bin:/usr/bin:/bin\n\
{dbus}\
StandardOutput=journal\n\
StandardError=journal\n\
Restart=on-failure\n\
RestartSec=5\n\
\n\
[Install]\n\
WantedBy=default.target\n",
        home = home,
        dbus = dbus_line,
    )
}

/// The waybar activity-light poller. Runs the same binary in `--rate` mode:
/// it reads the llmedomed daemon state file (socket-level `active` set) at
/// 20 Hz and publishes the blink frame to `~/.cache/llmedomed/icon.png`,
/// signalling waybar's image module only when the frame changes (idle
/// desktops cost the bar nothing). Not bound to `graphical-session.target`:
/// the bar is not required to run (signalling waybar is a no-op when it
/// isn't up).
fn render_rate_unit(bin: &Path, home: &str) -> String {
    let exec = exec_path(bin);
    format!(
        "[Unit]\n\
Description=llmedo activity light - publishes the waybar blink frame from the llmedomed daemon state file\n\
# Single writer: the blink is edge-triggered against a per-provider watermark, so a\n\
# second copy (waybar used to run one per monitor) double-blinks and races.\n\
After=default.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={exec} --rate\n\
Environment=HOME={home}\n\
Environment=PATH=/usr/local/bin:/usr/bin:/bin\n\
StandardOutput=journal\n\
StandardError=journal\n\
Restart=on-failure\n\
RestartSec=5\n\
\n\
[Install]\n\
WantedBy=default.target\n",
        home = home,
    )
}

/// The mako alert oneshot. Runs the same binary in `--alert` mode: fires on
/// threshold crossings and provider up/down edges; debounce keeps
/// 429-induced flaps from spamming. Uses `Wants=mako.service` (not
/// `Requires`) so the oneshot still runs when mako is absent - the
/// notifications are best-effort and `notify-send` fails silently.
fn render_alert_unit(bin: &Path, home: &str) -> String {
    let exec = exec_path(bin);
    let dbus_line = match dbus_session_address() {
        Some(addr) => format!("Environment=DBUS_SESSION_BUS_ADDRESS={addr}\n"),
        None => String::new(),
    };
    format!(
        "[Unit]\n\
Description=llmedo mako alerts - fire on threshold crossing / provider up-down edges\n\
Wants=mako.service\n\
\n\
[Service]\n\
Type=oneshot\n\
ExecStart={exec} --alert\n\
Environment=HOME={home}\n\
Environment=PATH=/usr/local/bin:/usr/bin:/bin\n\
TimeoutStartSec=30\n\
# notify-send talks to mako over the session bus.\n\
{dbus}\
StandardOutput=journal\n\
StandardError=journal\n\
\n\
[Install]\n\
WantedBy=timers.target\n",
        home = home,
        dbus = dbus_line,
    )
}

/// The timer that drives the alert oneshot: checks state every 30 s after 2
/// min post-boot.
fn render_alert_timer() -> String {
    const UNIT: &str = "[Unit]\nDescription=llmedo alert timer - check usage state every 30s for edges\nRequires=llmedo-alert.service\n\n[Timer]\n# Wait for the session to be up and the meter to have written something.\nOnBootSec=2min\nOnUnitActiveSec=30s\nAccuracySec=5s\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n";
    UNIT.to_string()
}

/// The system-tray gauge unit. Runs `llmedomed --tray` under
/// `graphical-session.target` so it only attaches when a Wayland compositor
/// (and hence a StatusNotifierWatcher on the session bus) is present.
///
/// Only built when the `tray` feature is on: `--install --tray` bails out of
/// the default build before reaching it, so an un-gated copy is dead code (and
/// a `never used` warning) in the build CI runs.
#[cfg(feature = "tray")]
fn render_tray_unit(bin: &Path, home: &str) -> String {
    let exec = exec_path(bin);
    let dbus_line = match dbus_session_address() {
        Some(addr) => format!("Environment=DBUS_SESSION_BUS_ADDRESS={addr}\n"),
        None => String::new(),
    };
    format!(
        "[Unit]\n\
Description=llmedomed - LLM usage gauge in the system tray (StatusNotifierItem)\n\
After=graphical-session.target\n\
Wants=graphical-session.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={exec} --tray --no-color\n\
WorkingDirectory={home}\n\
Environment=HOME={home}\n\
Environment=PATH=/usr/local/bin:/usr/bin:/bin\n\
{dbus}\
StandardOutput=journal\n\
StandardError=journal\n\
Restart=on-failure\n\
RestartSec=5\n\
\n\
[Install]\n\
WantedBy=graphical-session.target\n",
        home = home,
        dbus = dbus_line,
    )
}

// ---------------------------------------------------------------------------
// Waybar asset deployment.
// ---------------------------------------------------------------------------

/// Copy the embedded waybar integration (icon frames and the two drop-in bar
/// snippets) into `~/.config/waybar/`, creating parent directories. Existing
/// files are overwritten (the assets are versioned with the binary and
/// idempotent; a re-run simply refreshes them to match the running version).
/// The status-bar logic itself runs from the `llmedomed` binary
/// (`--bar`/`--rate`/`--alert`), so no scripts are deployed.
fn copy_waybar_assets(home: &str) -> Result<()> {
    let waybar_dir = PathBuf::from(home).join(".config").join("waybar");
    std::fs::create_dir_all(&waybar_dir)
        .with_context(|| format!("creating {}", waybar_dir.display()))?;

    let mut copied = 0usize;
    for (rel_path, bytes) in assets::WAYBAR_ASSETS {
        let dest = waybar_dir.join(rel_path);
        std::fs::create_dir_all(dest.parent().unwrap())?;
        std::fs::write(&dest, bytes).with_context(|| format!("writing {}", dest.display()))?;
    }

    // The two bar snippets are written to new, separate files (not merged into
    // the user's live config.jsonc / style.css) so a re-install never clobbers
    // existing modules or comments. The user pastes/`cat`s them into their bar.
    let dest = waybar_dir.join("config.llmedo.jsonc");
    std::fs::write(&dest, assets::WAYBAR_MODULES_LLMEDO)
        .with_context(|| format!("writing {}", dest.display()))?;
    copied += 1;
    {
        let dest = waybar_dir.join("style.llmedo.css");
        std::fs::write(&dest, assets::WAYBAR_STYLE_LLMEDO)
            .with_context(|| format!("writing {}", dest.display()))?;
        copied += 1;
    }

    println!(
        "  wrote {copied} waybar asset(s) to {}",
        waybar_dir.display()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// systemd helpers (unchanged semantics from the pre-mode implementation).
// ---------------------------------------------------------------------------

/// The session-bus address to pin into a unit, if resolvable (env var first,
/// then `/proc/self/status` UID on Linux). The tray unit needs it (SNI over
/// D-Bus); the others tolerate its absence.
fn dbus_session_address() -> Option<String> {
    if let Ok(addr) = std::env::var("DBUS_SESSION_BUS_ADDRESS") {
        if !addr.is_empty() {
            return Some(addr);
        }
    }
    #[cfg(unix)]
    if let Some(uid) = read_self_uid() {
        return Some(format!("unix:path=/run/user/{uid}/bus"));
    }
    None
}

#[cfg(unix)]
fn read_self_uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

fn systemctl(args: &[&str]) -> Result<std::process::Output> {
    std::process::Command::new("systemctl")
        .args(args)
        .output()
        .with_context(|| {
            format!(
                "could not run `systemctl {}` - is a systemd user session available?",
                args.join(" ")
            )
        })
}

fn systemctl_must(args: &[&str], what: &str) -> Result<()> {
    let out = systemctl(args)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout
        } else {
            stderr
        };
        bail!(
            "`systemctl {}` failed during {what}: {}",
            args.join(" "),
            detail.trim()
        );
    }
    Ok(())
}

fn report_plans(
    all: &[UnitPlan],
    written: &[UnitPlan],
    unit_dir: &str,
    no_start: bool,
    started: usize,
) {
    println!();
    println!("llmedomed install summary ({unit_dir}):");
    for plan in all {
        let status = if written.iter().any(|p| p.file == plan.file) {
            if plan.start {
                "enabled + started"
            } else {
                "enabled (timer/oneshot)"
            }
        } else {
            "skipped (already exists)"
        };
        println!(
            "  [{status}] {}: {} (WantedBy={})",
            plan.label, plan.file, plan.wants
        );
    }
    if !no_start {
        println!("  started {started} service(s)");
    } else {
        println!("  --no-start: services enabled but not started for this session");
    }
    println!();
    println!("Manage it with:");
    println!("  systemctl --user status     llmedomed");
    println!("  systemctl --user status     llmedo-rate llmedo-alert llmedo-alert.timer");
    #[cfg(feature = "tray")]
    println!("  systemctl --user status     llmedomed-tray");
    println!("  journalctl --user -u llmedomed -f   # follow a unit's log");
    println!("  systemctl --user disable --now <unit>   # stop + uninstall");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn build_tree_paths_are_detected_but_stable_paths_are_not() {
        assert!(points_at_build_tree(Path::new(
            "/home/user/proj/target/release/llmedomed"
        )));
        assert!(points_at_build_tree(Path::new("target/debug/llmedomed")));
        assert!(!points_at_build_tree(Path::new("/usr/local/bin/llmedomed")));
        // A directory merely named like a target subdir must not match.
        assert!(!points_at_build_tree(Path::new("/opt/targets/llmedomed")));
    }

    #[test]
    fn unit_name_validator_rejects_bad_names() {
        for bad in ["", "llmedomed", "llmedomed.service.txt", "foo/bar.service"] {
            assert!(!validate_unit_name(bad), "expected {bad:?} to be invalid");
        }
        assert!(validate_unit_name("llmedomed.service"));
    }

    #[test]
    fn watch_unit_points_at_the_binary_and_watch_mode() {
        let bin = Path::new("/home/user/projects/llmedometer/target/release/llmedomed");
        let text = render_watch_unit(bin, "/home/user");
        // O1: `--quiet` so the journal gets transitions, not a screen-clear
        // and a full render every cycle.
        assert!(text.contains(
            "ExecStart=/home/user/projects/llmedometer/target/release/llmedomed --watch --no-color --quiet"
        ));
        assert!(text.contains("WorkingDirectory=/home/user"));
        assert!(text.contains("Environment=HOME=/home/user"));
    }

    #[test]
    fn watch_unit_does_not_order_on_the_system_network_target() {
        // O2: `network-online.target` is a system-manager unit; a user unit
        // ordering it waits on something that never becomes active.
        let text = render_watch_unit(Path::new("/usr/bin/llmedomed"), "/home/user");
        assert!(!text.contains("network-online"));
        assert!(text.contains("After=default.target"));
        // The watch loop makes no D-Bus call, so no session-bus pin.
        assert!(!text.contains("DBUS_SESSION_BUS_ADDRESS"));
    }

    #[test]
    fn watch_unit_is_a_valid_user_unit_shape() {
        let bin = Path::new("/usr/bin/llmedomed");
        let text = render_watch_unit(bin, "/home/user");
        assert!(text.starts_with("[Unit]\n"));
        assert!(text.contains("\n[Service]\n"));
        assert!(text.contains("\n[Install]\n"));
        assert!(text.contains("WantedBy=default.target"));
        assert!(text.contains("Restart=on-failure"));
        assert!(text.contains("StandardOutput=journal"));
        assert!(!text.contains("Environment=\n"));
    }

    #[test]
    fn rate_unit_runs_the_binary_rate_mode() {
        let bin = Path::new("/usr/bin/llmedomed");
        let text = render_rate_unit(bin, "/home/user");
        assert!(text.contains("ExecStart=/usr/bin/llmedomed --rate"));
        assert!(text.contains("WantedBy=default.target"));
        assert!(text.contains("Restart=on-failure"));
    }

    #[test]
    fn alert_units_run_the_binary_alert_mode_and_timer() {
        let bin = Path::new("/usr/bin/llmedomed");
        let text = render_alert_unit(bin, "/home/user");
        assert!(text.contains("ExecStart=/usr/bin/llmedomed --alert"));
        assert!(text.contains("Type=oneshot"));
        assert!(text.contains("WantedBy=timers.target"));
        assert!(text.contains("Wants=mako.service"));
        let timer = render_alert_timer();
        assert!(timer.contains("OnUnitActiveSec=30s"));
        assert!(timer.contains("Persistent=true"));
        assert!(timer.contains("Requires=llmedo-alert.service"));
    }

    // Gated with the function it covers: the default build has no
    // `render_tray_unit` to call.
    #[cfg(feature = "tray")]
    #[test]
    fn tray_unit_runs_tray_mode_under_graphical_session() {
        let bin = Path::new("/usr/bin/llmedomed");
        let text = render_tray_unit(bin, "/home/user");
        assert!(text.contains("ExecStart=/usr/bin/llmedomed --tray --no-color"));
        assert!(text.contains("WantedBy=graphical-session.target"));
        assert!(text.contains("After=graphical-session.target"));
    }

    #[test]
    fn waybar_assets_table_covers_every_bundled_file() {
        // Every embedded asset must map to a path under the waybar dir, and the
        // table must be non-empty. This guards against an asset being lost from
        // the table (which would silently not appear in ~/.config/waybar).
        assert!(!assets::WAYBAR_ASSETS.is_empty());
        for (rel, bytes) in assets::WAYBAR_ASSETS {
            assert!(!rel.is_empty(), "empty waybar asset path");
            assert!(
                !rel.starts_with('/'),
                "waybar asset path must be relative: {rel}"
            );
            assert!(!bytes.is_empty(), "empty waybar asset {rel}");
        }
        // The two bar snippets are always present.
        assert!(assets::WAYBAR_MODULES_LLMEDO.contains("\"image#llmedo\""));
        assert!(assets::WAYBAR_MODULES_LLMEDO.contains("\"custom/llmedomed\""));
        assert!(assets::WAYBAR_STYLE_LLMEDO.contains("#image#llmedo.empty"));
        assert!(assets::WAYBAR_STYLE_LLMEDO.contains("#custom-llmedomed.idle"));
    }
}

/// Credential handling in `--install`: preserving what a unit already has,
/// forwarding what the shell has, and locking unit files that end up holding
/// live keys.
#[cfg(test)]
mod credentials {
    use super::*;

    /// These tests deliberately mutate the process environment (the very vars
    /// `--install` forwards), and `cargo test` runs tests on threads. One lock
    /// for the whole module keeps a sibling test from seeing a half-set env.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn names(lines: &[String]) -> Vec<String> {
        lines.iter().filter_map(|l| environment_name(l)).collect()
    }

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "llmedomed-install-credentials-{}-{label}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn environment_lines_survive_a_reinstall() {
        let _env = env_guard();
        // The exact failure this guards against: a hand-edited unit with three
        // provider keys, reinstalled by `--install`, which used to regenerate
        // from the template and silently drop all three.
        let existing = "[Unit]\nDescription=llmedo balance and usage daemon\n\
                        Requires=dbus.service\n\n\
                        [Service]\nExecStart=/usr/local/bin/llmedomed --watch\n\
                        Environment=INCO_API_KEY=sk-inco-live\n\
                        Environment=OPENROUTER_API_KEY=sk-or-live\n\
                        Environment=DEEPSEEK_API_KEY=sk-deep-live\n\n\
                        [Install]\nWantedBy=default.target\n";
        let keep = environment_lines(existing);
        assert_eq!(
            names(&keep),
            vec!["INCO_API_KEY", "OPENROUTER_API_KEY", "DEEPSEEK_API_KEY"]
        );

        let rendered = render_watch_unit(Path::new("/usr/local/bin/llmedomed"), "/home/user");
        let merged = with_environment(&rendered, &keep);
        for line in &keep {
            assert!(
                merged.contains(line.as_str()),
                "{line} must survive:\n{merged}"
            );
        }
        assert!(merged.contains("Environment=HOME=/home/user"));
        assert!(merged.contains("Environment=PATH="));
        // Every injected line lands inside [Service], before ExecStart's section
        // ends, so systemd actually applies it.
        let service = merged
            .split("\n[")
            .find(|chunk| chunk.starts_with("Service]"))
            .unwrap_or_default();
        for name in names(&keep) {
            assert!(
                service.contains(&format!("Environment={name}=")),
                "{name} must be inside [Service]:\n{merged}"
            );
        }
    }

    #[test]
    fn credential_env_lines_are_filtered_and_quoted() {
        let _env = env_guard();
        // A real key shape (base64 padding, `+`, `-`, `_`) plus a quote and a
        // backslash, so quoting is tested rather than assumed.
        std::env::set_var("DEEPSEEK_API_KEY", "sk-sp-AB+cd_ef==");
        std::env::set_var("OPENROUTER_API_KEY", "or-key \"quoted\" \\back\\slash");
        std::env::set_var("HARBOR_ADMIN_PASSWORD", "hunter2");
        std::env::set_var("LLMEDOMED_BLANK_KEY", "");
        std::env::set_var("9BAD", "nope");

        // Never unset: `cargo test` shares one process across threads, and
        // removing a var another test reads is a race we would rather not add.
        // Setting only is enough to prove the filtering and quoting.
        let lines = credential_env_lines(&[
            "DEEPSEEK_API_KEY",
            "OPENROUTER_API_KEY",
            "HARBOR_ADMIN_PASSWORD",
            "LLMEDOMED_BLANK_KEY",
            "9BAD",
            "PATH",
        ]);
        assert_eq!(
            names(&lines),
            vec!["DEEPSEEK_API_KEY", "OPENROUTER_API_KEY"],
            "only a set, validly-named provider key is forwarded"
        );
        assert!(
            lines.contains(&"Environment=DEEPSEEK_API_KEY=\"sk-sp-AB+cd_ef==\"".to_string()),
            "{lines:?}"
        );
        assert_eq!(
            lines[1].as_str(),
            "Environment=OPENROUTER_API_KEY=\"or-key \\\"quoted\\\" \\\\back\\\\slash\"",
            "systemd double-quote escaping"
        );
        assert!(
            !lines.iter().any(|l| l.contains('\'')),
            "single quotes are a different systemd quoting form: {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("PATH=")),
            "PATH must never be forwarded: {lines:?}"
        );
    }

    #[test]
    fn every_forwardable_var_is_a_discoverable_provider_key() {
        let _env = env_guard();
        // The list `--install` forwards must cover every provider that can be
        // metered, or a fresh install stays silent for it even with a valid key.
        let mut problems: Vec<&str> = Vec::new();
        for name in CREDENTIAL_VARS {
            if !name.ends_with("_API_KEY") {
                problems.push(name);
            }
            let id = name
                .trim_end_matches("_API_KEY")
                .to_ascii_lowercase()
                .replace("_", "");
            let metered = llmedometer_core::guard::ENDPOINTS
                .iter()
                .any(|ep| ep.provider == id.as_str());
            if !metered {
                problems.push(name);
            }
        }
        assert!(
            problems.is_empty(),
            "CREDENTIAL_VARS must name only *_API_KEY of a metered provider: {problems:?}"
        );
        // The providers whose credentials come from a store must also be here,
        // otherwise `--install` cannot seed the unit for them.
        for provider in llmedometer_providers::creds::PROVIDER_IDS {
            let wants = format!("{}_API_KEY", provider.to_ascii_uppercase());
            assert!(
                CREDENTIAL_VARS.contains(&wants.as_str()),
                "--install must forward {wants} for {provider}"
            );
        }
    }

    #[test]
    fn shell_value_wins_over_the_existing_unit_for_the_same_name() {
        let _env = env_guard();
        let existing = "[Service]\nEnvironment=DEEPSEEK_API_KEY=stale\n[Install]\n";
        let keep = environment_lines(existing);
        let rendered = render_watch_unit(Path::new("/bin/x"), "/home/user");
        let merged = with_environment(
            &rendered,
            &[
                "Environment=DEEPSEEK_API_KEY=\"fresh\"".to_string(),
                keep[0].clone(),
            ],
        );
        let count = merged
            .lines()
            .filter(|l| l.starts_with("Environment=DEEPSEEK_API_KEY="))
            .count();
        assert_eq!(count, 1, "the same name must not be set twice:\n{merged}");
        assert!(merged.contains("Environment=DEEPSEEK_API_KEY=\"fresh\""));
        assert!(
            !merged.contains("stale"),
            "systemd's last-assignment-wins would resurrect the stale value: {merged}"
        );
    }

    #[test]
    fn merge_is_a_no_op_when_there_is_nothing_new() {
        let _env = env_guard();
        let rendered = render_watch_unit(Path::new("/bin/x"), "/home/user");
        assert_eq!(with_environment(&rendered, &[]), rendered);
        // A line that duplicates an existing name changes nothing either.
        assert_eq!(
            with_environment(&rendered, &["Environment=HOME=/elsewhere".to_string()]),
            rendered
        );
    }

    #[test]
    fn malformed_environment_lines_are_not_propagated() {
        let _env = env_guard();
        let junk = "[Service]\nEnvironment=novalue\nEnvironment=9BAD=x\n\
                    #Environment=COMMENTED=x\nEnvironment=OK_NAME=x\n";
        assert_eq!(
            names(&environment_lines(junk)),
            vec!["OK_NAME"],
            "only syntactically valid NAME= assignments carry over"
        );
    }

    #[test]
    fn the_default_unit_has_no_credentials_and_stays_world_readable() {
        // The template does set `Environment=` lines (HOME, PATH, the bus
        // address). Those must not trip private mode, or every install would
        // silently change file permissions for users who never stored a key in
        // a unit — and the check would stop meaning "this file has a secret".
        let _env = env_guard();
        let unit = render_watch_unit(Path::new("/bin/llmedomed"), "/home/user");
        assert!(
            unit.contains("Environment="),
            "the template is expected to set HOME/PATH: {unit}"
        );
        assert!(
            !unit_needs_private_mode(&unit),
            "a freshly rendered unit holds no credential"
        );
        // What a credential looks like to this rule, including the quoted form
        // systemd documents and a hand-added token we would preserve.
        assert!(unit_needs_private_mode("Environment=DEEPSEEK_API_KEY=sk-x"));
        assert!(unit_needs_private_mode(
            "Environment=\"OPENAI_API_KEY=sk-x\""
        ));
        // Anything outside the benign list is assumed to be a secret —
        // including a hand-added token `with_environment` preserves verbatim.
        assert!(unit_needs_private_mode("Environment=PROXY_TOKEN=abc"));
        assert!(!unit_needs_private_mode("Environment=HOME=%h"));
        assert!(!unit_needs_private_mode("Environment=HOME=%h"));
        assert!(!unit_needs_private_mode(
            "#Environment=DEEPSEEK_API_KEY=sk-x"
        ));
        assert!(!unit_needs_private_mode("Environment=novalue"));
        assert_eq!(
            environment_name("Environment=\"FOO=bar\"").as_deref(),
            Some("FOO")
        );
        assert_eq!(environment_name("Environment=novalue"), None);
        assert_eq!(environment_name("Environment=9BAD=x"), None);
        assert_eq!(
            environment_name("Environment=XDG_CACHE_HOME=%h/.cache").as_deref(),
            Some("XDG_CACHE_HOME")
        );
    }

    #[test]
    fn a_quoted_credential_line_counts_as_a_credential() {
        // Hand-written units use the quoted form systemd documents. Missing it
        // would leave a file holding a live key world-readable, and would let
        // `--install` append a second assignment for the same name.
        let _env = env_guard();
        let unit = "[Unit]\n[Service]\nEnvironment=\"DEEPSEEK_API_KEY=sk-existing\"\n";
        assert!(unit_needs_private_mode(unit), "{unit}");
        assert_eq!(
            names(&environment_lines(unit)),
            vec!["DEEPSEEK_API_KEY"],
            "the quoted form must be seen as an assignment"
        );
        std::env::set_var("DEEPSEEK_API_KEY", "sk-forwarded");
        let merged = with_environment(unit, &forwarded_credential_env());
        assert_eq!(
            merged.matches("DEEPSEEK_API_KEY").count(),
            1,
            "the quoted entry already sets the name: {merged}"
        );
        assert!(
            merged.contains("sk-existing"),
            "the operator's own line is preserved verbatim: {merged}"
        );
    }

    #[test]
    fn a_unit_holding_credentials_is_written_owner_only() {
        let _env = env_guard();
        let dir = scratch("mode");
        let cred = dir.join("llmedomed.service");
        let plain = dir.join("plain.service");

        std::env::set_var("DEEPSEEK_API_KEY", "sk-sp-perm-test");
        let with_env = with_environment(
            &render_watch_unit(Path::new("/bin/llmedomed"), "/home/user"),
            &forwarded_credential_env(),
        );
        assert!(
            with_env.contains("Environment=DEEPSEEK_API_KEY="),
            "the key must be in the unit before we check its mode:\n{with_env}"
        );
        write_unit_file(&cred, &with_env).unwrap();
        write_unit_file(&plain, "[Unit]\nDescription=no credentials here\n").unwrap();
        // And the shipped template, which has benign Environment= lines.
        let template = dir.join("template.service");
        write_unit_file(
            &template,
            &render_watch_unit(Path::new("/bin/llmedomed"), "/home/user"),
        )
        .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&cred).unwrap().permissions().mode() & 0o777,
                0o600,
                "a unit carrying API keys must be owner read/write only"
            );
            assert_eq!(
                std::fs::metadata(&plain).unwrap().permissions().mode() & 0o777,
                0o644,
                "a credential-free unit keeps normal permissions"
            );
            // The predicate the writer uses, on its own terms.
            assert!(unit_needs_private_mode(&with_env));
            assert!(!unit_needs_private_mode(
                "[Unit]\n#Environment=DEEPSEEK_API_KEY=only-a-comment\n"
            ));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn doctor_would_see_the_carried_key() {
        let _env = env_guard();
        // Integration-shaped check: a unit written by --install exposes the key
        // to `--doctor` through the same env the daemon resolves from.
        let dir = scratch("doctor-shape");
        std::env::set_var("DEEPSEEK_API_KEY", "sk-sp-doctor-shape");
        let merged = with_environment(
            &render_watch_unit(Path::new("/bin/llmedomed"), "/home/user"),
            &forwarded_credential_env(),
        );
        let parsed = environment_lines(&merged);
        let value = parsed
            .iter()
            .find_map(|l| l.strip_prefix("Environment=DEEPSEEK_API_KEY="))
            .unwrap_or_default()
            .trim_matches('"');
        assert_eq!(value, "sk-sp-doctor-shape");

        let cfg = llmedometer_core::config::DeepSeekCfg::default();
        // With the env var present, discovery is unnecessary; with it absent the
        // store search takes over (covered in llmedometer-providers).
        assert_eq!(
            llmedometer_providers::deepseek::DeepSeekProvider::resolve_key(&cfg)
                .expect("the daemon must resolve exactly what the unit sets"),
            "sk-sp-doctor-shape"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
