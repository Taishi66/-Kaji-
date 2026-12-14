# Kaji roadmap

Updated 2026-10-23. This is the repository view of the maintainer's canonical
project roadmap. Historical delivery records and architectural decisions remain
in the maintainer's vault.

**Resumed at the maintainer's request, 2026-10-09.** Changes are preserved.
The preceding lot was published as `3b9e3189a` on the tracked
`feat/kaji-init` branch. The published source excludes earlier forge,
mission-control and Git-display edits and generated graph files, which stay local.
Its isolated CLI library suite passes **1,146 tests, zero failures, two ignored**.
Strict lean CLI clippy on all targets also passes for that isolated source.
The document preview/suggestion lot passed the lean CLI library suite, strict
clippy and a rebuilt debug terminal. The earlier minimal-terminal baseline also
passed default-feature tests and produced optimised executables and matched
runtime measurements. Those executables and measurements precede this lot.
Remaining workspace-wide checks are required before release/merge.

## Current priority: the terminal

A minimal, polished terminal that makes tasks, activity and decisions easy to
understand. The maintainer clarified that runtime speed, responsiveness and RAM
efficiency take priority over executable size. Disk footprint is secondary if
the runtime benefits are measured.
The desktop follows terminal work. Existing UI copy stays in English; kanji remain
visual accents accompanied by meaningful text.

**Primary platforms, maintainer decision 2026-10-21: Linux and macOS, with equal
priority.** Windows is secondary. Completion requires evidence on both OSes;
macOS-only validation does not close a terminal feature. Target full functional
parity, reliable isolation and measured performance/RAM, without claiming a
universal numerical optimum. Desktop Tauri stays after this terminal work.

Next platform gates, before claiming terminal readiness:

- [x] Record the Linux/macOS priority in repository agent instructions and acceptance criteria.
- [x] Configure native terminal portability CI for Linux/macOS on x86_64 and ARM64.
  The workflow is local and has not run; configuration is not validation evidence.
- [x] Deliver and verify the first Linux native shell backend on Ubuntu x86_64:
  Bubblewrap/seccomp, 111 selected tests, both engines and a real CLI recipe pass.
  macOS ARM64 retains 107 passing selected tests. Host prerequisites and remaining
  architecture/distribution gates are documented below; no silent downgrade.
- [x] Pass native builds, targeted tests and strict clippy on both primary OSes,
  with real legacy/state-machine turns and CLI/TUI workflows.
  Verified on Ubuntu x86_64 and macOS ARM64 with the same lean CLI features and
  a deterministic localhost provider. Other architectures, broader terminal
  acceptance, default/workspace/release checks and performance remain open.
- [ ] Measure startup, interactive latency, peak/idle/long-session RAM and disk
  growth separately on both OSes using the same bounded workload. Keep compiler
  time, model latency and sandbox overhead separate from runtime improvements.
- [ ] Finish default-feature/workspace/release checks and terminal acceptance on
  both OSes; document supported distributions, OS versions and architectures.

Contracts and observed platform gaps:
[primary-platform design](docs/superpowers/specs/2026-10-21-terminal-platforms-design.md),
[validation report](docs/superpowers/reports/2026-10-21-terminal-platforms-validation.md).
Initial read-only probes on Atari (Ubuntu 24.04.5, kernel 6.8, Bubblewrap 0.9.0)
failed namespace setup. Kernel audit confirmed AppArmor denials. The maintainer
then explicitly approved a temporary launcher-specific compatibility profile;
native tests and the real CLI recipe pass with it, and each run removes it.
No persistent host policy/sysctl change was made. A compatible host policy remains
a prerequisite; installing/finding a launcher is not proof of working isolation.

## Implemented and locally validated

| Change | State | Evidence |
| --- | --- | --- |
| Short welcome; complete help on demand | Validated | `tui/mod.rs`, startup render tests |
| Shared, short command descriptions | Validated | `COMMANDS` in `tui/app.rs` |
| One height measurement per chat line | Validated | `tui/ui.rs`, loader regression test |
| Separate lean build | Configuration written | `profile.lean`, `just release-lean`; features documented in README |
| Persistent permission-mode name | Validated | `tui/statusbar.rs`, mode and highlight tests |
| Standard text by default; optional Nerd Font icons | Validated | `tui/icons.rs`, `App::new`, resolver tests |
| Labelled tokens, agents and thinking; activity preserved as the bar narrows | Validated | `tui/statusbar.rs`, `tui/ui.rs`, narrow-bar test |
| Compact, responsive command palette | Validated | Six visible entries, stacked descriptions in narrow columns, selection/render tests |
| Bounded Markdown render cache | Validated | At most 256 recent answers and 1 MiB of retained payload; source maps included, exact text/width/theme invalidation; explicit RAM/CPU tradeoff |
| File completion sends on the next Enter | Validated | File dropdown closes; directory completion keeps its children |
| Readable tool grant before approval | Validated | Command and refusal visible at 80×24 and 40×24; anti-masking tests retained |
| Honest headless failure result | Validated | Typed provider failures exit 1 in text/JSON/stream-JSON, both engines; success still exits 0 |
| Hide internal context on resume/restore | Validated | Uses the typed metadata; user text and stored history are preserved |
| Kaji-specific setup documentation | Written | README |
| Local document previews through `/open <path>` | Validated | Code/UTF-16, DOCX, ODT, PPTX, XLSX, PDF text and PNG/JPEG/WebP; bounded worker and hostile-input tests |
| Readable documents across terminal widths | Validated | Cached Unicode wrapping, last-page resize regression, read-only document footer |
| Suggestions off by default, `/suggest on\|off` | Validated | Current chat context, bounded streamed output, cancellation and failure cleanup; localhost terminal checks |

Validation and subsequent publication were explicitly authorised on 2026-10-09.
The preceding preview/suggestion working tree passed **1,157 tests, zero failures, two ignored**.
Strict lean CLI clippy and debug compilation pass. The previous baseline passed
1,130 tests in both lean and default-feature configurations; default-feature and
workspace checks have not been repeated for the latest lot.
That 1,157 count includes 11 tests from the earlier local edits excluded from
the published commit. Its isolated source passes 1,146 tests instead;
the test count difference is deliberate, not skipped tests.
One ignored test is the explicit render timing comparison, run separately.
Earlier local changes to the
forge thread, mission control and Git display are preserved and are not claimed
as delivered by this session.

## Earlier minimal-terminal acceptance steps

Completed checks below belong to the baseline before the document/suggestion
lot. Outstanding release, recipe and comparative checks remain applicable.

- [x] Build the lean-feature debug executable and launch its terminal.
- [x] Complete initial optimised lean and full builds; final fixes require rebuilt artifacts.
- [x] Run the lean CLI library tests, including welcome, palette, modes, Unicode,
  loader, cache invalidation and turn navigation (1,130 passed).
- [x] Run clippy on all lean CLI targets with `-D warnings`, including headless failure handling and resume/restore metadata filtering.
- [x] Run the default-feature CLI library suite in release mode (1,130 passed, zero failed, two ignored).
- [ ] Check the remaining workspace before release or merge.
- [x] Run the manual debug render comparison: 32 answers, 9.340 → 3.975 ms/frame;
  128 answers, 28.074 → 23.045 ms/frame (80×24, 200 frames per variant).
- [x] Inspect real startup and command palette at 80×24 and 40×24 in an isolated
  tmux terminal (before the final status-bar spacing change).
- [x] Inspect wide/light layouts, readable approvals, denial and mode changes on the rebuilt debug binary.
- [x] Finish the optimised lean binary containing all final fixes; eight real-binary headless checks pass.
- [x] Finish the full optimised binary containing all final fixes.
- [x] Measure the final release renderer: 32 answers 0.711 → 0.277 ms/frame;
  128 answers 2.734 → 2.725 ms/frame (no material long-history gain established).
- [x] Verify real startup, session resume, file attachment and interruption using an isolated localhost provider.
- [x] Verify the final metadata filter hides internal context on session resume with the rebuilt binary.
- [x] Attempt the updated self-test recipe; the configured model returns HTTP 410 (retired).
- [ ] Obtain a successful recipe run with an available model; no provider configuration was changed.
- [ ] Extend the baseline to peak RSS, much longer sessions, input latency and
  tool workloads in both engines. Compare competitor runtime, task success and
  token cost using the same model before claiming competitive superiority.
- [x] Establish a matched 32-turn runtime baseline: lean/full startup medians
  86.83/86.02 ms (warm), idle RSS 44.47/49.00 MiB, after 32 answers 105.20/109.84 MiB,
  local turn latency 141.65/141.66 ms. Corrected fixture handles ancillary calls;
  counts verified: 192 main turns, 192 suggestions and six memory curations.
  Small RSS saving, no meaningful runtime speed advantage established.

The matched runtime fixture uses the same 32 Markdown answers, fresh session and
memory stores, 80×24 terminals and three alternating passes per variant. It measures
startup to a usable terminal, process-tree RSS and local turn-to-display
latency. This isolates local harness overhead; it is not a model-quality or
cold-machine benchmark. Runtime performance and RAM determine the preferred
distribution; binary size alone does not.

The maintainer explicitly requested builds, tests and clippy on 2026-10-09.
The local `sccache` wrapper fails even outside the sandbox; validation uses direct
compilation with `RUSTC_WRAPPER=`. Validation resumed at the maintainer's request.
Rust 1.96.1 on macOS 27 rejected the stripped `sqlx-macros` dylib. An explicit
`strip = "none"` override for this dev dependency fixes the test build; lean
build-time dependencies have the same exemption, with final binary stripping kept.
The existing `target/debug/deps` contains 893,903 entries (directory enumeration
took 38.85 seconds). Lean validation uses `/tmp/kaji-validation-2026-10-09`;
the full release build reuses the existing `target/release` cache. Lean builds use four jobs; the full build uses two jobs, with incremental compilation disabled. Existing build
artifacts are preserved; a disk-retention policy needs separate review.
Both debug and release render workloads and a matched 32-turn runtime baseline
are measured. Competitor runtime and task evaluations remain pending. Real
terminal checks passed on the final debug binary. See the
[validation report](docs/superpowers/reports/2026-10-09-terminal-validation.md).

Resume commands and environment details are in that report. The previous baseline passed
1,130 CLI library tests, lean CLI clippy and five targeted security integration tests. No commit, push or installed-binary
replacement was performed. Preserve the earlier unrelated local edits when resuming.

## Code, chat and documents — latest validated lot

The maintainer chose previews inside the terminal, according to its graphical
capabilities. `/open <path>` loads locally without a model request. One dedicated
reader and a latest-request queue keep loading out of the event loop; stale
results cannot reopen a closed viewer or replace a newer file. Reload failures
preserve the previous readable snapshot. Rich documents are read-only previews;
Unicode wrapping is cached for the current width. PNG/JPEG/WebP use colour half
blocks with a retained thumbnail of at most 160×160 pixels.

Office previews extract text without running macros, formulas or external links.
ZIP entry count, central-directory size and XML expansion are bounded; DTDs are
rejected. PDF text conversion requires `pdftotext`, uses a private bounded input
snapshot, clears inherited secrets, times out and reaps its child. Converter
resource limits vary by platform; there is no hard converter RAM limit on macOS
and this is not an OS sandbox. Graphics, layout, OCR and spreadsheet formatting
are not reproduced. Explicit Office/PDF model attachments are implemented in
the subsequent lot below.

- [x] Suggestions disabled by default and explicitly selectable; current recent
  chat replaces the stale initial context. At most one owned task, cancelled on
  editing/new turns/exit; 10-second timeout and bounded context/output.
- [x] Nine local terminal previews make zero provider requests. Five fixture
  chat turns validate suggestion acceptance, current context, editing cancellation,
  error cleanup and disabling; 40×24 and 120×30 previews and last-page reflow pass.
- [x] Lean CLI tests: **1,157 passed, zero failed, two ignored**; all-target clippy
  `-D warnings` and debug build pass with the locked dependency graph.
- [x] Updated self-test recipe attempted: configured retired model still returns
  HTTP 410 and exit 1. The recipe has not passed.
- [ ] Account for ancillary inference, including provider retries, in the usage
  ledger. The failure fixture produces four HTTP attempts for one suggestion.
- [ ] Repeat default-feature/workspace verification before release; build the
  optimised artifacts containing this lot. No new runtime/RAM gain is claimed.

Evidence and limitations:
[document validation report](docs/superpowers/reports/2026-10-09-documents-validation.md).

## Security and robustness — highest priority

The maintainer explicitly requested maximum security robustness and an honest
comparison with other harnesses. Permissions alone are not OS isolation. The
default native shell path executes a host shell. The opt-in Linux/macOS workspace
backends are implemented and natively validated below. Declared provider credential
environment inheritance is filtered in the new shared shell path;
`configure_subprocess` manages process groups, not filesystem/network confinement.

- [ ] Define and enforce a sandbox boundary for shell commands and their child
  processes; test blocked writes, reads and network egress, symlinks and escape
  attempts. Keep an explicit, reviewable path for authorised exceptions.
  - [x] First opt-in native macOS backend, validated locally 2026-10-21. Broader
    platform support and the remaining tool boundaries keep this milestone open.
  - [x] First native Linux x86_64 backend, validated on Atari with an explicitly
    approved temporary compatibility profile, removed after every run.
  - [ ] Execute the remaining distribution/architecture CI matrix and complete
    broader security/resource verification before claiming release readiness.
- [ ] Keep provider credentials outside untrusted subprocesses; audit logs,
  exports, memory recall and MCP boundaries using fake-secret fixtures.
  Limited shell inheritance filtering is implemented: current builtin/custom
  provider secret-key names plus BASH_ENV/ENV are removed from native children,
  Flatpak host/launcher and login-PATH probes; custom refresh is transactional.
  This leaves profiles, files/keychain, undeclared keys and MCP/hooks outside its
  boundary. The broader milestone remains open. Evidence:
  [shell environment validation](docs/superpowers/reports/2026-10-09-shell-provider-environment-validation.md).
- [ ] Verify denied requests stay denied in both engines, including delegation,
  retries and chained/substituted shell commands. Five existing security tests
  pass; this does not constitute a complete audit.
- [ ] Test cancellation/timeout of child processes and resource limits against
  hostile or oversized tool/model output, beyond the bounded display cache.
- [ ] Audit dependency advisories and update verification for both build variants;
  document supported platforms and failure behavior. No complete audit ran here.
- [x] Prevent typed provider/stream errors from being reported as headless success;
  real binary checks pass for both engines and all three output formats.
- [ ] Provide a clear recovery path for unavailable/retired models, and measure
  cold startup plus idle/long-session RAM and disk growth with controlled fixtures.

The target is evidenced security properties, never a promise of zero vulnerabilities.

## Following work

**Current lot:** explicit Office/PDF model attachments are implemented outside
the terminal input loop, with a single worker, one queued request, a six-second
deadline, quoted filenames and visible refusal/truncation. Text retains existing
64 KiB/file and 256 KiB total limits, with at most 32 references. Cancelled
preparation cannot publish stale notices or start a model request. Ordinary chat,
queued steering and the first goal work prompt share the preparation path.
Exact staged-source validation: **1,157 passed, zero failed, two ignored**;
strict all-target CLI clippy and formatting checks pass. Working-tree validation:
**1,168 passed, zero failed, two ignored**, including 11 earlier unrelated tests
excluded from publication; strict CLI clippy and debug build pass. Feature recipe
attempt remains HTTP 410 / exit 1.
Actual terminal: **20 primary messages in the two engines**, two curations;
extracted payloads, truncation/refusal, quoted reader gesture, responsive typing,
Esc and whole-preparation timeout verified. Cancelled/timed-out preparations send
zero model requests and reap their converter. Source edits do not alter past
attachment snapshots. No new optimised runtime or RAM claim.
Design: [document attachments](docs/superpowers/specs/2026-10-09-document-attachments-design.md).
Evidence: [attachment validation](docs/superpowers/reports/2026-10-09-attachments-validation.md).

Audit ancillary inference token-cost accounting and retries. Optional suggestions,
current context, bounded output and cancellation are implemented and validated.
Asynchronous Office/PDF attachments with explicit budgets and visible truncation
are implemented. Prioritise shell/credential isolation, ancillary usage accounting
and long-session/attachment-history profiling before a competitive claim.
Evaluate native terminal image protocols and OCR
only with measured costs, safe cancellation and readable fallbacks. Keep preview
separate from model attachment, and document format/layout limitations.
Profile shared initialisation and history allocations. Assess rendering
much longer histories: the release cache gain at 128 answers is negligible.
Improve activity and error summaries before exposing advanced
details. Finish the state-machine migration with parity checks and replay coverage,
then remove the legacy loop. Carry forward the earlier roadmap's robustness work:
turn-start exclusivity, workflow shutdown on errors, deterministic tests, remaining
feature-gated failures and live control of workflow agents. Reassess each item
against the current code before marking it complete.

Desktop Tauri v2 on ACP remains planned, after the terminal priorities.

Scope and verification design:
[2026-10-09 terminal design](docs/superpowers/specs/2026-10-09-terminal-minimal-design.md).

## Responsive terminal reading — validated implementation

The prior functional checks remain evidence of their own scope, while the user
rejected the previous visual readability. Visual acceptance is reopened. Clean
40/80/120/200-column renders received Astra/root review; user acceptance remains
pending. Tables preserve full cell content, use available width with prose-cell
measures ≤96 and label measures ≤28, and become readable records at 40 columns.
Prose wraps at 88; code uses the available width. The compact single-line composer
keeps horizontal caret scrolling. Logical source anchors preserve reading through
resize, and scroll gestures use the effective resized position.

A bounded 256-entry / 1 MiB render cache replaces 32 / 128 KiB, adding 896 KiB to
the retained payload bound to avoid repeated history misses. Controlled debug
128-answer warm frames measure 14.432/23.717 ms at 40/200 columns with zero cache
misses. This is a RAM/CPU tradeoff, not an RSS, optimized-runtime or superiority
claim. Working-tree TUI868/3 ignored, strict CLI clippy and debug build pass;
state-machine terminal resize/follow-bottom checks pass. Exact published-source CLI tests pass **1,155/0 failed/4 ignored** and strict
all-target clippy passes. The recipe provider responded, but the run was
intentionally interrupted after a sccache/environment error; it has not passed.
[Responsive reading evidence](docs/superpowers/reports/2026-10-09-responsive-reading-validation.md).


## Session status and reader controls — validation in progress

The current lot separates estimated context against an explicit configured prompt
budget from recorded session-tree input/output spending. The model identity is
resolved from the active session. Cost coverage distinguishes unknown prices
from a known partial subtotal, including unreconciled or historical carried-forward
usage. Local pricing overrides now feed both legacy and state-machine usage
enrichment without changing ledger storage or replay recording gates.

The selected `ollama_cloud / deepseek-v4.1-flash` has no matching bundled price
or configured override in the inspected local configuration. Its cost remains
unknown unless supplied by the provider. No model, profile or price was changed.
Unrecorded ancillary inference remains outside this accounting scope.

Core targeted usage checks pass sequentially and on a repeat parallel run
(34 tests each). The initial parallel compaction assertion failure did not recur;
its cause has not been established. Pricing tests pass (11), and strict core
all-target clippy passes. On 2026-10-12 the lean CLI check, library tests
(1,170 passed, zero failed, five ignored), strict clippy and debug build pass on
`ee90e4000`, and an agent-driven tmux run confirmed the status line at 40 to 200
columns, the Docker summary and the reader controls. The default-feature build
fails here on the vendored `cpp-httplib` dependency; cause not established.
A local `ollama / qwen3.5:4b` run confirmed that resumed totals are not doubled
and match `/cost`. The quick self-test recipe passes on that build (62 passed,
zero failed, seven skipped, one not run). Exact published-source tests are pending. This work does not start Docker. User visual acceptance
remains open.
[Session status evidence](docs/superpowers/reports/2026-10-09-terminal-session-status-validation.md).

## Path permission denials — local implementation 2026-10-21

The next canonical backlog item is implemented locally on top of `56b68ab91`:
write/edit path denials use the session working directory and compare lexical
absolute paths plus resolved symbolic-link targets. Rules retain their raw
spelling; links are resolved before following `..`. Missing parents, dangling
targets and resolution failures are covered. Checks run off the async event
loop and denials still take precedence over grants and read-only annotations
in Approve/SmartApprove modes. Auto/Chat behavior is unchanged.

Both engines record `tool_inspection` verdict snapshots and serve them during
replay, avoiding live filesystem/policy checks. Missing snapshots for historical
path-tool requests in approval modes are reported explicitly; malformed and
duplicate snapshots are refused. The new kind follows replay retention.

The new integration suite passes **15 tests, zero failures**, including real
legacy/state-machine turns and replay after changing a symlink and permissions.
The targeted gates pass: **237 distinct tests** across the new integration suite,
existing permissions and replay/precedence suites, plus strict core all-target
clippy and per-file formatting checks. This is local source work, not a published
commit, release or installed executable update.
Inspection-time checks do not prevent concurrent link replacement or establish
OS isolation. Full sandbox/secrets, ancillary usage accounting, RAM profiling,
state-machine migration and desktop priorities remain open.

Design and evidence:
[path denial design](docs/superpowers/specs/2026-10-21-path-permission-denials-design.md),
[validation report](docs/superpowers/reports/2026-10-21-path-permission-denials-validation.md).

## Native shell sandbox — first macOS lot, 2026-10-21

The maintainer selected explicit activation: `KAJI_SHELL_SANDBOX=workspace`.
The shared native shell now has a macOS backend with workspace/private-temp
filesystem access, protected project metadata, blocked network/Unix sockets,
fixed Bash without startup profiles and a clean environment. Both engines enforce
the policy in Auto mode. Invalid configuration, an unavailable backend or failed
isolation returns an error; there is no automatic host retry or tool-call override.
Unset/`off` retains existing host execution. This first lot refused other platforms;
the Linux continuation below adds native support.

Selected final gates: **107 tests passed**, zero failed, covering native isolation,
Developer units, environment filtering, path denials and replay capture/hermeticity.
Strict core all-target clippy and the lean-feature CLI build pass. The rebuilt
CLI executes the sandbox smoke recipe with a deterministic local provider:
workspace work succeeds and reading an outside fake-secret file is refused.
The installed/debug binary is preserved; this remains local uncommitted work.

This first boundary covers native shell children. In-process file/document tools,
MCP, hooks, external runtimes and secrets inside the project remain outside its
guarantees. Subsequent Linux work is recorded below. Windows, hostile-output
resource limits, broader secret isolation and release/workspace verification
remain open. The canonical Shosoin roadmap is
not rewritten by this repository update.

Design and evidence:
[sandbox design](docs/superpowers/specs/2026-10-21-shell-sandbox-design.md),
[validation report](docs/superpowers/reports/2026-10-21-shell-sandbox-validation.md).

## Linux shell sandbox — native continuation, 2026-10-21

`KAJI_SHELL_SANDBOX=workspace` now supports Linux through `/usr/bin/bwrap` and a
native seccomp filter. The launcher creates private namespaces and a restricted
filesystem view; sockets (including project Unix sockets), io_uring and privileged
escape operations are blocked. Fixed Bash, clean environment, private HOME/TMPDIR
and immutable activation are shared with macOS. A refused setup never retries on
the host. Linux metadata guards are read-only, coordinated across processes and
cleaned without deleting pre-existing/user data; abrupt drops can retain empty
guards. Concurrent strict jobs in one workspace return a busy error.

Final selected gates: **111 tests on Ubuntu x86_64**, **107 on macOS ARM64**, zero
failures; strict core all-target clippy passes on both. Native isolation fixtures
exercise both full agent loops. Rebuilt CLIs execute the sandbox recipe through
deterministic localhost providers on both OSes: workspace work succeeds, outside
fake-secret reads are refused, files stay intact. A replay fixture's implicit
dependency on the host Git identity was removed using scoped fake values.

Linux tests required the maintainer-approved temporary AppArmor compatibility
profile, removed after each run. The normal Atari policy is preserved, so namespace
permission remains a deployment prerequisite. No installed binary, permanent
security setting, commit or release was changed. Linux ARM64/macOS Intel CI runs,
broader distro support, production checkpoint behavior without a Git identity,
full-agent isolation and matched runtime/RAM measurements remain open.

Design and evidence:
[Linux backend design](docs/superpowers/specs/2026-10-21-linux-shell-sandbox-design.md),
[native validation report](docs/superpowers/reports/2026-10-21-linux-shell-sandbox-validation.md).

## Terminal parity and live confirmations — 2026-10-22/23

Linux x86_64 and macOS ARM64 now pass native validation with identical lean CLI
features: `tui,rustls-tls,system-keyring,update`. Each OS passes **1,170 CLI tests**
(five explicit timing/artifact helpers ignored), **49 state-machine lifecycle
tests** and **40 permission/replay integration tests**, plus strict core/CLI
clippy on all targets and a rebuilt debug terminal. Additional approval-replay
results are recorded in the report below; no full/default/workspace/release
validation follows from these selected gates.

Real TUI acceptance exposed a live confirmation gap in the state-machine Agent:
`y` displayed “allowed” but the request had no registered receiver. The live path
now registers before prompting and consumes the decision through the existing
hidden typed response, while standalone machines retain persist-and-resume and
replay reads recorded approvals. A legacy approval wait now observes cancellation
too. Three regression tests exercise both engines: allow/deny/mixed batches,
cancelled waits and dropped streams. Test memory and permissions are isolated.
The restore fixture also uses a scoped fake Git identity; production checkpoints
without a configured identity remain a separate open issue.

The same real-terminal fixture passes on both OSes and engines: bare `kaji` in a
repository, startup at 80/40 columns, local document reading without inference,
attachment delivery, allow/refuse tool decisions, clean exit and session resume.
It waits for a completed turn before testing normal resume. These are controlled
transport/workflow checks, not autonomous model-quality or performance results.
CI configuration now includes lifecycle/live confirmations and replay intercepts;
syntax/configuration checks pass, while remote matrix runs remain pending.

On Atari, `kaji` already resolves from `~/.local/bin` after the 2026-10-21 install.
That installed debug binary precedes this fix; these rebuilt validation artifacts
remain separate. The AppArmor compatibility profile stays removed and the opt-in
sandbox still needs compatible host policy. No permanent security setting,
commit, push, merge or release was changed by this continuation.

Sources: [confirmation design](docs/superpowers/specs/2026-10-22-live-tool-confirmations-design.md),
[validation report](docs/superpowers/reports/2026-10-22-terminal-parity-validation.md).
