//! `okd`: read-only diagnosis of an OKD/OpenShift cluster through the
//! Kubernetes REST API.
//!
//! No write can leave this module, by construction:
//! - every request goes through [`ReadOnlyCluster`], whose only methods send
//!   `GET` (the shared HTTP layer has no other verb either);
//! - every path comes from one of the fixed [`Resource`] templates, whose
//!   variable parts are DNS-1123 names, so `exec`, `attach`, `portforward`,
//!   `proxy`, `eviction` or `secrets` cannot be reached.

use super::args::{self, lenient_u64, required};
use super::http::{self, Auth, ConnectorHttp, Reply};
use super::output::{self, items, one_line, render_list, scalar, text};
use anyhow::{bail, Result};
use rmcp::model::JsonObject;
use serde::Deserialize;
use serde_json::{json, Value};

pub const TOOL: &str = "okd";

const ORIGIN: &str = "an OKD cluster";
const LIST_LIMIT: u32 = 50;
const EVENTS_FETCHED: u32 = 500;
const EVENTS_SHOWN: usize = 30;
const DEFAULT_TAIL_LINES: u64 = 200;
const MAX_TAIL_LINES: u64 = 2_000;
const LOG_LIMIT_BYTES: u64 = 262_144;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Pods,
    Logs,
    Events,
    Routes,
    Deployments,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::Pods => "pods",
            Op::Logs => "logs",
            Op::Events => "events",
            Op::Routes => "routes",
            Op::Deployments => "deployments",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Params {
    pub op: Op,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub selector: Option<String>,
    #[serde(default)]
    pub container: Option<String>,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub tail: Option<u64>,
    #[serde(default)]
    pub previous: Option<bool>,
}

pub fn description() -> String {
    format!(
        "Read an OKD/OpenShift cluster (read-only, GET only). op and its arguments (* = \
         required): pods(namespace*, selector) phase, readiness, restarts, last termination · \
         logs(namespace*, name* = pod, container, tail default {DEFAULT_TAIL_LINES} max \
         {MAX_TAIL_LINES}, previous) · events(namespace*, name = involved object) last \
         {EVENTS_SHOWN} · routes(namespace*) · deployments(namespace*, name)."
    )
}

pub fn schema() -> JsonObject {
    let schema = json!({
        "type": "object",
        "properties": {
            "op": {"type": "string", "enum": ["pods", "logs", "events", "routes", "deployments"]},
            "namespace": {"type": "string"},
            "name": {"type": "string", "description": "logs: pod; events: involved object; deployments: one deployment"},
            "selector": {"type": "string", "description": "pods: label selector, e.g. app=front"},
            "container": {"type": "string", "description": "logs: container of the pod"},
            "tail": {"type": "integer", "description": "logs: last lines"},
            "previous": {"type": "boolean", "description": "logs: the previous (crashed) container"}
        },
        "required": ["op", "namespace"]
    });
    match schema {
        Value::Object(object) => object,
        _ => unreachable!("the okd schema is a JSON object"),
    }
}

pub fn auth(token: String) -> Auth {
    Auth::Bearer(token)
}

/// The only paths this connector can request.
enum Resource<'a> {
    Pods { namespace: &'a str },
    PodLog { namespace: &'a str, pod: &'a str },
    Events { namespace: &'a str },
    Routes { namespace: &'a str },
    Deployments { namespace: &'a str },
    Deployment { namespace: &'a str, name: &'a str },
    DeploymentConfigs { namespace: &'a str },
}

impl Resource<'_> {
    fn segments(&self) -> Vec<&str> {
        match *self {
            Resource::Pods { namespace } => vec!["api", "v1", "namespaces", namespace, "pods"],
            Resource::PodLog { namespace, pod } => {
                vec!["api", "v1", "namespaces", namespace, "pods", pod, "log"]
            }
            Resource::Events { namespace } => vec!["api", "v1", "namespaces", namespace, "events"],
            Resource::Routes { namespace } => vec![
                "apis",
                "route.openshift.io",
                "v1",
                "namespaces",
                namespace,
                "routes",
            ],
            Resource::Deployments { namespace } => {
                vec!["apis", "apps", "v1", "namespaces", namespace, "deployments"]
            }
            Resource::Deployment { namespace, name } => vec![
                "apis",
                "apps",
                "v1",
                "namespaces",
                namespace,
                "deployments",
                name,
            ],
            Resource::DeploymentConfigs { namespace } => vec![
                "apis",
                "apps.openshift.io",
                "v1",
                "namespaces",
                namespace,
                "deploymentconfigs",
            ],
        }
    }
}

/// The cluster as this connector sees it: `GET` on a [`Resource`], nothing else.
struct ReadOnlyCluster<'a> {
    http: &'a ConnectorHttp,
    auth: &'a Auth,
}

impl ReadOnlyCluster<'_> {
    async fn get(&self, resource: Resource<'_>, query: &[(&str, String)]) -> Result<Reply> {
        let url = self.http.url(&resource.segments(), query)?;
        self.http.get(url, self.auth).await
    }

    async fn get_any(&self, resource: Resource<'_>, query: &[(&str, String)]) -> Result<Reply> {
        let url = self.http.url(&resource.segments(), query)?;
        self.http.get_any(url, self.auth).await
    }

    fn label(&self) -> &'static str {
        self.http.label()
    }
}

pub async fn call(
    http: &ConnectorHttp,
    auth: &Auth,
    allowed_namespaces: &[String],
    arguments: Option<JsonObject>,
) -> Result<String> {
    let params: Params = args::parse(TOOL, arguments)?;
    let op = params.op.name();
    let namespace = http::dns_label(
        "namespace",
        required(&params.namespace, TOOL, op, "namespace")?,
    )?;
    if !allowed_namespaces.is_empty()
        && !allowed_namespaces
            .iter()
            .any(|allowed| *allowed == namespace)
    {
        bail!(
            "okd: namespace {namespace:?} is not in connectors.okd.namespaces ({})",
            allowed_namespaces.join(", ")
        );
    }
    let name = match &params.name {
        Some(name) => Some(http::dns_subdomain("name", name)?),
        None => None,
    };
    let cluster = ReadOnlyCluster { http, auth };
    let body = match params.op {
        Op::Pods => pods(&cluster, &namespace, params.selector.as_deref()).await?,
        Op::Logs => {
            let pod = required(&name, TOOL, op, "name")?;
            logs(&cluster, &namespace, pod, &params).await?
        }
        Op::Events => events(&cluster, &namespace, name.as_deref()).await?,
        Op::Routes => routes(&cluster, &namespace).await?,
        Op::Deployments => deployments(&cluster, &namespace, name.as_deref()).await?,
    };
    let source = format!("OKD {} — {op} in {namespace}", http.host());
    Ok(super::untrusted_frame(ORIGIN, &source, &body))
}

fn more_than_limit(list: &Value) -> Option<String> {
    let token = text(list, "/metadata/continue");
    (!token.is_empty())
        .then(|| format!("… more than {LIST_LIMIT} objects: narrow the request (selector or name)"))
}

fn now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

fn age(timestamp: &str, now: i64) -> String {
    let Ok(created) = chrono::DateTime::parse_from_rfc3339(timestamp) else {
        return "?".to_owned();
    };
    let seconds = (now - created.timestamp()).max(0);
    if seconds >= 86_400 {
        format!("{}d{}h", seconds / 86_400, (seconds % 86_400) / 3_600)
    } else if seconds >= 3_600 {
        format!("{}h{}m", seconds / 3_600, (seconds % 3_600) / 60)
    } else {
        format!("{}m", seconds / 60)
    }
}

async fn pods(
    cluster: &ReadOnlyCluster<'_>,
    namespace: &str,
    selector: Option<&str>,
) -> Result<String> {
    let mut query = vec![("limit", LIST_LIMIT.to_string())];
    if let Some(selector) = selector {
        query.push(("labelSelector", http::query_text("selector", selector)?));
    }
    let list = cluster
        .get(Resource::Pods { namespace }, &query)
        .await?
        .json(cluster.label())?;
    let now = now_seconds();
    let lines: Vec<String> = items(&list, "/items")
        .iter()
        .map(|pod| {
            let statuses = items(pod, "/status/containerStatuses");
            let ready = statuses
                .iter()
                .filter(|status| status.get("ready").and_then(Value::as_bool) == Some(true))
                .count();
            let restarts: u64 = statuses
                .iter()
                .filter_map(|status| status.get("restartCount").and_then(Value::as_u64))
                .sum();
            let mut notes = Vec::new();
            for status in statuses {
                let waiting = text(status, "/state/waiting/reason");
                if !waiting.is_empty() {
                    notes.push(format!("waiting:{waiting}"));
                }
                let terminated = text(status, "/lastState/terminated/reason");
                if !terminated.is_empty() {
                    notes.push(format!("last:{terminated}"));
                }
            }
            format!(
                "{} {} ready {ready}/{} restarts {restarts}{} node {} age {}",
                text(pod, "/metadata/name"),
                text(pod, "/status/phase"),
                statuses.len(),
                if notes.is_empty() {
                    String::new()
                } else {
                    format!(" {}", notes.join(" "))
                },
                text(pod, "/spec/nodeName"),
                age(text(pod, "/metadata/creationTimestamp"), now),
            )
        })
        .collect();
    Ok(render_list(
        &format!("Pods in {namespace} (name phase ready restarts node age):"),
        &lines,
        more_than_limit(&list),
    ))
}

async fn logs(
    cluster: &ReadOnlyCluster<'_>,
    namespace: &str,
    pod: &str,
    params: &Params,
) -> Result<String> {
    let tail = params
        .tail
        .unwrap_or(DEFAULT_TAIL_LINES)
        .clamp(1, MAX_TAIL_LINES);
    let mut query = vec![
        ("tailLines", tail.to_string()),
        ("limitBytes", LOG_LIMIT_BYTES.to_string()),
    ];
    if let Some(container) = &params.container {
        query.push(("container", http::dns_label("container", container)?));
    }
    if params.previous == Some(true) {
        query.push(("previous", "true".to_owned()));
    }
    let reply = cluster
        .get(Resource::PodLog { namespace, pod }, &query)
        .await?;
    let log = output::strip_ansi(&reply.text());
    let header = format!("Last {tail} lines of {pod} in {namespace}:\n");
    Ok(header + &output::cap_tail(log.trim_end()))
}

fn event_time(event: &Value) -> &str {
    [
        "/lastTimestamp",
        "/eventTime",
        "/metadata/creationTimestamp",
    ]
    .iter()
    .map(|pointer| text(event, pointer))
    .find(|value| !value.is_empty())
    .unwrap_or("")
}

async fn events(
    cluster: &ReadOnlyCluster<'_>,
    namespace: &str,
    name: Option<&str>,
) -> Result<String> {
    let mut query = vec![("limit", EVENTS_FETCHED.to_string())];
    if let Some(name) = name {
        query.push(("fieldSelector", format!("involvedObject.name={name}")));
    }
    let list = cluster
        .get(Resource::Events { namespace }, &query)
        .await?
        .json(cluster.label())?;
    let mut events: Vec<&Value> = items(&list, "/items").iter().collect();
    events.sort_by(|left, right| event_time(left).cmp(event_time(right)));
    let skipped = events.len().saturating_sub(EVENTS_SHOWN);
    let lines: Vec<String> = events
        .iter()
        .skip(skipped)
        .map(|event| {
            format!(
                "{} {} {} {}/{} (x{}): {}",
                event_time(event),
                text(event, "/type"),
                text(event, "/reason"),
                text(event, "/involvedObject/kind"),
                text(event, "/involvedObject/name"),
                match scalar(event, "/count").as_str() {
                    "" => "1".to_owned(),
                    count => count.to_owned(),
                },
                one_line(text(event, "/message"), 400),
            )
        })
        .collect();
    let subject = name.map_or_else(|| "all objects".to_owned(), str::to_owned);
    let header = if skipped > 0 {
        format!(
            "Last {EVENTS_SHOWN} of {} events for {subject} in {namespace} (oldest first):",
            events.len()
        )
    } else {
        format!("Events for {subject} in {namespace} (oldest first):")
    };
    Ok(render_list(&header, &lines, more_than_limit(&list)))
}

async fn routes(cluster: &ReadOnlyCluster<'_>, namespace: &str) -> Result<String> {
    let query = [("limit", LIST_LIMIT.to_string())];
    let list = cluster
        .get(Resource::Routes { namespace }, &query)
        .await?
        .json(cluster.label())?;
    let lines: Vec<String> = items(&list, "/items")
        .iter()
        .map(|route| {
            let admitted = items(route, "/status/ingress")
                .iter()
                .flat_map(|ingress| items(ingress, "/conditions"))
                .find(|condition| text(condition, "/type") == "Admitted")
                .map(|condition| text(condition, "/status"))
                .unwrap_or("unknown");
            let termination = match text(route, "/spec/tls/termination") {
                "" => "none",
                termination => termination,
            };
            format!(
                "{} {}{} tls:{termination} → service {} admitted:{admitted}",
                text(route, "/metadata/name"),
                text(route, "/spec/host"),
                text(route, "/spec/path"),
                text(route, "/spec/to/name"),
            )
        })
        .collect();
    Ok(render_list(
        &format!("Routes in {namespace} (name host+path tls service admitted):"),
        &lines,
        more_than_limit(&list),
    ))
}

fn workload_line(kind: &str, workload: &Value) -> String {
    let images: Vec<&str> = items(workload, "/spec/template/spec/containers")
        .iter()
        .map(|container| text(container, "/image"))
        .collect();
    let conditions: Vec<String> = items(workload, "/status/conditions")
        .iter()
        .map(|condition| {
            let reason = text(condition, "/reason");
            if reason.is_empty() {
                format!(
                    "{}={}",
                    text(condition, "/type"),
                    text(condition, "/status")
                )
            } else {
                format!(
                    "{}={} ({reason})",
                    text(condition, "/type"),
                    text(condition, "/status")
                )
            }
        })
        .collect();
    let zero = |pointer: &str| match scalar(workload, pointer).as_str() {
        "" => "0".to_owned(),
        value => value.to_owned(),
    };
    format!(
        "{kind}/{} replicas want {} updated {} ready {} available {} · image {} · {}",
        text(workload, "/metadata/name"),
        zero("/spec/replicas"),
        zero("/status/updatedReplicas"),
        zero("/status/readyReplicas"),
        zero("/status/availableReplicas"),
        images.join(", "),
        conditions.join(" "),
    )
}

async fn deployments(
    cluster: &ReadOnlyCluster<'_>,
    namespace: &str,
    name: Option<&str>,
) -> Result<String> {
    if let Some(name) = name {
        let deployment = cluster
            .get(Resource::Deployment { namespace, name }, &[])
            .await?
            .json(cluster.label())?;
        return Ok(workload_line("deployment", &deployment));
    }

    let query = [("limit", LIST_LIMIT.to_string())];
    let list = cluster
        .get(Resource::Deployments { namespace }, &query)
        .await?
        .json(cluster.label())?;
    let mut lines: Vec<String> = items(&list, "/items")
        .iter()
        .map(|deployment| workload_line("deployment", deployment))
        .collect();

    // DeploymentConfig is deprecated: a cluster without the API answers 404,
    // which is not an error for this listing.
    let reply = cluster
        .get_any(Resource::DeploymentConfigs { namespace }, &query)
        .await?;
    match reply.status {
        200..=299 => {
            let configs = reply.json(cluster.label())?;
            lines.extend(
                items(&configs, "/items")
                    .iter()
                    .map(|config| workload_line("deploymentconfig", config)),
            );
        }
        404 => {}
        status => lines.push(format!("deploymentconfigs: not readable ({status})")),
    }

    Ok(render_list(
        &format!("Deployments in {namespace}:"),
        &lines,
        more_than_limit(&list),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_schema_property_is_a_field() {
        let example = json!({
            "op": "logs", "namespace": "eos-dev", "name": "front-7d9f", "selector": "app=front",
            "container": "front", "tail": 50, "previous": true
        });
        let properties = schema()["properties"].as_object().unwrap().len();
        assert_eq!(properties, example.as_object().unwrap().len());
        let params: Params = serde_json::from_value(example).unwrap();
        assert_eq!(params.tail, Some(50));
    }

    #[test]
    fn every_op_deserialises() {
        for op in ["pods", "logs", "events", "routes", "deployments"] {
            let params: Params =
                serde_json::from_value(json!({"op": op, "namespace": "eos-dev"})).unwrap();
            assert_eq!(params.op.name(), op);
        }
    }

    #[test]
    fn every_template_stays_under_its_namespace() {
        let resources = [
            Resource::Pods { namespace: "ns" },
            Resource::PodLog {
                namespace: "ns",
                pod: "p",
            },
            Resource::Events { namespace: "ns" },
            Resource::Routes { namespace: "ns" },
            Resource::Deployments { namespace: "ns" },
            Resource::Deployment {
                namespace: "ns",
                name: "d",
            },
            Resource::DeploymentConfigs { namespace: "ns" },
        ];
        for resource in resources {
            let segments = resource.segments();
            assert!(segments.contains(&"namespaces"));
            assert!(!segments.iter().any(|segment| matches!(
                *segment,
                "exec" | "attach" | "portforward" | "proxy" | "eviction" | "secrets"
            )));
        }
    }

    #[test]
    fn ages_are_compact() {
        let created = chrono::DateTime::parse_from_rfc3339("2026-12-10T00:00:00Z")
            .unwrap()
            .timestamp();
        assert_eq!(age("2026-12-10T00:00:00Z", created + 90_000), "1d1h");
        assert_eq!(age("2026-12-10T00:00:00Z", created + 600), "10m");
        assert_eq!(age("garbage", created), "?");
    }
}
