//! Embedded waybar assets for `llmedomed --install --waybar`.
//!
//! `--install --waybar` copies the waybar integration (icon frames and the
//! two bar snippets) to `~/.config/waybar/`. Rather than read them off disk
//! (which would break a cargo cleaned or installed binary), the assets live in
//! the crate and are embedded with include_bytes! and include_str!.
//!
//! The status-bar logic itself is no longer a bundled script: the bar module,
//! the blink poller, and the alert oneshot are all subcommands of the
//! `llmedomed` binary (`--bar`, `--rate`, `--alert`), so `--install --waybar`
//! only needs to ship the icon frames and the drop-in config snippets.
//!
//! WAYBAR_ASSETS lists every file to materialise under the target waybar dir
//! as (relative_path, embedded_bytes). Paths are string literals so the table
//! is a plain const; the writer resolves them into PathBufs at runtime.

/// Files to copy under `~/.config/waybar/`. (relative_path, bytes).
pub const WAYBAR_ASSETS: &[(&str, &[u8])] = &[
    (
        "llmedo-icons/anthropic.png",
        include_bytes!("waybar/llmedo-icons/anthropic.png"),
    ),
    (
        "llmedo-icons/openai.png",
        include_bytes!("waybar/llmedo-icons/openai.png"),
    ),
    (
        "llmedo-icons/deepseek.png",
        include_bytes!("waybar/llmedo-icons/deepseek.png"),
    ),
    (
        "llmedo-icons/openrouter.png",
        include_bytes!("waybar/llmedo-icons/openrouter.png"),
    ),
    (
        "llmedo-icons/inco.png",
        include_bytes!("waybar/llmedo-icons/inco.png"),
    ),
    (
        "llmedo-icons/frames/anthropic/30.png",
        include_bytes!("waybar/llmedo-icons/frames/anthropic/30.png"),
    ),
    (
        "llmedo-icons/frames/anthropic/100.png",
        include_bytes!("waybar/llmedo-icons/frames/anthropic/100.png"),
    ),
    (
        "llmedo-icons/frames/openai/30.png",
        include_bytes!("waybar/llmedo-icons/frames/openai/30.png"),
    ),
    (
        "llmedo-icons/frames/openai/100.png",
        include_bytes!("waybar/llmedo-icons/frames/openai/100.png"),
    ),
    (
        "llmedo-icons/frames/deepseek/30.png",
        include_bytes!("waybar/llmedo-icons/frames/deepseek/30.png"),
    ),
    (
        "llmedo-icons/frames/deepseek/100.png",
        include_bytes!("waybar/llmedo-icons/frames/deepseek/100.png"),
    ),
    (
        "llmedo-icons/frames/inco/30.png",
        include_bytes!("waybar/llmedo-icons/frames/inco/30.png"),
    ),
    (
        "llmedo-icons/frames/inco/100.png",
        include_bytes!("waybar/llmedo-icons/frames/inco/100.png"),
    ),
    (
        "llmedo-icons/frames/openrouter/30.png",
        include_bytes!("waybar/llmedo-icons/frames/openrouter/30.png"),
    ),
    (
        "llmedo-icons/frames/openrouter/100.png",
        include_bytes!("waybar/llmedo-icons/frames/openrouter/100.png"),
    ),
];

/// The two waybar bar modules that --install --waybar makes available.
pub const WAYBAR_MODULES_LLMEDO: &str = include_str!("waybar/config.llmedo.jsonc");

/// The CSS rules that collapse the waybar section when there is no recent
/// metered activity.
pub const WAYBAR_STYLE_LLMEDO: &str = include_str!("waybar/style.llmedo.css");
