# Primary terminal platforms — validation 2026-10-21

This report records the initial platform-priority/configuration lot. The subsequent
[Linux/macOS native sandbox validation](2026-10-21-linux-shell-sandbox-validation.md)
supersedes its then-current Linux backend gap and preliminary namespace diagnosis.

## Decision and delivered scope

The maintainer explicitly prioritized Linux and macOS equally, where the product
will mainly be used. The repository's AGENTS.md, README, ROADMAP and self-test
recipe now carry that requirement. Security, runtime speed, responsiveness and RAM
require evidence on each OS. Windows is secondary and desktop Tauri stays later.
This decision does not establish that either OS is already completely optimized.

A dedicated `.github/workflows/terminal-platforms.yml` prepares native portability
gates on Linux x86_64/ARM64 and macOS Apple Silicon/Intel, without replacing the
existing broader workflow. It runs Developer units, permissions/shell/replay
integration, lean CLI library tests, strict all-target core and CLI clippy and a
native terminal build. The Linux job summary explicitly labels the sandbox as
unimplemented; its current refusal test is not counted as working isolation.

The workflow uses pinned existing checkout/toolchain/cache actions, read-only repo
permissions, bounded job timeout, cancelled superseded runs and two build jobs.
It installs normal Linux build headers only; it does not disable host security,
start containers or launch a provider. No workflow was published or triggered.

## Checks performed

- Parsed the workflow with a YAML loader rejecting duplicate keys.
- Verified four distinct native runner labels, read-only permissions, pinned
  action SHAs, locked Cargo commands, declared features and strict lint flags.
- Verified every named integration target exists and the Linux coverage limit
  is present in the job summary.
- Parsed each run block with `/bin/bash -n`.
- `git diff --check` passed after the workflow correction.
- The first YAML parse caught the plain scalar ending with Rust's `::` module
  separator. It was changed to a folded command block and the checks rerun.

These checks verify local configuration, not execution on GitHub's runners.
No Rust code changed in this platform-priority lot; compilation/tests/clippy from
the preceding shell lot remain its evidence and were not repeated for doc/YAML edits.
Native CI runs, full/default workspace release checks, real terminal acceptance
and paired performance/RAM measurements are still pending.

## Read-only Linux observations

Atari is reachable over the existing private SSH connection. Probes report:

- Ubuntu 24.04.5 LTS, Linux `6.8.0-147-generic`, x86_64, unprivileged UID 1000.
- Bubblewrap 0.9.0 already installed; Cargo 1.97.1 already available in user storage.
- `kernel.unprivileged_userns_clone=1`, but
  `kernel.apparmor_restrict_unprivileged_userns=1` as well.
- A temporary namespace launch including a network namespace failed with
  `loopback: Failed RTM_NEWADDR: Operation not permitted` (exit 1).
- Another launch using user/PID/IPC namespaces failed with
  `setting up uid map: Permission denied` (exit 1).

These are failed sandbox setup probes, not passing isolation tests. Ubuntu
documents application-specific restrictions on unprivileged user namespaces and
their capabilities:
<https://documentation.ubuntu.com/security/security-features/privilege-restriction/apparmor/>.
The observations are consistent with restricted namespaces; the exact denial
cause has not been established from kernel/AppArmor audit logs. Merely finding
Bubblewrap or `unprivileged_userns_clone=1` is insufficient compatibility evidence.

No packages, security settings, services, existing containers or live binaries
were changed. Colima is stopped locally and Lima has no instance; neither was
started. These probes inform the next Linux backend design. The existing native
Developer workspace sandbox still supports macOS only, and Linux isolation stays
an open priority. Do not promise automatic Bubblewrap compatibility on this host.

Design and acceptance criteria:
[primary platforms](../specs/2026-10-21-terminal-platforms-design.md).
