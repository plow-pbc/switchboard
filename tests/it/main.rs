//! Integration tests, built as one test crate so they share the fake chat
//! service and the helpers below.

mod acp;
mod delivery;
mod events;
mod fake;
mod install;
mod installer;
mod mcp;
mod plugin;
mod session;
mod tools;
mod update;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use switchboard::config::{self, Config};
use switchboard::tools::Tools;

use crate::fake::FakeProvider;

/// A new, empty folder of its own.
fn temp_dir() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let folder = format!(
        "switchboard-it-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let dir = std::env::temp_dir().join(folder);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A new `switchboard.toml` in a folder of its own, with Linq configured and
/// no chats joined.
fn config_file() -> PathBuf {
    let path = temp_dir().join(config::FILE_NAME);
    std::fs::write(&path, "[linq]\n").unwrap();
    path
}

/// The tools over `service`, with a fresh config.
fn linq_tools(service: FakeProvider) -> Tools<FakeProvider> {
    let config = Config::load(&config_file()).unwrap();
    Tools::new("linq", service, config)
}
