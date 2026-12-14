# AGENTS Instructions

kaji is an AI agent framework in Rust with a CLI interface. The desktop UI target is Tauri v2 on ACP (not yet implemented — see ADR `2026-08-08-ipc-core-lib-tui-inprocess-desktop-acp`, kept in the maintainer's decision log outside this repo); the legacy Electron desktop (`ui/desktop`) has been removed.

## Primary platforms

Linux and macOS are equally important primary platforms for the terminal product
(maintainer decision, 2026-10-21). Windows is secondary; Tauri follows the terminal.
Prioritize security, runtime speed, responsiveness and RAM on both primary OSes.
Do not infer Linux readiness from macOS tests or the reverse. Record the tested
OS, architecture, toolchain and feature set; separate configured CI from completed
runs. A feature unavailable on a primary OS remains incomplete even if it fails
closed correctly. Never weaken isolation or alter host security settings to make
a platform test pass. See `docs/superpowers/specs/2026-10-21-terminal-platforms-design.md`.

## Workflow

Kaji is an independent product, maintained directly from this repository. There is no upstream target: work is tracked in the repo's own issues, and changes land on `main` via the maintainer's local branch workflow.

- The issue is the source of truth when a change is worth tracking before implementation.
- Features that are purely local or exploratory (this session, this machine) do not require an issue.
- Read the agreed design, constraints, non-goals, and verification plan before changing code.
- Keep the implementation within the intended scope; if implementation reveals a material design change, stop and reassess before continuing.
- Structure new issues on the matching template in `.github/ISSUE_TEMPLATE/` and set the issue type (e.g. Bug, Feature). `gh issue create` does not apply templates automatically.

## Agent Loop Migration

We are replacing the legacy agent loop in `crates/kaji/src/agents/agent.rs` with the state machine in `crates/kaji/src/agents/state_machine/`. The state-machine path is enabled with `KAJI_STATE_MACHINE=1`.

Until the migration is complete, changes to agent-loop behavior must be implemented and tested in both paths. When reviewing code, check whether a change to either path also applies to the other and flag missing parity.

## Setup
```bash
source bin/activate-hermit
cargo build
```

## Commands

### Build
```bash
cargo build                   # debug
cargo build --release         # release  
just release-binary           # release binary
```

### Test
```bash
cargo test                   # all tests
cargo test -p kaji          # specific crate
cargo test --package kaji --test mcp_integration_test
just record-mcp-tests        # record MCP
```

### Lint/Format
```bash
cargo fmt
cargo clippy --all-targets -- -D warnings
```

`rustfmt.toml` pins `style_edition = "2021"`. Never run `cargo fmt` while unrelated
uncommitted files sit in the tree — format per file (`rustfmt <file>`) instead.

## Structure
```
crates/
├── kaji              # core logic
├── kaji-acp-macros   # ACP proc macros
├── kaji-cli          # CLI entry
├── kaji-mcp          # MCP extensions
├── kaji-test         # test utilities
└── kaji-test-support # test helpers
```

## Development Loop
```bash
# 1. source bin/activate-hermit
# 2. Make changes
# 3. cargo fmt
```

### Run these only if the user has asked you to build/test your changes:
```
# 1. cargo build
# 2. cargo test -p <crate>
# 3. cargo clippy --all-targets -- -D warnings
```

## Rules

- Test: Prefer tests/ folder, e.g. crates/kaji/tests/
- Test: When adding features, update kaji-self-test.yaml, rebuild, then run `kaji run --recipe kaji-self-test.yaml` to validate
- Error: Use anyhow::Result
- Provider: Implement Provider trait see providers/base.rs
- MCP: Extensions in crates/kaji-mcp/
- Replay v2: toute nouvelle source d'état externe entrant dans le prompt (hints, extensions, splices futurs) exige son kind d'événement dans session_events + son service au replay — sinon le replay diverge silencieusement (voir spec 2026-08-27)

## Code Quality

- Comments: Write self-documenting code - prefer clear names over comments
- Comments: Never add comments that restate what code does
- Comments: Only comment for complex algorithms, non-obvious business logic, or "why" not "what"
- Simplicity: Don't make things optional that don't need to be - the compiler will enforce
- Simplicity: Booleans should default to false, not be optional
- Errors: Don't add error context that doesn't add useful information (e.g., `.context("Failed to X")` when error already says it failed)
- Simplicity: Avoid overly defensive code - trust Rust's type system
- Logging: Clean up existing logs, don't add more unless for errors or security events

## Never

- Cargo.toml: For human-authored dependency changes, use `cargo add` instead of manually editing dependency entries unless there is a specific reason not to.
- Cargo.toml: Automated dependency bump PRs are exempt; when manual edits are necessary, keep `Cargo.lock` consistent.
- Never: Skip cargo fmt
- Never: Merge without running clippy
- Never: Comment self-evident operations (`// Initialize`, `// Return result`), getters/setters, constructors, or standard Rust idioms
- Never: Overwrite a live binary in place (e.g. `cp`/`fs.copyFileSync` onto an existing executable) - unlink or atomic-rename the destination first, otherwise macOS SIGKILLs running processes with "Code Signature Invalid"

## Entry Points
- CLI: crates/kaji-cli/src/main.rs
- Agent: crates/kaji/src/agents/agent.rs
