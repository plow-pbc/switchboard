use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use switchboard::{install, session};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the MCP server (started by Claude Code or Codex).
    Mcp { agent: Agent },
    /// Register switchboard with an agent tool.
    Install { agent: Agent },
    /// Remove switchboard from an agent tool.
    Uninstall { agent: Agent },
}

#[derive(Clone, Copy, ValueEnum)]
enum Agent {
    Claude,
    Codex,
}

fn main() -> ExitCode {
    let claude = Path::new("claude");
    let codex = Path::new("codex");
    let done = match Cli::parse().command {
        Command::Install {
            agent: Agent::Claude,
        } => std::env::current_exe().and_then(|switchboard| {
            install::install_claude(claude, &switchboard, &claude_plugin())
        }),
        Command::Uninstall {
            agent: Agent::Claude,
        } => {
            install::uninstall_claude(claude);
            Ok(())
        }
        Command::Install {
            agent: Agent::Codex,
        } => std::env::current_exe()
            .and_then(|switchboard| install::install_codex(codex, &switchboard)),
        Command::Uninstall {
            agent: Agent::Codex,
        } => install::uninstall_codex(codex),
        Command::Mcp {
            agent: Agent::Claude,
        } => mcp_claude(),
        // `mcp codex` runs a session the same way, with the Codex agent tool.
        _ => Err(std::io::Error::other("not implemented yet")),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("switchboard: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Serve the Claude Code session that started switchboard, in its folder.
fn mcp_claude() -> std::io::Result<()> {
    let folder = std::env::current_dir()?;
    let home = std::env::home_dir().expect("a home folder");
    // Claude Code starts switchboard itself. Its CLAUDE_PID would be wrong
    // here: a session started from inside another inherits the outer one's.
    let claude_pid = std::os::unix::process::parent_id();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let ran = runtime.block_on(session::claude(&folder, &home, claude_pid));
    // A signal can end the session while a read of stdin is still waiting,
    // and that read can't be cancelled: don't wait for it.
    runtime.shutdown_background();
    ran.map_err(std::io::Error::other)
}

/// Where `install claude` writes switchboard's Claude Code plugin.
fn claude_plugin() -> PathBuf {
    let home = std::env::home_dir().expect("a home folder");
    home.join(".switchboard").join("claude-plugin")
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::Cli;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn help_lists_the_three_subcommands() {
        let cli = Cli::command();
        let names: Vec<&str> = cli.get_subcommands().map(|c| c.get_name()).collect();
        assert_eq!(names, ["mcp", "install", "uninstall"]);
    }
}
