//! A connector write through the whole agent loop, in both engines: the
//! person is asked first; a refusal sends nothing to the instance, an
//! approval sends the write once and re-reads it.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures::StreamExt;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::dummy_api::{DummyApi, ProviderFeatures};
use crate::agents::platform_extensions::connectors::{
    ConnectorsClient, ConnectorsSettings, SecretSource,
};
use crate::agents::ExtensionConfig;
use crate::agents::{Agent, AgentConfig, AgentEvent, KajiPlatform, SessionConfig};
use crate::config::permission::PermissionManager;
use crate::config::KajiMode;
use crate::conversation::message::{ActionRequiredData, Message, MessageContent};
use crate::permission::permission_confirmation::PrincipalType;
use crate::permission::{Permission, PermissionConfirmation};
use crate::providers::base::Provider;
use crate::session::{SessionManager, SessionType};
use kaji_providers::model::ModelConfig;

const WRITE: &str = "gitlab_write";
const DISCUSSION: &str = "/api/v4/projects/g%2Fp/merge_requests/4/discussions/abc1";

struct FakeSecret;

impl SecretSource for FakeSecret {
    fn secret(&self, _key: &str) -> Option<String> {
        Some("fake-connector-token".to_owned())
    }
}

fn thread(resolved: bool) -> Value {
    json!({"id": "abc1", "notes": [
        {"id": 1, "body": "question", "resolvable": true, "resolved": resolved}
    ]})
}

async fn gitlab() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(DISCUSSION))
        .respond_with(ResponseTemplate::new(200).set_body_json(thread(false)))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(DISCUSSION))
        .respond_with(ResponseTemplate::new(200).set_body_json(thread(true)))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(DISCUSSION))
        .respond_with(ResponseTemplate::new(200).set_body_json(thread(true)))
        .mount(&server)
        .await;
    server
}

async fn agent_with_connectors(
    gitlab: &MockServer,
) -> Result<(Agent, Arc<DummyApi>, String, tempfile::TempDir)> {
    crate::kaji::isolate_test_memory_dir();
    let api = Arc::new(DummyApi::start(ProviderFeatures::default()).await);
    let api_client = kaji_providers::api_client::ApiClient::new_with_tls(
        api.uri(),
        kaji_providers::api_client::AuthMethod::NoAuth,
        None,
    )?;
    let provider: Arc<dyn Provider> = Arc::new(
        kaji_providers::openai::OpenAiProviderBuilder::new(api_client)
            .name("openai")
            .build(),
    );

    let temp_dir = tempfile::tempdir()?;
    let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
    let session = session_manager
        .create_session(
            temp_dir.path().to_path_buf(),
            "connector-write".to_string(),
            SessionType::User,
            KajiMode::Auto,
        )
        .await?;
    let agent = Agent::with_config(AgentConfig::new(
        Arc::clone(&session_manager),
        Arc::new(PermissionManager::new(temp_dir.path().join("permissions"))),
        None,
        KajiMode::Auto,
        true,
        KajiPlatform::KajiCli,
    ));
    agent
        .update_provider(
            provider,
            ModelConfig::new(kaji_providers::openai::OPEN_AI_DEFAULT_MODEL)
                .with_canonical_limits("openai"),
            &session.id,
        )
        .await?;

    let settings: ConnectorsSettings =
        serde_yaml::from_str(&format!("gitlab: {{url: '{}'}}", gitlab.uri()))?;
    let connectors = ConnectorsClient::new(settings, None, Arc::new(FakeSecret))
        .expect("gitlab is configured")
        .with_session_guard(session_manager);
    agent
        .extension_manager
        .add_client(
            "connectors".into(),
            ExtensionConfig::Platform {
                name: "connectors".into(),
                description: "Connectors".into(),
                display_name: None,
                bundled: None,
                available_tools: vec![],
            },
            Arc::new(connectors),
            None,
            None,
        )
        .await;
    Ok((agent, api, session.id, temp_dir))
}

async fn next_confirmation(
    stream: &mut futures::stream::BoxStream<'_, Result<AgentEvent>>,
) -> Result<String> {
    while let Some(event) = stream.next().await {
        if let AgentEvent::Message(message) = event? {
            for content in message.content {
                if let MessageContent::ActionRequired(action) = content {
                    if let ActionRequiredData::ToolConfirmation { id, .. } = action.data {
                        return Ok(id);
                    }
                }
            }
        }
    }
    anyhow::bail!("reply ended before the write was put to the person")
}

#[tokio::test]
async fn a_connector_write_waits_for_the_person_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        for permission in [Permission::DenyOnce, Permission::AllowOnce] {
            let server = gitlab().await;
            let (agent, api, session_id, _root) = agent_with_connectors(&server).await?;
            api.on("resolve the thread").calls([(
                "w1",
                WRITE,
                json!({"op": "resolve", "project": "g/p", "iid": 4, "discussion_id": "abc1"}),
            )]);
            api.on("verified on the remote").reply("write finished");
            api.on(crate::agents::tool_execution::DECLINED_RESPONSE)
                .reply("write finished");
            api.on_system("You are the memory curator").reply("[]");

            let mut stream = agent
                .reply(
                    Message::user().with_text("resolve the thread"),
                    SessionConfig {
                        id: session_id.clone(),
                        schedule_id: None,
                        max_turns: Some(3),
                        retry_config: None,
                    },
                    Some(CancellationToken::new()),
                )
                .await?;
            let id = tokio::time::timeout(Duration::from_secs(10), next_confirmation(&mut stream))
                .await??;
            assert!(
                server
                    .received_requests()
                    .await
                    .unwrap_or_default()
                    .is_empty(),
                "engine={state_machine:?}: nothing leaves before the person answers"
            );
            agent
                .handle_confirmation(
                    id,
                    PermissionConfirmation {
                        principal_type: PrincipalType::Tool,
                        permission: permission.clone(),
                    },
                )
                .await;
            let replies = tokio::time::timeout(Duration::from_secs(10), async {
                let mut replies = Vec::new();
                while let Some(event) = stream.next().await {
                    if let AgentEvent::Message(message) = event? {
                        replies.push(message.as_concat_text());
                    }
                }
                anyhow::Ok(replies)
            })
            .await??;

            let requests = server.received_requests().await.unwrap_or_default();
            let puts = requests
                .iter()
                .filter(|request| request.method.as_str() == "PUT")
                .count();
            let reads_after_put = requests
                .iter()
                .skip_while(|request| request.method.as_str() != "PUT")
                .filter(|request| request.method.as_str() == "GET")
                .count();
            let context = format!("engine={state_machine:?}, {permission:?}, replies={replies:?}");
            if permission == Permission::AllowOnce {
                assert_eq!(puts, 1, "{context}");
                assert!(reads_after_put >= 1, "the write is re-read: {context}");
            } else {
                assert!(requests.is_empty(), "a refusal sends nothing: {context}");
            }
            assert!(replies.join("").contains("write finished"), "{context}");
        }
    }
    Ok(())
}
