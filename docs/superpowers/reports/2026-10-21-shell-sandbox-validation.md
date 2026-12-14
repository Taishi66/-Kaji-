# Opt-in native shell sandbox validation — 2026-10-21

Base: `56b68ab91`, plus the preserved local path-denial lot. This report describes
local source work; no commit, push, merge or installed binary update is implied.

## Contract and implementation

The maintainer explicitly selected opt-in activation. `KAJI_SHELL_SANDBOX=workspace`
is captured when the native Developer ShellTool is constructed. Unset/`off`
retains host mode; unknown/non-UTF-8 values fail initialization. Tool arguments,
approval Auto mode and later environment changes cannot disable an existing tool's
policy. Failure to prepare or launch isolation returns a tool error without a host
retry. Other platforms refuse requested workspace execution.

The macOS backend invokes the absolute `/usr/bin/sandbox-exec` with an embedded,
default-deny profile. Dynamic paths are `-D` parameters, not Scheme interpolation.
The existing absolute session working directory is canonicalized; root, home,
home ancestors, missing directories and relative/missing session paths are refused.
Each command gets a private TempDir retained until command completion and cleanup.
Its HOME and TMPDIR are independent of the parent's home and other jobs.

The shell is `/bin/bash --noprofile --norc -c`, with `env_clear`, system PATH,
LC_ALL, private HOME/TMPDIR and optional session ID. Strict mode never starts the
host login-PATH probe. Neither provider keys nor arbitrary inherited environment,
startup hooks, authentication sockets or proxy/injection variables are passed.

The policy permits workspace/private-temp data access and system runtime reads
from `/System`, `/bin`, `/sbin`, `/usr/{bin,sbin,lib,libexec,share}` and
`/Library/Apple`, plus named passwd/group/timezone/random-device files. Metadata
reads are global; the root directory itself is readable for dyld's root-relative
open operations. This is not permission to read arbitrary files below root.
Only the named opendirectory Mach lookup is allowed; general service/keychain
lookup and networking remain denied. Writes to project `.git`, `.kaji`, `.agents`
and `.codex` are denied, including directory rename. Stdout/stderr/null devices
remain usable. Reads of files already inside the project are allowed.

Cancellation/timeout preserve process-group termination. Strict mode additionally
terminates remaining processes in the group after a normal shell exit, before
deleting private storage. This is not a hostile-process resource limit or proof
against a child that changes process groups; the kernel sandbox remains inherited.

Both agent engines use the shared native shell implementation. Shell results are
already recorded in `tool_result`; no new external state is spliced into the
prompt and no new replay event kind is needed.

## Verification

Hermit toolchain, `RUSTC_WRAPPER=`, `CARGO_INCREMENTAL=0`, `CARGO_BUILD_JOBS=4`,
locked/offline dependency resolution. Core gates select `--no-default-features
--features rustls-tls`.

- Developer unit tests: **59 passed**, zero failed/ignored, including the three
  new mode/root-validation tests and existing shell/stream/process tests.
- Path permission integration: **15 passed**.
- Replay capture: **22 passed**; replay hermeticity: **3 passed**.
- Existing shell environment integration: **1 passed**, with its subprocess
  fixture deliberately ignored by the outer harness and invoked by the parent.
- Native sandbox integration: **7 passed**, zero failed; its ignored subprocess
  helper is invoked by the parent fixtures, not skipped as an isolation check.
- Strict core all-target clippy: **passed**, 4 minutes 50 seconds.

Total for these selected final gates: **107 distinct tests passed**, zero failed;
two intentionally ignored outer-harness helpers run inside controlled subprocesses.
Per-file rustfmt `--check` and `git diff --check`: **passed** after final Rust edits.

The native suite uses real sandbox-exec, fake secrets, private temporary projects
and owned loopback/Unix listeners. It covers allowed workspace/private-temp work,
environment/profile suppression, quoted/newline paths, outside reads/writes,
file/directory symlink escapes, protected metadata writes/rename, TCP/UDP/Unix
connections, descendants, timeout, cancellation, background cleanup, immutable
activation and both full agent loops in Auto mode. A separate fixture makes the
native backend inexecutable while leaving host Bash available, to check that
launch refusal cannot trigger an unsandboxed retry.

macOS refuses applying sandbox-exec inside the Codex enclosing sandbox. Native
checks therefore run with explicit execution approval outside it. Initial profile
probes aborted in Apple's dyld/libignition startup; the system's installed
`/System/Library/Sandbox/Profiles/dyld-support.sb` showed the required root-directory
read. Adding that literal read fixed startup without importing the broader
`system.sb` policy. No isolation success is inferred from a refused launch.
The initial cleanup test had an assertion expecting a serialized `false` field
that is actually omitted; the assertion was corrected before the final gate.

The lean CLI feature set (`tui,rustls-tls,system-keyring,update`) builds successfully.
The validation executable is `/private/tmp/kaji-shell-cli-nma2dp3r/kaji`; the existing
`target/debug/kaji` was preserved by atomic renames, SHA256 before/after:
`5209b6105bdffb789c7accdc0f2da2e19e07b984cd72113ad3ad4422227ae740`.
The custom `rustc -o` destination generated two expected output-path warnings;
these are separate from the strict clippy gate.

The updated `kaji-self-test.yaml` has a bounded `test_phases=sandbox` smoke phase.
The first local-model launch mistakenly used `--no-profile` without an explicit
builtin, which removes recipe extensions too. It exited zero without tool calls
or a probe file: **not a passing sandbox check**. First artifacts:
`/private/tmp/kaji-sandbox-recipe-__t9yy_2/`. The corrected launch adds
`--with-builtin developer` and keeps all configuration/data in temporary storage.
That local `ollama/qwen3.5:4b` retry also exited zero without creating the probe;
it is not counted as a passing autonomous recipe run. Retry artifacts:
`/private/tmp/kaji-sandbox-recipe-7dyw59l7/`. Both outside fixtures stayed unchanged.

The corrected recipe also ran through the real rebuilt CLI with a deterministic
local OpenAI-compatible SSE fixture: **passed**. Three provider requests carried
the rendered recipe and actual tool results. Workspace write/read via a nested
shell succeeded; the outside fake-secret read returned `Operation not permitted`,
without exposing its contents, and the file stayed unchanged. Artifacts:
`/private/tmp/kaji-sandbox-cli-smoke-39cqible/{stdout.jsonl,requests.json,stderr.log}`.
This verifies CLI/recipe/tool plumbing with controlled inference, not autonomous
model quality or completion of all self-test phases. No external service was used.

## Remaining limits

Native macOS only. Apple does not support custom third-party SBPL profiles:
<https://developer.apple.com/forums/thread/661939>. The backend needs continuing
version-specific testing and fails closed when unavailable. No Linux/Windows
runtime proof or full workspace/default-feature build was performed.

This confines the native shell and inherited descendants. In-process document,
read/write/edit tools, MCP servers, hooks and external provider runtimes have
separate access; secrets inside the selected workspace remain readable. No claim
of full-agent isolation, full secret protection, CPU/RAM/output limits or a complete
syscall/security audit. The broader security roadmap milestone remains open.

Design: [shell sandbox](../specs/2026-10-21-shell-sandbox-design.md).
