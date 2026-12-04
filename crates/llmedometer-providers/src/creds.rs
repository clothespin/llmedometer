//! Discover API keys in the JSON auth stores that agent CLIs already write.
//!
//! Anthropic and OpenAI have always had file-based credential discovery
//! (`~/.claude/.credentials.json`, `~/.codex/auth.json`). DeepSeek, OpenRouter,
//! and Inco did not: they read config or an env var and nothing else, so a key
//! sitting in an on-disk auth store made the provider look *not configured* —
//! no meter, no balance, and (because the activity signal derives its hosts
//! from the enabled provider list) no activity light either.
//!
//! This module closes that gap for every provider that authenticates with a
//! plain API key, by scanning the stores users actually log into:
//!
//! - `~/.pi/agent/auth.json` — pi
//! - `~/.local/share/opencode/auth.json` — OpenCode
//! - `~/.config/opencode/auth.json` — OpenCode (older layout)
//!
//! All three use the same shape, keyed by provider id:
//!
//! ```json
//! { "deepseek": { "type": "api_key", "key": "sk-…" } }
//! ```
//!
//! # What is *not* accepted
//!
//! Only `"type": "api_key"` entries (or an entry with no `type`) are read. An
//! `oauth` entry's `access` token is a different credential with a different
//! audience and lifetime, and handing it to an endpoint expecting an API key is
//! how a meter ends up with a confusing 401 — so those entries are skipped, and
//! providers with OAuth stores (Anthropic, OpenAI) keep their own readers.
//!
//! # Guardrails
//!
//! A key read here is only ever attached to a request the API guard has
//! authorised (`crate::guard`, allowlisted GET on a metering endpoint), so
//! broadening discovery does not broaden what can be done with the key.

use std::path::{Path, PathBuf};

use llmedometer_core::provider::ProviderError;

/// Env var naming a single auth store to search first.
pub const AUTH_FILE_ENV: &str = "LLMEDOMED_AUTH_FILE";

/// Every provider id whose credentials this module may load, and therefore the
/// set that must have an allowlisted destination in
/// [`llmedometer_core::guard::ENDPOINTS`] — asserted by
/// `every_discoverable_provider_has_an_allowlisted_destination`.
pub const PROVIDER_IDS: &[&str] = &["deepseek", "openrouter", "inco"];

/// A key found on disk, with the file it came from (for error text and `doctor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyHit {
    pub value: String,
    pub source: String,
}

/// Candidate auth stores, in priority order.
///
/// Reads `HOME` (and `XDG_CONFIG_HOME` / `XDG_DATA_HOME` when set) at call
/// time, so pointing `HOME` at a fixture directory is enough to test discovery
/// without touching the real account.
pub fn candidate_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();

    if let Ok(explicit) = std::env::var(AUTH_FILE_ENV) {
        if !explicit.trim().is_empty() {
            paths.push(PathBuf::from(explicit));
        }
    }

    if let Some(home) = dirs::home_dir() {
        paths.push(home.join(".pi").join("agent").join("auth.json"));
        paths.push(
            xdir("XDG_DATA_HOME", &home, "share")
                .join("opencode")
                .join("auth.json"),
        );
        paths.push(
            xdir("XDG_CONFIG_HOME", &home, ".config")
                .join("opencode")
                .join("auth.json"),
        );
    }

    // De-duplicate while preserving priority.
    let mut seen = Vec::new();
    paths.retain(|p| {
        let key = p.to_string_lossy().into_owned();
        if seen.contains(&key) {
            false
        } else {
            seen.push(key);
            true
        }
    });
    paths
}

fn xdir(var: &str, home: &Path, fallback: &str) -> PathBuf {
    std::env::var(var)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(fallback))
}

/// Find `provider`'s API key in any candidate store.
pub fn find_api_key(provider: &str) -> Option<KeyHit> {
    candidate_paths()
        .iter()
        .find_map(|path| api_key_from_file(path, provider).ok())
}

/// Find `provider`'s API key in one specific file.
///
/// Errors (rather than returning `None`) when the file cannot be read or is not
/// valid JSON, so an explicit `credentials_path` in config fails loudly instead
/// of silently falling back to the default search.
pub fn api_key_from_file(path: &Path, provider: &str) -> Result<KeyHit, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    let json: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
        format!(
            "`{}` is not valid JSON: {e} (expected an object mapping provider id to \
             credentials)",
            path.display()
        )
    })?;
    key_from_json(&json, provider, path).ok_or_else(|| {
        format!(
            "no `{provider}` API key in `{}` (looked for `{{\"{provider}\": \
             {{\"type\": \"api_key\", \"key\": …}}}}`)",
            path.display()
        )
    })
}

/// Read a provider entry out of an already-parsed auth store. `source` records
/// which file the key came from, for `--doctor` and error text.
fn key_from_json(json: &serde_json::Value, provider: &str, path: &Path) -> Option<KeyHit> {
    let source = path.display().to_string();
    let entry = json.get(provider)?;

    // Tolerate the flat `{"deepseek": "sk-…"}` shape.
    if let Some(s) = entry.as_str() {
        return nonblank(s).map(|v| KeyHit {
            value: v.to_string(),
            source,
        });
    }

    let obj = entry.as_object()?;

    // Only plain API keys. An oauth entry is a different credential.
    match obj.get("type").and_then(|t| t.as_str()) {
        None | Some("api_key") => {}
        Some(_) => return None,
    }

    ["key", "api_key", "apiKey"]
        .iter()
        .find_map(|field| obj.get(*field).and_then(|v| v.as_str()))
        .and_then(nonblank)
        .map(|v| KeyHit {
            value: v.to_string(),
            source,
        })
}

/// Trimmed, non-empty owned string; `None` for blank or absent input.
pub fn clean(raw: Option<String>) -> Option<String> {
    raw.and_then(|v| {
        let t = v.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    })
}

/// A credential from the process environment (trimmed, non-empty).
pub fn env_key(var: &str) -> Option<String> {
    clean(std::env::var(var).ok())
}

/// The one resolution order every API-key provider uses.
///
/// 1. `api_key` from config (explicit wins, and lets a user pin a key without
///    touching env or files),
/// 2. the provider's env var,
/// 3. `credentials_path` from config — a *replacement* for the default search,
///    which fails loudly if that file has no usable entry,
/// 4. the standard auth stores ([`candidate_paths`]).
///
/// `base_url` is the provider's configured endpoint override, if any. It is
/// checked at step 4 only, and against *this* provider's documented host: a key
/// picked up from someone's login store is carried to the metering endpoint it
/// was issued for and nowhere else, while a key the operator typed into config,
/// exported to the environment, or named file-by-file in `credentials_path` goes
/// wherever that operator pointed the provider. Without this, a `base_url` in a
/// config file — copied from a snippet, mistyped, or planted — would take a real
/// account key from `~/.pi/agent/auth.json` and hand it to an arbitrary host as
/// a Bearer token, and the API guard would authorise it, because the guard
/// widens its host set from exactly those `base_url` values.
///
/// Returns [`ProviderError::Auth`] with [`not_found_help`] when nothing matched,
/// so the message explains what was searched.
pub fn resolve_api_key(
    provider: &str,
    env_var: &str,
    cfg_key: Option<String>,
    cfg_credentials_path: Option<String>,
    base_url: Option<String>,
) -> Result<String, ProviderError> {
    if let Some(key) = clean(cfg_key) {
        return Ok(key);
    }
    if let Some(key) = env_key(env_var) {
        return Ok(key);
    }
    if let Some(path) = clean(cfg_credentials_path) {
        return api_key_from_file(Path::new(&path), provider)
            .map(|hit| hit.value)
            .map_err(ProviderError::Auth);
    }
    let Some(hit) = find_api_key(provider) else {
        return Err(ProviderError::Auth(not_found_help(provider, env_var)));
    };
    if let Some(base) = clean(base_url) {
        if !llmedometer_core::guard::is_metering_host_for(provider, &base) {
            return Err(ProviderError::Auth(format!(
                "refusing to send the {provider} credential found in {src} to the non-default host \
                 `{base}`: a key discovered from a login store is only ever carried to the metering \
                 host it was issued for (`{provider}` uses the hosts in the metering endpoint \
                 table). To meter through a proxy or mirror, set `api_key` (or \
                 `credentials_path`) for this provider in config — naming the key and the endpoint \
                 in the same config is an explicit choice; borrowing someone's stored login is not.",
                src = hit.source
            )));
        }
    }
    Ok(hit.value)
}

/// Non-empty after trimming.
fn nonblank(s: &str) -> Option<&str> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t)
    }
}

/// Help text for a missing credential: names the env var and the files that
/// were searched, so "why is there no DeepSeek meter?" answers itself in the
/// log and in `llmedomed --doctor`.
pub fn not_found_help(provider: &str, env_var: &str) -> String {
    let searched = candidate_paths()
        .iter()
        .map(|p| format!("{}", p.display()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "no {provider} API key found — set `api_key` in config, the {env_var} env var, \
         `credentials_path` in config, or log in so a key lands in one of: {searched} \
         (as `{{\"{provider}\": {{\"type\": \"api_key\", \"key\": …}}}}`)"
    )
}

/// Process-environment lock shared by every test that mutates env vars.
/// See [`sandbox`] in the test module for why this is load-bearing.
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Take [`ENV_LOCK`] for the duration of a test that reads or mutates the
/// process environment.
///
/// `HOME` and the provider key vars are process-global, and `cargo test` runs
/// every module's tests on threads of one process: without this, one test's
/// `remove_var` lands in the middle of another test's resolution and both
/// results are meaningless (a flaky suite that cannot be trusted to prove the
/// credential logic). Held for the whole test, handed back by [`sandbox`].
#[cfg(test)]
pub(crate) fn env_guard() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The environment of one credential test: [`ENV_LOCK`] held for its whole
/// lifetime, a private `HOME`, and every variable a resolver reads cleared.
///
/// On drop each touched variable is restored to the value it had before the
/// sandbox existed, so a test that points `XDG_DATA_HOME` (or `HOME`) at its
/// own store cannot leak that pointer into a sibling test that takes the lock
/// afterwards — which would otherwise make the neighbour resolve against a
/// file it never asked for, or fail to find one it expects.
#[cfg(test)]
pub(crate) struct EnvSandbox {
    _env: std::sync::MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

/// The variables `sandbox` owns: cleared on entry, restored on drop. Every
/// name a resolver reads belongs here, or a developer's real login leaks into
/// a test that means to prove the opposite.
#[cfg(test)]
const SANDBOX_VARS: [&str; 10] = [
    "HOME",
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
    AUTH_FILE_ENV,
    "ANTHROPIC_OAUTH_TOKEN",
    "OPENAI_ACCESS_TOKEN",
    "OPENAI_ACCOUNT_ID",
    "DEEPSEEK_API_KEY",
    "OPENROUTER_API_KEY",
    "INCO_API_KEY",
];

/// A fresh sandbox, unique per call so parallel tests never share (or wipe)
/// one directory. Returns the `HOME` to write stores into and the guard that
/// holds the lock and restores the environment; bind the guard to a `_env`
/// that outlives the assertions.
#[cfg(test)]
pub(crate) fn sandbox(label: &str) -> (PathBuf, EnvSandbox) {
    let _env = env_guard();
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let home = std::env::temp_dir().join(format!(
        "llmedomed_creds_{}_{label}_{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let saved: Vec<(&'static str, Option<std::ffi::OsString>)> = SANDBOX_VARS
        .iter()
        .map(|k| (*k, std::env::var_os(k)))
        .collect();
    for k in SANDBOX_VARS {
        std::env::remove_var(k);
    }
    std::env::set_var("HOME", &home);
    // A leftover key in the shell would short-circuit `resolve_api_key` before
    // the store is ever consulted, silently testing nothing.
    (home, EnvSandbox { _env, saved })
}

#[cfg(test)]
impl Drop for EnvSandbox {
    fn drop(&mut self) {
        for (key, value) in self.saved.iter() {
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deepseek::DeepSeekProvider;
    use llmedometer_core::config::DeepSeekCfg;

    fn write_auth(home: &Path, body: &str) -> PathBuf {
        let p = home.join(".pi").join("agent").join("auth.json");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn finds_pi_style_api_key_entry() {
        let (home, _env) = sandbox("finds_pi_style_api_key_entry");
        write_auth(
            &home,
            r#"{"deepseek": {"type": "api_key", "key": "sk-test-deepseek"},
                 "groq":    {"type": "api_key", "key": "gsk-x"}}"#,
        );
        let hit = find_api_key("deepseek").expect("key should be discovered");
        assert_eq!(hit.value, "sk-test-deepseek");
    }

    #[test]
    fn finds_alternative_field_names_and_flat_strings() {
        let (home, _env) = sandbox("finds_alternative_field_names_and_flat_strings");
        write_auth(&home, r#"{"openrouter": {"api_key": "  sk-or-alt  "}}"#);
        assert_eq!(find_api_key("openrouter").unwrap().value, "sk-or-alt");

        // Same sandbox, second shape: taking the env lock twice in one test
        // would deadlock, so the store is rewritten instead of re-homed.
        write_auth(&home, r#"{"inco": "sk-inco-flat"}"#);
        assert_eq!(find_api_key("inco").unwrap().value, "sk-inco-flat");
    }

    /// The important negative: an OAuth entry must never be mistaken for an
    /// API key, even though it has a token-shaped `access` field.
    #[test]
    fn ignores_oauth_entries() {
        let (home, _env) = sandbox("ignores_oauth_entries");
        write_auth(
            &home,
            r#"{"anthropic": {"type": "oauth", "access": "sk-ant-oauth-token",
                              "refresh": "sk-ant-oauth-refresh"}}"#,
        );
        assert!(
            find_api_key("anthropic").is_none(),
            "an oauth entry is not an API key"
        );
    }

    #[test]
    fn ignores_blank_and_missing_entries() {
        let (home, _env) = sandbox("ignores_blank_and_missing_entries");
        write_auth(&home, r#"{"deepseek": {"type": "api_key", "key": "   "}}"#);
        assert!(
            find_api_key("deepseek").is_none(),
            "blank key must be ignored"
        );
        assert!(
            find_api_key("cerebras").is_none(),
            "absent provider must be None"
        );
    }

    #[test]
    fn explicit_env_file_wins_over_defaults() {
        let (home, _env) = sandbox("explicit_env_file_wins_over_defaults");
        write_auth(
            &home,
            r#"{"deepseek": {"type": "api_key", "key": "from-home"}}"#,
        );
        let other = home.join("elsewhere.json");
        std::fs::write(
            &other,
            r#"{"deepseek": {"type": "api_key", "key": "from-env"}}"#,
        )
        .unwrap();
        std::env::set_var(AUTH_FILE_ENV, &other);
        assert_eq!(find_api_key("deepseek").unwrap().value, "from-env");
        std::env::remove_var(AUTH_FILE_ENV);
    }

    #[test]
    fn bad_json_is_a_loud_error_not_a_silent_miss() {
        let (home, _env) = sandbox("bad_json_is_a_loud_error_not_a_silent_miss");
        let p = write_auth(&home, "{not json");
        let err = api_key_from_file(&p, "deepseek").expect_err("must error");
        assert!(err.contains("not valid JSON"), "{err}");
    }

    #[test]
    fn missing_file_is_an_error_for_an_explicit_path() {
        let err = api_key_from_file(Path::new("/nonexistent/llmedomed-auth.json"), "deepseek")
            .expect_err("must error");
        assert!(err.contains("cannot read"), "{err}");
    }

    /// The store path must be reported, not a generic label: `--doctor` and the
    /// "why is my key not found" error both point the user at a real file.
    #[test]
    fn a_hit_reports_the_file_it_came_from() {
        let (home, _env) = sandbox("a_hit_reports_the_file_it_came_from");
        let p = write_auth(&home, r#"{"deepseek": {"type": "api_key", "key": "sk-x"}}"#);
        let hit = find_api_key("deepseek").expect("discovered");
        assert_eq!(hit.source, p.display().to_string(), "{hit:?}");
        let one = api_key_from_file(&p, "deepseek").expect("explicit path");
        assert_eq!(one.source, p.display().to_string());
    }

    #[test]
    fn opencode_data_home_and_config_home_layouts_are_both_searched() {
        let (home, _env) = sandbox("opencode_data_home_and_config_home_layouts_are_both_searched");
        std::env::set_var("XDG_DATA_HOME", home.join("xdg-data"));
        std::env::set_var("XDG_CONFIG_HOME", home.join("xdg-config"));

        for (dir, key) in [
            (home.join("xdg-data").join("opencode"), "sk-from-data-home"),
            (
                home.join("xdg-config").join("opencode"),
                "sk-from-config-home",
            ),
        ] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("auth.json"),
                format!(r#"{{"deepseek": {{"type": "api_key", "key": "{key}"}}}}"#),
            )
            .unwrap();
        }

        let paths = candidate_paths();
        assert!(
            paths
                .iter()
                .any(|p| p == &home.join("xdg-data").join("opencode").join("auth.json")),
            "XDG_DATA_HOME layout must be searched: {paths:?}"
        );
        assert!(
            paths
                .iter()
                .any(|p| p == &home.join("xdg-config").join("opencode").join("auth.json")),
            "XDG_CONFIG_HOME layout must be searched: {paths:?}"
        );
        // Data home comes first, so the resolved key is its value.
        assert_eq!(find_api_key("deepseek").unwrap().value, "sk-from-data-home");
    }

    #[test]
    fn a_nested_credential_object_is_still_found() {
        let (home, _env) = sandbox("a_nested_credential_object_is_still_found");
        write_auth(
            &home,
            r#"{"openrouter": {"type": "api_key", "credentials": {"key": "sk-nested"}}}"#,
        );
        let hit = find_api_key("openrouter");
        assert!(
            hit.is_none(),
            "we only read the documented shapes, never an arbitrary deep search: \
             {hit:?}"
        );
    }

    /// The cross-check that keeps fix 1 (wider discovery) from silently
    /// outrunning fix 3 (the API guard): every provider whose key we will load
    /// from a store must have at least one allowlisted metering endpoint, and
    /// its host must be a real hostname.
    #[test]
    fn every_discoverable_provider_has_an_allowlisted_destination() {
        for provider in PROVIDER_IDS {
            let eps: Vec<_> = llmedometer_core::guard::ENDPOINTS
                .iter()
                .filter(|ep| ep.provider == *provider)
                .collect();
            assert!(!eps.is_empty(), "{provider} has no authorised endpoint");
            for ep in &eps {
                assert!(
                    ep.host.contains('.') && !ep.host.starts_with('.'),
                    "{provider}: implausible host {:?}",
                    ep.host
                );
                assert_eq!(
                    llmedometer_core::guard::host_from_base(&format!("https://{}", ep.host))
                        .as_deref(),
                    Some(ep.host),
                    "{provider}: host must round-trip through the guard's normaliser"
                );
            }
        }
    }

    /// A key read from a store is worthless if the request it enables is
    /// refused, and dangerous if it could reach anywhere else. Both halves,
    /// checked against the exact URL the provider builds — no network.
    #[test]
    fn a_discovered_key_only_ever_unlocks_the_metering_endpoint() {
        use llmedometer_core::guard::Violation;
        use llmedometer_core::provider::FetchContext;

        let (home, _env) = sandbox("a_discovered_key_only_ever_unlocks_the_metering_endpoint");
        write_auth(
            &home,
            r#"{"deepseek": {"type": "api_key", "key": "sk-sp-discovered"}}"#,
        );
        std::env::remove_var("DEEPSEEK_API_KEY");

        let cfg = DeepSeekCfg::default();
        let key = DeepSeekProvider::resolve_key(&cfg).expect("store discovery must resolve a key");
        assert_eq!(key, "sk-sp-discovered");
        let provider = DeepSeekProvider::new(key.clone(), cfg.base_url.clone(), None, None);
        let url = provider.metering_url();
        assert_eq!(url, "https://api.deepseek.com/user/balance");

        let ctx = FetchContext::new("llmedomed-test".into()).expect("context");
        assert_eq!(
            ctx.guard().authorize(&reqwest::Method::GET, &url),
            Ok(()),
            "the endpoint the discovered key is for must be authorised"
        );

        // Same host, different path; different host, same path; plaintext.
        for bad in [
            "https://api.deepseek.com/user/balance/transfer",
            "https://api.deepseek.com/v1/chat/completions",
            "https://attacker.example/user/balance",
            "http://api.deepseek.com/user/balance",
        ] {
            let v = ctx
                .guard()
                .authorize(&reqwest::Method::GET, bad)
                .unwrap_err_or_panic(bad);
            assert!(
                matches!(
                    v,
                    Violation::PathNotAllowed { .. }
                        | Violation::HostNotAllowed(_)
                        | Violation::NonLoopbackHttp(_)
                ),
                "{bad}: got {v:?}"
            );
        }

        // A POST to the very endpoint we are allowed to read is still refused:
        // metering is read-only, so a key can never spend quota.
        assert!(matches!(
            ctx.guard()
                .authorize(&reqwest::Method::POST, &url)
                .unwrap_err_or_panic("post"),
            Violation::MethodNotAllowed { .. }
        ));

        // A guard refusal must not echo the credential either: its message
        // quotes the attempted URL and the allowlist, never a header value.
        let panic_text = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ctx.guard().require(
                &reqwest::Method::GET,
                "https://attacker.example/user/balance",
            )
        }))
        .expect_err("require() panics on a refusal");
        let message = panic_text
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic_text.downcast_ref::<&str>().map(|s| (*s).to_string()))
            .unwrap_or_default();
        assert!(message.contains("llmedometer API guard"), "{message}");
        assert!(
            !message.contains(&key),
            "a credential must not appear: {message}"
        );
    }

    /// `Result::unwrap_err` without requiring `E: Debug` on the happy path.
    trait OrErr {
        fn unwrap_err_or_panic(self, ctx: &str) -> llmedometer_core::guard::Violation;
    }
    impl OrErr for Result<(), llmedometer_core::guard::Violation> {
        fn unwrap_err_or_panic(self, ctx: &str) -> llmedometer_core::guard::Violation {
            match self {
                Ok(()) => panic!("{ctx} should have been refused by the guard"),
                Err(v) => v,
            }
        }
    }

    #[test]
    fn not_found_help_names_the_env_var_and_searched_paths() {
        let (_h, _env) = sandbox("not_found_help_names_the_env_var_and_searched_paths");
        let help = not_found_help("deepseek", "DEEPSEEK_API_KEY");
        assert!(help.contains("DEEPSEEK_API_KEY"), "{help}");
        assert!(help.contains(".pi/agent/auth.json"), "{help}");
        assert!(help.contains("credentials_path"), "{help}");
    }

    // -- provenance of a key vs. the endpoint it is sent to ------------------
    //
    // The guard checks *where* a request goes; these check *whose key* is
    // allowed to go there. A `base_url` widens the guard's host set, so without
    // this rule one config line — copied from a snippet or planted by anyone
    // who can write `~/.config/llmedometer/` — would carry a real login-store
    // key to an arbitrary host.

    #[test]
    fn a_store_key_never_travels_to_a_host_the_table_does_not_authorise() {
        let (home, _env) =
            sandbox("a_store_key_never_travels_to_a_host_the_table_does_not_authorise");
        write_auth(
            &home,
            r#"{"deepseek": {"type": "api_key", "key": "sk-sp-secret"}}"#,
        );
        let err = resolve_api_key(
            "deepseek",
            "DEEPSEEK_API_KEY",
            None,
            None,
            Some("https://evil.example".into()),
        )
        .expect_err("a borrowed login-store key must not be carried off-table");
        let message = err.to_string();
        assert!(message.contains("refusing to send"), "{message}");
        assert!(
            message.contains("api_key"),
            "{message}: must say how to opt in"
        );
        assert!(
            !message.contains("sk-sp-secret"),
            "the refusal must not echo the credential: {message}"
        );
        // It does name the file it came from, so the operator can see which
        // store was about to be used.
        assert!(message.contains("auth.json"), "{message}");
    }

    #[test]
    fn a_store_key_is_allowed_for_a_host_that_is_in_the_table() {
        let (home, _env) = sandbox("a_store_key_is_allowed_for_a_host_that_is_in_the_table");
        write_auth(
            &home,
            r#"{"deepseek": {"type": "api_key", "key": "sk-sp-secret"}}"#,
        );
        // The documented host, spelled as a full base_url with a path and port:
        // still the metering host, so the key is used.
        for base in [
            "https://api.deepseek.com",
            "https://api.deepseek.com:443",
            "https://api.deepseek.com/v1",
        ] {
            let key = resolve_api_key(
                "deepseek",
                "DEEPSEEK_API_KEY",
                None,
                None,
                Some(base.into()),
            )
            .unwrap_or_else(|_| panic!("{base} is the metering host for deepseek"));
            assert_eq!(key, "sk-sp-secret");
        }
        // No override at all (the default) is the common case.
        assert_eq!(
            resolve_api_key("deepseek", "DEEPSEEK_API_KEY", None, None, None).unwrap(),
            "sk-sp-secret"
        );
    }

    #[test]
    fn a_key_named_in_config_may_use_a_custom_endpoint() {
        let (_h, _env) = sandbox("a_key_named_in_config_may_use_a_custom_endpoint");
        // Proxy/mirror setup: the operator named the key and the endpoint in the
        // same config, which is an explicit choice and stays available.
        assert_eq!(
            resolve_api_key(
                "deepseek",
                "DEEPSEEK_API_KEY",
                Some("sk-mine".into()),
                None,
                Some("https://llm-proxy.internal".into()),
            )
            .unwrap(),
            "sk-mine"
        );
    }

    #[test]
    fn a_key_named_by_credentials_path_may_use_a_custom_endpoint() {
        let (home, _env) = sandbox("a_key_named_by_credentials_path_may_use_a_custom_endpoint");
        let store = write_auth(
            &home,
            r#"{"deepseek": {"type": "api_key", "key": "sk-from-named-file"}}"#,
        );
        assert_eq!(
            resolve_api_key(
                "deepseek",
                "DEEPSEEK_API_KEY",
                None,
                Some(store.display().to_string()),
                Some("https://llm-proxy.internal".into()),
            )
            .unwrap(),
            "sk-from-named-file"
        );
    }

    #[test]
    fn a_store_key_is_not_carried_to_a_loopback_stub() {
        let (home, _env) = sandbox("a_store_key_is_not_carried_to_a_loopback_stub");
        write_auth(
            &home,
            r#"{"deepseek": {"type": "api_key", "key": "sk-sp-secret"}}"#,
        );
        // The guard will authorise an allowlisted *path* on loopback for local
        // fakes, but a real login-store key has no business crossing the wire
        // unencrypted to a stub. A test must hand the stub its own key.
        let err = resolve_api_key(
            "deepseek",
            "DEEPSEEK_API_KEY",
            None,
            None,
            Some("http://127.0.0.1:9999".into()),
        )
        .expect_err("a stub must be given an explicit test key");
        assert!(err.to_string().contains("refusing to send"), "{err}");
        assert_eq!(
            resolve_api_key(
                "deepseek",
                "DEEPSEEK_API_KEY",
                Some("sk-test-stub".into()),
                None,
                Some("http://127.0.0.1:9999".into()),
            )
            .unwrap(),
            "sk-test-stub"
        );
    }

    #[test]
    fn a_store_key_is_refused_for_another_providers_host() {
        // api.deepseek.com and openrouter.ai are both metering hosts, so the
        // generic table check would pass. A DeepSeek key belongs to DeepSeek's
        // host only: aimed at OpenRouter it would reach an authorised host at a
        // path the guard does not list — a panic in the watch loop rather than
        // this clean refusal.
        //
        // The key comes from a sandbox store, not the developer's real login:
        // resolution reads the process-global `HOME`, so a sibling test's
        // sandbox would otherwise race this one (and a clean CI machine, which
        // has no `~/.pi/agent/auth.json`, would fail to find a key to refuse).
        let (home, _env) = sandbox("a_store_key_is_refused_for_another_providers_host");
        write_auth(
            &home,
            r#"{"deepseek": {"type": "api_key", "key": "sk-test-deepseek"}}"#,
        );
        let err = resolve_api_key(
            "deepseek",
            "DEEPSEEK_API_KEY",
            None,
            None,
            Some("https://openrouter.ai".into()),
        )
        .expect_err("a DeepSeek key must not travel to OpenRouter's host");
        assert!(err.to_string().contains("refusing to send"), "{err}");
        // Its own host, spelled any way, is fine.
        for base in ["https://api.deepseek.com", "api.deepseek.com/v1"] {
            assert!(
                llmedometer_core::guard::is_metering_host_for("deepseek", base),
                "{base}"
            );
        }
    }
}
