//! `install` and `uninstall`, against fake Claude Code and Codex CLIs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use switchboard::install::{install_claude, install_codex, uninstall_claude, uninstall_codex};

/// A folder of its own holding a fake `claude` that records each command it
/// is given in `calls.log`. Removing what isn't there fails with a complaint,
/// as the real CLI does on a first install.
fn fake_claude(test: &str) -> (PathBuf, PathBuf) {
    let folder = std::env::temp_dir().join(format!("switchboard-{test}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let script = "#!/bin/sh\necho \"$*\" >> \"$(dirname \"$0\")/calls.log\"\ncase \"$1 $2\" in \"mcp remove\"|\"plugin uninstall\") echo \"✘ not installed\"; echo \"✘ not installed\" >&2; exit 1;; esac\n";
    let claude = folder.join("claude");
    write_script(&claude, script);
    (claude, folder)
}

/// Write an executable script from a child shell, so this process never
/// holds the file open for writing. On Linux, another test's process
/// started meanwhile would inherit that handle until it runs, and running
/// the script then fails with "Text file busy".
fn write_script(path: &Path, script: &str) {
    let write = "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"";
    let status = Command::new("sh")
        .args(["-c", write, "sh", script])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "couldn't write {}", path.display());
}

fn calls(folder: &Path) -> String {
    fs::read_to_string(folder.join("calls.log")).unwrap()
}

#[test]
fn install_enables_the_plugin_carrying_the_server() {
    let (claude, folder) = fake_claude("install");
    let plugin = folder.join("claude-plugin");
    install_claude(&claude, Path::new("/bin/switchboard"), &plugin).unwrap();

    assert_eq!(
        calls(&folder),
        format!(
            "mcp remove --scope local switchboard\n\
             plugin uninstall --scope local switchboard@switchboard\n\
             plugin marketplace add --scope local {}\n\
             plugin install --scope local switchboard@switchboard\n",
            plugin.display()
        )
    );
    for file in [
        ".claude-plugin/marketplace.json",
        "switchboard/.claude-plugin/plugin.json",
        "switchboard/hooks/hooks.json",
        "switchboard/hooks/deliver.ts",
    ] {
        assert!(plugin.join(file).is_file(), "{file} not written");
    }
    let manifest = fs::read_to_string(plugin.join("switchboard/.claude-plugin/plugin.json"));
    let manifest: serde_json::Value = serde_json::from_str(&manifest.unwrap()).unwrap();
    assert_eq!(
        manifest["mcpServers"]["switchboard"],
        serde_json::json!({"command": "/bin/switchboard", "args": ["mcp", "claude"]})
    );
}

#[test]
fn a_failed_step_stops_the_install() {
    let (claude, folder) = fake_claude("failed-install");
    write_script(&claude, "#!/bin/sh\nexit 1\n");
    let error = install_claude(&claude, Path::new("/bin/switchboard"), &folder.join("p"));
    let error = error.unwrap_err().to_string();
    assert!(error.contains(r#""marketplace" "add""#), "{error}");
}

#[test]
fn uninstall_removes_both_even_when_one_is_missing() {
    let (claude, folder) = fake_claude("uninstall");
    uninstall_claude(&claude).unwrap();
    assert_eq!(
        calls(&folder),
        "mcp remove --scope local switchboard\n\
         plugin uninstall --scope local switchboard@switchboard\n\
         plugin marketplace remove --scope local switchboard\n"
    );
}

/// A folder of its own holding a fake `codex` that records each command it
/// is given in `calls.log` and exits with `status`.
fn fake_codex(test: &str, status: u8) -> (PathBuf, PathBuf) {
    let (codex, folder) = fake_claude(test);
    let script =
        format!("#!/bin/sh\necho \"$*\" >> \"$(dirname \"$0\")/calls.log\"\nexit {status}\n");
    write_script(&codex, &script);
    (codex, folder)
}

#[test]
fn codex_install_and_uninstall_go_through_its_cli() {
    let (codex, folder) = fake_codex("codex", 0);
    install_codex(&codex, Path::new("/bin/switchboard")).unwrap();
    uninstall_codex(&codex).unwrap();
    assert_eq!(
        calls(&folder),
        "mcp add switchboard -- /bin/switchboard mcp codex\n\
         mcp remove switchboard\n"
    );
}

#[test]
fn a_failing_codex_cli_fails_the_install() {
    let (codex, _) = fake_codex("failed-codex", 1);
    let error = install_codex(&codex, Path::new("/bin/switchboard")).unwrap_err();
    assert!(error.to_string().contains(r#""mcp" "add""#), "{error}");
}

#[test]
fn uninstall_fails_when_the_agent_cli_cannot_run() {
    for agent in ["claude", "codex"] {
        let uninstall = Command::new(env!("CARGO_BIN_EXE_switchboard"))
            .args(["uninstall", agent])
            .env("PATH", "")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&uninstall.stderr);
        assert!(!uninstall.status.success(), "{agent}: {stderr}");
        assert!(
            stderr.contains(&format!("can't run \"{agent}\"")),
            "{stderr}"
        );
    }
}

/// Run this binary with `args` in `work`, finding fake agent CLIs in
/// `folder`, and return what it printed. It must succeed.
fn switchboard(args: &[&str], work: &Path, folder: &Path) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_switchboard"))
        .args(args)
        .current_dir(work)
        .env("PATH", format!("{}:/usr/bin:/bin", folder.display()))
        .env("HOME", folder)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!format!("{stdout}{stderr}").contains("not installed"));
    stdout
}

const KEPT: &str = "[linq]\njoined = [\"chat-123\"]\n";

#[test]
fn install_creates_switchboard_toml_once_and_quietly() {
    for agent in ["claude", "codex"] {
        let (claude, folder) = fake_claude(&format!("config-{agent}"));
        fs::copy(&claude, folder.join("codex")).unwrap();
        let work = folder.join("work");
        fs::create_dir_all(&work).unwrap();
        let config = work.join("switchboard.toml");

        let created = switchboard(&["install", agent], &work, &folder);
        assert!(created.contains("Created"), "{agent}: {created}");
        assert_eq!(fs::read_to_string(&config).unwrap(), "[linq]\n");

        fs::write(&config, KEPT).unwrap();
        let quiet = switchboard(&["install", agent], &work, &folder);
        assert!(!quiet.contains("switchboard.toml"), "{agent}: {quiet}");
        assert_eq!(fs::read_to_string(&config).unwrap(), KEPT);
    }
}

#[test]
fn init_creates_switchboard_toml_or_says_it_is_there() {
    let (_, folder) = fake_claude("init");
    let work = folder.join("work");
    fs::create_dir_all(&work).unwrap();
    let config = work.join("switchboard.toml");

    let created = switchboard(&["init"], &work, &folder);
    assert!(created.contains("Created"), "{created}");
    assert_eq!(fs::read_to_string(&config).unwrap(), "[linq]\n");

    fs::write(&config, KEPT).unwrap();
    let kept = switchboard(&["init"], &work, &folder);
    assert!(kept.contains("already exists"), "{kept}");
    assert!(!kept.contains("Created"), "{kept}");
    assert_eq!(fs::read(&config).unwrap(), KEPT.as_bytes());
    assert!(!folder.join("calls.log").exists(), "no agent CLI ran");
}
