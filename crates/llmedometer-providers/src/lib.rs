//! # llmedometer-providers
//!
//! One module per provider, each implementing `llmedometer_core::Provider`
//! against that provider's real data surface. `registry.rs` turns config into
//! a list of live providers.

pub mod anthropic;
pub mod creds;
pub mod deepseek;
pub mod inco;
pub mod openai;
pub mod openrouter;
pub mod registry;
