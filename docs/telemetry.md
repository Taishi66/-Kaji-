# Telemetry

kaji sends nothing anywhere unless you configure an exporter. Local log files
under kaji's state directory (`logs/cli/<date>/`) are always written and are not
covered by this page.

## OpenTelemetry (OTLP) export

Build: the `otel` cargo feature (enabled in the default kaji-cli build).

### Turning it on

| Variable | Effect |
|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | Enables traces, metrics and logs to this collector (for example `http://collector.example.internal:4318`). |
| `OTEL_EXPORTER_OTLP_{TRACES,METRICS,LOGS}_ENDPOINT` | Enables one signal only. |
| `OTEL_{TRACES,METRICS,LOGS}_EXPORTER` | `otlp`, `console` (stdout) or `none`. |
| `OTEL_EXPORTER_OTLP_PROTOCOL` | `http/protobuf` (default) or `http/json`. gRPC is not built in. |
| `OTEL_SDK_DISABLED=true` | Disables every signal. |
| `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES` | Override the service name, add resource attributes (for example `team=platform,deployment.environment=prod`). |
| `OTEL_LOG_LEVEL` | Minimum log level for exported logs (after `RUST_LOG`). |

The config keys `otel_exporter_otlp_endpoint` and `otel_exporter_otlp_timeout`
are used when the matching environment variable is unset; a value the team
file locks wins over the variable (see
[Where each setting comes from](#team-metrics)).

### The content switch

`OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT` is the single switch for
conversation content in OTLP export. It is **off** unless set to `true`.
When the variable is absent, kaji reads the config key
`otel_instrumentation_genai_capture_message_content` instead (set it from
`kaji configure`, Telemetry); a variable that is set wins, whatever its value.
The kaji CLI and the ACP server (`kaji acp`) apply the saved switch the same
way. A team file (see [team-setup.md](team-setup.md)) can set the key as a
default or lock it; a locked value wins over the variable too, and so does a
locked `otel_exporter_otlp_endpoint`.

With the switch off (the default), the export carries numbers and identifiers
only:

- **Spans** keep an allowlist of attributes: `session.id`, `session.user`
  (hashed), `session.agent_type`, `gen_ai.operation.name`,
  `gen_ai.conversation.id`, `gen_ai.provider.name`, `gen_ai.request.model`,
  `gen_ai.request.stream`, `gen_ai.response.model`, `gen_ai.usage.*` token
  counts, `gen_ai.tool.name`, `gen_ai.tool.call.id`, `error.type`,
  `kaji.chat.purpose`, `kaji.hook.event`, `kaji.hook.plugin`, plus the code
  location, thread and timing attributes added by the tracing bridge. Span
  events are dropped and error descriptions are emptied: both are free text.
- **Logs** contain only WARN and ERROR records emitted by kaji's own crates.
  Each record keeps its severity, target, callsite name, trace context and
  `session.id` / `session.agent_type` / `session.user`. The message body and
  every other field are removed, because messages can quote prompts, commands
  and file paths.
- **Metrics** carry numbers and the bounded labels listed under
  [Team metrics](#team-metrics). The content switch does not change them: no
  metric ever carries prompt, reply, tool argument, tool output, command or
  path text, a raw user name, or a session or request id.

With the switch set to `true`, spans additionally carry the prompt and reply
(`gen_ai.input.messages`, `gen_ai.output.messages`), tool arguments and results
(`gen_ai.tool.call.arguments`, `gen_ai.tool.call.result`), and logs are exported
in full at the configured level from every crate. Only enable it on a collector
that is allowed to store source code and conversations.

Both agent loops (the legacy loop and `KAJI_STATE_MACHINE=1`) produce the same
spans, so summing `gen_ai.usage.*` over spans counts each call once:

- one `invoke_agent` span per turn (`reply`), carrying `session.user`,
  `session.agent_type`, `gen_ai.conversation.id`, `gen_ai.provider.name`,
  `gen_ai.request.model` and the turn's token totals;
- one `chat` span per model call, carrying that call's tokens, and
  `error.type` when the call failed. The state machine wraps it in an
  `inference` span that carries no usage;
- one `execute_tool` span per tool call: `gen_ai.tool.name`,
  `gen_ai.tool.call.id`, and `error.type` when the call failed (`tool_error`,
  `tool_execution_error`, `hook_denied`).

### Team metrics

Metrics for an IT department: what kaji costs, which models a team uses, how
fast they answer, how often tools fail and how often a permission is denied.
A ready collector, OpenShift manifests and Grafana dashboard live in
[`deploy/telemetry/`](../deploy/telemetry/README.md).

Names follow the OpenTelemetry GenAI semantic conventions, release v0.1.0 of
`open-telemetry/semantic-conventions-genai` (status Development), where one
exists; the `kaji.*` instruments have no convention. Durations use the
advised buckets (0.01 s to 81.92 s, doubling). Both agent loops emit every
instrument at the same points; replayed turns emit nothing.

| Instrument | Type | Unit | Labels besides the common ones |
|---|---|---|---|
| `gen_ai.client.inference.usage.input_tokens` | counter | `{token}` | operation, provider, response model, token modality |
| `gen_ai.client.inference.usage.output_tokens` | counter | `{token}` | same |
| `gen_ai.client.inference.usage.cache_read.input_tokens` | counter | `{token}` | same |
| `gen_ai.client.inference.usage.cache_write.input_tokens` | counter | `{token}` | same |
| `gen_ai.client.inference.duration` | histogram | `s` | operation, provider, request model, response model, `error.type` on failure |
| `gen_ai.client.inference.time_to_first_chunk` | histogram | `s` | operation, provider, request model, response model |
| `gen_ai.execute_tool.duration` | histogram | `s` | operation, tool name, `kaji.outcome`, `error.type` unless ok |
| `kaji.cost.usd` | counter (f64) | `{USD}` | operation, provider, response model, `kaji.cost.source` |
| `kaji.provider.retries` | counter | `{retry}` | provider, `error.type` |
| `kaji.compactions` | counter | `{compaction}` | `kaji.outcome` (`ok`, `error`) |
| `kaji.permission.decisions` | counter | `{decision}` | `kaji.permission.mode`, `kaji.permission.decision` |
| `kaji.sessions.opened` | counter | `{session}` | none |
| `kaji.sessions.closed` | counter | `{session}` | none |
| `kaji.background_processes.started` | counter | `{process}` | none |

Common labels on every point: `kaji.version`, `user.hash`,
`kaji.project.hash`, `kaji.agent.loop` (`legacy`, `state_machine`; absent on retries,
sessions and background processes), and `kaji.team` when a team is set.

Label values:

- `gen_ai.operation.name`: `chat` or `execute_tool`.
  `gen_ai.token.modality`: `unknown` (providers report no split by modality).
- `kaji.outcome` for tools: `ok`, `error`, `interrupted` (cancelled, or the
  turn ended before the result), `denied` (a hook or the user refused it).
- `kaji.permission.decision`: `allowed`, `denied`, `asked`.
  `kaji.permission.mode`: `auto`, `approve`, `smart_approve`, `chat`.
- `kaji.cost.source`: `provider_reported`, `estimated` (priced from the
  pricing table), or `unknown`: the model has no price, the point is `0` and
  says so rather than passing for a free call.
- `error.type`: the provider error kind (`rate_limited`, `server_error`, …),
  `interrupted` for a model call cut short, the tool outcome for tools.

Sessions: one per agent instance, so subagents and scheduled runs count.
Active sessions are `opened - closed`; a process killed with `SIGKILL` never
reports its close.

**Team label.** Set `KAJI_TELEMETRY_TEAM` (team file, config file or
environment; 1 to 64 letters, digits, `-`, `_` and `.`) to add `kaji.team` to
every point. It is a metric label as well as a resource attribute (see
[Identity attributes](#identity-attributes)), so that it survives the
collector's resource filtering and reaches Prometheus as `kaji_team`. A value
outside these rules is not exported, and `kaji configure --check` warns about
it.

**Where each setting comes from.** For the collector endpoint
(`otel_exporter_otlp_endpoint`), its timeout (`otel_exporter_otlp_timeout`), the
content switch (`otel_instrumentation_genai_capture_message_content`) and the
team label (`KAJI_TELEMETRY_TEAM`), kaji takes a value locked by the team file
first, then the environment variable (the key in upper case), then the config
files, team defaults included. The exporter, the metric labels, the settings
hub and `kaji configure --check` read them the same way: a locked value wins
over the environment everywhere.

**Guarantees, and how they are checked.**

- kaji enforces the label allowlist (`LABEL_ALLOWLIST` in
  `crates/kaji/src/telemetry_metrics.rs`) itself: the meter provider it
  installs has a view that drops every other label key from every metric,
  including counters recorded through `tracing` events and the `message`
  field of those events. A collector of your own receives no other key.
- `otel_metrics_test` records `tracing` metrics with arbitrary fields and
  sentinel strings through that provider and fails if any key outside the
  allowlist, or any sentinel, comes out.
- The same test runs scripted turns through both loops, with a sentinel
  string in the prompt, the MCP tool arguments and output, and a background
  command, the content switch off and on. It fails if any label key is off
  the allowlist, if a sentinel reaches a metric name, description, unit,
  label or value, or if the two loops differ in instruments or label keys.
  `otel_span_parity_test` does the same for every metric of a turn that
  raises a prompt-injection finding (sentinel in the command).
- The collector in `deploy/telemetry/` keeps only these labels again
  (`keep_keys`), as defence in depth, and drops every resource attribute
  except `service.name` and `service.namespace`.

Older counters recorded through `tracing` are still exported, reduced to
the allowlist, so most of them carry no label at all:
`kaji.session_starts`, `kaji.session_completions`, `kaji.session_duration_ms`
(CLI and scheduled sessions), `kaji.recipe_runs`, `kaji.cli_commands`,
`kaji.prompt_injection_*` and `kaji.security_*_classifier_enabled`.
`kaji.prompt_injection_user_decisions` carries `kaji.permission.decision`
(`allowed`, `denied`). `kaji.tool_calls`, `kaji.tool_completions` and
`kaji.session_tokens` were removed: `gen_ai.execute_tool.duration` and the
`gen_ai.client.inference.usage.*` counters count the same thing.

**Settings hub.** The Telemetry row of `kaji configure` shows and sets the
OTLP endpoint (`otel_exporter_otlp_endpoint`) and the content switch
(`otel_instrumentation_genai_capture_message_content`); an environment
variable of the same name wins and is shown as such. The row turns team
metrics on or off together with the other signals: they go wherever the
endpoint points. The content switch has no effect on metrics. The team label
is not on the row; set it in the config file or the environment.

### Identity attributes

Every signal carries these resource attributes:

| Attribute | Value |
|---|---|
| `service.name`, `service.namespace` | `kaji` |
| `service.version` | kaji version |
| `host.name` | machine host name |
| `user.hash` | first 16 hex characters of SHA-256 over the OS login (`$USER`, then `$LOGNAME`). Stable for a login, never the login itself. |
| `kaji.project.hash` | same hash over the git root of the directory kaji was started in (the directory itself outside a repository). The same repository cloned at two paths yields two values. |
| `service.instance.id` | random per process, so a collector can add up the counters of many kaji processes. Never a metric label. |

These are pseudonyms, not anonymisation: anyone who can guess a login or a path
can recompute its hash. Add team or environment labels with
`OTEL_RESOURCE_ATTRIBUTES`, or set `KAJI_TELEMETRY_TEAM` (team file, config
file or environment; see [Team label](#team-metrics)): kaji adds it as
`kaji.team=<label>`, replacing any `kaji.team` already in
`OTEL_RESOURCE_ATTRIBUTES`.

## Langfuse

Langfuse is a content-tracing tool and is not gated by the content switch. It
is active when `LANGFUSE_PUBLIC_KEY` (or `LANGFUSE_INIT_PROJECT_PUBLIC_KEY`) and
`LANGFUSE_SECRET_KEY` (or `LANGFUSE_INIT_PROJECT_SECRET_KEY`) are set, and sends
to `LANGFUSE_URL` (or `LANGFUSE_BASE_URL`, `LANGFUSE_HOST`; default
`http://localhost:3000`).

It receives every kaji span and event, including the user prompt, the final
reply, tool arguments and tool results. Only point it at an instance that is
allowed to store that content.

## PostHog

Compiled only with the `telemetry` cargo feature, which no default kaji-cli
build enables. It needs an explicit opt-in (`KAJI_TELEMETRY_ENABLED`) and an API
key (`KAJI_TELEMETRY_POSTHOG_KEY`); `KAJI_TELEMETRY_OFF=1` forces it off. It
sends usage counts and sanitised error messages, never conversation content.
