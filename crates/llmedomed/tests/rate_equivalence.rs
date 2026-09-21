//! Equivalence: the Rust `--rate-step` blink state machine vs the original
//! `llmedo_rate.py` `compute()`.
//!
//! A Python driver (`tests/rate_equivalence_driver.py`) runs the same scripted
//! active-set timeline through the release binary's `--rate-step` mode and the
//! bundled Python script, and asserts the sidecar fields match at every step.
//! Both lineages start empty and advance with an explicit `now`, so all
//! deterministic sidecar fields must match exactly (state_mtime excluded —
//! it is a file property, not part of the compute contract).
//!
//! This test is the regression guard for removing the Python dependency:
//! once the scripts are deleted from `src/waybar/`, the bundled source this
//! test feeds it is what the old `llmedo-rate.service` ran.

#[cfg(unix)]
#[test]
fn rate_step_matches_python_compute() {
    let bin = std::env::var("CARGO_BIN_EXE_llmedomed").expect("cargo bin path");
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir");
    let workspace = format!("{manifest}/../..");
    let py = std::fs::read_to_string(format!(
        "{workspace}/crates/llmedomed/src/waybar/llmedo_rate.py"
    ))
    .expect("bundled llmedo_rate.py");
    let driver = format!("{manifest}/tests/rate_equivalence_driver.py");

    let out = std::process::Command::new("python3")
        .arg(&driver)
        .env("LLMEDOMED_BIN", &bin)
        .env("LLMEDO_RATE_PY", py)
        .output()
        .expect("run driver");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "rate equivalence diverged:\n{stdout}\n{stderr}"
    );
}
