# Path permission denials — validation 2026-10-21

Base revision: `56b68ab91`. Local implementation; no commit, push, merge or
installed-binary replacement. Existing `.graphifyignore` and `graphify-out/`
are preserved. Design: [path denials](../specs/2026-10-21-path-permission-denials-design.md).

## Scope

Path-specific `never_allow` rules on write/edit are anchored to the session's
working directory and matched against lexical and filesystem-resolved identities.
Rules retain their original spelling so a link followed by `..` is resolved in
filesystem order. Missing parents and dangling targets are supported. Filesystem
resolution runs off the async event loop, with limits of 40 links / 4096 components.
Resolution errors or missing/relative session context deny the affected tool.
Refusals precede session/persisted grants and read-only annotations in Approve
and SmartApprove modes. Auto/Chat and lexical allow-rule semantics are retained.

Both engines record and serve `tool_inspection` snapshots. Replay avoids live
inspection when a snapshot exists. A missing snapshot is an explicit error in
turns carrying inspection snapshots and for historical write/edit requests in
approval modes. Invalid
JSON, invalid payloads, mismatched request IDs and duplicate snapshots are errors.
The new kind is included in replay retention.

## Verification

The maintainer explicitly requested targeted tests and clippy. Touched Rust
files are formatted individually. Commands use Hermit, locked/offline
dependencies, `RUSTC_WRAPPER=`, `CARGO_INCREMENTAL=0`, `CARGO_BUILD_JOBS=4`.
No full CLI executable is rebuilt or installed.

- Path denial integration suite: **15 passed, zero failed/ignored**, 0.77 seconds.
  Includes both real agent engines refusing an aliased write and recording Deny;
  a protected file retains its original contents. The controlled replay snapshot
  is served twice after changing a symlink and permissions, with identical results.
  Repeated request IDs remain distinct across model calls. New-turn snapshots do
  not disable historical non-path replay when an older session is resumed.
- Existing permission-filtered unit tests: **156 passed, zero failed/ignored**,
  0.09 seconds; 1,966 unrelated unit tests filtered out.
- Replay integration suites: capture **22**, golden record/replay **25**,
  hermetic replay **3**, record payloads **6**, retention **7**, refusal precedence
  **3**; all pass with zero failures/ignored after the model-call addressing fix.
  Golden replay passes again after the historical-turn compatibility change
  (**25 passed**, 41.12 seconds); the final new integration suite also passes.
- Strict core all-target clippy with `--no-default-features --features rustls-tls`:
  **passed with `-D warnings`**, including final verification after the
  historical-turn compatibility change (3 minutes 22 seconds).
- Per-file `rustfmt --check --edition 2021 --config skip_children=true` and
  `git diff --check`: passed on all touched Rust files, including the new test.

Total: **237 distinct targeted tests**, zero failures/ignored in the final
relevant runs. Repeated validation passes are not added to this count.

Reproduction, after sourcing `bin/activate-hermit` with the environment above:

```sh
cargo test --locked --offline -p kaji --no-default-features --features rustls-tls --lib permission::
cargo test --locked --offline --no-fail-fast -p kaji --no-default-features --features rustls-tls --test path_permission_denials --test replay_golden_test --test replay_capture_test --test replay_record_test --test replay_retention_test --test replay_hermetic_test --test tool_inspection_permission_precedence
cargo clippy --locked --offline -p kaji --no-default-features --features rustls-tls --all-targets -- -D warnings
```

The first integration command rebuilt dependencies whose cached artifacts do not
match this feature selection.
The self-test recipe points to the isolated integration suite. The model-driven
recipe, default-feature/workspace gates, Linux and Windows are outside this lot's
validation; historical successes are not claimed for this revision.

The first golden replay run exposed four legacy failures: toolshim and model
switching can inspect a reused request ID in distinct calls of the same turn.
The initial `(turn_seq, request_id)` key rejected these as duplicates. Snapshots
now use `(turn_seq, call_idx, request_id)`, with a dedicated regression preserving
different verdicts for the same ID in successive model calls. Duplicate snapshots
within the same call remain errors.

## Boundaries

This is inspection-time path matching, not an OS sandbox. It does not prevent
link replacement between inspection and execution, detect hard-link aliases or
prove handling of all filesystem-specific aliases. Shell/MCP execution, credential
isolation and full dependency auditing remain separate roadmap items. No provider,
model or user permission configuration is changed by the implementation or tests.
