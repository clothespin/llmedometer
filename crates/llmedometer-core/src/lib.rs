//! # llmedometer-core
//!
//! The provider-agnostic heart of llmedometer: a small, pure meter model plus
//! the `Provider` trait every provider implements. No display logic, no
//! provider-specific HTTP — just the types that let any provider feed any
//! display module.
//!
//! See `meter.rs` for the data model, `provider.rs` for the trait, and
//! `store.rs` for the shared snapshot a polling loop hands to displays.

pub mod active;
pub mod config;
pub mod guard;
pub mod meter;
pub mod provider;
pub mod statefile;
pub mod store;
pub mod util;

pub use config::{
    AnthropicCfg, Config, DeepSeekCfg, GeneralCfg, OpenAiCfg, OpenRouterCfg, ProviderCfg,
    DEFAULT_SERVE_PORT,
};
pub use guard::{ApiGuard, Endpoint, Violation, ENDPOINTS};
pub use meter::{BalanceReading, Capabilities, MeterReading, Status, Unit, WindowReading};
pub use provider::{FetchContext, GuardedRequest, Provider, ProviderError};
pub use statefile::{
    build, default_path, write_atomic, Headline, NextReset, StateFile, StateProvider,
};
pub use store::MeterStore;
