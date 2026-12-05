//! `switchboard install` and `uninstall`: register switchboard with an agent
//! tool through that tool's own CLI, which edits its own config.

use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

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

/// Register switchboard's MCP server and plugin with Claude Code for the
/// current folder. `claude` is the Claude Code CLI to run, `switchboard` this
/// binary, and `plugin` the folder to write the plugin to.
pub fn install_claude(claude: &Path, switchboard: &Path, plugin: &Path) -> io::Result<()> {
    // Removed first so a reinstall points at this binary; absent is fine.
    let _ = run(claude, "mcp remove -s local switchboard");
    let mut add = Command::new(claude);
    add.args(["mcp", "add", "-s", "local", "switchboard", "--"]);
    check(add.arg(switchboard).args(["mcp", "claude"]))?;

    for (path, text) in CLAUDE_PLUGIN {
        let path = plugin.join(path);
        fs::create_dir_all(path.parent().expect("each file is in a folder"))?;
        fs::write(path, text)?;
    }
    // Claude Code installs its own copy of a plugin, so the old copy goes
    // first; absent is fine.
    let _ = run(claude, "plugin uninstall -s local switchboard@switchboard");
    let add = ["plugin", "marketplace", "add", "--scope", "local"];
    check(Command::new(claude).args(add).arg(plugin))?;
    run(claude, "plugin install -s local switchboard@switchboard")
}

/// Remove switchboard's MCP server and plugin from Claude Code for the
/// current folder. Each step runs even if an earlier one fails, since there
/// may be nothing to remove.
pub fn uninstall_claude(claude: &Path) {
    let _ = run(claude, "mcp remove -s local switchboard");
    let _ = run(claude, "plugin uninstall -s local switchboard@switchboard");
    let _ = run(
        claude,
        "plugin marketplace remove --scope local switchboard",
    );
}

/// Register switchboard's MCP server with Codex for every folder of this
/// user, which is the only scope Codex's CLI offers. Adding replaces an entry
/// already there. `codex` is the Codex CLI to run and `switchboard` this
/// binary.
pub fn install_codex(codex: &Path, switchboard: &Path) -> io::Result<()> {
    let mut add = Command::new(codex);
    add.args(["mcp", "add", "switchboard", "--"]);
    check(add.arg(switchboard).args(["mcp", "codex"]))
}

/// Remove switchboard's MCP server from Codex. Codex's CLI succeeds when
/// there is nothing to remove.
pub fn uninstall_codex(codex: &Path) -> io::Result<()> {
    run(codex, "mcp remove switchboard")
}

/// Run `program` with `args`, a list of words separated by spaces.
fn run(program: &Path, args: &str) -> io::Result<()> {
    check(Command::new(program).args(args.split(' ')))
}

/// Run `command`, failing if it exits unsuccessfully. Its output goes to
/// ours, so the person running the install sees what the CLI says.
fn check(command: &mut Command) -> io::Result<()> {
    let status = command.status()?;
    if status.success() {
        return Ok(());
    }
    let args: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_string_lossy())
        .collect();
    Err(io::Error::other(format!(
        "`{} {}` failed ({status})",
        command.get_program().to_string_lossy(),
        args.join(" ")
    )))
}
