//! `switchboard install` and `uninstall`: register switchboard with an agent
//! tool through that tool's own CLI, which edits its own config.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};

use serde_json::Value;

use crate::config;

/// switchboard's Claude Code plugin, a marketplace of one plugin, as files
/// relative to the folder it is written to. The plugin's manifest, which
/// declares switchboard's MCP server, is written apart: see `manifest_for`.
const CLAUDE_PLUGIN: [(&str, &str); 3] = [
    (
        ".claude-plugin/marketplace.json",
        include_str!("../plugin/.claude-plugin/marketplace.json"),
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

/// switchboard's Pi extension. It is written with this binary's path filled
/// in: see `extension_for`.
const PI_EXTENSION: &str = include_str!("../plugin/pi/switchboard.ts");
/// The line of the extension naming the binary that serves its MCP server.
const PI_COMMAND: &str = "const SWITCHBOARD = 'switchboard'";
/// Installing or removing an extension reaches running Pi sessions only once
/// they reload.
const PI_RELOAD: &str = "Run /reload in open Pi sessions to apply.";

/// Removes the MCP server earlier versions registered on their own. Claude
/// Code files a local-scope server under the folder's git repository, so it
/// showed up in every worktree; the plugin is enabled for one folder only.
const OLD_MCP_REMOVE: &str = "mcp remove --scope local switchboard";
/// Removes switchboard's plugin from the current folder.
const PLUGIN_UNINSTALL: &str = "plugin uninstall --scope local switchboard@switchboard";

/// Enable switchboard's plugin, which carries its MCP server, in Claude Code
/// for the current folder. `claude` is the Claude Code CLI to run,
/// `switchboard` this binary, and `plugin` the folder to write the plugin to.
pub fn install_claude(claude: &Path, switchboard: &Path, plugin: &Path) -> io::Result<()> {
    remove_quietly(&mut cli(claude, OLD_MCP_REMOVE))?;
    for (path, text) in CLAUDE_PLUGIN {
        write_file(&plugin.join(path), text)?;
    }
    let manifest = plugin.join("switchboard/.claude-plugin/plugin.json");
    write_file(&manifest, &manifest_for(switchboard))?;
    // Installed again so Claude Code reads the plugin afresh.
    remove_quietly(&mut cli(claude, PLUGIN_UNINSTALL))?;
    run(cli(claude, "plugin marketplace add --scope local").arg(plugin))?;
    run(&mut cli(
        claude,
        "plugin install --scope local switchboard@switchboard",
    ))
}

/// Remove switchboard's plugin, and with it its MCP server, from Claude Code
/// for the current folder.
pub fn uninstall_claude(claude: &Path) -> io::Result<()> {
    remove_quietly(&mut cli(claude, OLD_MCP_REMOVE))?;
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

/// Install switchboard's Pi extension, which carries its MCP server, for
/// every folder of this user: it wakes Pi only in a folder with a
/// `switchboard.toml`. (A project install would write this home's path into
/// the project's `.pi/settings.json`.) Installing again replaces it. `pi` is
/// the Pi CLI to run, `switchboard` this binary, and `extension` the file to
/// write the extension to.
pub fn install_pi(pi: &Path, switchboard: &Path, extension: &Path) -> io::Result<()> {
    write_file(extension, &extension_for(switchboard))?;
    run(cli(pi, "install").arg(extension))?;
    println!("{PI_RELOAD}");
    Ok(())
}

/// Remove switchboard's Pi extension, and with it its MCP server. Pi's CLI
/// fails when the extension isn't installed, saying only that, which leaves
/// nothing to do.
pub fn uninstall_pi(pi: &Path, extension: &Path) -> io::Result<()> {
    let mut command = cli(pi, "remove");
    command.arg(extension).stderr(Stdio::piped());
    let program = command.get_program().to_owned();
    let removed = command
        .output()
        .map_err(|e| io::Error::new(e.kind(), format!("can't run {program:?}: {e}")))?;
    let complaint = String::from_utf8_lossy(&removed.stderr);
    let not_installed = complaint.trim().lines().count() == 1
        && complaint.trim().starts_with("No matching package found");
    if !removed.status.success() && not_installed {
        return Ok(());
    }
    eprint!("{complaint}");
    if !removed.status.success() {
        let status = removed.status;
        return Err(io::Error::other(format!("{command:?} failed ({status})")));
    }
    println!("{PI_RELOAD}");
    Ok(())
}

/// The Pi extension, its MCP server started as `switchboard`. A JSON string
/// is a JavaScript string too.
fn extension_for(switchboard: &Path) -> String {
    let command = serde_json::to_string(&switchboard.to_string_lossy()).expect("a string is JSON");
    PI_EXTENSION.replacen(PI_COMMAND, &format!("const SWITCHBOARD = {command}"), 1)
}

/// The plugin's manifest, its MCP server started as `switchboard`.
fn manifest_for(switchboard: &Path) -> String {
    let manifest = include_str!("../plugin/switchboard/.claude-plugin/plugin.json");
    let mut manifest: Value = serde_json::from_str(manifest).expect("the manifest is JSON");
    manifest["mcpServers"]["switchboard"]["command"] = switchboard.to_string_lossy().into();
    manifest.to_string()
}

fn write_file(path: &Path, text: &str) -> io::Result<()> {
    fs::create_dir_all(path.parent().expect("each file is in a folder"))?;
    fs::write(path, text)
}

/// Write `switchboard.toml` in `folder` with Linq set up, unless the folder
/// already has one, so the first session there can chat at once. Returns
/// whether it wrote the file.
pub fn create_config(folder: &Path) -> io::Result<bool> {
    let path = folder.join(config::FILE_NAME);
    match File::create_new(&path) {
        Ok(mut file) => {
            file.write_all(b"[linq]\n")?;
            println!("Created {} for Linq (iMessage).", path.display());
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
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
