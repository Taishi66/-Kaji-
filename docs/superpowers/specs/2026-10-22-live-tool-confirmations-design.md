# Live tool confirmations — 2026-10-22

Type: Bug. GitHub issues are disabled; this local report follows the bug template.

## Describe the bug

Real TUI acceptance on macOS ARM64 and Ubuntu x86_64 exposes a state-machine
integration gap. In approve mode, `y` displays “shell allowed” but the tool never
executes and the turn ends as interrupted. The legacy engine completes the same
scenario. Unit tests for the standalone machine append confirmation messages
directly and resume it, so they do not exercise `Agent::handle_confirmation`.

## Reproduce and expected behavior

Launch a temporary repository with `KAJI_STATE_MACHINE=1`, approve mode and a
localhost OpenAI fixture requesting a shell write. Press `y` at the confirmation.
The write must happen exactly once and inference must resume. `n` and Esc must
prevent execution. Batch requests must each receive their own decision.

## Diagnostics and scope

`ToolApprovalOperation` emits requests without registering receivers on the live
agent's `ToolConfirmationRouter`. The standalone machine correctly yields for
persisted decisions, but the live Agent client uses a router instead of appending
those decisions itself. Fix that boundary while preserving the standalone API.

The live Agent supplies the existing router to the approval operation. Register
before emitting each request, await its answer with cancellation, then append the
hidden typed confirmation response through normal state effects. Standalone
machines retain the existing persist-and-resume contract. Replay serves the
existing recorded approval and never waits for the live router. No new external
prompt state or session-event kind is introduced. Cancellation must not grant
permission, execute tools or leave the stream blocked. No permission defaults,
saved grants, host policy or frontend-specific transport change is intended.

## Verification

First reproduce with real Agent streams and callback confirmations, using a fake
calculator extension in both engines. Cover allow, deny, sequential batch
decisions, cancellation and dropping a waiting stream. Run state-machine lifecycle,
path-denial, replay and CLI tests plus strict core/CLI clippy on Linux and macOS.
Rebuild both CLI artifacts and repeat the same tmux scenario (bare launch,
80/40-column startup, local reader, attachment, allow, deny, quit and resume).
Use isolated state and a localhost provider; no real credentials or host-security
changes. Full workspace/release/performance and other architectures remain open.

The new cancellation regression also exposes a legacy wait that awaits only the
confirmation channel. Make that wait cancellation-aware using its existing turn
token, with cancellation taking precedence over a concurrent late approval.
