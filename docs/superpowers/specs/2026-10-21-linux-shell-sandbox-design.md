# Linux native shell sandbox — 2026-10-21

Type: Feature. GitHub issues are disabled; this follows the local specification
workflow used for the preceding security lots. Read together with the shell and
primary-platform designs dated 2026-10-21. Existing dirty work is preserved.

## Outcome and boundary

Deliver the existing opt-in `KAJI_SHELL_SANDBOX=workspace` contract on Linux:
fixed Bash and clean environment, project/private-temp filesystem access,
protected `.git`, `.kaji`, `.agents`, `.codex`, blocked network and Unix sockets,
inherited restrictions, actionable failure without a host retry. Both engines
use the shared ShellTool; recorded tool results already serve replay.

Use the system-owned absolute `/usr/bin/bwrap` on Linux. This adds an explicit
runtime prerequisite for the optional isolated mode, not a daemon, container
image, Cargo dependency or default host-mode requirement. Reimplementing mount,
PID and user namespaces would enlarge Kaji's unsafe security-sensitive code.
Landlock alone cannot express a protected child exclusion beneath a writable
project, and older ABIs do not cover all requested network/Unix socket operations.
Never select a weaker backend automatically when namespace setup fails.

Bubblewrap receives required user, PID, IPC, UTS and network namespaces, a private
proc/dev view, no capabilities, disabled further user namespaces and a detached
terminal session. Bind only named system runtime directories read-only; bind the
canonical workspace and per-job scratch read-write. The parent root mount is
read-only. Do not expose the host root, home, /run or host /proc.

Apply a native-architecture seccomp filter through a per-job inherited descriptor
consumed by Bubblewrap: reject unexpected architectures/x32, socket/socketpair,
io_uring setup and privileged namespace/process/keyring escape operations. This
blocks a host pathname Unix socket even when its inode is in the writable project.
The filter is installed by the launcher after namespace setup and before Bash.
Any unsupported option, filter application error or launcher refusal is an error.

## Protected metadata

Read-only bind existing metadata at its resolved in-project location. Reject
metadata symlinks rather than leave a replaceable alias or expose outside targets.
For absent reserved paths, create empty temporary guard directories before
binding them read-only, then remove only still-empty directories with the same
device/inode after the command has reaped its child. Never delete pre-existing metadata or user data.
Document this temporary visibility; a killed process or dropped execution future
retains empty guards rather than unmask paths before child termination is known.

Hold a nonblocking, process-shared lock for the canonical workspace through guard
creation, execution and cleanup. A concurrent strict command returns a busy error;
it cannot remove another command's active guard or wait outside its timeout.
Store locks outside the project in a private per-user directory and reject
symlinks, wrong ownership or permissive lock storage. Do not change parent-file
descriptor flags; clear CLOEXEC only in the forked child for its own filter FD.

## Compatibility and native validation

Atari's kernel audit now confirms AppArmor denies Bubblewrap under the generic
`unprivileged_userns` profile, including uid_map and namespace capabilities. No
sysctl or security profile is modified by implementation or diagnosis. A separate
temporary, narrowly attached AppArmor compatibility profile is reviewable; loading
it requires explicit maintainer approval and must be rolled back after validation.
It authorizes namespaces for `/usr/bin/bwrap`, not for arbitrary executables.

Run shared real isolation fixtures on Linux and macOS, including existing/absent
metadata, symlink escape, TCP/UDP/pathname and abstract Unix sockets, descendants,
normal/cancelled/timed-out cleanup, concurrent jobs, unavailable backend, both
engines and recorded replay results. A denied setup is not a passing isolation
test. Use only private temporary workspaces and fake credentials. Build Linux in
an isolated temporary checkout with bounded jobs, without overwriting binaries.
Use the inherited authorization for targeted tests, build and strict clippy.
Update recipe, CI prerequisites, README and repository roadmap with actual results.

Limits: native x86_64/aarch64 syscall profiles initially; no Windows backend,
whole-agent confinement, hostile-output/CPU/RAM limits or universal distro support.
Workspace secrets remain readable. No performance or completion claim without
native evidence on each OS. Canonical Shosoin updates remain Inbox drafts.

Primary references:
<https://github.com/containers/bubblewrap/blob/main/bwrap.xml>,
<https://docs.kernel.org/userspace-api/landlock.html>,
<https://documentation.ubuntu.com/security/security-features/privilege-restriction/apparmor/>.
