use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::LazyLock;
use std::{fs, io};

use clap::{Parser, Subcommand, ValueEnum};
use switchboard::agent::{acp, plugin};
use switchboard::{install, session, update};

static VERSION: LazyLock<String> = LazyLock::new(|| update::version(update::RELEASE_TAG));

#[derive(Parser)]
#[command(version = VERSION.as_str(), about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the MCP server (bare for any polling client, or pass claude/codex/pi to push incoming messages).
    Mcp {
        agent: Option<Agent>,
        /// Serve this folder instead of the one switchboard starts in.
        #[arg(long, short = 'C', value_name = "PATH")]
        dir: Option<PathBuf>,
    },
    /// Create switchboard.toml in this folder, turning switchboard on here.
    Init,
    /// Register switchboard with an agent tool.
    Install { agent: Agent },
    /// Remove switchboard from an agent tool.
    Uninstall { agent: Agent },
    /// Replace this binary with the latest release.
    Update,
    /// Start an ACP agent in this folder and prompt it with incoming messages.
    Acp {
        /// A first prompt, sent once the agent has switchboard's tools.
        #[arg(long)]
        prompt: Option<String>,
        /// The agent's command, such as `opencode acp`.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Relay an ACP agent's MCP connection to `switchboard acp`.
    #[command(hide = true)]
    AcpRelay { socket: PathBuf },
}

#[derive(Clone, Copy, ValueEnum)]
enum Agent {
    Claude,
    Codex,
    Pi,
}

fn main() -> ExitCode {
    let claude = Path::new("claude");
    let codex = Path::new("codex");
    let pi = Path::new("pi");
    let command = Cli::parse().command;
    // Before anything reads the folder: its config, and the CLIs switchboard runs.
    if let Command::Mcp { dir: Some(dir), .. } = &command
        && let Err(error) = std::env::set_current_dir(dir)
    {
        eprintln!("switchboard: can't serve {}: {error}", dir.display());
        return ExitCode::FAILURE;
    }
    let done = match command {
        Command::Init => init(),
        Command::Install {
            agent: Agent::Claude,
        } => std::env::current_exe()
            .and_then(|switchboard| install::install_claude(claude, &switchboard, &claude_plugin()))
            .and_then(|()| install::create_config(&std::env::current_dir()?).map(drop)),
        Command::Uninstall {
            agent: Agent::Claude,
        } => install::uninstall_claude(claude),
        Command::Install {
            agent: Agent::Codex,
        } => std::env::current_exe()
            .and_then(|switchboard| install::install_codex(codex, &switchboard))
            .and_then(|()| install::create_config(&std::env::current_dir()?).map(drop)),
        Command::Uninstall {
            agent: Agent::Codex,
        } => install::uninstall_codex(codex),
        Command::Install { agent: Agent::Pi } => std::env::current_exe()
            .and_then(|switchboard| install::install_pi(pi, &switchboard, &pi_extension()))
            .and_then(|()| install::create_config(&std::env::current_dir()?).map(drop)),
        Command::Uninstall { agent: Agent::Pi } => install::uninstall_pi(pi, &pi_extension()),
        Command::Update => self_update(),
        Command::Acp { prompt, command } => std::env::current_dir().and_then(|folder| {
            let home = std::env::home_dir().expect("a home folder");
            run_session(acp::session(&folder, &home, &command, prompt.as_deref()))
        }),
        Command::AcpRelay { socket } => run_session(async move {
            let relayed = acp::relay(&socket).await;
            relayed.map_err(|e| format!("can't relay to {}: {e}", socket.display()))
        }),
        Command::Mcp { agent: None, .. } => mcp_bare(),
        Command::Mcp {
            agent: Some(Agent::Claude),
            ..
        } => mcp_plugin("claude"),
        Command::Mcp {
            agent: Some(Agent::Codex),
            ..
        } => mcp_codex(),
        Command::Mcp {
            agent: Some(Agent::Pi),
            ..
        } => mcp_plugin("pi"),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("switchboard: {error}");
            ExitCode::FAILURE
        }
    }
}

/// `switchboard init`: create the folder's `switchboard.toml`, or say it
/// already exists.
fn init() -> io::Result<()> {
    let folder = std::env::current_dir()?;
    if !install::create_config(&folder)? {
        let path = folder.join(switchboard::config::FILE_NAME);
        println!("{} already exists (left unchanged).", path.display());
    }
    Ok(())
}

/// Serve any MCP client the tools of the folder it started switchboard in.
fn mcp_bare() -> io::Result<()> {
    let folder = std::env::current_dir()?;
    run_session(session::bare(&folder))
}

/// Serve the session of the agent tool `agent` (Claude Code or Pi) that
/// started switchboard, in its folder, through switchboard's plugin in it.
fn mcp_plugin(agent: &str) -> io::Result<()> {
    let folder = std::env::current_dir()?;
    let home = std::env::home_dir().expect("a home folder");
    // The agent tool starts switchboard itself. Claude Code's CLAUDE_PID
    // would be wrong here: a session started from inside another inherits
    // the outer one's.
    let socket = plugin::socket_path(&home, agent, std::os::unix::process::parent_id());
    run_session(session::plugin(&folder, socket))
}

/// Serve the Codex thread that started switchboard, in its folder.
fn mcp_codex() -> io::Result<()> {
    let folder = std::env::current_dir()?;
    run_session(session::codex(&folder))
}

fn run_session(session: impl Future<Output = Result<(), String>>) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let ran = runtime.block_on(session);
    // A signal can end the session while a read of stdin is still waiting,
    // and that read can't be cancelled: don't wait for it.
    runtime.shutdown_background();
    ran.map_err(io::Error::other)
}

/// `switchboard update`, on the running binary's real path.
fn self_update() -> io::Result<()> {
    let exe = std::env::current_exe().and_then(fs::canonicalize)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let message = runtime.block_on(update::update(
        update::RELEASES,
        update::SWITCHBOARD_RELEASE_PUBKEY,
        update::RELEASE_TAG,
        &exe,
    ))?;
    println!("{message}");
    Ok(())
}

/// Where `install claude` writes switchboard's Claude Code plugin.
fn claude_plugin() -> PathBuf {
    let home = std::env::home_dir().expect("a home folder");
    home.join(".switchboard").join("claude-plugin")
}

/// Where `install pi` writes switchboard's Pi extension.
fn pi_extension() -> PathBuf {
    let home = std::env::home_dir().expect("a home folder");
    home.join(".switchboard").join("pi").join("switchboard.ts")
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser, ValueEnum};

    use super::{Cli, Command};

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn help_lists_the_subcommands() {
        let cli = Cli::command();
        let names: Vec<&str> = cli.get_subcommands().map(|c| c.get_name()).collect();
        assert_eq!(
            names,
            [
                "mcp",
                "init",
                "install",
                "uninstall",
                "update",
                "acp",
                "acp-relay"
            ]
        );
    }

    #[test]
    fn mcp_takes_an_optional_agent_and_folder() {
        for (args, agent, folder) in [
            (&["switchboard", "mcp"][..], None, None),
            (&["switchboard", "mcp", "codex"], Some("codex"), None),
            (&["switchboard", "mcp", "--dir", "a"], None, Some("a")),
            (
                &["switchboard", "mcp", "-C", "a", "pi"],
                Some("pi"),
                Some("a"),
            ),
            (
                &["switchboard", "mcp", "claude", "-C", "a"],
                Some("claude"),
                Some("a"),
            ),
        ] {
            let Command::Mcp { agent: parsed, dir } = Cli::try_parse_from(args).unwrap().command
            else {
                panic!("not mcp");
            };
            let parsed = parsed.map(|a| a.to_possible_value().unwrap().get_name().to_owned());
            assert_eq!(parsed.as_deref(), agent);
            assert_eq!(dir.as_deref(), folder.map(std::path::Path::new));
        }
    }
}
