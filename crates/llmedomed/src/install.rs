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
    let mut written: Vec<&UnitPlan> = Vec::new();
    for plan in &plans {
        let path = unit_dir.join(&plan.file);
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
        let tmpname = format!("{}.tmp", plan.file);
        let tmp = unit_dir.join(tmpname);
        std::fs::write(&tmp, plan.content.as_bytes())
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()))?;
        written.push(plan);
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

/// The watch-daemon unit: runs `--watch --no-color` and owns `latest.json`.
fn render_watch_unit(bin: &Path, home: &str) -> String {
    let dbus_line = match dbus_session_address() {
        Some(addr) => format!("Environment=DBUS_SESSION_BUS_ADDRESS={addr}\n"),
        None => String::new(),
    };
    format!(
        "[Unit]\n\
Description=llmedomed - LLM usage metering daemon (watch loop, writes ~/.cache/llmedomed/latest.json)\n\
After=network-online.target\n\
Wants=network-online.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={bin} --watch --no-color\n\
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
        bin = bin.display(),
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
    format!(
        "[Unit]\n\
Description=llmedo activity light - publishes the waybar blink frame from the llmedomed daemon state file\n\
# Single writer: the blink is edge-triggered against a per-provider watermark, so a\n\
# second copy (waybar used to run one per monitor) double-blinks and races.\n\
After=default.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={bin} --rate\n\
Environment=HOME={home}\n\
Environment=PATH=/usr/local/bin:/usr/bin:/bin\n\
StandardOutput=journal\n\
StandardError=journal\n\
Restart=on-failure\n\
RestartSec=5\n\
\n\
[Install]\n\
WantedBy=default.target\n",
        bin = bin.display(),
        home = home,
    )
}

/// The mako alert oneshot. Runs the same binary in `--alert` mode: fires on
/// threshold crossings and provider up/down edges; debounce keeps
/// 429-induced flaps from spamming. Uses `Wants=mako.service` (not
/// `Requires`) so the oneshot still runs when mako is absent - the
/// notifications are best-effort and `notify-send` fails silently.
fn render_alert_unit(bin: &Path, home: &str) -> String {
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
ExecStart={bin} --alert\n\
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
        bin = bin.display(),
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
fn render_tray_unit(bin: &Path, home: &str) -> String {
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
ExecStart={bin} --tray --no-color\n\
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
        bin = bin.display(),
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
    written: &[&UnitPlan],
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
    fn unit_name_validator_rejects_bad_names() {
        for bad in ["", "llmedomed", "llmedomed.service.txt", "foo/bar.service"] {
            assert!(!validate_unit_name(bad), "expected {bad:?} to be invalid");
        }
        assert!(validate_unit_name("llmedomed.service"));
    }

    #[test]
    fn watch_unit_points_at_the_binary_and_watch_mode() {
        let bin = Path::new("/home/ian/projects/llmedometer/target/release/llmedomed");
        let text = render_watch_unit(bin, "/home/ian");
        assert!(text.contains(
            "ExecStart=/home/ian/projects/llmedometer/target/release/llmedomed --watch --no-color"
        ));
        assert!(text.contains("WorkingDirectory=/home/ian"));
        assert!(text.contains("Environment=HOME=/home/ian"));
    }

    #[test]
    fn watch_unit_is_a_valid_user_unit_shape() {
        let bin = Path::new("/usr/bin/llmedomed");
        let text = render_watch_unit(bin, "/home/ian");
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
        let text = render_rate_unit(bin, "/home/ian");
        assert!(text.contains("ExecStart=/usr/bin/llmedomed --rate"));
        assert!(text.contains("WantedBy=default.target"));
        assert!(text.contains("Restart=on-failure"));
    }

    #[test]
    fn alert_units_run_the_binary_alert_mode_and_timer() {
        let bin = Path::new("/usr/bin/llmedomed");
        let text = render_alert_unit(bin, "/home/ian");
        assert!(text.contains("ExecStart=/usr/bin/llmedomed --alert"));
        assert!(text.contains("Type=oneshot"));
        assert!(text.contains("WantedBy=timers.target"));
        assert!(text.contains("Wants=mako.service"));
        let timer = render_alert_timer();
        assert!(timer.contains("OnUnitActiveSec=30s"));
        assert!(timer.contains("Persistent=true"));
        assert!(timer.contains("Requires=llmedo-alert.service"));
    }

    #[test]
    fn tray_unit_runs_tray_mode_under_graphical_session() {
        let bin = Path::new("/usr/bin/llmedomed");
        let text = render_tray_unit(bin, "/home/ian");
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
