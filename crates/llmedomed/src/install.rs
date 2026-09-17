//! `llmedomed --install` — install a systemd *user* service for the watch daemon
//! so the meter survives a logout and starts back up without a hand-written unit.
//!
//! What it does:
//!   1. Writes `~/.config/systemd/user/llmedomed.service` (atomic write).
//!   2. `systemctl --user daemon-reload`
//!   3. `systemctl --user enable --now llmedomed.service`
//!   4. Reports enabled/active state and the management commands.
//!
//! It installs the **watch daemon** (`--watch`), the one process that owns the
//! shared state file (`latest.json`). The lightweight display modes (waybar,
//! mako, `--serve`, `--jsonl`) are pure readers of that file and do not need
//! their own units to be useful. The unit points at the *running* binary
//! (`current_exe()`), so `--install` is correct no matter where it was built
//! or invoked from.
//!
//! `--no-start` creates + enables the unit but leaves it stopped for the
//! current session. `--unit-name` overrides the unit file name (default
//! `llmedomed.service`).

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

/// Run `--install`. `unit_name` is the target unit file name (e.g.
/// `llmedomed.service`); `start` controls whether the unit is started now
/// (`--no-start` sets this false).
pub fn run(unit_name: &str, start: bool) -> Result<()> {
    let unit_name = unit_name.trim();
    if unit_name.is_empty() {
        bail!("unit name is empty");
    }
    if !unit_name.ends_with(".service") {
        bail!("unit name `{unit_name}` does not end in `.service` (systemd requires it)");
    }

    // The binary to run: the executable that is performing the install. This
    // keeps the unit correct whether the user built with cargo, copied the
    // binary, or runs it from a symlink — we always record the real path.
    let bin = std::env::current_exe()
        .context("could not determine the path of the running llmedomed binary")?;
    let bin = bin
        .canonicalize()
        .with_context(|| format!("resolving the real path of {}", bin.display()))?;
    if !bin.is_file() {
        bail!("binary not found at {}", bin.display());
    }

    let home = std::env::var("HOME")
        .context("HOME is not set; cannot locate the systemd user unit directory")?;
    if home.is_empty() {
        bail!("HOME is empty; cannot locate the systemd user unit directory");
    }
    let unit_dir = PathBuf::from(&home)
        .join(".config")
        .join("systemd")
        .join("user");
    std::fs::create_dir_all(&unit_dir)
        .with_context(|| format!("creating {}", unit_dir.display()))?;
    let unit_path = unit_dir.join(unit_name);

    // Atomic write: temp file in the same dir, then rename over the target, so
    // a crash mid-write never leaves a truncated unit behind.
    let text = render_unit(&bin, &home);
    let replaced = unit_path.exists();
    let tmp = unit_dir.join(format!(".{unit_name}.tmp"));
    std::fs::write(&tmp, text.as_bytes()).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &unit_path).with_context(|| {
        format!(
            "renaming {} into place at {}",
            tmp.display(),
            unit_path.display()
        )
    })?;
    println!(
        "wrote {}{}",
        unit_path.display(),
        if replaced {
            " (replaced existing unit)"
        } else {
            ""
        }
    );

    // Reload so systemd sees the new unit, then enable it. `enable --now`
    // also starts it for the current session.
    systemctl_must(&["--user", "daemon-reload"], "daemon-reload")?;
    if start {
        systemctl_must(&["--user", "enable", "--now", unit_name], "enable + start")?;
    } else {
        systemctl_must(&["--user", "enable", unit_name], "enable")?;
    }

    // Report real state (is-active / is-enabled) rather than assuming.
    let active = systemctl_stdout(&["--user", "is-active", unit_name]);
    let enabled = systemctl_stdout(&["--user", "is-enabled", unit_name]);

    println!();
    println!("llmedomed user service:");
    println!("  unit:      {}", unit_path.display());
    println!("  enabled:   {enabled}");
    if start {
        println!("  active:    {active}");
        if active != "active" {
            eprintln!();
            eprintln!("  it did not come up active — inspect with:");
            eprintln!("    systemctl --user status {unit_name}");
        }
    } else {
        println!("  started:   no (used --no-start; enable it with the command below)");
    }
    println!();
    println!("Manage it with:");
    println!("  systemctl --user status    {unit_name}");
    println!("  systemctl --user restart   {unit_name}");
    println!("  systemctl --user start     {unit_name}     # start now");
    println!("  journalctl --user -u {unit_name} -f       # follow its log");
    println!("  systemctl --user disable --now {unit_name}   # stop + uninstall");
    Ok(())
}

/// Render the unit file. The DBUS session-bus address is included when we can
/// resolve it (env var first, then `/proc/self/status` UID on Linux) and
/// omitted otherwise — the watch daemon does not depend on it, so a missing
/// address must never break installation.
fn render_unit(bin: &Path, home: &str) -> String {
    let dbus_line = match dbus_session_address() {
        Some(addr) => format!("Environment=DBUS_SESSION_BUS_ADDRESS={addr}\n"),
        None => String::new(),
    };
    format!(
        "[Unit]\n\
Description=llmedomed — LLM usage metering daemon (watch loop, writes ~/.cache/llmedomed/latest.json)\n\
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

/// The session bus address to pin into the unit, if resolvable.
fn dbus_session_address() -> Option<String> {
    // 1. Trust the environment we were launched from — most accurate.
    if let Ok(addr) = std::env::var("DBUS_SESSION_BUS_ADDRESS") {
        if !addr.is_empty() {
            return Some(addr);
        }
    }
    // 2. Linux: derive from the numeric UID (/run/user/<uid>/bus).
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

/// Run `systemctl` and return the raw output. The error context explains the
/// likely cause (no systemd user session) since that is the common failure.
fn systemctl(args: &[&str]) -> Result<std::process::Output> {
    std::process::Command::new("systemctl")
        .args(args)
        .output()
        .with_context(|| {
            format!(
                "could not run `systemctl {}` — is a systemd user session available?",
                args.join(" ")
            )
        })
}

/// Run `systemctl` and fail with the stderr if it exits non-zero.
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

/// Run `systemctl`, returning trimmed stdout (empty on error) for reporting.
fn systemctl_stdout(args: &[&str]) -> String {
    match systemctl(args) {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Err(_) => String::from("unknown"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn rejects_non_service_unit_names() {
        for bad in ["", "llmedomed", "llmedomed.service.txt", "foo/bar"] {
            assert!(run(bad, true).is_err(), "expected {bad:?} to be rejected");
        }
    }

    #[test]
    fn render_unit_points_at_the_binary_and_watch_mode() {
        let bin = PathBuf::from("/home/ian/projects/llmedometer/target/release/llmedomed");
        let text = render_unit(&bin, "/home/ian");
        assert!(text.contains(
            "ExecStart=/home/ian/projects/llmedometer/target/release/llmedomed --watch --no-color"
        ));
        assert!(text.contains("WorkingDirectory=/home/ian"));
        assert!(text.contains("Environment=HOME=/home/ian"));
    }

    #[test]
    fn render_unit_is_a_valid_user_unit_shape() {
        let bin = std::path::Path::new("/usr/bin/llmedomed");
        let text = render_unit(bin, "/home/ian");
        // Must have the three required sections and be enabled under default.target.
        assert!(text.starts_with("[Unit]\n"));
        assert!(text.contains("\n[Service]\n"));
        assert!(text.contains("\n[Install]\n"));
        assert!(text.contains("WantedBy=default.target"));
        // Restart policy so a transient provider 429 never kills the daemon.
        assert!(text.contains("Restart=on-failure"));
        // Journal logging for `journalctl --user -u llmedomed`.
        assert!(text.contains("StandardOutput=journal"));
        assert!(text.contains("StandardError=journal"));
    }

    #[test]
    fn render_unit_includes_dbus_address_when_available() {
        // If the process has a session bus, pin it; otherwise the line is absent.
        // Either way the unit must remain well-formed (no empty `Environment=`).
        let bin = std::path::Path::new("/usr/bin/llmedomed");
        let text = render_unit(bin, "/home/ian");
        if let Some(addr) = dbus_session_address() {
            assert!(text.contains(&format!("Environment=DBUS_SESSION_BUS_ADDRESS={addr}")));
        }
        // Never an empty/blank Environment line.
        assert!(!text.contains("Environment=\n"));
    }
}
