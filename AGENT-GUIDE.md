# Agent guide — KAJI

Complements `AGENTS.md` (read it first). No duplication here: this file covers
what is specific to KAJI.

## Origin and naming

KAJI started as a fork of goose and is now an independent product with no
upstream target (see `AGENTS.md`). The rebrand (commit `fc96153f9`) renamed the
12 `goose*` crates to `kaji*` (directories, `Cargo.toml`, imports,
`Cargo.lock`), the binary and CLI to `kaji`, environment variables `GOOSE_*` to
`KAJI_*` (including `KAJI_STATE_MACHINE`), `.goosehints` to `.kajihints`,
`.goose` to `.kaji`, and the self-test to `kaji-self-test.yaml`.

**Names that intentionally keep `goose`** (do not "fix" them by reflex):
- The crates.io dependency **`v8-goose = "145.0.2"`** (`vendor/v8/Cargo.toml`)
  keeps that name: it is the published name of the vendored crate, not a
  leftover of the rename.
- The `LICENSE` and copyright/attribution notices inherited from goose are a
  legal requirement and stay intact.

Upstream URLs (`goose-docs.ai`, `github.com/aaif-goose/goose`) do not document
or host kaji; do not point instructions or links at them.

## Memory subsystem

- **Engine**: `crates/kaji-core/src/memory.rs` — SQLite FTS5 store
  (`rusqlite`), BM25 recall, `anchored_view`, budget `BUDGET_MIN`/`BUDGET_MAX`
  (0.6/0.7). No dependency beyond `rusqlite`.
- **Bridge to the agent core**: `crates/kaji/src/kaji.rs` — `SessionMemory`
  (shared store `shared.db`), `splice_memory_block`/`ingest_turn` called
  identically in `agents/agent.rs` (legacy) and
  `agents/state_machine/ops_llm.rs` (state machine).
- **CLI**: `kaji memory list` (`--session`, `--limit`, `--format text|json`)
  and `kaji memory clear` (`<session>` or `--all` — one of the two is
  required, to prevent accidental deletion). Implementation:
  `crates/kaji-cli/src/commands/memory.rs`.
- **Test isolation**: `KAJI_MEMORY_DIR` redirects the store away from the
  user's real data dir — set it in every test that touches
  `SessionMemory`/`kaji memory`, or the test pollutes (or reads) the real
  shared store.

## Known pitfalls

- **Rebuilding the CLI binary**: `cargo build -p kaji-cli --bin kaji` is
  needed to pick up a change to the memory bridge or any code in
  `crates/kaji`. `cargo build -p kaji` alone does **not** regenerate
  `target/debug/kaji` (observed during the memory E2E run of 2026-08-08).
- **8 pre-existing failures** on `cargo test --package kaji --lib` (1671
  passing / 8 failing, re-checked at several successive HEADs): 2 compaction
  tests, 4 `gcpauth`, 1 `prompt_manager` snapshot, 1 cutoff. Unrelated to the
  memory work — do not try to "fix" them in passing, and do not worry if they
  reappear unchanged after an unrelated change.
- **Legacy/state-machine parity**: any change touching the agent loop
  (prompt, memory, compaction, tool calling) must be applied in
  `crates/kaji/src/agents/agent.rs` **and**
  `crates/kaji/src/agents/state_machine/` — the switch is
  `KAJI_STATE_MACHINE=1` (`agents/state_machine/mod.rs::enabled()`). A change
  in only one path is a parity bug, not a simplification.
- **Never overwrite a live binary in place** — `cp`/direct copy onto a running
  executable gets it SIGKILLed on macOS ("Code Signature Invalid").
  `just install` already unlinks correctly (`rm -f` then `cp`); do not
  bypass it.

## Workflow

- Current working branch: `feat/kaji-init`.
- `cargo fmt` and `cargo clippy --all-targets -- -D warnings` are mandatory
  before every commit — never skip them.
- Run per-crate tests (`cargo test -p kaji-core`, `cargo test -p kaji-cli`,
  etc.) rather than the full suite while iterating; `cargo test -p
  kaji --test <name>` for a single file under `crates/kaji/tests/`.
- `just release-binary` builds the CLI in release mode (`cargo build --release
  -p kaji-cli --bin kaji`) — there is no desktop copy step since `ui/desktop`
  was removed. To install the binary locally, use `./install.sh`
  (atomic install to `~/.local/bin/kaji`) or `just install` (unlink +
  codesign).
