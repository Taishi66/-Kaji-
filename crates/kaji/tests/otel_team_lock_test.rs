//! A team file that locks the collector endpoint, its timeout and the team
//! label decides what the exporter uses: neither the user's config file nor
//! the environment overrides them, and the locked label reaches both the
//! exported resource and every metric point, through kaji's allowlist view.
//! The process-wide config is read once, so this target holds one test.

#![cfg(feature = "otel")]

kaji_test_support::isolated_home!();

use kaji::config::Config;
use kaji::otel::otlp::meter_provider_builder;
use kaji::telemetry_metrics::{self, LABEL_ALLOWLIST, TEAM};
use kaji::telemetry_policy::{SettingSource, TelemetrySettings};
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader};

const LOCKED_ENDPOINT: &str = "http://locked-collector.example.test:4318";
const LOCKED_TEAM: &str = "locked-team";

fn keys_and_team<T>(data: &MetricData<T>) -> Vec<(Vec<String>, Option<String>)> {
    let read = |attributes: Vec<&opentelemetry::KeyValue>| {
        let keys = attributes.iter().map(|pair| pair.key.to_string()).collect();
        let team = attributes
            .iter()
            .find(|pair| pair.key.as_str() == TEAM)
            .map(|pair| pair.value.to_string());
        (keys, team)
    };
    match data {
        MetricData::Sum(sum) => sum
            .data_points()
            .map(|point| read(point.attributes().collect()))
            .collect(),
        MetricData::Gauge(gauge) => gauge
            .data_points()
            .map(|point| read(point.attributes().collect()))
            .collect(),
        MetricData::Histogram(histogram) => histogram
            .data_points()
            .map(|point| read(point.attributes().collect()))
            .collect(),
        MetricData::ExponentialHistogram(histogram) => histogram
            .data_points()
            .map(|point| read(point.attributes().collect()))
            .collect(),
    }
}

#[test]
fn a_locked_endpoint_and_team_label_win_over_user_config_and_environment() {
    let root = tempfile::tempdir().unwrap();
    let team_file = root.path().join("team.yaml");
    std::fs::write(
        &team_file,
        format!(
            "locked:\n  otel_exporter_otlp_endpoint: {LOCKED_ENDPOINT}\n  otel_exporter_otlp_timeout: 7000\n  KAJI_TELEMETRY_TEAM: {LOCKED_TEAM}\n"
        ),
    )
    .unwrap();
    let path_root = root.path().join("kaji");
    let config_dir = path_root.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.yaml"),
        "otel_exporter_otlp_endpoint: http://user-collector.example.test:4318\notel_exporter_otlp_timeout: 1000\nKAJI_TELEMETRY_TEAM: user-team\n",
    )
    .unwrap();
    let team_file = team_file.display().to_string();
    let path_root = path_root.display().to_string();
    let _env = kaji_test_support::otel::clear_otel_env(&[
        ("KAJI_TEAM_CONFIG", Box::leak(team_file.into_boxed_str())),
        ("KAJI_PATH_ROOT", Box::leak(path_root.into_boxed_str())),
        ("KAJI_TELEMETRY_TEAM", "env-team"),
        (
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "http://env-collector.example.test:4318",
        ),
        ("OTEL_EXPORTER_OTLP_TIMEOUT", "2000"),
        ("OTEL_RESOURCE_ATTRIBUTES", "deployment.environment=test"),
    ]);

    let config = Config::global();
    assert!(config.team().is_some(), "{:?}", config.team_error());
    assert_eq!(
        config
            .get_user_param::<String>("KAJI_TELEMETRY_TEAM")
            .unwrap(),
        "user-team",
        "the user's own file holds another label"
    );

    kaji::telemetry_policy::apply_config(config);
    let settings = TelemetrySettings::current(config);
    assert_eq!(
        settings
            .endpoint
            .as_ref()
            .map(|s| (s.value.as_str(), s.source)),
        Some((LOCKED_ENDPOINT, SettingSource::Locked))
    );
    assert_eq!(
        settings.team.as_ref().map(|s| (s.value.as_str(), s.source)),
        Some((LOCKED_TEAM, SettingSource::Locked))
    );
    assert_eq!(
        std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").unwrap(),
        LOCKED_ENDPOINT
    );
    assert_eq!(std::env::var("OTEL_EXPORTER_OTLP_TIMEOUT").unwrap(), "7000");
    assert_eq!(
        std::env::var("OTEL_RESOURCE_ATTRIBUTES").unwrap(),
        format!("deployment.environment=test,kaji.team={LOCKED_TEAM}")
    );
    assert_eq!(
        kaji::telemetry_policy::startup_env("OTEL_EXPORTER_OTLP_ENDPOINT").as_deref(),
        Some("http://env-collector.example.test:4318"),
        "what kaji wrote for the exporter is not mistaken for the user's environment"
    );

    let exporter = InMemoryMetricExporter::default();
    let meter_provider = meter_provider_builder()
        .with_reader(PeriodicReader::builder(exporter.clone()).build())
        .build();
    opentelemetry::global::set_meter_provider(meter_provider.clone());
    telemetry_metrics::record_background_process_started();
    telemetry_metrics::record_compaction(telemetry_metrics::AgentLoop::StateMachine, true);
    meter_provider.force_flush().unwrap();

    let exported = exporter.get_finished_metrics().unwrap();
    let resource_team = exported.iter().find_map(|metrics| {
        metrics
            .resource()
            .get(&opentelemetry::Key::from_static_str(TEAM))
            .map(|value| value.to_string())
    });
    assert_eq!(resource_team.as_deref(), Some(LOCKED_TEAM));

    let points: Vec<_> = exported
        .iter()
        .flat_map(|metrics| metrics.scope_metrics())
        .flat_map(|scope| scope.metrics())
        .flat_map(|metric| match metric.data() {
            AggregatedMetrics::F64(data) => keys_and_team(data),
            AggregatedMetrics::U64(data) => keys_and_team(data),
            AggregatedMetrics::I64(data) => keys_and_team(data),
        })
        .collect();
    assert!(points.len() >= 2, "{points:?}");
    for (keys, team) in &points {
        assert_eq!(team.as_deref(), Some(LOCKED_TEAM), "{keys:?}");
        assert!(
            keys.iter()
                .all(|key| LABEL_ALLOWLIST.contains(&key.as_str())),
            "{keys:?}"
        );
    }
    meter_provider.shutdown().unwrap();
}
