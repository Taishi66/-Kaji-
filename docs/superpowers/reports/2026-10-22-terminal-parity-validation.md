# Terminal parity and live confirmations — 2026-10-22

Validation begun 2026-10-22, completed 2026-10-23 on the local working tree.
No commit, push, merge or release is performed by this lot.

## Scope and discovered defects

The same lean terminal feature set is checked on Ubuntu x86_64 and macOS ARM64:
`--no-default-features --features tui,rustls-tls,system-keyring,update`. This
closes the earlier feature-set gap in which the Linux validation build omitted
keyring and update. Cargo downloads locked dependencies; no Linux system package
or host-security change is needed for these CLI checks.

Real tmux acceptance found that the state-machine Agent did not register live
confirmation receivers. A user could press `y`, see “allowed”, and still get no
execution. Standalone-machine tests had persisted decisions directly and missed
the live callback boundary. The Agent now supplies its existing confirmation
router to the approval operation; each receiver is registered before the prompt,
and its response becomes the existing hidden typed state effect. Standalone
persist-and-resume callers retain their contract. Replay uses recorded approvals.

The cancellation regression also found a legacy confirmation wait that ignored
the turn token. Both engines now cancel a pending wait without executing the
tool; cancellation wins over a concurrently ready decision. New Agent tests
exercise allow, deny, mixed two-request batches, cancellation and dropping a
waiting stream across both engines. Fixtures isolate permissions and memory,
handle curator inference separately, and check main inference counts without
mistaking background calls for duplicate main turns.

The CLI restore test relied on a configured host Git identity. Four fake scoped
author/committer values make the fixture portable without modifying user Git
configuration. This fixes the test only: production checkpoint creation on a host
without Git identity remains a separate open issue.

## Native verification

Pinned Rust 1.96.1; Linux Ubuntu 24.04.5/kernel 6.8 x86_64 on Atari, and macOS
27.0.1 ARM64. Incremental compilation and the Rust wrapper are disabled. Linux
uses two build jobs and macOS four. Core features: `rustls-tls` only; CLI features
as above. The final source is checked with locked, offline Cargo commands.
Keyring support is compiled, but fixtures set `KAJI_DISABLE_KEYRING=1` and do not
exercise a real Secret Service/Apple Keychain login. The updater is compiled and
linted; no live update or release installation is exercised.

| Gate | Ubuntu x86_64 | macOS ARM64 |
| --- | --- | --- |
| State-machine library lifecycle suite, including live Agent regressions | 49 passed | 49 passed |
| Path-denial, replay capture and hermetic replay integration | 15 + 22 + 3 passed | 15 + 22 + 3 passed |
| Recorded approval replay through Agent | 8 intercept tests passed | 8 intercept tests passed |
| Strict core clippy, all targets | Passed | Passed |
| Lean CLI library suite | 1,170 passed, 5 ignored | 1,170 passed, 5 ignored |
| Strict lean CLI clippy, all targets | Passed | Passed |
| Fresh lean-feature debug terminal build | Passed | Passed |
| Real TUI fixture, legacy and state-machine | Both passed | Both passed |

The initial CLI suite passed 1,170 tests with five ignored on both OSes; Linux
first exposed the Git-identity fixture failure. Final results after the production
confirmation fix are reported separately in the table. The five ignored cases
are explicit timing/artifact-generation helpers, not silently skipped failures.

The TUI fixture uses a private tmux socket, temporary Git project, isolated
configuration/data/memory and a deterministic localhost OpenAI SSE provider.
It launches bare `kaji`, checks 80×24 and 40×24 startup, previews a local text
document with zero model calls, sends an attachment, verifies the shell has not
run before approval, allows a write, refuses a second write, exits cleanly and
resumes the session without a repeated welcome. The same script runs on both OSes
and engines. It does not assess autonomous model quality or replace human visual
acceptance. Native shell sandbox fixtures were validated in the preceding lot;
this TUI lot runs with `KAJI_SHELL_SANDBOX=off` and does not reload AppArmor policy.

The portable [TUI fixture](../fixtures/kaji-terminal-smoke.py) is retained in the
repository. Invoke it with the validation binary and `--engine legacy` or
`--engine state-machine`. It waits for the idle composer after the final streamed
text before quitting: text visibility alone does not establish that the turn and
its journal have finished. An earlier Linux attempt quit during that window and
correctly resumed an interrupted turn; the final synchronized scenario passes.
The first attachment Enter validates completion; the second sends the prompt.

The local native-platform CI now includes the state-machine lifecycle/live-Agent
suite and the replay intercept target. YAML duplicate keys, matrix labels,
immutable action pins, Cargo flags, test-target existence and Bash syntax pass
local validation; this is not a remote workflow execution.

## Artifacts and limits

Local logs/builds: `/private/tmp/kaji-terminal-parity-20261022`; Atari equivalents:
`/tmp/kaji-terminal-parity-20261022`. Linux source/target caches stay in the
isolated directories recorded by the preceding report. Existing debug binaries
are preserved by atomic rename while fresh validation artifacts are built.
Final TUI artifacts: macOS `kaji-terminal-smoke-621udi5e` (legacy) and
`kaji-terminal-smoke-6e3aols5` (state-machine), under the user temporary directory;
Linux `/tmp/kaji-terminal-smoke-f30xn8xd` and `/tmp/kaji-terminal-smoke-0nony4yv`.
Each retains terminal captures, request bodies containing only fixture data and
six asserted workflow outcomes. Each run observed five main requests and two
session-title requests. These are deterministic transport/workflow checks.

The first extra macOS replay compile waited in dyld while loading a proc-macro
library. A process sample identified the wait; after interrupting only that
validation compile, the library's signature verified as valid on disk. An
unchanged locked/offline retry passed all eight replay-intercept tests. No cached
library, host-security policy or source change was needed for the retry.

On 2026-10-21, the earlier minimal-feature debug binary was installed in
`/home/isha/.local/bin/kaji` on Atari, and interactive PATH resolution was verified.
That install is distinct from these validation artifacts. Ordinary use is
`cd /path/to/project && kaji`; provider configuration is a first-use step.

Full/default/workspace/release checks, Linux ARM64/macOS Intel native runs,
matched optimized performance/RAM/long-session measurements, broad terminal
acceptance, full-agent isolation and production checkpoint identity remain open.
No universal optimization or release-readiness claim follows from these gates.
GitHub CI remains configured locally and has not run on the remote.

Design: [live confirmations](../specs/2026-10-22-live-tool-confirmations-design.md).
