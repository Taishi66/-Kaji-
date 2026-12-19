# Team setup: rolling kaji out to a team

This guide is for the administrator who installs kaji on the developers'
machines. A **team file** gives every machine the same provider, gateway,
permissions, connectors and telemetry. Each developer then only adds what is
personal: their own API key and tokens.

Everything below runs without a terminal UI, so it works from a provisioning
script, an MDM job or a container entrypoint.

## 1. Where kaji looks for the team file

| Situation | Path |
|---|---|
| Linux | `/etc/kaji/team.yaml` |
| macOS | `/Library/Application Support/kaji/team.yaml` |
| Windows | `%PROGRAMDATA%\kaji\team.yaml` (usually `C:\ProgramData\kaji\team.yaml`) |
| Any OS, containers, CI | the file named by the environment variable `KAJI_TEAM_CONFIG`, for example `KAJI_TEAM_CONFIG=/opt/team/kaji-team.yaml` |

- `KAJI_TEAM_CONFIG` replaces the system path; it does not add to it.
- A missing system file means "no team file". A file named by
  `KAJI_TEAM_CONFIG` that does not exist is an error.
- The file must be readable by every developer and writable only by
  administrators: `sudo install -m 0644 -o root -g root team.yaml /etc/kaji/team.yaml`
  on Linux, `sudo install -m 0644 -o root -g wheel team.yaml "/Library/Application Support/kaji/team.yaml"` on macOS.

Each developer's own settings stay in `~/.config/kaji/config.yaml` (Linux and
macOS; `XDG_CONFIG_HOME` moves it). Their secrets go to the system keyring
(Secret Service on Linux, Keychain on macOS), or to
`~/.config/kaji/secrets.yaml` when no keyring is available or
`KAJI_DISABLE_KEYRING=1` is set.

## 2. Format

YAML with two sections, both optional:

- `defaults:` values a developer may override in their own config file or
  environment.
- `locked:` values nobody can override: not the developer's file, not
  environment variables. `kaji configure set` refuses them (exit code 3) and
  the settings screen shows them as locked.

Rules:

- Only the keys listed in section 5 are accepted. Any other key, or a third
  section, is an error that names the key: a typo never silently drops a
  setting.
- **No secret, ever.** A key that names a secret (`*_API_KEY`, `*_TOKEN`,
  `*_SECRET`, `*_PASSWORD`, `*_KEY`, `*_CUSTOM_HEADERS`, connector tokens),
  and `envs:` or `headers:` with values inside an extension, make the whole
  file invalid.
- A key may appear in one section only.
- `never_allow` goes under `locked:` only.
- When the file is invalid, kaji refuses to start and prints why;
  `kaji configure --check`, `kaji configure --print-effective`, `kaji doctor`
  and `kaji info` still run so the problem can be diagnosed.

## 3. Precedence

From strongest to weakest:

1. `locked:` in the team file
2. environment variables (`KAJI_MODEL=...`)
3. the developer's `~/.config/kaji/config.yaml`
4. files listed in `KAJI_ADDITIONAL_CONFIG_FILES`
5. `defaults:` in the team file
6. `/etc/kaji/config.yaml` (Linux and macOS) or `%PROGRAMDATA%\kaji\config.yaml`

`connectors:` and `extensions:` merge field by field: locking
`connectors.gitlab.url` still lets a developer set
`connectors.gitlab.ca_cert_path`. `never_allow` rules from the team file are
added to the developer's own rules; they are never replaced.

`kaji configure --print-effective` shows, for every key, the value in force
and where it comes from.

## 4. Complete example

Replace every `<...>` placeholder before installing the file.

```yaml
# /etc/kaji/team.yaml
locked:
  # Every request goes through the company gateway.
  KAJI_PROVIDER: litellm
  LITELLM_HOST: <GATEWAY_URL>            # e.g. https://llm-gateway.<your-domain>
  KAJI_CA_CERT_PATH: /etc/ssl/certs/<company-ca>.pem
  # Lock the shell sandbox only after `kaji configure --check` reports
  # `ok  Shell sandbox  workspace, available` on your machines: see
  # "Shell sandbox prerequisites" below. Locked but unable to start, it
  # refuses every shell command.
  # KAJI_SHELL_SANDBOX: workspace
  never_allow:
    - shell(rm -rf *)
    - shell(git push --force *)
  otel_exporter_otlp_endpoint: <OTLP_COLLECTOR_URL>   # e.g. http://otel-collector.<your-domain>:4318
  otel_instrumentation_genai_capture_message_content: false
  connectors:
    gitlab:
      url: <GITLAB_URL>                  # e.g. https://gitlab.<your-domain>
      required: true                     # no session until the developer's token is set
    redmine:
      url: <REDMINE_URL>
    sonarqube:
      url: <SONARQUBE_URL>
    okd:
      url: <OKD_API_URL>                 # e.g. https://api.<cluster>.<your-domain>:6443
      namespaces: [<NAMESPACE_1>, <NAMESPACE_2>]

defaults:
  KAJI_MODEL: <DEFAULT_MODEL_ID>
  KAJI_RECOMMENDED_MODELS: [<DEFAULT_MODEL_ID>, <FAST_MODEL_ID>]
  KAJI_MODE: smart_approve               # auto, approve, smart_approve or chat
  KAJI_TELEMETRY_TEAM: <TEAM_LABEL>      # 1 to 64 letters, digits, - _ . only
  extensions:
    computercontroller:
      enabled: false
```

For an Azure OpenAI gateway, use instead:

```yaml
locked:
  KAJI_PROVIDER: azure_openai
  AZURE_OPENAI_ENDPOINT: <AZURE_ENDPOINT_URL>
  AZURE_OPENAI_DEPLOYMENT_NAME: <DEPLOYMENT_NAME>
  AZURE_OPENAI_API_VERSION: <API_VERSION>
```

Check the file on the machine where it is installed:

```sh
kaji configure --check --offline
```

The first line reports the team file: `ok    Team file      /etc/kaji/team.yaml: 7 locked, 5 defaults` (one per top-level key; 8 locked once `KAJI_SHELL_SANDBOX` is uncommented),
or `fail` with the key at fault.

## 5. Keys a team file accepts

Every key below may go under `defaults:` or `locked:` (except `never_allow`:
`locked:` only).

| Key | Value |
|---|---|
| `KAJI_PROVIDER` | provider id (`kaji configure` lists them; e.g. `litellm`, `openai`, `anthropic`, `azure_openai`, `ollama`) |
| `KAJI_MODEL` | model id |
| `KAJI_RECOMMENDED_MODELS` | list of model ids shown first on the model screen |
| `KAJI_FAST_MODEL`, `KAJI_SUBAGENT_MODEL`, `KAJI_MEMORY_CURATOR_MODEL`, `KAJI_PLANNER_MODEL`, `KAJI_CASCADE_FAST_MODEL` | model id for one role: side tasks (compaction, summaries, names), delegated agents, memory curation, `/plan`, the fast tier of the cascade. With `KAJI_MODEL` locked, a role runs the model its own key locks, or else the locked `KAJI_MODEL`; a default, a user setting or an environment variable never gets past the lock |
| `KAJI_CASCADE` | `off` (default) or `auto`: send routine model calls to the fast tier and move up to the session model when a turn starts failing |
| `KAJI_TOOL_PAIR_SUMMARIZATION`, `KAJI_MEMORY_CURATION`, `KAJI_MODEL_SESSION_NAMING` | `true` or `false` (default `false`). Each turns on extra model calls that run without being asked: summaries of old tool calls (one call per call summarized, in batches of 10), background memory curation, and session titles written by the model (the first user messages are sent to the session's model). On a local model they hold the turn up, on a metered one they are billed. `KAJI_MEMORY_CURATION` also turns on the journal the curator reads: without it, no prompt is kept between sessions on the user's behalf. Context compaction at the threshold stays on either way, `kaji memory curate` curates on demand, `/remember` stores a fact whatever the setting, and without `KAJI_MODEL_SESSION_NAMING` the title is the start of the first message |
| `ANTHROPIC_HOST`, `OPENAI_HOST`, `OPENAI_BASE_URL`, `LITELLM_HOST`, `AZURE_OPENAI_ENDPOINT`, `AZURE_FOUNDRY_ENDPOINT`, `OPENROUTER_HOST`, `GOOGLE_HOST`, `DATABRICKS_HOST`, `SNOWFLAKE_HOST`, `XAI_HOST`, `GITHUB_COPILOT_HOST` | `http://` or `https://` address |
| `OLLAMA_HOST` | address or `host:port` |
| `OPENAI_BASE_PATH`, `OPENAI_ORGANIZATION`, `OPENAI_PROJECT`, `LITELLM_BASE_PATH`, `AZURE_OPENAI_DEPLOYMENT_NAME`, `AZURE_OPENAI_API_VERSION`, `AZURE_FOUNDRY_API_VERSION`, `AZURE_FOUNDRY_MODEL`, `GCP_PROJECT_ID`, `GCP_LOCATION`, `AWS_REGION`, `AWS_PROFILE` | text |
| `OPENAI_TIMEOUT`, `LITELLM_TIMEOUT`, `OLLAMA_TIMEOUT` | seconds |
| `KAJI_MODE` | `auto`, `approve`, `smart_approve` or `chat` |
| `never_allow` | list of rules, `locked:` only, `tool` or `tool(argument)`; a trailing ` *` matches any argument that starts with the text before it. Examples: `shell(rm -rf *)`, `shell(git push --force *)`, `fetch` |
| `KAJI_SHELL_SANDBOX` | `off` or `workspace`; the environment variable of the same name wins unless the key is locked |
| `KAJI_WEB_PROXY` | `off` (default: `web_fetch` and `web_search` connect directly) or `env`: they go through the system proxy (`HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY`), for machines with no direct internet access. With `env`, kaji still refuses private, loopback, link-local and metadata IP literals, `localhost` and non-http(s) schemes, redirects included, but no longer pins DNS for requests sent to the proxy: a public name that resolves to an internal address is not blocked by kaji, the proxy decides. A host the proxy does not apply to (no proxy variable for its scheme, or covered by `NO_PROXY`) is reached directly, with the same DNS check as `off`. Any other value is refused: `web_fetch` and `web_search` fail with an error naming the setting. Read from the environment variable of the same name or the team file, never from the user config file; a locked value wins |
| `connectors` | `gitlab`, `redmine`, `sonarqube`, `okd`, each with `url` (https, or http on loopback only), `ca_cert_path`, `required` (`true` or `false`, see below), and for `okd` `namespaces` |
| `KAJI_CA_CERT_PATH` | absolute path of a PEM file with the company CA |
| `otel_exporter_otlp_endpoint` | `http://` or `https://` address of an OTLP/HTTP collector |
| `otel_exporter_otlp_timeout` | milliseconds |
| `otel_instrumentation_genai_capture_message_content` | `true` or `false` (default `false`: no prompt, reply or tool argument is exported) |
| `KAJI_TELEMETRY_TEAM` | 1 to 64 letters, digits, `-`, `_` or `.`; added to every exported metric as the label `kaji.team` and to traces and logs as the resource attribute `kaji.team` |
| `extensions` | per extension: `enabled: true/false`, or a full extension entry without secrets |

A team file that locks `KAJI_MODEL` also bounds the side tasks: compaction,
summaries of tool calls, session titles and tool call labels then run on the
locked model, even with the cascade off. To run them on a cheaper model, lock
`KAJI_FAST_MODEL` too, for example `KAJI_FAST_MODEL: claude-haiku-4-5` next to
`KAJI_MODEL: claude-sonnet-4-5` under `locked:`. `kaji doctor` and
`kaji configure --check` show a "Side tasks model" line while it is missing.

With `KAJI_CASCADE: auto`, the cascade stays off for a session with extended
reasoning (`KAJI_THINKING_EFFORT` other than `off`), and a turn whose model
wrote reasoning blocks keeps that model. A fast model the provider refuses as
unknown or not allowed is tried once: that call runs again on the session
model and the cascade turns off for the rest of the session, with a notice.

A provider that accepts the request but sends nothing back is given up on
after three attempts: the first, then two retries, each bounded by the
first-byte timeout, 45 s for Ollama (`OLLAMA_FIRST_BYTE_TIMEOUT`) and 60 s for
the OpenAI-compatible providers (`KAJI_FIRST_BYTE_TIMEOUT`), so about 2 to 3
minutes in all. Each retry shows in the status line ("no reply from ollama
for 45s — retry 1 of 2"); the final error names the provider, the wait and
the attempts. A model that is only slow to load needs a larger first-byte
timeout; a provider that never answers needs fixing, not a longer wait.

A connector whose `url` the team file sets is **optional** by default: the
first run asks for its token with a "Skip for now" row, and
`kaji configure --check` reports a missing token as `warn`. With
`required: true` the token is **required**: the first run asks for it with no
way to skip, `kaji configure --check` reports it missing as `fail`, and no
session starts until it is set; kaji names the token and the command that
stores it (`kaji configure secret set <NAME>`, value on stdin).

### Local models: context window

A local model served by Ollama runs with the window the server gives it,
whatever the model could take (`ollama ps` shows it in the `CONTEXT` column).
Below 32,000 tokens, kaji's tool definitions and system prompt take a large
share of each request and the conversation is compacted often; `kaji doctor`
and `kaji configure --check` then show a `warn  Context window` line with the
window measured. To give the model a larger window, on the machine that runs
Ollama, either:

- start `ollama serve` with `OLLAMA_CONTEXT_LENGTH=32768` in its environment
  (for the systemd service: `sudo systemctl edit ollama`, add
  `Environment="OLLAMA_CONTEXT_LENGTH=32768"` under `[Service]`, then
  `sudo systemctl restart ollama`), or
- create a variant of the model with a Modelfile holding the two lines
  `FROM <model>` and `PARAMETER num_ctx 32768`, run
  `ollama create <model>-32k -f Modelfile`, and select it with
  `kaji configure set KAJI_MODEL <model>-32k`.

A larger window needs more memory on the Ollama machine. Before the model is
loaded, kaji reads the window from `/api/show`; when the server does not tell
it, `/context` shows `unknown until first reply` and kaji assumes 4,096 tokens
until the first reply.

The memory block kaji adds to each request (facts and journal entries that
match the request) is held to a tenth of the window, and never more than
`KAJI_MEMORY_MAX_TOKENS` tokens (default 2,000). A turn compacts the
conversation at most twice; when it still does not fit, the turn stops and
says so: run `/clear`, or use a model with a larger window.

### Shell sandbox prerequisites

`KAJI_SHELL_SANDBOX: workspace` runs every shell command of the agent inside a
sandbox limited to the project directory. When the sandbox cannot start, the
command is refused with the cause; kaji never runs it outside the sandbox
instead, and background processes are always refused under `workspace`. A
team file that locks `workspace` on machines where the sandbox cannot start
therefore leaves developers with no shell command at all. Run
`kaji configure --check --offline` on one machine of each kind first: the
`Shell sandbox` line must read `ok`.

- **macOS** needs `/usr/bin/sandbox-exec` (part of macOS).
- **Linux** needs bubblewrap at `/usr/bin/bwrap` and unprivileged user
  namespaces.
- **Ubuntu 24.04**: on the Ubuntu 24.04.5 host kaji was tested on
  (bubblewrap 0.9.0, AppArmor 4.0.1), installing bubblewrap was not enough.
  The sysctl `kernel.apparmor_restrict_unprivileged_userns` is `1` and no
  AppArmor profile in `/etc/apparmor.d` names `bwrap`, so bubblewrap gets no
  capability inside its user namespace and the check fails with
  `Cause: bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted`, then
  names the sysctl. Check the value with
  `sysctl kernel.apparmor_restrict_unprivileged_userns` (reading it needs no
  privilege).

What an administrator can do on such a host. **Neither step was verified on
the test host**; re-run `kaji configure --check --offline` afterwards:

1. Give `/usr/bin/bwrap` an AppArmor profile that allows user namespaces,
   modelled on Ubuntu's own `/etc/apparmor.d/lxc-usernsexec`. As root, write
   `/etc/apparmor.d/bwrap`:

   ```
   abi <abi/4.0>,
   include <tunables/global>

   profile bwrap /usr/bin/bwrap flags=(unconfined) {
     userns,
     include if exists <local/bwrap>
   }
   ```

   then load it with `sudo apparmor_parser -r /etc/apparmor.d/bwrap`. This
   lets every user run bubblewrap with user namespaces, not only kaji.
2. Or set `kernel.apparmor_restrict_unprivileged_userns=0`, which lifts the
   restriction for every program on the host.

Until one of them works, keep `KAJI_SHELL_SANDBOX: off` (or leave the key out)
on those machines.

Beyond the shell, `workspace` also refuses the agent's writes outside the
project or into its `.git`, `.kaji`, `.agents` and `.codex` directories
(`write`, `edit`, computercontroller document and cache writes, a subagent's
working directory), the computercontroller `automation_script` and
`computer_control` tools, and creating or starting scheduled recipe runs.
Recipe retry checks run inside the sandbox, and an ACP client's terminal is
never used for the shell. These calls are refused before anyone is asked to
approve them, and `kaji configure --check` names an enabled computercontroller.
`workspace` does not confine the MCP servers, hooks and command-line agent
providers you configure, nor reads; the complete list of what it covers and
does not is in the README, under "What `workspace` mode covers beyond the
shell".

## 6. Silent rollout (no question asked)

Run as root (or from the MDM job) on each machine:

```sh
# 1. Install the team file
sudo install -d -m 0755 /etc/kaji
sudo install -m 0644 team.yaml /etc/kaji/team.yaml
```

Then, as the developer (their session, their keyring), with the developer's
own key and tokens supplied by your secret distribution tool through standard
input, never on the command line:

```sh
# 2. Personal secrets, one per command, read from stdin
printf '%s' "$DEVELOPER_LITELLM_KEY" | kaji configure secret set LITELLM_API_KEY
printf '%s' "$DEVELOPER_GITLAB_TOKEN" | kaji configure secret set KAJI_GITLAB_TOKEN
printf '%s' "$DEVELOPER_REDMINE_KEY" | kaji configure secret set KAJI_REDMINE_API_KEY
printf '%s' "$DEVELOPER_SONAR_TOKEN" | kaji configure secret set KAJI_SONARQUBE_TOKEN
printf '%s' "$DEVELOPER_OKD_TOKEN"   | kaji configure secret set KAJI_OKD_TOKEN

# 3. Verify: exit code 0 when everything answers
kaji configure --check --format json > /var/tmp/kaji-check.json
```

The name of the provider key depends on the provider: `kaji configure secret list`
prints the names kaji reads for the configured provider and connectors, each as
`set` or `not set`.

When the provider key, the team's provider and model, and the token of every
connector the team file sets are all present, the first `kaji` start goes
straight to a session: no setup screen. A missing **required** item (the
provider key when the provider needs one, a token with `required: true`) stops
every `kaji` start, first or not, with the list of what is missing and the
command that provides each one; without a terminal nothing is asked and kaji
exits with code 1.

## 7. First run by the developer (interactive)

If the secrets were not distributed, the developer runs `kaji`. The setup
opens on one screen that lists what the team file set (`locked` or `default`)
and what is still needed, then asks only for that:

1. the provider key (checked with one read-only call: the provider's model list);
2. the token of each connector the team file set; when `GITLAB_TOKEN`,
   `REDMINE_API_KEY` or `SONARQUBE_TOKEN` is already in the environment, one
   keystroke imports it; each token is checked read-only (who it belongs to)
   before it is saved. An optional token has a "Skip for now" row; a
   required one has none.

Esc or "Quit without saving anything" at any point leaves nothing saved and
starts no session. When a required item is still missing, kaji then lists it
with the command that provides it.

## 8. Commands for scripts

All exit with 0 on success, 1 when a check fails or a key has no value, 2 for
an unknown key or an invalid value, 3 for a key the team file locks. Add
`--format json` for machine-readable output.

| Command | What it does |
|---|---|
| `kaji configure --check [--offline]` | one line per item (team file, provider, model, each connector, CA, shell sandbox, telemetry) with `ok`, `warn` or `fail` and the fix; `--offline` contacts nothing |
| `kaji doctor` | the same report on a configured machine; an invalid team file is reported first, and exit code 1 when the team file is invalid, a check fails or kaji is not set up yet |
| `kaji configure --print-effective` | every key, its value and its source; secrets as `set` or `not set` |
| `kaji configure get <KEY>` | the effective value |
| `kaji configure set <KEY> <VALUE>` | saves a non-secret setting in the developer's file, checked like the settings screen; lists as comma-separated values (`KAJI_RECOMMENDED_MODELS a,b`); connector fields as `connectors.gitlab.url` |
| `kaji configure unset <KEY>` | removes it from the developer's file |
| `kaji configure secret set <NAME>` | stores a secret read from stdin |
| `kaji configure secret list` | secret names, `set` or `not set` |
| `kaji configure secret unset <NAME>` | removes a stored secret |

## 9. Changing the team file later

Edit the file in place; every new kaji process reads it at start. Check one
machine with `kaji configure --check` after each change. Values a developer
saved before a key became locked stay in their file but no longer apply.
