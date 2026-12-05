//! `switchboard install` and `uninstall`: register switchboard with an agent
//! tool through that tool's own CLI, which edits its own config.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};

use crate::config;

/// switchboard's Claude Code plugin, a marketplace of one plugin, as files
/// relative to the folder it is written to.
const CLAUDE_PLUGIN: [(&str, &str); 4] = [
    (
        ".claude-plugin/marketplace.json",
        include_str!("../plugin/.claude-plugin/marketplace.json"),
    ),
    (
        "switchboard/.claude-plugin/plugin.json",
        include_str!("../plugin/switchboard/.claude-plugin/plugin.json"),
    ),
    (
        "switchboard/hooks/hooks.json",
        include_str!("../plugin/switchboard/hooks/hooks.json"),
    ),
    (
        "switchboard/hooks/deliver.ts",
        include_str!("../plugin/switchboard/hooks/deliver.ts"),
    ),
];

/// The Claude Code commands that remove switchboard's MCP server and plugin
/// from the current folder: install runs them too, before adding.
const MCP_REMOVE: &str = "mcp remove --scope local switchboard";
const PLUGIN_UNINSTALL: &str = "plugin uninstall --scope local switchboard@switchboard";

/// Register switchboard's MCP server and plugin with Claude Code for the
/// current folder. `claude` is the Claude Code CLI to run, `switchboard` this
/// binary, and `plugin` the folder to write the plugin to.
pub fn install_claude(claude: &Path, switchboard: &Path, plugin: &Path) -> io::Result<()> {
    // Removed first so a reinstall points at this binary.
    remove_quietly(&mut cli(claude, MCP_REMOVE))?;
    let add = &mut cli(claude, "mcp add --scope local switchboard --");
    run(add.arg(switchboard).args(["mcp", "claude"]))?;

    for (path, text) in CLAUDE_PLUGIN {
        let path = plugin.join(path);
        fs::create_dir_all(path.parent().expect("each file is in a folder"))?;
        fs::write(path, text)?;
    }
    // Claude Code installs its own copy of a plugin, so the old copy goes
    // first.
    remove_quietly(&mut cli(claude, PLUGIN_UNINSTALL))?;
    run(cli(claude, "plugin marketplace add --scope local").arg(plugin))?;
    run(&mut cli(
        claude,
        "plugin install --scope local switchboard@switchboard",
    ))
}

/// Remove switchboard's MCP server and plugin from Claude Code for the
/// current folder.
pub fn uninstall_claude(claude: &Path) -> io::Result<()> {
    remove(&mut cli(claude, MCP_REMOVE))?;
    remove(&mut cli(claude, PLUGIN_UNINSTALL))?;
    remove(&mut cli(
        claude,
        "plugin marketplace remove --scope local switchboard",
    ))
}

/// Register switchboard's MCP server with Codex for every folder of this
/// user, which is the only scope Codex's CLI offers. Adding replaces an entry
/// already there. `codex` is the Codex CLI to run and `switchboard` this
/// binary.
pub fn install_codex(codex: &Path, switchboard: &Path) -> io::Result<()> {
    let add = &mut cli(codex, "mcp add switchboard --");
    run(add.arg(switchboard).args(["mcp", "codex"]))
}

/// Remove switchboard's MCP server from Codex. Codex's CLI succeeds when
/// there is nothing to remove.
pub fn uninstall_codex(codex: &Path) -> io::Result<()> {
    run(&mut cli(codex, "mcp remove switchboard"))
}

/// Write `switchboard.toml` in `folder` with Linq set up, unless the folder
/// already has one, so the first session there can chat at once.
pub fn create_config(folder: &Path) -> io::Result<()> {
    let path = folder.join(config::FILE_NAME);
    match File::create_new(&path) {
        Ok(mut file) => {
            file.write_all(b"[linq]\n")?;
            println!("Created {} for Linq (iMessage).", path.display());
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

/// A command running `program` with `words`, separated by spaces. A path,
/// which may hold a space, is added with `arg`.
fn cli(program: &Path, words: &str) -> Command {
    let mut command = Command::new(program);
    command.args(words.split(' '));
    command
}

/// Run `command`, failing if it can't start or exits unsuccessfully. Its
/// output goes to ours, so the person installing sees what the CLI says.
fn run(command: &mut Command) -> io::Result<()> {
    let status = start(command)?;
    if !status.success() {
        return Err(io::Error::other(format!("{command:?} failed ({status})")));
    }
    Ok(())
}

/// Run a removal, which exits unsuccessfully when there is nothing to
/// remove: only failing to start it is an error.
fn remove(command: &mut Command) -> io::Result<()> {
    start(command).map(drop)
}

/// Run a removal that clears the way for an install, hiding its output: on
/// a first install there is nothing to remove, and the CLI's complaint would
/// read as a failure.
fn remove_quietly(command: &mut Command) -> io::Result<()> {
    remove(command.stdout(Stdio::null()).stderr(Stdio::null()))
}

fn start(command: &mut Command) -> io::Result<ExitStatus> {
    let program = command.get_program().to_owned();
    let status = command.status();
    status.map_err(|e| io::Error::new(e.kind(), format!("can't run {program:?}: {e}")))
}
