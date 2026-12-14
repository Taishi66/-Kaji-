# Harbor benchmark tooling for Kaji

A small command-line tool for running and comparing terminal-bench-style
benchmarks against different agent harnesses, models, and kaji builds.

## Status

- Pinned to **Harbor 0.28.0** (`cmd.py` inline deps). Harbor ships no kaji
  adapter: `KajiBinaryAgent` subclasses Harbor's `BaseInstalledAgent` directly.
  The goose -> kaji rename had pointed it at `harbor.agents.installed.kaji`,
  which never existed, so the adapter could not be imported.
- **No result in this directory has been produced by kaji yet.** The table
  below is inherited from upstream goose runs on Terminal-Bench 2.0, before the
  rename; the rename rewrote `goose-*` job names to `kaji-*` and
  "harbor's vanilla `Goose`" to `Kaji`. Kept for context only.

<details>
<summary>Legacy goose results (Terminal-Bench 2.0, 89 tasks, not reproduced with kaji)</summary>

Job names restored to their original `goose-*` form. `compute` is the sum of
per-trial durations; `turns` is the total number of agent turns.

```
job_name                            model                         rate  compute     in     out  turns     cost  pass/fail/err/tout
-----------------------------------------------------------------------------------------------------------------------------------
claude-sonnet46-full                claude-sonnet-4-6            55.1%    20.2h  102.3M    1.2M     3k   $42.83          49/23/1/16
goose-1.30-sonnet46-full            claude-sonnet-4-6            50.6%    23.7h    2.4M       -     3k        -          45/24/2/18
goose-sonnet46-full-code-mode       claude-sonnet-4-6            57.3%    22.0h   63.3M    1.1M     3k  $206.43          51/20/2/16
nemotron-full                       nemotron-3-nano-30b-a3b       1.1%    21.8h    9.5M    2.2M     1k        -           1/64/2/22
opencode-sonnet46-full              claude-sonnet-4-6            52.8%    22.2h  111.5M    1.6M     3k   $70.30          47/23/0/19
pi-sonnet46-full                    claude-sonnet-4-6            47.2%    24.4h  114.4M    1.8M     3k   $74.82          42/25/1/21
sonnet46-dev-only                   claude-sonnet-4-6            48.3%    23.2h   70.6M    1.2M     3k  $229.19          43/25/2/19
sonnet46-full                       claude-sonnet-4-6            50.6%    22.5h   62.4M       -     3k        -          45/21/3/20
sonnet46-sum_codem                  claude-sonnet-4-6            57.3%    21.9h   78.1M    1.4M     3k  $254.53          51/23/2/13
sonnet46-summon-full                claude-sonnet-4-6            55.1%    23.5h   67.2M    1.0M     3k  $217.28          49/19/3/18
```

`claude-sonnet46-full` used Harbor's built-in `Goose` agent (curl-installed
upstream goose release), not this adapter.

</details>

## Datasets

Verified against the Harbor registry with Harbor 0.28.0 on 2026-12-14:

| Dataset ref | Tasks | Notes |
|---|---|---|
| `terminal-bench/terminal-bench@4.1.0` | 66 | Official Terminal-Bench 4.1 (default). `@latest` resolves to the same digest. |
| `terminal-bench/terminal-bench-cpu-only@4.1.0` | 63 | Same tasks minus `fp8-rmsnorm-gemm`, `jax-speedrun-gpu`, `math-eval-grader` (GPU). Use it with the local Docker environment. |
| `terminal-bench/terminal-bench-2` | 89 | Terminal-Bench 2.0, used by the legacy goose runs. |

Task filters need the qualified name (`terminal-bench/<task>`); a bare name
fails with "No tasks matched the filter(s)".

Every task environment image (`harborframework/terminal-bench:*-environment-*`,
pinned by digest) is a single-architecture **linux/amd64** image. On an
Apple Silicon host Docker runs them under emulation, and the kaji binary you
upload must be an **x86_64 Linux** binary. Base images range from Ubuntu 22.04
(glibc 2.35) to Fedora 42, so the binary must need glibc 2.35 or older, or be
statically linked (musl).

## Setup

Requires `uv` and Docker (Docker Desktop on macOS) on the host. `cmd.py` is a
[PEP 723 inline-uv script](https://peps.python.org/pep-0723/), so `uv`
installs `harbor==0.28.0` and `PyYAML` on first run. To call `harbor` directly
(oracle check, stock harnesses), install the same version:

```bash
uv tool install 'harbor==0.28.0'
```

Secrets live in a `.env` file. `cmd.py` looks for one in the current working
directory first, then in this script's directory, or you can export them in
your shell. Only the keys for the provider in `--model` are needed:

| `--model` prefix | Variables |
|---|---|
| `ollama_cloud/` | `OLLAMA_CLOUD_API_KEY` |
| `anthropic/` | `ANTHROPIC_API_KEY` |
| `openai/` | `OPENAI_API_KEY` |
| `openrouter/` | `OPENROUTER_API_KEY` |
| `google/`, `gemini/` | `GOOGLE_API_KEY`, `GEMINI_API_KEY` |
| `databricks/` | `DATABRICKS_HOST`, `DATABRICKS_TOKEN` |

The keys are passed to the `kaji run` process only, not to the container-wide
environment or the verifier.

## Building the Linux binary

The repository has no `just` recipe for a Linux binary. The existing recipes:

- `.github/workflows/build-cli-linux.yml`, matrix entry `x86_64` /
  `unknown-linux-musl` (preferred: static, so independent of the task image's
  glibc; `local-inference` is off, so `libgomp1` should not be needed, untested). It runs on an x86_64 Ubuntu runner with `musl-tools`:

  ```bash
  rustup target add x86_64-unknown-linux-musl
  cargo build --release --target x86_64-unknown-linux-musl -p kaji-cli --bin kaji \
    --no-default-features --features portable-default
  # -> target/x86_64-unknown-linux-musl/release/kaji
  ```

- The same workflow's `x86_64` / `unknown-linux-gnu` entry builds inside
  `quay.io/pypa/manylinux_2_28_x86_64` (glibc 2.28) with default features; that
  binary needs `libgomp1` in the task container (the `cmd.py` default installs
  it).
- The root `Dockerfile` builds on Debian bookworm (glibc 2.36), newer than the
  Ubuntu 22.04 task images; avoid it for benchmarks.

Run the musl command on an x86_64 Linux machine; `build-cli-linux.yml` is
the reference for its build dependencies. On an Apple Silicon Mac there is no native recipe:
the Rust target needs an x86_64 musl cross linker.

## Smoke check without inference

The `oracle` agent runs each task's reference solution: no model, no API key.
It proves Docker, image pulls (amd64 emulation on Apple Silicon) and the
verifier work:

```bash
harbor run -d terminal-bench/terminal-bench-cpu-only@4.1.0 \
  -i terminal-bench/interleaved-vigenere -a oracle -o evals/harbor/runs \
  --job-name oracle-smoke
./evals/harbor/cmd.py show oracle-smoke
```

`--dry-run` on `cmd.py run` writes the generated Harbor config under
`runs/<job>/_generated_config.json` without launching anything.

## Running a kaji benchmark

The `run` subcommand builds a Harbor config that uses our `KajiBinaryAgent`
adapter: it uploads your local Linux kaji binary into each task container,
writes a `config.yaml` from the template with the requested extensions enabled,
runs the recipe with `--output-format stream-json`, and reads token and cost
totals from the final `complete` event.

```bash
# Two-task smoke run (paid: calls the model)
./evals/harbor/cmd.py run target/x86_64-unknown-linux-musl/release/kaji \
  --model ollama_cloud/<model-id> \
  --dataset terminal-bench/terminal-bench-cpu-only@4.1.0 \
  --tasks terminal-bench/interleaved-vigenere,terminal-bench/html-js-filter \
  --no-install-kaji-runtime-deps --job-name kaji-smoke

# Full CPU-only Terminal-Bench 4.1, 5 samples per task
./evals/harbor/cmd.py run target/x86_64-unknown-linux-musl/release/kaji \
  --model ollama_cloud/<model-id> \
  --dataset terminal-bench/terminal-bench-cpu-only@4.1.0 \
  --trials 5 --no-install-kaji-runtime-deps --job-name kaji-tb41-cpu

# Toggle which extensions are enabled in config.yaml
./evals/harbor/cmd.py run /path/to/kaji --model <provider>/<model-id> \
  --extensions developer,todo,codemode --job-name codemode-run

# Double the per-task timeout
./evals/harbor/cmd.py run /path/to/kaji --model <provider>/<model-id> \
  --timeout-multiplier 2.0 --job-name retry-2x
```

`--model` is required. Defaults:
- dataset: `terminal-bench/terminal-bench@4.1.0`
- extensions: `developer,todo`
- concurrency: 4
- max turns: 100 (`kaji run --max-turns`)
- trials (`n_samples`): 1
- installs `libgomp` in each container through Harbor's package-manager
  detection (skip with `--no-install-kaji-runtime-deps`, right for the musl
  build)

`cmd.py run` writes `runs/<job>/_generated_config.json` and then runs
`harbor run -c <that file>` with `evals/harbor` on `PYTHONPATH` (the agent
import path is `agent:KajiBinaryAgent`). To relaunch a generated config by hand:

```bash
PYTHONPATH=evals/harbor harbor run -c evals/harbor/runs/<job>/_generated_config.json
```

## Running a non-kaji harness

Stock harnesses that harbor ships with (opencode, pi, aider, claude-code, ...)
don't need our adapter — they install themselves in the container and read
secrets from env. Write a harbor YAML config directly and call `harbor run`:

```yaml
# opencode-tb41.yaml
schema_version: 2
job_name: opencode-tb41
jobs_dir: /path/to/kaji/evals/harbor/runs    # so cmd.py picks it up
n_samples: 1
n_concurrent_trials: 4
environment:
  type: docker
  force_build: false
  delete: true
agents:
  - name: opencode
    model_name: anthropic/<model-id>
datasets:
  - name: terminal-bench/terminal-bench-cpu-only
    ref: "4.1.0"
```

```bash
export ANTHROPIC_API_KEY=...
uv tool install 'harbor==0.28.0'
harbor run -c opencode-tb41.yaml
```

The output lands under `evals/harbor/runs/opencode-sonnet46-full/`, alongside
kaji runs. `cmd.py list / show / compare` treats them identically — they're
all harbor `TrialResult` JSON under the hood.

Any built-in agent works the same way, for example pi:

```yaml
agents:
  - name: pi
    model_name: anthropic/<model-id>
```

`harbor agent --help` lists the built-in agents and their options.

## Inspecting results

`cmd.py list` shows every run under `runs/` with one line per job:

```bash
./evals/harbor/cmd.py list
```

Drill into a specific run:

```bash
./evals/harbor/cmd.py show <job_name>                  # all tasks
./evals/harbor/cmd.py show <job_name> --status error   # filter by outcome
./evals/harbor/cmd.py show <job_name> --status timeout
```

Drill into a single task in a single run:

```bash
./evals/harbor/cmd.py task <job_name> <task_name>
./evals/harbor/cmd.py task <job_name> <task_name> --tail 50   # tail agent log
```

Compare two runs head-to-head:

```bash
./evals/harbor/cmd.py compare <job_a> <job_b>           # summary
./evals/harbor/cmd.py compare <job_a> <job_b> -v        # plus per-task diffs
```

Delete runs:

```bash
./evals/harbor/cmd.py rm <job_name> [<job_name> ...]    # confirms by default
./evals/harbor/cmd.py rm <job_name> -y                  # skip the prompt
```

## Syncing runs between machines

If you run benchmarks on a remote box and want to inspect them locally:

```bash
# Pull everything
./evals/harbor/cmd.py pull user@host:/path/to/kaji

# Just specific jobs
./evals/harbor/cmd.py pull user@host:/path/to/kaji \
  --jobs sonnet46-full pi-sonnet46-full

# Mirror exactly (delete local runs that aren't on the remote)
./evals/harbor/cmd.py pull user@host:/path/to/kaji --delete
```

The remote argument is `user@host:/path/to/kaji` — `pull` appends
`evals/harbor/runs/` to it and rsyncs into the local `runs/`.

## A typical comparison workflow

```bash
# Run two configurations on the remote (in screen / mosh / tmux)
ssh user@host
cd /path/to/kaji
./evals/harbor/cmd.py run ./target/release/kaji --job-name baseline
./evals/harbor/cmd.py run ./target/release/kaji \
  --extensions developer,todo,codemode --job-name codemode

# Pull results locally
./evals/harbor/cmd.py pull user@host:/path/to/kaji \
  --jobs baseline codemode

# Diff
./evals/harbor/cmd.py compare baseline codemode -v
```

For deeper per-task understanding (why did A pass and B fail on this one
task?), see the `compare_tasks` skill under `.agents/skills/`. Delegate to
it with the two job names and a task name and it will read both
trajectories, the task spec, and the verifier output, then explain the
mechanism behind the divergence.

