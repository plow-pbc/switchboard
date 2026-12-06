//! `install` and `uninstall`, against fake Claude Code, Codex and Pi CLIs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use switchboard::install::{
    install_claude, install_codex, install_pi, uninstall_claude, uninstall_codex, uninstall_pi,
};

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
fn pi_install_writes_the_extension_and_installs_it_for_the_user() {
    let (pi, folder) = fake_codex("pi", 0);
    let extension = folder.join("pi/switchboard.ts");
    install_pi(&pi, Path::new("/bin/switchboard"), &extension).unwrap();
    uninstall_pi(&pi, &extension).unwrap();
    let extension_path = extension.display();
    let expected = format!("install {extension_path}\nremove {extension_path}\n");
    assert_eq!(calls(&folder), expected);
    let written = fs::read_to_string(&extension).unwrap();
    assert!(written.contains("const SWITCHBOARD = \"/bin/switchboard\"\n"));
    assert!(written.contains("args: ['mcp', 'pi']"));
}

#[test]
fn a_failing_pi_cli_fails_the_install_and_the_uninstall() {
    let (pi, folder) = fake_codex("failed-pi", 1);
    let extension = folder.join("pi/switchboard.ts");
    let error = install_pi(&pi, Path::new("/bin/switchboard"), &extension).unwrap_err();
    assert!(error.to_string().contains(r#""install""#), "{error}");
    let error = uninstall_pi(&pi, &extension).unwrap_err();
    assert!(error.to_string().contains(r#""remove""#), "{error}");
}

#[test]
fn uninstall_pi_says_to_reload_only_once_pi_has_removed_it() {
    // What the stand-in Pi CLI does, whether uninstall succeeds, and whether
    // it says to reload.
    let cases = [
        ("removed", "exit 0", true, true),
        (
            "not-installed",
            "echo \"No matching package found for $2\" >&2; exit 1",
            true,
            false,
        ),
        (
            "failed",
            "echo 'pi: permission denied' >&2; exit 1",
            false,
            false,
        ),
        // With malformed settings, Pi says so and that it found no package.
        (
            "malformed-settings",
            "echo 'pi: malformed settings.json' >&2; \
             echo \"No matching package found for $2\" >&2; exit 1",
            false,
            false,
        ),
    ];
    for (case, answer, succeeds, reloads) in cases {
        let (_, folder) = fake_codex(&format!("uninstall-pi-{case}"), 0);
        let script =
            format!("#!/bin/sh\necho \"$*\" >> \"$(dirname \"$0\")/calls.log\"\n{answer}\n");
        write_script(&folder.join("pi"), &script);
        let uninstall = Command::new(env!("CARGO_BIN_EXE_switchboard"))
            .args(["uninstall", "pi"])
            .env("PATH", format!("{}:/usr/bin:/bin", folder.display()))
            .env("HOME", &folder)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&uninstall.stdout);
        let stderr = String::from_utf8_lossy(&uninstall.stderr);
        assert_eq!(uninstall.status.success(), succeeds, "{case}: {stderr}");
        assert_eq!(stdout.contains("/reload"), reloads, "{case}: {stdout}");
        assert_eq!(stderr.contains("pi: "), !succeeds, "{case}: {stderr}");
        // Pi's "No matching package" is passed on only alongside another
        // complaint.
        let passed_on = stderr.contains("No matching package");
        assert_eq!(passed_on, case == "malformed-settings", "{case}: {stderr}");
        assert!(calls(&folder).starts_with("remove "), "{case}");
    }
}

#[test]
fn uninstall_fails_when_the_agent_cli_cannot_run() {
    for agent in ["claude", "codex", "pi"] {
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
fn config_creation_by_command() {
    // On a repeat, init says the file exists; install stays quiet about it.
    let rows: [(&[&str], Option<&str>); 3] = [
        (&["install", "claude"], None),
        (&["install", "codex"], None),
        (&["init"], Some("already exists")),
    ];
    for (args, repeat_says) in rows {
        let name = args.join("-");
        let (claude, folder) = fake_claude(&format!("config-{name}"));
        fs::copy(&claude, folder.join("codex")).unwrap();
        let work = folder.join("work");
        fs::create_dir_all(&work).unwrap();
        let config = work.join("switchboard.toml");

        let created = switchboard(args, &work, &folder);
        assert!(created.contains("Created"), "{name}: {created}");
        assert_eq!(fs::read_to_string(&config).unwrap(), "[linq]\n");

        fs::write(&config, KEPT).unwrap();
        let again = switchboard(args, &work, &folder);
        assert!(!again.contains("Created"), "{name}: {again}");
        match repeat_says {
            Some(message) => assert!(again.contains(message), "{name}: {again}"),
            None => assert!(!again.contains("switchboard.toml"), "{name}: {again}"),
        }
        assert_eq!(fs::read(&config).unwrap(), KEPT.as_bytes(), "{name}");
        let agent_ran = folder.join("calls.log").exists();
        assert_eq!(agent_ran, args[0] == "install", "{name}: agent CLI ran");
    }
}
