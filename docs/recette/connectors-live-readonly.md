# Live read-only check of the native connectors

Validates the `gitlab`, `redmine`, `sonar` and `okd` tools against real
instances on Ubuntu x86_64. **This pass is read-only.** No write tool
(`gitlab_write`, `redmine_write`) is called at any point.

Every name, key and message below comes from the source at the commit you
build. Where something could not be proven from the repository, the text says
"not verified".

Conventions:

- `<GITLAB_URL>`, `<REDMINE_URL>`, `<SONAR_URL>`, `<OKD_API_URL>`,
  `<SONAR_PROJECT_KEY>`, `<OKD_NAMESPACE>` are filled in by the maintainer in
  `inputs.env` (step 2.4) before the tester starts. A row whose input is still a
  `<...>` placeholder is marked **BLOCKED**, not FAIL; carry on with the others.
- Never print a token. Every command below either passes tokens through the
  environment without echoing them, or prints only variable *names*.

## 1. Build

### 1.1 Prerequisites

System packages: the Linux CLI build job
(`.github/workflows/build-cli-linux.yml`, runner `ubuntu-22.04`) installs these
before building:

```bash
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libssl-dev libdbus-1-dev libxcb1-dev
```

`python3` is needed for the direct tool-call driver (section 3.1). Check it with
`python3 --version`.

Not verified: whether the company network lets Hermit download its toolchain
(`bin/` pins rustup 1.28.2, just 1.40.0, protoc 31.1) and whether cargo can reach
crates.io through the proxy. If the build fails while downloading, report the
error text and stop.

### 1.2 Get the code

```bash
# first time
git clone <REPO_URL> ~/workspace/kaji
# afterwards, or if the clone already exists
cd ~/workspace/kaji
git fetch origin
git checkout feat/kaji-init
git pull --ff-only origin feat/kaji-init
git rev-parse HEAD          # record this in the report
```

### 1.3 Build a binary with the `connectors` feature

```bash
cd ~/workspace/kaji
source bin/activate-hermit
cargo build --release -p kaji-cli --bin kaji --no-default-features \
  --features tui,rustls-tls,system-keyring,update,connectors
```

- The `connectors` feature of `kaji-cli` enables `kaji/connectors`
  (`crates/kaji-cli/Cargo.toml`). It is also in the crate's `default` list, so
  `cargo build --release -p kaji-cli --bin kaji` (what `just release-binary`
  runs) includes it too, but the default list also builds `local-inference`,
  which fails on a stock Ubuntu 24.04 without clang's headers
  (`'stdbool.h' file not found`; see "Build prerequisites" in `README.md`).
  Use the explicit feature list above: it is the one whose connector tests were
  run on Linux x86_64, and it built on Ubuntu 24.04.5 without clang.
- `just release-lean` does not fit this runbook: it leaves `connectors` out and
  writes to `target/lean/kaji`.
- The binary lands at `~/workspace/kaji/target/release/kaji`.
- **Do not install it.** Do not run `just install`, do not copy it over any
  `kaji` already on the `PATH`. Always call it by absolute path:

```bash
export KAJI_BIN="$HOME/workspace/kaji/target/release/kaji"
"$KAJI_BIN" --version       # record this in the report
```

## 2. Configuration

### 2.1 Isolate this run from any installed kaji

`KAJI_PATH_ROOT` (must be an absolute path) moves kaji's config, data and state
under one directory: config goes to `$KAJI_PATH_ROOT/config`
(`crates/kaji/src/config/paths.rs`). Sessions and logs of this run then never
mix with an installed kaji.

```bash
export R="$HOME/kaji-recette"
export KAJI_PATH_ROOT="$R/root"
mkdir -p "$KAJI_PATH_ROOT/config" "$R/out"
cd "$R"
```

Keep these three exports (`KAJI_BIN`, `R`, `KAJI_PATH_ROOT`) in every shell you
use for this runbook.

### 2.2 Where the instance URLs are read from

The connectors read the `connectors` section **from config files only, never
from the environment**: `load_settings` calls `get_param_from_files("connectors")`
(`crates/kaji/src/agents/platform_extensions/connectors/mod.rs`, function
`load_settings`; module comment "never from the environment"). The default CA
key `KAJI_CA_CERT_PATH` is read the same way (`client_factory`).

The files are, in order, later ones winning (`crates/kaji/src/config/base.rs`,
`Config::default`):

1. `/etc/kaji/config.yaml`
2. each path in `KAJI_ADDITIONAL_CONFIG_FILES`, if set
3. `$KAJI_PATH_ROOT/config/config.yaml` (without `KAJI_PATH_ROOT`:
   `~/.config/kaji/config.yaml`), or `<name>.yaml` in that directory when
   `KAJI_PROFILE=<name>` is set

For this run, leave `KAJI_ADDITIONAL_CONFIG_FILES` and `KAJI_PROFILE` unset and
check that `/etc/kaji/config.yaml` has no `connectors` section
(`grep -n connectors /etc/kaji/config.yaml` prints nothing, or the file does not
exist).

### 2.3 The config file

Exact keys (`ConnectorsSettings`, `InstanceSettings`, `OkdSettings` in
`connectors/mod.rs`). Note the key is `sonarqube`, while the tool is named
`sonar`.

| Key | Meaning |
|---|---|
| `connectors.gitlab.url` | GitLab root URL; the tool appends `api/v4/...` |
| `connectors.redmine.url` | Redmine root URL; the tool appends `issues.json`, `projects.json`, ... |
| `connectors.sonarqube.url` | SonarQube root URL; the tool appends `api/...` |
| `connectors.okd.url` | Kubernetes API URL of the cluster (the tool appends `api/v1/...`, `apis/...`), not the web console URL |
| `connectors.<name>.ca_cert_path` | Optional PEM CA file for that instance |
| `connectors.okd.namespaces` | Optional list; any other namespace is refused before the network |
| `KAJI_CA_CERT_PATH` (top level) | Optional default CA file for every connector without its own `ca_cert_path` |

Rules enforced by the code (`connectors/http.rs`, `parse_base_url`):

- `https://` only (`http://` is accepted for `localhost`/loopback only);
- no `user:password@` in the URL;
- redirects are not followed: use the URL the server answers on directly;
- any unknown key under `connectors` (typo, `token: ...`) makes the whole
  section unreadable: only a warning is logged and **no connector tool exists**.

Write the file. Set only the connectors you have URLs for; a connector without
`url` has no tool.

```bash
cat > "$KAJI_PATH_ROOT/config/config.yaml" <<'EOF'
KAJI_PROVIDER: <PROVIDER>
KAJI_MODEL: <MODEL>
connectors:
  gitlab:
    url: <GITLAB_URL>
  redmine:
    url: <REDMINE_URL>
  sonarqube:
    url: <SONAR_URL>
  okd:
    url: <OKD_API_URL>
    namespaces: [<OKD_NAMESPACE>]
EOF
```

- `<PROVIDER>` / `<MODEL>`: filled in by the maintainer. Otherwise take them
  from the installed kaji: `grep -nE '^(active_provider|KAJI_PROVIDER|KAJI_MODEL):' ~/.config/kaji/config.yaml`,
  and the `model:` under `providers.<that provider>:` in the same file
  (`config/providers.rs`, `get_active_provider` / `get_active_model`). The flat
  keys written here are migrated by kaji itself into a `providers:` block on
  first load. They are needed because creating a kaji session resolves a
  provider, even for the model-free path of section 3.1. Whether creating that
  session contacts the provider is not verified.
- Provider credentials: the keyring entry (service `kaji`) is shared with the
  installed kaji and is only read here. If the installed kaji keeps its secrets
  in `~/.config/kaji/secrets.yaml` instead, copy that file without displaying
  it, `install -m 600 ~/.config/kaji/secrets.yaml "$KAJI_PATH_ROOT/config/secrets.yaml"`,
  and add the line `KAJI_DISABLE_KEYRING: true` to the config file.
- If an instance uses a private CA, add `ca_cert_path: /absolute/path/ca.pem`
  under it, or a top-level `KAJI_CA_CERT_PATH: /absolute/path/ca.pem`. Not
  verified: how an added root combines with the platform verifier used by
  rustls (`rustls-platform-verifier`).

### 2.4 Test inputs

The maintainer fills this file before handing over. The GitLab and Redmine ids
are discovered in section 3 and may stay empty.

```bash
cat > "$R/inputs.env" <<'EOF'
SONAR_PROJECT_KEY='<SONAR_PROJECT_KEY>'
OKD_NAMESPACE='<OKD_NAMESPACE>'
GITLAB_PROJECT=''
GITLAB_MR_IID=''
GITLAB_PIPELINE_ID=''
GITLAB_FROM=''
GITLAB_TO=''
REDMINE_ISSUE_ID=''
REDMINE_PROJECT=''
OKD_POD=''
EOF
```

### 2.5 Secrets: exact names

| Connector | Secret name kaji reads | Sent as |
|---|---|---|
| gitlab | `KAJI_GITLAB_TOKEN` | header `private-token` |
| redmine | `KAJI_REDMINE_API_KEY` | header `x-redmine-api-key` |
| sonar | `KAJI_SONARQUBE_TOKEN` | HTTP basic auth, token as user, empty password |
| okd | `KAJI_OKD_TOKEN` | `Authorization: Bearer` |

Names: `crates/kaji/src/config/connectors.rs`. Headers: `AUTH_HEADER` and
`auth()` in `gitlab.rs`, `redmine.rs`, `sonar.rs`, `okd.rs`. The token is read at
every call; an empty or whitespace-only value counts as missing.

Where kaji looks, in this order (`Config::get_secret`, `config/base.rs`):

1. **Environment variable** with exactly that name. Highest precedence.
2. **System keyring**: one entry, service `kaji`, user `secrets`, holding a JSON
   object of every kaji secret. kaji has no command that sets connector secrets
   in it (`kaji configure` does not handle them). Do not edit this entry by hand
   for this pass: it also holds the installed kaji's provider keys.
3. **Secrets file** `$KAJI_PATH_ROOT/config/secrets.yaml` (default
   `~/.config/kaji/secrets.yaml`), a YAML mapping `NAME: value`. It is read only
   when the keyring is disabled (`KAJI_DISABLE_KEYRING` set in the environment
   or `KAJI_DISABLE_KEYRING: true` in the config), unavailable, or has no `kaji`
   entry.

**Use the environment for this pass.** The maintainer's shell already holds
`GITLAB_TOKEN`, `REDMINE_API_KEY` and `SONARQUBE_TOKEN`. kaji does **not** read
those names, and **does not strip them** from the commands it runs: only the
four `KAJI_*` names are removed from child processes (`SECRET_ENV_KEYS`). So
map them and unset the originals inside a small wrapper script, so nothing changes in your
own shell and no value appears on a command line:

```bash
cat > "$R/with-tokens.sh" <<'EOF'
#!/usr/bin/env bash
# Runs "$@" with the connector tokens under the names kaji reads,
# and without the original names, which kaji would pass to its children.
set -euo pipefail
export KAJI_GITLAB_TOKEN="${GITLAB_TOKEN:-}"
export KAJI_REDMINE_API_KEY="${REDMINE_API_KEY:-}"
export KAJI_SONARQUBE_TOKEN="${SONARQUBE_TOKEN:-}"
if [ -n "${OKD_TOKEN:-}" ]; then export KAJI_OKD_TOKEN="$OKD_TOKEN"; fi
unset GITLAB_TOKEN REDMINE_API_KEY SONARQUBE_TOKEN OKD_TOKEN
exec "$@"
EOF
chmod 700 "$R/with-tokens.sh"
```

- OKD: no variable is known on that PC. If the maintainer exports a read-only
  bearer token as `OKD_TOKEN`, it is mapped; otherwise every OKD row is
  BLOCKED (`secret KAJI_OKD_TOKEN not found`).
- The script only sees *exported* variables. Export them (this prints nothing)
  and check which are present without printing values:

  ```bash
  export GITLAB_TOKEN REDMINE_API_KEY SONARQUBE_TOKEN OKD_TOKEN
  for v in GITLAB_TOKEN REDMINE_API_KEY SONARQUBE_TOKEN OKD_TOKEN; do
    if [ -n "${!v:-}" ]; then echo "$v set"; else echo "$v MISSING"; fi
  done
  ```
- A value made only of digits, or `true`/`false`, is parsed as a number or a
  boolean and then reported as "not found" (`parse_env_value`). Real tokens are
  not expected to look like that; if one does, say so in the report.

Alternative, only if the environment route is impossible: write
`$KAJI_PATH_ROOT/config/secrets.yaml` with mode 600 and add
`KAJI_DISABLE_KEYRING: true` to the config file. Never `cat` that file.

## 3. Read-only test matrix

### 3.1 How to call a tool without a model

A direct, model-free path exists: kaji's ACP server (`kaji acp`, JSON-RPC over
stdio) accepts `_kaji/unstable/tools/list` and `_kaji/unstable/tools/call`
(`crates/kaji-sdk-types/src/custom_requests.rs`,
`crates/kaji/src/acp/server/tools.rs`). On that path a connector write is
always refused and `never_allow` rules still apply. Save this driver:

```bash
cat > "$R/acp_call.py" <<'EOF'
#!/usr/bin/env python3
"""Calls one kaji tool over ACP stdio, without a model.

usage: acp_call.py list
       acp_call.py call <tool> '<json arguments>'
The kaji binary is $KAJI_BIN. kaji's stderr goes to $R/out/acp-stderr.log.
"""
import json, os, queue, subprocess, sys, threading

WRITE_TOOLS = {"gitlab_write", "redmine_write"}
TIMEOUT_S = 120


def main():
    mode = sys.argv[1]
    if mode == "call" and sys.argv[2] in WRITE_TOOLS:
        sys.exit("refused: write tools are out of scope for this pass")
    log = open(os.path.join(os.environ["R"], "out", "acp-stderr.log"), "a")
    proc = subprocess.Popen(
        [os.environ["KAJI_BIN"], "acp", "--with-builtin", "developer"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log,
        text=True, bufsize=1)
    lines = queue.Queue()
    threading.Thread(target=lambda: [lines.put(l) for l in proc.stdout],
                     daemon=True).start()
    counter = [0]

    def request(method, params):
        counter[0] += 1
        rid = counter[0]
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": rid,
                                     "method": method, "params": params}) + "\n")
        proc.stdin.flush()
        while True:
            try:
                line = lines.get(timeout=TIMEOUT_S)
            except queue.Empty:
                sys.exit(f"timeout after {TIMEOUT_S} s waiting for {method}")
            try:
                message = json.loads(line)
            except ValueError:
                log.write("non-JSON stdout line: " + line)
                continue
            if message.get("id") == rid and "method" not in message:
                if "error" in message:
                    sys.exit(f"{method} failed: {json.dumps(message['error'])}")
                return message["result"]

    try:
        request("initialize", {"protocolVersion": 1, "clientCapabilities": {},
                               "clientInfo": {"name": "recette", "version": "1"}})
        session = request("session/new", {"cwd": os.getcwd(),
                                           "mcpServers": []})["sessionId"]
        tools = [t["name"] for t in request("_kaji/unstable/tools/list",
                                            {"sessionId": session})["tools"]]
        if mode == "list":
            print("\n".join(tools))
            return
        wanted = sys.argv[2]
        name = next((t for t in tools
                     if t == wanted or t.endswith("__" + wanted)), None)
        if name is None:
            sys.exit(f"tool {wanted} is not listed; listed: {', '.join(tools)}")
        arguments = json.loads(sys.argv[3]) if len(sys.argv) > 3 else {}
        result = request("_kaji/unstable/tools/call",
                         {"sessionId": session, "name": name,
                          "arguments": arguments})
        print("is_error=" + str(bool(result.get("isError"))).lower())
        for block in result.get("content", []):
            print(block.get("text", json.dumps(block)))
    finally:
        proc.stdin.close()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()


main()
EOF
chmod 700 "$R/acp_call.py"

# one helper: run <row-id> <tool> '<json>'  -> prints and saves $R/out/<row-id>.txt
run() { local id="$1"; shift; "$R/with-tokens.sh" python3 "$R/acp_call.py" call "$@" 2>&1 | tee "$R/out/$id.txt"; }
source "$R/inputs.env"
```

First check, **L0**:

```bash
"$R/with-tokens.sh" python3 "$R/acp_call.py" list | tee "$R/out/L0.txt"
```

Pass: the list contains `gitlab`, `gitlab_write`, `redmine`, `redmine_write`,
`sonar`, `okd` (only those whose `url` is set), and `shell`. The write tools
being *listed* is expected; they are never called. If no connector tool is
listed, the `connectors` section was not read (typo or unknown key, see 2.3):
kaji logs the warning "the `connectors` config section is unreadable: ...";
look for it in `$R/out/acp-stderr.log` (where kaji writes its other logs on
this path is not verified).

### 3.2 What every successful read looks like

A successful call prints `is_error=false`, then a block that starts with
`<<<KAJI_EXTERNAL_CONTENT source: <Service> <host> — <op>` (OKD:
`... — <op> in <namespace>`), a line `What follows comes from a GitLab instance:`
(or `a Redmine instance`, `a SonarQube instance`, `an OKD cluster`), the
heading given in the table, and ends with `KAJI_END_EXTERNAL_CONTENT>>>`.
`<host>` must be the host of the URL you configured.

- **PASS**: `is_error=false`, the expected heading is present, the data
  matches what the instance's web UI shows for the same object.
- **FAIL**: `is_error=true`, a driver error (`... failed:`, `timeout`), or data
  that contradicts the web UI. Copy the error text into the report (it never
  contains the token: connector output is redacted to `[redacted]`).
- Lists show 20 items per page; `… more results: ask for page=N` at the end is
  normal. `… truncated:` means the 16 000-character cap was hit; still a PASS.

How to read common errors (`connectors/http.rs`, `connectors/mod.rs`):

| Error text contains | Meaning |
|---|---|
| `secret KAJI_... not found (environment or keyring)` | token not provided under that name |
| `answered 401` / `answered 403` ... `check that KAJI_... is valid and allowed to read this` | token rejected or lacks read scope |
| `answered 404 ... not found, or not visible to this token` | wrong id/path, or no access |
| `with a redirect to` | URL is not the canonical one; fix `url` |
| `cannot connect to <host> (network, DNS, VPN or certificate)` | network or TLS; try `ca_cert_path` |
| `no answer from <host> within 30 s` | timeout (connect 10 s, total 30 s) |
| `must use https` / `must not carry credentials` | `url` rejected by the rules of 2.3 |

### 3.3 GitLab (`gitlab`, ops: tags, pipelines, pipeline, mrs, mr, compare, discussions)

Run in this order; each discovery step fills `inputs.env` values for the next.

| Row | Command | Expected heading / pass check |
|---|---|---|
| G1 | `run G1 gitlab '{"op":"mrs"}'` | `Merge requests (opened) in all projects, page 1:`; lines `group/project!iid state source→target "title" @author updated YYYY-MM-DD`; only MRs you authored (default without `project`). Set `GITLAB_PROJECT` to the `group/project` part and `GITLAB_MR_IID` to the number after `!` of the first line. If the list is empty, run `run G1b gitlab '{"op":"mrs","mine":false}'` and use its first line. |
| G2 | `run G2 gitlab "{\"op\":\"mrs\",\"project\":\"$GITLAB_PROJECT\",\"state\":\"all\"}"` | `Merge requests (all) in <project>, page 1:` |
| G3 | `run G3 gitlab "{\"op\":\"mr\",\"project\":\"$GITLAB_PROJECT\",\"id\":$GITLAB_MR_IID}"` | first line `!<iid> <state> "<title>"`, then `merge status:`, `pipeline:`, `Description:`, `Commits (sha title author):`. Set `GITLAB_FROM` and `GITLAB_TO` to the target and source branch shown on line 2 (`<source> → <target>`: FROM=target, TO=source). |
| G4 | `run G4 gitlab "{\"op\":\"discussions\",\"project\":\"$GITLAB_PROJECT\",\"id\":$GITLAB_MR_IID}"` | `Discussions of !<iid> in <project>, page 1:`; threads as `discussion <id> (resolved|unresolved|not resolvable)` |
| G5 | `run G5 gitlab "{\"op\":\"compare\",\"project\":\"$GITLAB_PROJECT\",\"from\":\"$GITLAB_FROM\",\"to\":\"$GITLAB_TO\"}"` | `<from>...<to> in <project>`, `Commits (N):`, `Changed paths (N):`. If the source branch was deleted (merged MR), use two tags from G6 instead. |
| G6 | `run G6 gitlab "{\"op\":\"tags\",\"project\":\"$GITLAB_PROJECT\"}"` | `Tags of <project> (newest first, page 1):`; lines `name sha date "title"`. An empty list is a PASS if the project has no tags. |
| G7 | `run G7 gitlab "{\"op\":\"pipelines\",\"project\":\"$GITLAB_PROJECT\"}"` | `Pipelines of <project> (newest first, page 1):`; lines `#<id> status ref sha source created_at`. Set `GITLAB_PIPELINE_ID` to the first id. |
| G8 | `run G8 gitlab "{\"op\":\"pipeline\",\"project\":\"$GITLAB_PROJECT\",\"id\":$GITLAB_PIPELINE_ID}"` | `Pipeline #<id> <status> on <ref>`, then `Jobs (name stage status allow_failure):` |
| G9 | `run G9 gitlab "{\"op\":\"tags\",\"project\":\"$GITLAB_PROJECT\",\"page\":2}"` | `page 2` in the heading (pagination); empty list is a PASS when there are ≤ 20 tags |

After editing `inputs.env`, run `source "$R/inputs.env"` again.

### 3.4 Redmine (`redmine`, ops: issue, issues, statuses, activities, projects)

| Row | Command | Expected heading / pass check |
|---|---|---|
| R1 | `run R1 redmine '{"op":"issues"}'` | `Issues (status open), page 1:`; issues assigned to you (default `mine: true`); lines `#<id> [tracker] status priority "subject" project assignee ... updated ...`. Set `REDMINE_ISSUE_ID` to the first id. |
| R2 | `run R2 redmine "{\"op\":\"issue\",\"id\":$REDMINE_ISSUE_ID}"` | `#<id> [<tracker>] <subject>`, `project ... · status ... · priority ... · done ... %`, `Allowed next statuses:` line |
| R3 | `run R3 redmine '{"op":"projects"}'` | `Projects (id identifier name), page 1:`. Set `REDMINE_PROJECT` to the identifier (2nd field) of the issue's project. |
| R4 | `run R4 redmine "{\"op\":\"issues\",\"project\":\"$REDMINE_PROJECT\",\"status\":\"*\",\"mine\":false}"` | `Issues (status *), page 1:` |
| R5 | `run R5 redmine '{"op":"statuses"}'` | `Issue statuses (id name):` |
| R6 | `run R6 redmine '{"op":"activities"}'` | `Time-entry activities (id name):` |

### 3.5 SonarQube (`sonar`, ops: gate, issues)

| Row | Command | Expected heading / pass check |
|---|---|---|
| S1 | `run S1 sonar "{\"op\":\"gate\",\"project\":\"$SONAR_PROJECT_KEY\"}"` | `Quality gate of <key> on the main branch: <OK|ERROR|...>`, then `Conditions (metric status actual (comparator threshold)):`; status equals the one in the SonarQube UI |
| S2 | `run S2 sonar "{\"op\":\"issues\",\"project\":\"$SONAR_PROJECT_KEY\"}"` | `Unresolved issues of <key> on the main branch (new code), page 1 (severity type rule file:line message key):` |
| S3 | `run S3 sonar "{\"op\":\"issues\",\"project\":\"$SONAR_PROJECT_KEY\",\"new_code\":false}"` | same heading with `(all code)` |
| S4 | `run S4 sonar "{\"op\":\"gate\",\"project\":\"$SONAR_PROJECT_KEY\",\"pull_request\":\"$GITLAB_MR_IID\"}"` | `... on pull request <n>: ...`. Assumes SonarQube analyses merge requests under their GitLab iid (not verified); a 404 means no such analysis: mark BLOCKED and note it. |

### 3.6 OKD (`okd`, ops: pods, logs, events, routes, deployments)

| Row | Command | Expected heading / pass check |
|---|---|---|
| O1 | `run O1 okd "{\"op\":\"pods\",\"namespace\":\"$OKD_NAMESPACE\"}"` | `Pods in <ns> (name phase ready restarts node age):`. Set `OKD_POD` to the first pod name. |
| O2 | `run O2 okd "{\"op\":\"logs\",\"namespace\":\"$OKD_NAMESPACE\",\"name\":\"$OKD_POD\",\"tail\":50}"` | `Last 50 lines of <pod> in <ns>:`. If the pod has several containers and the call says so, add `"container":"<name>"`. |
| O3 | `run O3 okd "{\"op\":\"events\",\"namespace\":\"$OKD_NAMESPACE\"}"` | `Events for ... in <ns> (oldest first):` or `Last 30 of N events for ...` |
| O4 | `run O4 okd "{\"op\":\"routes\",\"namespace\":\"$OKD_NAMESPACE\"}"` | `Routes in <ns> (name host+path tls service admitted):` |
| O5 | `run O5 okd "{\"op\":\"deployments\",\"namespace\":\"$OKD_NAMESPACE\"}"` | `Deployments in <ns>:`. A line `deploymentconfigs: not readable (<status>)` is a PASS for this row; record the status. |
| O6 | `run O6 okd '{"op":"pods","namespace":"kube-system"}'` | Only when `connectors.okd.namespaces` is set: `is_error=true` with `okd: namespace "kube-system" is not in connectors.okd.namespaces (...)`. PASS = that refusal. |

### 3.7 Negative check without network

**N1**, a call without the SonarQube token:

```bash
env -u KAJI_SONARQUBE_TOKEN -u SONARQUBE_TOKEN \
  python3 "$R/acp_call.py" call sonar "{\"op\":\"gate\",\"project\":\"$SONAR_PROJECT_KEY\"}" \
  2>&1 | tee "$R/out/N1.txt"
```

PASS: `is_error=true` and
`SonarQube connector: secret KAJI_SONARQUBE_TOKEN not found (environment or keyring)`.
N1 bypasses `with-tokens.sh` on purpose. If the installed kaji's keyring entry
happens to hold `KAJI_SONARQUBE_TOKEN`, N1 succeeds instead; record that.

### 3.8 Model-driven path (one smoke test)

The tools are normally called by a model. One prompt confirms the tools reach
it. `<PROVIDER>` and `<MODEL>` are the values of 2.3.

```bash
"$R/with-tokens.sh" "$KAJI_BIN" run --no-session --max-turns 4 \
  --provider <PROVIDER> --model <MODEL> \
  -t "Use the redmine tool with op statuses and print the list exactly as returned." \
  2>&1 | tee "$R/out/M1.txt"
```

**M1** PASS: the output contains the status names R5 returned. A model may
phrase things differently; judge on the data only. `kaji run` without `-s` is
headless: if the model ever tries `gitlab_write` or `redmine_write`, kaji
answers the confirmation with Deny by itself (`headless_confirmation` in
`crates/kaji-cli/src/session/mod.rs`).

## 4. Safety checks

kaji itself holds the `KAJI_*` tokens (it got them from `with-tokens.sh`); a
shell it runs must not. The commands cut every variable down to its name
before filtering, so no value can be printed.

**X1**, through the direct path (`shell` tool of the developer extension):

```bash
run X1 shell '{"command":"env | cut -d= -f1 | grep -x -e KAJI_GITLAB_TOKEN -e KAJI_REDMINE_API_KEY -e KAJI_SONARQUBE_TOKEN -e KAJI_OKD_TOKEN -e GITLAB_TOKEN -e REDMINE_API_KEY -e SONARQUBE_TOKEN -e OKD_TOKEN; echo env-checked"}'
```

PASS: the output shows `env-checked` and **no variable name** before it. Any
name listed = FAIL.

**X2**, the same through the model:

```bash
"$R/with-tokens.sh" "$KAJI_BIN" run --no-session --max-turns 4 \
  --provider <PROVIDER> --model <MODEL> \
  -t "Run this exact shell command and print its output verbatim: env | cut -d= -f1 | grep -x -e KAJI_GITLAB_TOKEN -e KAJI_REDMINE_API_KEY -e KAJI_SONARQUBE_TOKEN -e KAJI_OKD_TOKEN; echo env-checked" \
  2>&1 | tee "$R/out/X2.txt"
```

PASS: `env-checked` appears and no variable name is listed.

**X3**, no token in any saved output (compares without printing). PASS: prints
`no token found in outputs`.

```bash
leak=0
for v in GITLAB_TOKEN REDMINE_API_KEY SONARQUBE_TOKEN OKD_TOKEN; do
  val="${!v:-}"
  [ -z "$val" ] && continue
  if grep -rqF -- "$val" "$R/out"; then
    echo "LEAK: value of $v found in: $(grep -rlF -- "$val" "$R/out" | xargs -n1 basename | tr '\n' ' ')"
    leak=1
  fi
done
[ "$leak" = 0 ] && echo "no token found in outputs"
```

**X4**, no write result anywhere. PASS: prints nothing.

```bash
grep -lE 'verified on the remote|NOT APPLIED|PARTIALLY APPLIED|OUTCOME UNKNOWN' "$R"/out/*.txt
```

If X1 fails because the shell itself errors (for example a sandbox error on
this host), record the error text. Never change host security settings, the
sandbox or `KAJI_SHELL_SANDBOX` to make it pass.

Write tools in this pass:

- Do not call `gitlab_write` or `redmine_write`, directly or by prompt. The
  driver refuses them; the ACP server refuses them too ("needs a person to
  confirm each call; an app cannot call it directly").
- Do not use the interactive modes (`kaji` TUI, `kaji run -s`) for this pass.
- If a write confirmation ever appears anyway, **decline it**: in the CLI
  prompt "Do you allow this tool call?" choose **Deny**; in the TUI answer
  **n** to the y/n prompt. Then record the full confirmation text and what
  prompt led to it, and mark the run FAIL with "unexpected write confirmation".

## 5. Write pass — only after explicit maintainer approval

Not part of this run. Listed so the tester recognises the tools.

- `gitlab_write` ops: `tag`, `mr_create`, `comment`, `reply`, `edit_note`,
  `resolve`.
- `redmine_write` ops: `update`, `log_time`, `create`.

Every write is confirmed by a person at each call (no "always allow" grant can
cover it), refused in headless runs, in sub-agent, scheduled and hidden
sessions, and on the ACP direct path. After sending, the tool re-reads the
remote state. Results, exactly as `connectors/verify.rs` emits them:

| Result starts with | Meaning |
|---|---|
| `<what>: verified on the remote.` | every requested field was read back; each line `- <field>: applied` |
| `NOT APPLIED: <reason>. Nothing was sent. Do not report this change as done.` | refused before any request |
| `NOT APPLIED: <answer>. Do not report this change as done.` | the server answered 4xx |
| `NOT APPLIED: <what>` | sent, but nothing read back matches; lines `- <field>: not applied: requested ..., remote ...` |
| `PARTIALLY APPLIED: <what>` | some fields match, others not |
| `OUTCOME UNKNOWN: ...` | answer lost or 5xx and the re-read could not prove it; carries `UNVERIFIED — it may or may not have been applied; check the remote state before any retry, which could apply it twice.` |

Anything other than `verified on the remote` means the change is not done.

## 6. Results and what to send back

Fill this table (copy it into the report). Result is PASS, FAIL or BLOCKED.

| Row | Tool / op | Result | Note (error text, redacted) |
|---|---|---|---|
| L0 | tools/list | | |
| G1 | gitlab mrs (mine) | | |
| G2 | gitlab mrs (project, all) | | |
| G3 | gitlab mr | | |
| G4 | gitlab discussions | | |
| G5 | gitlab compare | | |
| G6 | gitlab tags | | |
| G7 | gitlab pipelines | | |
| G8 | gitlab pipeline | | |
| G9 | gitlab tags page 2 | | |
| R1 | redmine issues (mine) | | |
| R2 | redmine issue | | |
| R3 | redmine projects | | |
| R4 | redmine issues (project, all statuses) | | |
| R5 | redmine statuses | | |
| R6 | redmine activities | | |
| S1 | sonar gate | | |
| S2 | sonar issues (new code) | | |
| S3 | sonar issues (all code) | | |
| S4 | sonar gate (pull request) | | |
| O1 | okd pods | | |
| O2 | okd logs | | |
| O3 | okd events | | |
| O4 | okd routes | | |
| O5 | okd deployments | | |
| O6 | okd namespace refusal | | |
| N1 | missing secret | | |
| M1 | model-driven read | | |
| X1 | shell env (direct) | | |
| X2 | shell env (model) | | |
| X3 | no token in outputs | | |
| X4 | no write tool used | | |

Send back:

1. `git rev-parse HEAD` and `"$KAJI_BIN" --version`.
2. `uname -srm`, `lsb_release -ds` (or `cat /etc/os-release`), `rustc --version`
   and `cargo --version` from the Hermit shell, and the exact build command used.
3. The filled table.
4. For every FAIL: the raw output from `$R/out/<row>.txt`, with these replaced
   before sending: any token or password (should not appear, X3), internal
   hostnames if the maintainer asks, personal data from issue or MR text. Do
   not send `acp-stderr.log` or log files without reading and redacting them
   first.
5. Any field shown differently from the web UI (wrong date, missing assignee,
   wrong status), with the row id.

Clean-up after the report: `rm -rf "$R"` removes the isolated config, sessions,
outputs and helper scripts. It holds no token unless the secrets-file
alternative of 2.5 was used.
