//! Configuration types. Parsed from TOML in the binary; held as plain data here
//! so it's testable and reusable.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralCfg {
    /// Poll interval in seconds.
    pub refresh_secs: u64,
    /// Enable the tray gauge module (build with the `tray` feature).
    pub tray: bool,
    /// Disable ANSI color (auto-disabled when stdout is not a TTY).
    pub no_color: bool,
    /// Enable the minimal web dashboard (`llmedomed --serve`).
    pub serve: bool,
    /// Port the web dashboard listens on (default 47842). An explicit
    /// `--port` still wins for this run.
    pub serve_port: u16,
}

impl Default for GeneralCfg {
    fn default() -> Self {
        Self {
            refresh_secs: 30,
            tray: false,
            no_color: false,
            serve: false,
            serve_port: DEFAULT_SERVE_PORT,
        }
    }
}

/// Default dashboard port: a high, unlikely-to-collide number in the
/// dynamic/private range (49152–65535 is ephemeral; 47842 sits just below it,
/// away from the common 80/8080/3000/5173 crowd).
pub const DEFAULT_SERVE_PORT: u16 = 47842;

/// Anthropic (Claude Pro/Max subscription) configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AnthropicCfg {
    /// Explicit OAuth access token. Overrides the credentials file.
    pub token: Option<String>,
    /// Path to a Claude Code credentials file (default `~/.claude/.credentials.json`).
    pub credentials_path: Option<String>,
    /// Base URL override (default `https://api.anthropic.com`).
    pub base_url: Option<String>,
}

impl Default for AnthropicCfg {
    fn default() -> Self {
        Self {
            token: None,
            credentials_path: None,
            base_url: None,
        }
    }
}

/// OpenAI (ChatGPT subscription / API) configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenAiCfg {
    pub access_token: Option<String>,
    pub account_id: Option<String>,
    pub api_key: Option<String>,
    /// Base URL override (default `https://chatgpt.com`).
    pub base_url: Option<String>,
}
impl Default for OpenAiCfg {
    fn default() -> Self {
        Self {
            access_token: None,
            account_id: None,
            api_key: None,
            base_url: None,
        }
    }
}

/// DeepSeek (prepaid balance) configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DeepSeekCfg {
    pub api_key: Option<String>,
    /// Optional budget denominator so the gauge shows a fraction.
    pub budget_usd: Option<f64>,
    /// Base URL override (default `https://api.deepseek.com`).
    pub base_url: Option<String>,
    /// JSON auth store to read the key from, instead of the default search
    /// (see `llmedometer_providers::creds`). The file maps provider id → key.
    pub credentials_path: Option<String>,
}
impl Default for DeepSeekCfg {
    fn default() -> Self {
        Self {
            api_key: None,
            budget_usd: None,
            base_url: None,
            credentials_path: None,
        }
    }
}

/// OpenRouter (credit balance + optional per-key limit) configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenRouterCfg {
    pub api_key: Option<String>,
    /// Base URL override (default `https://openrouter.ai`).
    pub base_url: Option<String>,
    /// Optional budget denominator (USD) for the gauge when the key has no
    /// credit limit set.
    pub budget_usd: Option<f64>,
    /// JSON auth store to read the key from, instead of the default search.
    pub credentials_path: Option<String>,
}
impl Default for OpenRouterCfg {
    fn default() -> Self {
        Self {
            api_key: None,
            base_url: None,
            budget_usd: None,
            credentials_path: None,
        }
    }
}

/// Inco (inco.ai) configuration.
///
/// Inco is an inference provider (OpenAI- and Anthropic-compatible) with **no
/// usage/billing endpoint**: the account balance only exists on the dashboard,
/// behind an account cookie, not the API key. The meter therefore probes the
/// free `GET {base}/v1/models` endpoint and reads the account state from the
/// HTTP status (`200` active, `401` bad key, `402` empty balance, `429`
/// rate-limited, `5xx` upstream) — it never invents a balance number.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IncoCfg {
    pub api_key: Option<String>,
    /// Base URL override (default `https://api.inco.ai`).
    pub base_url: Option<String>,
    /// JSON auth store to read the key from, instead of the default search.
    pub credentials_path: Option<String>,
}
impl Default for IncoCfg {
    fn default() -> Self {
        Self {
            api_key: None,
            base_url: None,
            credentials_path: None,
        }
    }
}

/// One configured provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderCfg {
    #[serde(rename = "anthropic")]
    Anthropic(AnthropicCfg),
    #[serde(rename = "openai", alias = "open_ai")]
    OpenAi(OpenAiCfg),
    #[serde(rename = "deepseek", alias = "deep_seek")]
    DeepSeek(DeepSeekCfg),
    #[serde(rename = "openrouter", alias = "open_router")]
    OpenRouter(OpenRouterCfg),
    #[serde(rename = "inco")]
    Inco(IncoCfg),
}

impl ProviderCfg {
    /// Stable provider id, matching `Provider::id()` and the guard's allowlist.
    pub fn id(&self) -> &'static str {
        match self {
            ProviderCfg::Anthropic(_) => "anthropic",
            ProviderCfg::OpenAi(_) => "openai",
            ProviderCfg::DeepSeek(_) => "deepseek",
            ProviderCfg::OpenRouter(_) => "openrouter",
            ProviderCfg::Inco(_) => "inco",
        }
    }

    /// A configured `base_url` override, if any.
    ///
    /// The API guard widens its *host* set from exactly these values
    /// (`ApiGuard::with_override_hosts`) — paths and methods stay fixed.
    pub fn base_url(&self) -> Option<&str> {
        match self {
            ProviderCfg::Anthropic(c) => c.base_url.as_deref(),
            ProviderCfg::OpenAi(c) => c.base_url.as_deref(),
            ProviderCfg::DeepSeek(c) => c.base_url.as_deref(),
            ProviderCfg::OpenRouter(c) => c.base_url.as_deref(),
            ProviderCfg::Inco(c) => c.base_url.as_deref(),
        }
    }
}

/// Activity-signal tuning (`[activity]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ActivityCfg {
    /// Process names whose sockets never count as metered activity, matched
    /// against `/proc/<pid>/comm` (browsers, webviews — see
    /// `llmedomed::activity::DEFAULT_EXCLUDED_PROCESSES`).
    ///
    /// `None` (key absent) uses that built-in list. `Some(list)` replaces it
    /// outright, so `Some([])` disables owner filtering and browser traffic
    /// counts again — right for anyone who meters a *subscription* through
    /// the web app, where the browser really is the metered client.
    pub exclude_processes: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: GeneralCfg,
    /// Activity-signal tuning.
    pub activity: ActivityCfg,
    /// Providers to enable and their config.
    pub providers: Vec<ProviderCfg>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            general: GeneralCfg::default(),
            activity: ActivityCfg::default(),
            providers: Vec::new(),
        }
    }
}
