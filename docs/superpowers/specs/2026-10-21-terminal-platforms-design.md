# Primary terminal platforms — 2026-10-21

## What problem would this solve?

The maintainer explicitly states that Kaji will mainly be used on Linux and macOS
and that both must be the priority. Local macOS success currently risks hiding
Linux gaps: the new workspace sandbox explicitly refuses non-macOS execution.
The existing main CI emphasizes Ubuntu/default features and Windows, without
equivalent native macOS terminal gates. A refusal is safe failure, not a working
Linux sandbox. No claim of complete optimization on either platform is justified.

GitHub issues are disabled on this repository (verified in the canonical roadmap
and earlier repository inspection). This local specification follows the feature
request template and preserves the decision/verification scope before changes.
Type: Feature. No duplicate primary-platform specification exists in the repo.

## What would a good outcome look like?

Linux and macOS are equally important primary platforms. Windows is secondary;
desktop Tauri stays after the terminal. Runtime speed, responsiveness and RAM
remain more important than executable size. Target full parity and no known
blocking regressions, rather than an unmeasurable promise of a universal optimum.

| Acceptance area | Required evidence on each primary OS |
| --- | --- |
| Build and quality | Native lean terminal build, strict clippy, relevant core/CLI tests; full/default/workspace gates before release |
| Native shell security | Project/private-temp writes and runtime reads work; outside data, metadata modification, symlink escapes and TCP/UDP/Unix socket access are refused; unavailable isolation never retries on host |
| Engines | Same policy, errors, cancellation and process cleanup in legacy and state-machine; record/replay stays hermetic |
| Terminal behavior | Real startup, approvals, interruption, resume, attachments and document reader at narrow/wide widths; user visual acceptance tracked separately |
| Runtime | Reproducible startup and interactive latency, idle/peak/long-session RSS and disk growth, with OS/CPU/architecture/compiler/features/workload recorded |
| Compatibility | Tested OS/distribution/kernel/architecture versions and failure behavior published; untested combinations remain unverified |

Existing measurements and the 107-test shell lot were collected on macOS and
remain macOS evidence. Passing tests for an unsupported backend only verifies
refusal. New CI configuration is pending until actual runs complete; no release
or parity checkbox is closed by adding workflow YAML.

## Possible approaches and first implementation

Add a dedicated native portability workflow for Ubuntu 24.04 and macOS 15, on
x86_64 and ARM64, preserving existing broader CI. Use the documented lean feature
set for CLI checks and tests. Exercise current Developer, permissions, replay and
shell integration suites, plus strict clippy. Do not install an experimental
sandbox backend or disable host security settings in these gates. Report the
current Linux sandbox gap explicitly in the job summary.

Linux native isolation is the next implementation lot, not delivered by this
workflow change. Its subsequent design and native results are now recorded in
`2026-10-21-linux-shell-sandbox-design.md` and the corresponding validation report.
Evaluate Linux filesystem namespaces and syscall restrictions
against the existing macOS contract, including absent protected metadata paths,
workspace Unix sockets, descendants and failure under distribution policy.
Never replace network isolation with a silent permissive fallback. Avoid
privileged daemons and changes to a user's AppArmor/sysctl configuration.

Do not add a runtime dependency or a weaker Linux policy before its compatibility
and protection tradeoffs are documented. The current opt-in/off decision remains
unchanged. Existing local changes and the installed executable are preserved.

## Verification and limits

Validate workflow syntax and matrix/command configuration locally. Do not rerun
Rust compilation solely for documentation/workflow edits; native workflow runs
are required separately. Read-only Linux probes are allowed; use temporary
fixtures for policy experiments, never production files/services. Any native
backend implementation requires its own cross-OS tests and verification report.

Runner labels are taken from GitHub's official documentation:
<https://docs.github.com/en/actions/reference/runners/github-hosted-runners>.
They identify native runners, not emulated/cross-compiled test coverage.

The canonical Shosoin roadmap is not overwritten by this repo change. The actual
maintainer decision is captured as an Inbox draft with source paths for review.
