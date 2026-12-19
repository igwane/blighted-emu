// SPDX-License-Identifier: GPL-3.0-or-later
//! The player launcher (M2 spec section 6): logs in to a community server (password or Discord)
//! and starts New World directly under Proton with the server's launch arguments, in a private
//! network view that leads the server's Amazon names to the server ([`mirror`]). Its window is a
//! web page (`ui/`) in a Tauri shell; [`commands`] is the bridge between the two.

pub mod api;
/// The loopback proxy (`docs/re/2026-09-20-windows-launcher-network.md`) for a client patched
/// with `--aws-proxy`. It sends the game's Amazon calls to the server's own ports.
pub mod aws_proxy;
pub mod commands;
#[cfg(windows)]
pub mod credential_vault;
pub mod game;
pub mod mirror;
pub mod news;
pub mod news_html;
pub mod options;
pub mod patch_client;
/// The Lua pop-up patch of the client pak, made before each play.
pub mod patch_lua;
pub mod server;
pub mod session;
pub mod settings;
pub mod steam;
#[cfg(test)]
mod test_server;
pub mod updates;

/// Installs the `ring` TLS crypto provider for this process. A second call has no effect.
pub fn install_crypto_provider() {
    // Err only means a provider is already installed.
    let _ = rustls::crypto::ring::default_provider().install_default();
}
