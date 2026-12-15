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
are used when the matching environment variable is unset.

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
- **Metrics** carry counters whose attributes are bounded labels (session
  type, exit type, tool name, recipe name, command name, security action).
  Durations, token totals and request or finding identifiers are not metric
  labels.

With the switch set to `true`, spans additionally carry the prompt and reply
(`gen_ai.input.messages`, `gen_ai.output.messages`), tool arguments and results
(`gen_ai.tool.call.arguments`, `gen_ai.tool.call.result`), and logs are exported
in full at the configured level from every crate. Only enable it on a collector
that is allowed to store source code and conversations.

Both agent loops (the legacy loop and `KAJI_STATE_MACHINE=1`) produce the same
tool span: name `execute_tool`, attributes `gen_ai.tool.name`,
`gen_ai.tool.call.id`, and `error.type` when the call failed (`tool_error`,
`tool_execution_error`, `hook_denied`).

### Identity attributes

Every signal carries these resource attributes:

| Attribute | Value |
|---|---|
| `service.name`, `service.namespace` | `kaji` |
| `service.version` | kaji version |
| `host.name` | machine host name |
| `user.hash` | first 16 hex characters of SHA-256 over the OS login (`$USER`, then `$LOGNAME`). Stable for a login, never the login itself. |
| `kaji.project.hash` | same hash over the git root of the directory kaji was started in (the directory itself outside a repository). The same repository cloned at two paths yields two values. |

These are pseudonyms, not anonymisation: anyone who can guess a login or a path
can recompute its hash. Add team or environment labels with
`OTEL_RESOURCE_ATTRIBUTES`, or set `KAJI_TEAM_LABEL` (team file, config file
or environment; letters, digits, `-`, `_` and `.` only): kaji adds it as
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
