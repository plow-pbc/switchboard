use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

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
    let name = match Cli::parse().command {
        Command::Mcp { .. } => "mcp",
        Command::Install { .. } => "install",
        Command::Uninstall { .. } => "uninstall",
    };
    eprintln!("switchboard {name}: not implemented yet");
    ExitCode::FAILURE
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
