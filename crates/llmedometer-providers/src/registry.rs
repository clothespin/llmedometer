//! Turn a `Config` into a list of live `Provider`s.
//!
//! This is the extension seam at the config level: add a new provider by (1)
//! adding a `ProviderCfg` variant in core, (2) writing its provider module, and
//! (3) matching on it here.

use std::sync::Arc;

use llmedometer_core::config::{
    AnthropicCfg, Config, DeepSeekCfg, OpenAiCfg, OpenRouterCfg, ProviderCfg,
};
use llmedometer_core::meter::MeterReading;
use llmedometer_core::provider::{FetchContext, Provider, ProviderError};
use crate::anthropic::AnthropicProvider;
use crate::deepseek::DeepSeekProvider;
use crate::openai::OpenAiProvider;
use crate::openrouter::OpenRouterProvider;

/// A named provider, ready to `fetch`.
pub struct NamedProvider {
    pub id: String,
    pub provider: Box<dyn Provider>,
}

impl NamedProvider {
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// Build providers from config. Providers that can't be authenticated are
/// skipped (with a warning to stderr) so one missing credential never blocks the
/// others.
pub fn from_config(cfg: &Config) -> Vec<NamedProvider> {
    let mut out = Vec::new();
    for p in &cfg.providers {
        match p {
            ProviderCfg::Anthropic(acfg) => match AnthropicProvider::resolve_token(acfg) {
                Ok(token) => {
                    let prov = AnthropicProvider::new(
                        token,
                        acfg.base_url.clone(),
                        Some("Anthropic (Claude Max)".to_string()),
                    );
                    out.push(NamedProvider {
                        id: prov.id().to_string(),
                        provider: Box::new(prov),
                    });
                }
                Err(e) => {
                    eprintln!("llmedometer: skipping Anthropic — {e}");
                }
            },
            ProviderCfg::OpenAi(ocfg) => match OpenAiProvider::resolve_creds(ocfg) {
                Ok((token, account)) => {
                    let prov = OpenAiProvider::new(
                        token,
                        account,
                        ocfg.base_url.clone(),
                        Some("ChatGPT (OpenAI)".to_string()),
                    );
                    out.push(NamedProvider {
                        id: prov.id().to_string(),
                        provider: Box::new(prov),
                    });
                }
                Err(e) => {
                    eprintln!("llmedometer: skipping OpenAI/ChatGPT — {e}");
                }
            },
            ProviderCfg::DeepSeek(dcfg) => match DeepSeekProvider::resolve_key(dcfg) {
                Ok(key) => {
                    let prov = DeepSeekProvider::new(
                        key,
                        dcfg.base_url.clone(),
                        dcfg.budget_usd,
                        Some("DeepSeek".to_string()),
                    );
                    out.push(NamedProvider {
                        id: prov.id().to_string(),
                        provider: Box::new(prov),
                    });
                }
                Err(e) => {
                    eprintln!("llmedometer: skipping DeepSeek — {e}");
                }
            },
            ProviderCfg::OpenRouter(ocfg) => match OpenRouterProvider::resolve_key(ocfg) {
                Ok(key) => {
                    let prov = OpenRouterProvider::new(
                        key,
                        ocfg.base_url.clone(),
                        ocfg.budget_usd,
                        Some("OpenRouter".to_string()),
                    );
                    out.push(NamedProvider {
                        id: prov.id().to_string(),
                        provider: Box::new(prov),
                    });
                }
                Err(e) => {
                    eprintln!("llmedometer: skipping OpenRouter — {e}");
                }
            },
        }
    }
    out
}

/// Convenience for a single-provider quick build (tests, scripts).
pub fn anthropic(token: String) -> Arc<dyn Provider> {
    Arc::new(AnthropicProvider::new(token, None, None))
}

/// The outcome of probing a single provider for `--doctor`.
pub struct Probe {
    /// Stable provider id (`"anthropic"`, `"openai"`, ...).
    pub id: &'static str,
    /// Human display name (matches what `from_config` uses).
    pub display_name: &'static str,
    /// Whether the credential was resolved locally (config / env / file).
    pub cred_resolved: bool,
    /// Why the credential could not be resolved (None when it resolved).
    pub cred_error: Option<String>,
    /// The live fetch result: `Ok(reading)` when working, `Err(error)` when
    /// the credential was resolved but the provider rejected the request.
    pub fetch: Option<Result<MeterReading, ProviderError>>,
}

/// Probe every provider llmedometer knows about, end to end: resolve the
/// credential the same way `auto_detect` does, and — when that succeeds —
/// attempt one real fetch. Used by `--doctor` to report which providers are
/// working, which are detected-but-failing, and which are not detected at all.
///
/// This is independent of the user's configured provider list: doctor always
/// reports on the full set of known providers so it can explain *why* a
/// provider is absent (missing key, expired token, ...) rather than just
/// showing what happened to be configured.
pub fn probe(ctx: &FetchContext) -> Vec<Probe> {
    let mut out = Vec::new();
    match AnthropicProvider::resolve_token(&AnthropicCfg::default()) {
        Ok(token) => out.push(Probe {
            id: "anthropic",
            display_name: "Anthropic (Claude Max)",
            cred_resolved: true,
            cred_error: None,
            fetch: Some(
                AnthropicProvider::new(token, None, Some("Anthropic (Claude Max)".to_string()))
                    .fetch(ctx),
            ),
        }),
        Err(e) => out.push(Probe {
            id: "anthropic",
            display_name: "Anthropic (Claude Max)",
            cred_resolved: false,
            cred_error: Some(e.to_string()),
            fetch: None,
        }),
    }
    match OpenAiProvider::resolve_creds(&OpenAiCfg::default()) {
        Ok((token, account)) => out.push(Probe {
            id: "openai",
            display_name: "ChatGPT (OpenAI)",
            cred_resolved: true,
            cred_error: None,
            fetch: Some(
                OpenAiProvider::new(
                    token,
                    account,
                    None,
                    Some("ChatGPT (OpenAI)".to_string()),
                )
                .fetch(ctx),
            ),
        }),
        Err(e) => out.push(Probe {
            id: "openai",
            display_name: "ChatGPT (OpenAI)",
            cred_resolved: false,
            cred_error: Some(e.to_string()),
            fetch: None,
        }),
    }
    match DeepSeekProvider::resolve_key(&DeepSeekCfg::default()) {
        Ok(key) => out.push(Probe {
            id: "deepseek",
            display_name: "DeepSeek",
            cred_resolved: true,
            cred_error: None,
            fetch: Some(DeepSeekProvider::new(key, None, None, Some("DeepSeek".to_string())).fetch(ctx)),
        }),
        Err(e) => out.push(Probe {
            id: "deepseek",
            display_name: "DeepSeek",
            cred_resolved: false,
            cred_error: Some(e.to_string()),
            fetch: None,
        }),
    }
    match OpenRouterProvider::resolve_key(&OpenRouterCfg::default()) {
        Ok(key) => out.push(Probe {
            id: "openrouter",
            display_name: "OpenRouter",
            cred_resolved: true,
            cred_error: None,
            fetch: Some(
                OpenRouterProvider::new(key, None, None, Some("OpenRouter".to_string())).fetch(ctx),
            ),
        }),
        Err(e) => out.push(Probe {
            id: "openrouter",
            display_name: "OpenRouter",
            cred_resolved: false,
            cred_error: Some(e.to_string()),
            fetch: None,
        }),
    }
    out
}

/// Enable every provider whose credential can be resolved on this machine,
/// using default (env/file) credential lookup. Used when the user supplies no
/// explicit provider list, so a meter appears for each provider that is
/// actually logged in / keyed — and no meter for the rest.
pub fn auto_detect() -> Vec<ProviderCfg> {
    let mut out = Vec::new();
    match AnthropicProvider::resolve_token(&AnthropicCfg::default()) {
        Ok(_) => out.push(ProviderCfg::Anthropic(AnthropicCfg::default())),
        Err(_) => {}
    }
    match OpenAiProvider::resolve_creds(&OpenAiCfg::default()) {
        Ok(_) => out.push(ProviderCfg::OpenAi(OpenAiCfg::default())),
        Err(_) => {}
    }
    match DeepSeekProvider::resolve_key(&DeepSeekCfg::default()) {
        Ok(_) => out.push(ProviderCfg::DeepSeek(DeepSeekCfg::default())),
        Err(_) => {}
    }
    match OpenRouterProvider::resolve_key(&OpenRouterCfg::default()) {
        Ok(_) => out.push(ProviderCfg::OpenRouter(OpenRouterCfg::default())),
        Err(_) => {}
    }
    out
}
