# kaji team telemetry kit

Collects the metrics kaji exports over OTLP and shows them per team and
project in Grafana. Metrics carry numbers and low-cardinality labels only;
see `docs/telemetry.md` for the full instrument table and the privacy rules.

| Path | What it is |
|---|---|
| `collector/otel-collector.yaml` | OpenTelemetry Collector (contrib 0.167.0): OTLP/HTTP on 4318 in, Prometheus on 8889 out, label allowlist enforced a second time, traces pipeline optional (commented) |
| `openshift/` + `kustomization.yaml` | Deployment, Service, Route and ServiceMonitor for OpenShift/OKD; runs under the default `restricted-v2` SCC |
| `grafana/dashboards/kaji-team.json` | Team dashboard: cost per day, tokens per model, cache hit share, tool error rate, p50/p95 latency and time to first chunk, sessions, permission decisions, retries, compactions |
| `docker-compose.yaml`, `prometheus/`, `grafana/provisioning/` | Local trial: collector, Prometheus and Grafana on localhost |

kaji must be built with the `otel` cargo feature. Nothing is exported unless
an endpoint is set.

## Developer machine

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=https://kaji-otel.apps.example.internal   # local trial: http://localhost:4318
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
export KAJI_TELEMETRY_TEAM=platform-team    # or `KAJI_TELEMETRY_TEAM: platform-team` in config.yaml or the team file
```

- The endpoint can also be saved with `kaji configure`, row **Telemetry**.
- An administrator can set `otel_exporter_otlp_endpoint` and
  `KAJI_TELEMETRY_TEAM` for every developer in the team file
  ([docs/team-setup.md](../../docs/team-setup.md)); a locked value wins over
  these variables. `kaji configure --check` prints the endpoint and team kaji
  will actually use.
- Leave `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT` unset: content
  capture only affects traces and logs, and this kit discards both.
- `OTEL_SDK_DISABLED=true` turns every export off.

## Local trial (Docker or Podman)

```bash
docker compose -f deploy/telemetry/docker-compose.yaml up -d
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318 OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
kaji run -t "list the files in this directory"
```

Open http://localhost:3000, dashboard **kaji team** (Prometheus scrapes every
30 s; the first points appear within a minute). Stop with
`docker compose -f deploy/telemetry/docker-compose.yaml down`.

## OpenShift / OKD

1. Replace the placeholders: the namespace `kaji-telemetry` in
   `kustomization.yaml` and the host `kaji-otel.apps.example.internal` in
   `openshift/route.yaml`.
2. A cluster administrator enables user-workload monitoring once
   (`enableUserWorkload: true` in the `cluster-monitoring-config` ConfigMap
   of `openshift-monitoring`).
3. Deploy:

   ```bash
   oc new-project kaji-telemetry
   oc apply -k deploy/telemetry/
   oc -n kaji-telemetry rollout status deployment/kaji-otel-collector
   ```

4. In Grafana, add the cluster's Thanos Querier as a Prometheus data source
   and import `grafana/dashboards/kaji-team.json`; pick that data source in
   the dashboard's **Data source** variable.

The pod runs as an arbitrary non-root UID chosen by OpenShift, without
capabilities, privilege escalation, host paths or host network, with a
read-only root filesystem.

## Reading the numbers

- Series are summed across all kaji processes: the collector converts each
  process's cumulative counters to deltas and adds them up again, so a short
  `kaji run` counts as much as a long session. Restarting the collector
  restarts the running totals; `increase()` and `rate()` absorb it.
- **Active sessions** is sessions opened minus sessions closed. A process
  killed with `SIGKILL` never reports its close, and the gap stays until the
  collector restarts.
- **Models without a price** lists models kaji could not price; their cost is
  missing from the cost panel rather than reported as zero.
- `kaji.project.hash` and `user.hash` are hashes, not names: the dashboard
  never shows who or which directory, only which hash.

## Checked without a cluster

`cargo test -p kaji --test telemetry_deploy_kit_test` parses every file,
checks that each metric and label the dashboard queries is one kaji emits,
that the collector keeps exactly kaji's label allowlist, and that the
Deployment asks for no elevated privilege. It does not start a collector.
