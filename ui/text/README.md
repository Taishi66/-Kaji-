# Removed JavaScript TUI

> [!WARNING]
> **This directory is no longer used.**
>
> The experimental JavaScript terminal UI (TUI) inherited from goose, published
> upstream to npm as `@aaif/goose`, has been removed from this repository. kaji
> does not publish or maintain it.

## What to use instead

- **CLI** — the `kaji` command line interface (`crates/kaji-cli`).
- **Native in-process TUI** — `kaji` in an interactive terminal, or `kaji tui`
  (Ratatui, `crates/kaji-cli/src/tui/`).
- **Desktop app** — planned as a Tauri v2 client on ACP; not yet implemented.
- Any ACP-based TUI from https://agentclientprotocol.com/get-started/clients#cli-and-tui
