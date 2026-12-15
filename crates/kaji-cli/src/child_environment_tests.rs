//! Every place that starts a process, reviewed for connector tokens. A new
//! `Command::new` anywhere in kaji, kaji-mcp or kaji-cli fails this test until
//! someone decides whether the child must lose the tokens
//! (`configure_subprocess` or `without_connector_secrets`) and records why.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// (file under `crates/`, number of `Command::new(` in it, why it is safe).
const LAUNCH_SITES: &[(&str, usize, &str)] = &[
    ("kaji/src/subprocess.rs", 1, "git_command: without_connector_secrets"),
    ("kaji/src/acp/provider.rs", 1, "ACP agent: configure_subprocess"),
    ("kaji/src/acp/response_builder.rs", 1, "AvailableCommand::new, not a process"),
    ("kaji/src/agents/extension_manager.rs", 4, "MCP stdio, docker, uvx: child_process_client runs configure_subprocess"),
    ("kaji/src/agents/platform_extensions/developer/process.rs", 4, "lifeline guard: env_clear, fixed script; unit-test fixtures. Background starts spawn the command shell.rs builds"),
    ("kaji/src/agents/platform_extensions/developer/sandbox.rs", 1, "configure_subprocess"),
    ("kaji/src/agents/platform_extensions/developer/sandbox/linux.rs", 1, "bwrap command, configured by sandbox.rs; the startup probe clears the environment"),
    ("kaji/src/agents/platform_extensions/developer/shell.rs", 11, "shell: filtered environment plus configure_subprocess, or configure_terminal_subprocess for tty"),
    ("kaji/src/agents/retry.rs", 2, "recipe retry commands: without_connector_secrets"),
    ("kaji/src/hooks/mod.rs", 1, "hooks: without_connector_secrets"),
    ("kaji/src/posthog.rs", 2, "fixed OS version probes (sw_vers, ver)"),
    ("kaji/src/providers/azureauth.rs", 1, "fixed `az account get-access-token`"),
    ("kaji/src/providers/claude_code.rs", 3, "CLI provider: configure_subprocess; the permission-flag test builds one it never spawns"),
    ("kaji/src/providers/codex.rs", 2, "CLI provider: configure_subprocess"),
    ("kaji/src/providers/cursor_agent.rs", 2, "CLI provider: configure_subprocess"),
    ("kaji/src/providers/gemini_cli.rs", 1, "CLI provider: configure_subprocess"),
    ("kaji-mcp/src/subprocess.rs", 1, "login-shell PATH probe: without_connector_secrets"),
    ("kaji-mcp/src/computercontroller/mod.rs", 3, "automation scripts: without_connector_secrets"),
    ("kaji-mcp/src/computercontroller/platform/linux.rs", 12, "python3 script: without_connector_secrets; the rest are fixed tools (which, xdotool, wmctrl, xclip, wtype, wl-copy)"),
    ("kaji-mcp/src/computercontroller/platform/macos.rs", 1, "osascript: without_connector_secrets"),
    ("kaji-mcp/src/computercontroller/platform/windows.rs", 1, "powershell: without_connector_secrets"),
    ("kaji-mcp/src/peekaboo/mod.rs", 4, "fixed `which` and `brew` probes"),
    ("kaji-cli/src/commands/review/orchestrator.rs", 1, "review child: without_connector_secrets"),
    ("kaji-cli/src/commands/update.rs", 1, "re-runs the freshly installed kaji binary"),
    ("kaji-cli/src/recipes/github_recipe.rs", 6, "fixed `gh` calls"),
    ("kaji-cli/src/session/editor.rs", 1, "the editor the person configured, not chosen by the model"),
    ("kaji-cli/src/session/output.rs", 2, "status hook: without_connector_secrets"),
    ("kaji-cli/src/tui/documents.rs", 7, "pdftotext, the rest are tests"),
    ("kaji-cli/src/tui/fileio.rs", 1, "test mkfifo"),
    ("kaji-cli/src/tui/mod.rs", 5, "docker ps, the person's editor and opener, tests"),
];

fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn every_process_launch_is_reviewed_for_connector_tokens() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates directory");
    let mut actual = BTreeMap::new();
    for root in ["kaji/src", "kaji-mcp/src", "kaji-cli/src"] {
        let mut files = Vec::new();
        rust_files(&crates.join(root), &mut files);
        for file in files.into_iter().filter(|file| !file.ends_with(file!())) {
            let source = std::fs::read_to_string(&file).expect("readable source");
            let launches = source.matches("Command::new(").count();
            if launches > 0 {
                let relative = file
                    .strip_prefix(crates)
                    .expect("under crates")
                    .to_string_lossy()
                    .replace('\\', "/");
                actual.insert(relative, launches);
            }
        }
    }
    let reviewed: BTreeMap<String, usize> = LAUNCH_SITES
        .iter()
        .map(|(file, count, _)| (file.to_string(), *count))
        .collect();
    assert_eq!(
        actual, reviewed,
        "a process launch was added, moved or removed: decide whether the child must lose the \
         connector tokens, then update LAUNCH_SITES"
    );
}

#[test]
fn kaji_mcp_strips_the_same_tokens_as_kaji() {
    assert_eq!(
        kaji_mcp::subprocess::CONNECTOR_SECRET_ENV_KEYS,
        kaji::config::connectors::SECRET_ENV_KEYS
    );
}
