# Opt-in shell sandbox — 2026-10-21

Base commit `56b68ab91` plus the preserved, locally validated path-denial lot.
The maintainer requested continued terminal roadmap work and explicitly selected
an opt-in shell sandbox. GitHub issues are disabled; this specification records
the feature scope before implementation, as in the preceding security lots.
Canonical source: `01 - Projets/KAJI/Roadmap.md:148`.

## Problem and outcome

The native Developer shell currently executes with host filesystem/network
access. Process groups and filtered provider environment keys do not confine
reads, writes or descendants. Introduce a real, deliberately restricted first
backend on this machine, while retaining existing host execution when disabled.

`KAJI_SHELL_SANDBOX=workspace` selects an immutable policy when ShellTool is
created. Unset or `off` retains host execution. Unknown or non-UTF-8 values fail
initialization. No model-controlled tool parameter or automatic retry can turn
the policy off. Approval modes, including Auto, do not bypass it.

## Boundary

First backend: native macOS `/usr/bin/sandbox-exec`, with a profile authored for
this lot. Other platforms refuse requested workspace execution. Use an absolute
existing session working directory, canonicalize it, and reject root/home or an
ancestor of home as a workspace. Do not infer a missing session working directory.
Create a private temporary directory per command for HOME and TMPDIR; give no
access to sibling temporary directories. Permit reads of the workspace plus a
small, documented system runtime/tool set; permit writes only to the workspace,
private job directory and standard null/stdout/stderr handles. Protect project
security metadata from writes. Workspace contents themselves remain available
to the command; this cannot identify secrets inside project source files.

Use fixed `/bin/bash --noprofile --norc -c`, a clean environment and a fixed system
PATH. Do not run the login-PATH probe in sandbox mode. Set private HOME/TMPDIR
and the session ID only; do not inherit provider keys, arbitrary keys, SSH/auth
sockets, proxy variables, shell startup hooks or runtime injection variables.
This first mode is intentionally for system tools and workspace-local executables,
not automatic access to home-installed toolchains or package registries.

Default-deny network, including loopback and Unix sockets. Descendants inherit
the same kernel policy. Permit only narrowly needed process/system operations;
do not grant general Mach service lookup or keychain/launch-service access.
Use profile parameters for dynamic paths, never interpolate untrusted paths into
Scheme. Missing backend, invalid profile or failed application must return an
error; never retry without sandboxing. Cancellation/timeout keep process-group
cleanup and the private-directory lifetime through reaping.

Both agent engines and delegated native shell tools share ShellTool. Tool results
already pass through replay's recorded `tool_result`; replay must not reconstruct
or execute the sandbox. No new external state is inserted into prompt assembly.

## Verification

Use temporary files and fake secrets only. Test real system commands and a
descendant; permit workspace/temp work while denying outside reads/writes,
symlink escapes, protected metadata writes, Unix socket connections and TCP
connections to an owned localhost fixture. Exercise timeout/cancellation and
confirm parent environment/files stay intact. Verify startup-hook suppression,
invalid/missing configuration and unsupported backends. Native sandbox checks
must actually execute outside an enclosing sandbox when macOS refuses nesting;
never skip or report that refusal as successful isolation.

Use the inherited authorization for targeted tests/clippy. Format only touched
files, preserve all earlier changes, and update the recipe, README, repository
roadmap and validation report. Validate real legacy/state-machine turns using a
synthetic provider. Any binary needed for recipe validation uses a separate
destination; do not replace the maintainer's installed/debug executable.

## Limits and sources

This confines the native shell, not the whole agent. In-process write/edit,
document readers, MCP servers, hooks and remote/delegated provider runtimes
remain outside this boundary. No claim of full secret isolation, hostile-output
resource containment, Linux/Windows support, complete syscall auditing or
competitive superiority. Explicit host exceptions require a separately launched
host-mode process chosen by the operator; there is no in-session escape button.

Amended 2026-12-15: other model-triggered execution and write paths now follow
the same mode at tool dispatch. Recipe retry commands run inside the sandbox;
in-process write/edit and computercontroller document writes are held to the
shell's workspace write rules; computercontroller scripts, scheduled recipe runs
and ACP client terminals are refused. MCP servers, hooks, document readers and
delegated provider runtimes remain outside, as above. See the README.

Apple does not support custom SBPL profiles for third-party development:
https://developer.apple.com/forums/thread/661939 . The local backend must therefore
be exercised on supported releases and fail closed when unavailable. Current
primary-source reference for the executable path and inherited policy model:
https://github.com/openai/codex/blob/main/codex-rs/sandboxing/src/seatbelt.rs and
`seatbelt_base_policy.sbpl` in the same directory. This implementation does not
copy a complete upstream policy or adopt its broader access allowances.
