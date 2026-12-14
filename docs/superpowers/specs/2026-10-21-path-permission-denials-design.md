# Path permission denials — 2026-10-21

Base: `56b68ab91`. The maintainer requested continuation of the next roadmap
item: relative/absolute paths and symbolic links in `never_allow` rules.
GitHub issues are disabled; this local specification records scope before code,
following the preceding shell-security lot. Canonical backlog:
`01 - Projets/KAJI/Roadmap.md:506`.

## Behavior and design

Relative rules and calls use the session's working directory, never an implicit
process working directory. Absolute paths keep their absolute meaning. Apply
this to the existing write/edit tools and their developer-prefixed names.
Both engines use the shared PermissionInspector, before session/persistent
grants and read-only annotations, in Approve and SmartApprove modes.
Auto and Chat mode semantics are unchanged.

Preserve original rule/call paths until filesystem resolution. A symbolic link
must be expanded before a subsequent `..`. Compare both lexical absolute
identities and resolved absolute identities so a rule protects its named path
as well as aliases of its current target. Missing components are retained to
cover file creation, missing parents and dangling links. Resolve at most 40
symbolic links and 4096 components. Other resolution errors fail closed for
the affected tool when a path-specific denial exists. Missing session context
also fails closed; never guess another session's directory.

Path prefixes retain the existing space-boundary grammar; they do not become
directory-tree globs. Preserve existing lexical matching of allow rules without
adding filesystem aliases to their scope. Keep raw path spelling in stored
rules and derived grants so symbolic-link/parent information is not destroyed.

Filesystem work runs on a blocking worker, once per inspected batch requiring
path denials. No global cwd/environment mutation, new dependency, provider/model
configuration, installed executable replacement, commit, push or merge.

## Verification

Add temporary-directory integration regressions for relative/absolute matching,
file and directory links, dangling links, missing parents, symlink followed by
`..`, aliases in rules as well as calls, resolution errors, unrelated paths,
session isolation and denial precedence over grants/annotations. Exercise both
approval modes through the shared inspection manager used by both agent loops;
add engine-specific coverage where existing harnesses permit it. Preserve shell
rule behavior and lexical allow behavior. Update the self-test recipe.

Format touched files individually. Run builds, tests and clippy only if the
maintainer explicitly requests them, as required by AGENTS.md. Keep historical
validation evidence separate from this source revision's results.

## Limits

This checks filesystem paths at inspection time. It cannot prevent a link being
replaced between inspection and execution, detect a hard link or another
spelling of a file that does not exist yet (an existing file is also matched by
device and inode), constrain shell/MCP tools, or establish OS isolation.
Closing those boundaries requires the separate sandbox milestone.

A rule never denies a directory tree: `write(secrets)` or `write(secrets *)`
does not cover `secrets/key.pem`; each protected file needs its own rule.
`shell(...)` rules match the command text, not what it does: `cat ./secret.txt`,
`/bin/cat secret.txt`, `cat < secret.txt`, `cat $(echo secret.txt)` or
`c\at secret.txt` all escape `shell(cat secret.txt)`, and a shell that is not
denied as a whole can still write a file denied to write/edit
(`echo > secret.txt`). Only `never_allow: shell` closes that path.

Replay consumes recorded tool outcomes and
approvals. Inspection verdicts become filesystem-dependent, so both engines now
record `tool_inspection` events keyed by `(turn_seq, call_idx, request_id)`.
The model-call index is necessary because the legacy loop can inspect the same
tool request ID in different calls of one turn, notably with toolshim. Each stores all
inspection results, including denial, approval warnings and empty results.
Replay serves these snapshots without invoking live inspectors. The payload is
purgeable with the rest of replay v2. Missing, malformed or duplicate snapshots
must fail explicitly. Historical turns without any inspection snapshots may
use the prior behavior for non-path requests; write/edit requests in approval
modes require the new snapshot and report its absence rather than consulting
the current filesystem. No new filesystem content is inserted into prompts.
The capability is checked per turn so resuming an older session does not disable
replay of its historical non-path turns.
