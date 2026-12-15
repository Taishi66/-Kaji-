//! The deployment kit under `deploy/telemetry/` stays in step with the code:
//! every file parses, every metric and label the Grafana dashboard queries is
//! one kaji really emits (under the name the collector's Prometheus exporter
//! gives it), the collector keeps exactly kaji's label allowlist, and the
//! OpenShift manifests ask for no elevated privilege.

kaji_test_support::isolated_home!();

use kaji::telemetry_metrics::{InstrumentKind, INSTRUMENTS, LABEL_ALLOWLIST};
use serde_yaml::Value as Yaml;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn kit() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/telemetry")
}

fn read(relative: &str) -> String {
    std::fs::read_to_string(kit().join(relative))
        .unwrap_or_else(|error| panic!("{relative}: {error}"))
}

fn yaml(relative: &str) -> Yaml {
    serde_yaml::from_str(&read(relative)).unwrap_or_else(|error| panic!("{relative}: {error}"))
}

/// The Prometheus name of an OTLP metric under the collector's default
/// translation: dots become underscores, the unit `s` adds `_seconds`, a
/// `{annotation}` unit adds nothing, a counter ends in `_total`, a histogram
/// is queried through `_bucket`, `_count` and `_sum`.
fn prometheus_names() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for instrument in INSTRUMENTS {
        let mut base = instrument.name.replace('.', "_");
        match instrument.unit {
            "s" => base.push_str("_seconds"),
            unit => assert!(
                unit.starts_with('{') && unit.ends_with('}'),
                "{}: no translation rule for unit {unit}",
                instrument.name
            ),
        }
        match instrument.kind {
            InstrumentKind::Counter => {
                names.insert(format!("{base}_total"));
            }
            InstrumentKind::Histogram => {
                for suffix in ["_bucket", "_count", "_sum"] {
                    names.insert(format!("{base}{suffix}"));
                }
            }
        }
    }
    names
}

fn dashboard_expressions() -> Vec<String> {
    let dashboard: serde_json::Value =
        serde_json::from_str(&read("grafana/dashboards/kaji-team.json")).unwrap();
    let mut expressions = Vec::new();
    for panel in dashboard["panels"].as_array().unwrap() {
        for target in panel["targets"].as_array().unwrap() {
            expressions.push(target["expr"].as_str().unwrap().to_string());
        }
    }
    for variable in dashboard["templating"]["list"].as_array().unwrap() {
        if let Some(definition) = variable["definition"].as_str() {
            expressions.push(definition.to_string());
        }
    }
    expressions
}

#[test]
fn every_dashboard_query_reads_a_metric_kaji_emits() {
    let emitted = prometheus_names();
    let metric =
        regex::Regex::new(r"([a-zA-Z_:][a-zA-Z0-9_:]*)\{|label_values\(([a-zA-Z_:][a-zA-Z0-9_:]*)")
            .unwrap();
    let expressions = dashboard_expressions();
    assert!(expressions.len() > 10, "{expressions:?}");
    let mut queried = BTreeSet::new();
    for expression in &expressions {
        let names: Vec<_> = metric
            .captures_iter(expression)
            .filter_map(|capture| capture.get(1).or_else(|| capture.get(2)))
            .map(|name| name.as_str().to_string())
            .collect();
        assert!(!names.is_empty(), "no metric selector in {expression}");
        for name in names {
            assert!(
                emitted.contains(&name),
                "the dashboard queries {name}, which kaji does not emit: {expression}"
            );
            queried.insert(name);
        }
    }
    for wanted in [
        "kaji_cost_usd_total",
        "gen_ai_client_inference_usage_input_tokens_total",
        "gen_ai_client_inference_usage_cache_read_input_tokens_total",
        "gen_ai_execute_tool_duration_seconds_count",
        "gen_ai_client_inference_duration_seconds_bucket",
        "gen_ai_client_inference_time_to_first_chunk_seconds_bucket",
        "kaji_sessions_opened_total",
        "kaji_permission_decisions_total",
    ] {
        assert!(
            queried.contains(wanted),
            "the dashboard never shows {wanted}"
        );
    }
}

#[test]
fn every_dashboard_label_is_on_the_allowlist() {
    let allowed: BTreeSet<String> = LABEL_ALLOWLIST
        .iter()
        .map(|key| key.replace('.', "_"))
        .chain(["le".to_string()])
        .collect();
    let matcher = regex::Regex::new(r#"([a-zA-Z_][a-zA-Z0-9_]*)\s*(=~|!=|!~|=)\s*""#).unwrap();
    let grouping = regex::Regex::new(r"by \(([^)]*)\)").unwrap();
    let legend = regex::Regex::new(r"\{\{([a-zA-Z0-9_]+)\}\}").unwrap();
    let dashboard = read("grafana/dashboards/kaji-team.json");
    let mut labels = BTreeSet::new();
    for expression in dashboard_expressions() {
        for capture in matcher.captures_iter(&expression) {
            labels.insert(capture[1].to_string());
        }
        for capture in grouping.captures_iter(&expression) {
            labels.extend(capture[1].split(',').map(|label| label.trim().to_string()));
        }
    }
    for capture in legend.captures_iter(&dashboard) {
        labels.insert(capture[1].to_string());
    }
    assert!(labels.contains("kaji_team") && labels.contains("kaji_project_hash"));
    for label in labels {
        assert!(allowed.contains(&label), "label {label} is not exported");
    }
}

#[test]
fn the_collector_keeps_exactly_the_label_allowlist() {
    let config = yaml("collector/otel-collector.yaml");
    let statements = &config["processors"]["transform/allowlist"]["metric_statements"];
    let datapoint = statements
        .as_sequence()
        .unwrap()
        .iter()
        .find(|group| group["context"].as_str() == Some("datapoint"))
        .expect("a datapoint statement group");
    let statement = datapoint["statements"][0].as_str().unwrap();
    let kept: BTreeSet<&str> = regex::Regex::new(r#""([^"]+)""#)
        .unwrap()
        .captures_iter(statement)
        .map(|capture| capture.get(1).unwrap().as_str())
        .collect();
    let allowlist: BTreeSet<&str> = LABEL_ALLOWLIST.iter().copied().collect();
    assert_eq!(kept, allowlist);
    assert_eq!(
        config["exporters"]["prometheus"]["translation_strategy"].as_str(),
        Some("UnderscoreEscapingWithSuffixes"),
        "the dashboard relies on unit and _total suffixes"
    );

    let pipeline = &config["service"]["pipelines"]["metrics"];
    let processors: Vec<&str> = pipeline["processors"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|processor| processor.as_str().unwrap())
        .collect();
    assert_eq!(
        processors,
        [
            "memory_limiter",
            "cumulativetodelta",
            "transform/allowlist",
            "deltatocumulative",
            "batch"
        ]
    );
    for processor in &processors {
        assert!(
            config["processors"].get(*processor).is_some(),
            "{processor} is not configured"
        );
    }
}

#[test]
fn every_kit_file_parses_and_names_no_real_host() {
    let host = regex::Regex::new(r"(?:https?://|host:\s*)([a-zA-Z0-9.-]+)").unwrap();
    for relative in [
        "kustomization.yaml",
        "collector/otel-collector.yaml",
        "openshift/deployment.yaml",
        "openshift/service.yaml",
        "openshift/route.yaml",
        "openshift/servicemonitor.yaml",
        "docker-compose.yaml",
        "prometheus/prometheus.yml",
        "grafana/provisioning/datasources/prometheus.yaml",
        "grafana/provisioning/dashboards/kaji.yaml",
    ] {
        yaml(relative);
        for capture in host.captures_iter(&read(relative)) {
            let name = &capture[1];
            assert!(
                name.ends_with(".example.internal") || !name.contains('.'),
                "{relative} names the host {name}"
            );
        }
    }
    serde_json::from_str::<serde_json::Value>(&read("grafana/dashboards/kaji-team.json")).unwrap();
}

#[test]
fn the_collector_runs_without_elevated_privileges() {
    let deployment = yaml("openshift/deployment.yaml");
    let pod = &deployment["spec"]["template"]["spec"];
    assert_eq!(pod["securityContext"]["runAsNonRoot"].as_bool(), Some(true));
    assert!(pod["hostNetwork"].is_null() && pod["hostPID"].is_null());
    for volume in pod["volumes"].as_sequence().unwrap() {
        assert!(volume["hostPath"].is_null(), "{volume:?}");
    }
    for container in pod["containers"].as_sequence().unwrap() {
        let security = &container["securityContext"];
        assert_eq!(security["allowPrivilegeEscalation"].as_bool(), Some(false));
        assert_eq!(security["readOnlyRootFilesystem"].as_bool(), Some(true));
        assert!(security["privileged"].is_null());
        assert!(
            security["runAsUser"].is_null() && pod["securityContext"]["runAsUser"].is_null(),
            "restricted-v2 assigns the UID"
        );
        assert_eq!(security["capabilities"]["drop"][0].as_str(), Some("ALL"));
    }

    let monitor = yaml("openshift/servicemonitor.yaml");
    let service = yaml("openshift/service.yaml");
    let port = monitor["spec"]["endpoints"][0]["port"].as_str().unwrap();
    assert!(service["spec"]["ports"]
        .as_sequence()
        .unwrap()
        .iter()
        .any(|service_port| service_port["name"].as_str() == Some(port)));
}
