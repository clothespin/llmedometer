//! Turn a `Config` into a list of live `Provider`s.
//!
//! This is the extension seam at the config level: add a new provider by (1)
//! adding a `ProviderCfg` variant in core, (2) writing its provider module, and
//! (3) matching on it here.

use std::sync::Arc;

use llmedometer_core::config::{
    AnthropicCfg, Config, DeepSeekCfg, OpenAiCfg, OpenRouterCfg, ProviderCfg,
};
use llmedometer_core::provider::Provider;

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
