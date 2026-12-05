//! `install claude` and `uninstall claude`, against a fake Claude Code CLI.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use switchboard::install::{install_claude, uninstall_claude};

/// A folder of its own holding a fake `claude` that records each command it
/// is given in `calls.log`. Removing what isn't there fails, as the real CLI
/// does on a first install.
fn fake_claude(test: &str) -> (PathBuf, PathBuf) {
    let folder = std::env::temp_dir().join(format!("switchboard-{test}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let log = folder.join("calls.log");
    let script = format!(
        "#!/bin/sh\necho \"$*\" >> {}\ncase \"$1 $2\" in \"mcp remove\"|\"plugin uninstall\") exit 1;; esac\n",
        log.display()
    );
    let claude = folder.join("claude");
    fs::write(&claude, script).unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
    (claude, folder)
}

fn calls(folder: &Path) -> String {
    fs::read_to_string(folder.join("calls.log")).unwrap()
}

#[test]
fn install_registers_the_server_and_the_plugin() {
    let (claude, folder) = fake_claude("install");
    let plugin = folder.join("claude-plugin");
    install_claude(&claude, Path::new("/bin/switchboard"), &plugin).unwrap();

    assert_eq!(
        calls(&folder),
        format!(
            "mcp remove -s local switchboard\n\
             mcp add -s local switchboard -- /bin/switchboard mcp claude\n\
             plugin uninstall -s local switchboard@switchboard\n\
             plugin marketplace add --scope local {}\n\
             plugin install -s local switchboard@switchboard\n",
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
}

#[test]
fn a_failed_step_stops_the_install() {
    let (claude, folder) = fake_claude("failed-install");
    fs::write(&claude, "#!/bin/sh\nexit 1\n").unwrap();
    let error = install_claude(&claude, Path::new("/bin/switchboard"), &folder.join("p"));
    let error = error.unwrap_err().to_string();
    assert!(error.contains("mcp add -s local switchboard"), "{error}");
}

#[test]
fn uninstall_removes_both_even_when_one_is_missing() {
    let (claude, folder) = fake_claude("uninstall");
    uninstall_claude(&claude);
    assert_eq!(
        calls(&folder),
        "mcp remove -s local switchboard\n\
         plugin uninstall -s local switchboard@switchboard\n\
         plugin marketplace remove --scope local switchboard\n"
    );
}
