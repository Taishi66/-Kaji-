# Linux/macOS native shell sandbox — validation 2026-10-21

Local changes above `56b68ab91` and the preserved earlier security lots. No commit,
push, merge, release or installed-binary update has been performed.

## Delivered behavior

The opt-in `KAJI_SHELL_SANDBOX=workspace` now selects a native backend on Linux as
well as macOS. Mode is captured at ShellTool creation; later environment changes,
tool arguments and Auto approval cannot disable it. Unknown mode values fail
initialization. Isolation setup/launch failures never retry on the host. Both
agent engines use this implementation and record its ordinary tool results.

Linux uses absolute `/usr/bin/bwrap`: required user/PID/IPC/UTS/network namespaces,
private proc/dev, disabled further user namespaces, no capabilities and a detached
terminal session. Only named system runtime paths, canonical workspace and private
job storage are mounted. Root/system mounts are read-only. A native-architecture
seccomp filter blocks sockets/socketpair, io_uring setup, keyring and privileged
namespace/process escape operations; unexpected architectures/x32 are refused.
The filter FD is inherited only by the forked launcher and consumed before Bash.
No new Cargo dependency or privileged daemon was introduced. Bubblewrap is an
explicit system prerequisite for this optional mode.

Existing `.git`, `.kaji`, `.agents`, `.codex` paths are bound read-only. Symlinked
metadata is refused rather than expose a target or leave a replaceable alias.
Absent paths receive temporary empty guards. A private, process-shared workspace
lock prevents concurrent jobs from removing active guards; a busy job is refused
without waiting outside its command timeout. Owned empty guards are removed only
after reaping, using device/inode checks. User data and pre-existing paths stay.
An abruptly dropped execution future retains guards while kill-on-drop terminates
the launcher/namespace. Empty guard directories may remain in that exceptional
case. Private per-user lock files persist outside the project, one per workspace.

macOS retains its embedded sandbox-exec policy. Both backends share fixed Bash,
no startup profiles/login-PATH probe, environment clearing and private HOME/TMPDIR.
The boundary is the native shell, not all file/document/MCP/hook/provider paths.

## Native evidence

| Gate | Ubuntu Linux x86_64 | macOS ARM64 |
| --- | --- | --- |
| Developer unit tests | 61 passed | 59 passed |
| Native sandbox integration | 9 passed | 7 passed |
| Path permission integration | 15 passed | 15 passed |
| Replay capture | 22 passed | 22 passed |
| Replay hermeticity | 3 passed | 3 passed |
| Existing environment integration | 1 passed | 1 passed |
| Distinct tests in selected final gates | **111 passed** | **107 passed** |
| Strict core all-target clippy | Passed, 1m27s | Passed; final fixture update rechecked in 13.67s |
| CLI build / recipe | Build and deterministic CLI recipe passed | Build and deterministic CLI recipe passed |

Two helper test functions are intentionally ignored by each outer integration
harness; parent tests actually invoke them in controlled subprocesses. No native
isolation check was skipped or counted as a success because setup failed.

Linux: Atari, Ubuntu 24.04.5 LTS, kernel `6.8.0-147-generic`, UID 1000,
Bubblewrap 0.9.0. macOS: 27.0.1, ARM64. Both use the repository-pinned Rust 1.96.1;
Rustup fetched that toolchain into the existing Linux user's toolchain storage.
Core gates select `--no-default-features --features rustls-tls`, locked/offline
after the initial dependency fetch. Incremental compilation and the wrapper are
disabled; Linux uses two build jobs and macOS four.

The shared fixtures use private temporary projects, fake credentials and owned
listeners. A small C socket probe is compiled in each network fixture; its host
control connections must succeed and be drained first. In isolation it must print
a start marker, then fail with EPERM. A missing command, failed executable startup
or unhealthy listener cannot masquerade as network protection. TCP, UDP, pathname
Unix sockets and descendants are covered on both OSes; Linux additionally tests
abstract Unix sockets, guard contention and a dropped execution future.

Other cases cover outside reads/writes, file/directory symlinks, quoted/newline
workspace paths, existing/absent metadata, rename, environment/profile suppression,
immutable mode, unavailable backend, timeout, cancellation and background cleanup.
Full Auto-mode turns prove actual shell work succeeds inside the workspace and
outside writes fail on both engines, with errors recorded in session events.

## Linux compatibility approval and cleanup

Initial probes and kernel audit identify AppArmor's generic `unprivileged_userns`
profile denying Bubblewrap's uid-map operation and namespace capabilities. Merely
finding Bubblewrap and `unprivileged_userns_clone=1` does not prove readiness.

The maintainer explicitly approved loading the temporary compatibility profile
and removing it after tests. The exact reviewed fixture is
`docs/superpowers/fixtures/kaji-bubblewrap-userns.apparmor`, SHA256
`0fc0436904617a59d54ac82a20a4f136a0e38e5c49559f86f714a48539eca502`.
It attaches only to `/usr/bin/bwrap`, authorizing its user namespaces. Syntax was
checked with `apparmor_parser -Q -K` before approval or loading.

Native runs verify that SHA, load with `apparmor_parser -a -K`, and install an EXIT
trap removing the same profile with `-R -K`; signal traps also exit through cleanup.
The namespace probe, eight-case first integration gate and nine-case final gate
all reported **temporary_profile_removed**. No host sysctl or persistent AppArmor
configuration file was changed. The fixture is not an automatic product installer.
Atari's normal policy remains incompatible until its administrator explicitly
chooses a supported system configuration; after cleanup, ordinary launches must
again refuse rather than use host execution.

Final post-recipe verification reports `test_profile_count=0`,
`apparmor_restrict_unprivileged_userns=1`, and the original namespace probe again
fails with `uid map: Permission denied` (exit 1). This confirms restoration of
the observed host behavior, not a passing isolation run under the restored policy.

Ubuntu documents the relevant application-specific namespace policy:
<https://documentation.ubuntu.com/security/security-features/privilege-restriction/apparmor/>.
The first Linux compile also caught SHA-256 output formatting unsupported by the
current sha2 version; it was fixed without adding a dependency.

## Replay portability correction

The initial Linux replay-hermeticity gate failed two checkpoint-control assertions:
the temporary bare checkpoint repository had no Git author/committer identity.
`git var GIT_AUTHOR_IDENT` confirmed the host has none. The fixture now supplies
fake author/committer environment values under its existing env lock, scoped to
that test. No user/global Git configuration was changed and no assertion weakened.
All three tests then passed on Linux and macOS. CI also uses a fake runner-local
identity. This does not change production checkpoint identity behavior.

## Artifacts, CLI and remaining gates

Linux sources/builds are isolated in `/tmp/kaji-linux-validation-20261021` and
`/tmp/kaji-linux-validation-20261021-target`; fixture data has its own temporary
root. No existing NAS checkout or executable was replaced.
The new macOS lean-feature CLI is `/private/tmp/kaji-shell-cli-vu31z2vs/kaji`.
The original `target/debug/kaji` was preserved by atomic renames; its before/after
SHA256 is `5209b6105bdffb789c7accdc0f2da2e19e07b984cd72113ad3ad4422227ae740`.

macOS rebuilt CLI + `kaji run --recipe kaji-self-test.yaml`, `test_phases=sandbox`,
quick depth, isolated configuration and a deterministic local SSE provider: passed.
The actual nested shell wrote/read the workspace probe, the outside fake-secret
read was refused, and the fake file stayed unchanged. Artifacts:
`/private/tmp/kaji-sandbox-cli-smoke-igkrdij6/`.
This verifies recipe/CLI/tools with controlled inference, not autonomous model
quality or completion of every self-test phase.

Linux CLI build: `--no-default-features --features tui,rustls-tls`, 2m23s after
dependency fetching and core gates, executable
`/tmp/kaji-linux-validation-20261021-target/debug/kaji`. The same updated recipe
and controlled SSE protocol passed natively with the temporarily approved
launcher profile; artifacts: `/tmp/kaji-sandbox-cli-smoke-bolnux9x/`. Cleanup
reported **temporary_profile_removed**. This build excludes the optional keyring
and updater; the macOS validation build includes them. No full build parity or
release artifact claim follows from these deliberately identified feature sets.

The portability workflow now installs the normal Bubblewrap package and requires
real Linux sandbox fixtures. It never auto-loads compatibility policy or disables
host restrictions; a refusal fails the gate. The four-runner configuration is
checked locally, not executed/published. Linux ARM64, macOS Intel and other OS/
kernel versions remain unverified. Full/default workspace/release checks, full
TUI acceptance and matched performance/RAM measurements are still open. No CPU,
RAM, hostile-output resource limit or whole-agent isolation claim is made.

Final per-file rustfmt `--check`, workflow YAML/command checks and
`git diff --check` pass. No unrelated file was reformatted.

Design: [Linux sandbox](../specs/2026-10-21-linux-shell-sandbox-design.md).
