use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use switchboard::install;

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
