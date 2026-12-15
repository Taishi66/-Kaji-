# kaji

A native terminal AI agent, built in Rust. Describe what you want to do, follow
the work, and make decisions when Kaji asks.

Kaji is an independent project built from Goose. Its focus is a clear terminal
interface, a small local footprint, and useful memory across sessions.

Linux and macOS are the primary terminal platforms. Both require native
verification of behavior, security and runtime performance before release;
Windows is secondary. Full release and performance validation remains incomplete;
the opt-in native shell sandbox supports Linux and macOS. See the
[platform acceptance criteria](docs/superpowers/specs/2026-10-21-terminal-platforms-design.md).

## Start

Build from this repository with Rust 1.94.1 or newer:

```bash
cargo build --profile lean -p kaji-cli --bin kaji \
  --no-default-features --features tui,rustls-tls,system-keyring,update
```

With `just` installed, the same build is available as `just release-lean`.

Choose your model provider, then open Kaji in your project directory:

```bash
target/lean/kaji configure
target/lean/kaji
```

Once the binary is installed on your PATH, use `kaji` from any project. Interactive
terminals open the TUI automatically. You can also launch it with `kaji tui`.

Type a task or question and press **Enter**. No command is needed to start working.

| You want to… | Use |
| --- | --- |
| Discover commands | `/`, then ↑/↓ and Enter |
| See keyboard shortcuts | `/help` |
| Find a file to read or attach | `/files` or Ctrl+P |
| Read a file or document without a model request | `/open <path>` |
| Include a file in your message | `@` |
| See token usage and cost | `/cost` |
| Change colours | `/theme` |
| Change the permission mode | Shift+Tab |
| Interrupt the current task | Esc |
| Leave Kaji | `/quit` or Ctrl+C |

The terminal reader previews UTF-8/UTF-16 text and code, DOCX/ODT text, PPTX slide
text, cached XLSX cell values, PDF text, and PNG/JPEG/WebP thumbnails in colour
cells. PDF text needs `pdftotext` (Poppler) on PATH; scanned pages need OCR.
Office previews show extracted text, not page layout. Spreadsheet addresses are
retained; formulas and macros are never run. Long paragraphs reflow with the
terminal width using a bounded cached layout. Unsupported formats or exceeded
budgets show a clear notice. `/open` reads locally and does not attach or send.
`@` attachments support text, still images and extracted Office/PDF text;
use `@"notes du jour.docx"` for a filename with spaces. Document preparation runs
outside the input loop; Esc cancels it before sending. Text attachments retain
at most 64 KiB/file and 256 KiB total, with visible refusal/truncation notices.
Preparation uses one worker with one queued request, at most 32 references and a
six-second deadline. PDF attachments share the first-20-page text extraction;
Office styles, layout and formula/date formatting are not reproduced.

Preview reads run on a single worker. Text is capped at 256 KiB and 4,096 lines;
Office/PDF inputs at 8 MiB, Office XML at 512 KiB, images at 5 MiB and 4 megapixels.
PDF conversion has a four-second deadline; Unix additionally caps CPU and output,
and Linux caps address space. Images retain at most a 160×160 thumbnail. These budgets do not
constitute an OS security sandbox.

Next-prompt suggestions are **off by default**. `/suggest on` enables an extra
model request after replies; `/suggest off` stops it. Suggestions use the current
visible exchange with bounded context and are cancelled when you edit or start a
new turn. Failed requests may be retried by the provider client within the timeout.
They are optional; Tab accepts one into the composer for editing.

The welcome explains the current permission mode. Choose **approve** when you
want Kaji to ask before each tool call; **auto** allows it to act without asking.
Existing permission rules still apply.

On Linux or macOS, opt into the native shell sandbox when launching Kaji:

```bash
KAJI_SHELL_SANDBOX=workspace kaji
```

The shell can read system tools and the session's project directory, and write
inside that project or its private temporary directory. Writes to `.git`, `.kaji`,
`.agents` and `.codex` are blocked. Network connections, including localhost and
Unix sockets, are blocked. The shell uses system Bash without startup profiles,
a fixed system PATH and a clean environment; home-installed toolchains are not
automatically available. The selected policy also applies in **auto** mode and
cannot be disabled by a tool call. Missing isolation returns an error without
retrying on the host. A missing, home or overly broad working directory is refused.

Linux requires `/usr/bin/bwrap` (Bubblewrap), a compatible x86_64/ARM64 kernel and
host policy permitting unprivileged user namespaces. Some Ubuntu/AppArmor setups
require an administrator-approved application profile. Kaji does not modify host
security settings or fall back when they prevent isolation. On Linux, absent
reserved metadata paths become temporary empty directories during a command;
concurrent strict commands in the same project return a busy error. Cleanup keeps
pre-existing data; an abruptly dropped job can leave empty guard directories.
Metadata symbolic links are refused by this backend. On macOS, the backend uses
the system's sandbox-exec. Other platforms refuse requested isolated execution.

Unset `KAJI_SHELL_SANDBOX`, or set it to `off` (in the environment or with
`kaji configure set KAJI_SHELL_SANDBOX off`), for host execution in a separately
launched process; a team file that locks the key wins over both. Files and
secrets already inside the project remain readable. See the
[sandbox design](docs/superpowers/specs/2026-10-21-shell-sandbox-design.md) and
[Linux backend design](docs/superpowers/specs/2026-10-21-linux-shell-sandbox-design.md)
for scope and backend limitations.

What `workspace` mode covers beyond the shell: recipe retry checks and
`on_failure` commands run inside the same sandbox; an ACP client's terminal is
never used for the shell; the `write` and `edit` tools (including writes an ACP
client performs), computercontroller document and cache writes, and a
subagent's working directory are refused outside the session's project or
inside its `.git`, `.kaji`, `.agents` or `.codex` (symbolic links resolved);
computercontroller `automation_script` and `computer_control`, and creating or
starting scheduled recipe runs, are refused. A refused call is refused before
any approval is asked, its message starts with "Refused by the shell sandbox
(workspace)" and says how to turn the sandbox off, and the terminal shows it as
`✗ <tool> (refused by the shell sandbox)`. `kaji configure --check` names an
enabled computercontroller under `workspace`.
What it does not cover: MCP servers, hooks and project hooks you configure,
providers that delegate to another command-line agent, and ACP agents, keep
your own access; reads by the read, tree, image and document tools
are not confined; kaji's own web tools, connectors and `web_scrape` still reach
the network; kaji still writes its own sessions, caches and apps outside the
project; and an in-process write can still reach a file hard-linked into the
project or race a path change between the check and the write.

The terminal status update under validation separates model/context information
from recorded session spending. Context is an estimate against the configured
prompt budget, not verified provider capacity. Recorded spending includes the
session's subagent tree; auxiliary calls outside that ledger are not included.
Unknown prices stay unknown, and a known subtotal with incomplete coverage is
marked partial. Local `model_pricing` overrides take priority over the bundled
catalogue for new estimated usage; existing reported costs are retained.
See the [session status validation](docs/superpowers/reports/2026-10-09-terminal-session-status-validation.md)
for the current verification status and limits.

The status bar keeps the permission mode visible and labels tokens, active agents
and activity. It uses standard text by default. For optional Nerd Font icons,
set `KAJI_ICONS=nerd` in a terminal with a compatible font.

Resume your last session with `kaji tui --resume`. Use
`kaji tui --resume --session-id <id>` for a specific session.

## Build variants

The lean build includes the terminal UI, API providers outside the optional AWS
group, MCP tools, sessions and memory, Rustls TLS, the system keyring and the update
command. It leaves out the optional JavaScript code-mode runtime, embedded local
inference, AWS providers, Nostr and OpenTelemetry. External providers such as
Ollama remain available. The `lean` profile enables Thin LTO and strips debug
information; its binary is separate from the full build in `target/lean/kaji`.
Thin LTO may increase build time and memory during compilation.
Build-time macros retain their symbols to avoid a Rust 1.96/macOS 27 dylib loading
bug; this exemption does not change stripping of the final lean executable.

For all default features, use `just release-binary` or:

```bash
cargo build --release -p kaji-cli --bin kaji
```

The default features add embedded local inference (`local-inference`), which
compiles llama.cpp and needs clang on the build machine (see below). To add it to
a lean build, append `local-inference` to the feature list. Team setups that use
connectors ([team setup](docs/team-setup.md)) need `connectors` in the list too:
`--features tui,rustls-tls,system-keyring,update,connectors`.

### Build prerequisites

`source bin/activate-hermit` provides Rust (rustup 1.28.2, toolchain from
`rust-toolchain.toml`), `just` 1.40.0, `cmake` 4.2.3 and `protoc` 31.1. The system
packages below are what is established for each build; "not verified" means
nobody built it that way for this document.

- **Lean, Ubuntu 24.04 x86_64** (`just release-lean`, also with `connectors` and
  `otel`): built on Ubuntu 24.04.5 on 2026-12-15 with `build-essential`,
  `libssl-dev`, `libxcb1-dev` and `pkg-config` installed, and without
  `libdbus-1-dev`, `cmake`, `protobuf-compiler` or clang. The CI job
  `terminal-platforms.yml` (`ubuntu-24.04`) installs
  `libdbus-1-dev libxcb1-dev bubblewrap` before the same lean build.
- **Default, Ubuntu 24.04** (`just release-binary`): bindgen needs libclang and
  clang's own headers. With only `libclang1-18` installed, the build stops at
  `ggml.h:211:10: fatal error: 'stdbool.h' file not found`. On Ubuntu 24.04 these
  headers are in `libclang-common-18-dev`, which `clang` pulls in through
  `clang-18` (apt metadata). Not verified: that installing `clang` is enough to
  finish the build. The release container job (`build-cli-linux.yml`, AlmaLinux)
  installs `clang` and `cmake` for it.
- **macOS, lean and default**: CI builds the lean set on `macos-15` and
  `macos-15-intel` (`terminal-platforms.yml`) and the default set on
  `macos-latest` and `macos-15-intel` (`bundle-macos.yml`), with no package step.
  Not verified: which preinstalled runner tools (for example the Xcode command
  line tools) these builds rely on.

The full binary is in `target/release/kaji`. Build variants select optional
components; they do not change your saved sessions or configuration. A local
Apple M2 baseline measured about 136 MiB for lean and 266 MiB for full. Idle RAM
was about 44/49 MiB, then 105/110 MiB after the same 32 exchanges. Both started
in about 87 ms at the median in the repeated warm-start fixture. Local turn latency
was essentially equal. Speed and RAM matter more than executable size when
choosing a variant; these local measurements do not establish superiority over
other harnesses.
See the [validation report](docs/superpowers/reports/2026-10-09-terminal-validation.md)
for the exact scope, results and remaining checks.

## Development

See [AGENTS.md](AGENTS.md) for repository workflow and verification rules, and the
[terminal design](docs/superpowers/specs/2026-10-09-terminal-minimal-design.md) for
the current scope. The [roadmap](ROADMAP.md) records progress and remaining checks.
The terminal calls the Rust core in-process. A desktop client
using Tauri v2 and ACP is planned and is not implemented yet.

Kaji is licensed under [Apache 2.0](LICENSE). Original notices are preserved in
the repository.
