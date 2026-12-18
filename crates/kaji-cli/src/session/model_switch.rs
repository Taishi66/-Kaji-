//! Changing the provider and model of a running session. The line CLI and the
//! full-screen interface both go through [`prepare`] then [`apply`], so they
//! refuse the same things with the same words, and both land in
//! [`Agent::update_provider`], which persists the change to the session.
//!
//! [`prepare`] does everything that can fail before the session is touched:
//! a refusal leaves the session on its model.

use std::sync::Arc;
use std::time::Duration;

use kaji::agents::Agent;
use kaji::config::Config;
use kaji::providers::base::Provider;
use kaji_providers::model::ModelConfig;

/// How long a switch waits for a provider to list its models before falling
/// back on the models kaji knows for it.
pub const MODEL_LIST_TIMEOUT: Duration = Duration::from_secs(3);

const SUGGESTIONS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSource {
    /// The provider answered with its models.
    Live,
    /// The provider did not answer: the models kaji ships for it.
    Known,
    /// Neither: any id is taken as typed.
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelList {
    pub provider: String,
    pub source: ModelSource,
    pub names: Vec<String>,
}

impl ModelList {
    pub fn new(provider: &str, source: ModelSource, names: Vec<String>) -> ModelList {
        let mut unique: Vec<String> = Vec::with_capacity(names.len());
        for name in names {
            let name = name.trim();
            if !name.is_empty() && !unique.iter().any(|seen| seen == name) {
                unique.push(name.to_string());
            }
        }
        let source = if unique.is_empty() {
            ModelSource::Unavailable
        } else {
            source
        };
        ModelList {
            provider: provider.to_string(),
            source,
            names: unique,
        }
    }

    pub fn contains(&self, model: &str) -> bool {
        self.names.iter().any(|name| name == model)
    }

    /// What a list that did not come from the provider must say above itself.
    pub fn notice(&self) -> Option<String> {
        match self.source {
            ModelSource::Live => None,
            ModelSource::Known => Some(format!(
                "{} did not list its models: showing the models kaji knows",
                self.provider
            )),
            ModelSource::Unavailable => Some(format!(
                "{} did not list its models: type a model id, it is used unchecked",
                self.provider
            )),
        }
    }

    /// `Err` refuses the model; `Ok(Some(_))` accepts it with a warning. Only
    /// the provider's own list can refuse a model: the list kaji ships lags
    /// behind new releases.
    pub fn check(&self, model: &str) -> Result<Option<String>, String> {
        if self.contains(model) {
            return Ok(None);
        }
        match self.source {
            ModelSource::Live => {
                let closest = closest_names(model, &self.names, SUGGESTIONS);
                Err(if closest.is_empty() {
                    format!("{} does not offer '{model}'", self.provider)
                } else {
                    format!(
                        "{} does not offer '{model}'; try {}",
                        self.provider,
                        closest.join(", ")
                    )
                })
            }
            ModelSource::Known => Ok(Some(format!(
                "{} did not list its models and kaji does not know '{model}': used unchecked",
                self.provider
            ))),
            ModelSource::Unavailable => Ok(Some(format!(
                "{} did not list its models: '{model}' used unchecked",
                self.provider
            ))),
        }
    }
}

/// The models kaji ships for `provider_name`, its default first.
pub async fn known_models(provider_name: &str) -> Vec<String> {
    match kaji::providers::get_from_registry(provider_name).await {
        Ok(entry) => {
            let metadata = entry.metadata();
            std::iter::once(metadata.default_model.clone())
                .chain(metadata.known_models.iter().map(|model| model.name.clone()))
                .filter(|name| !name.is_empty())
                .collect()
        }
        Err(_) => Vec::new(),
    }
}

/// Asks the provider for its models, bounded by `timeout`; falls back on the
/// models kaji knows for it.
pub async fn list_models(provider: &dyn Provider, timeout: Duration) -> ModelList {
    let name = provider.get_name().to_string();
    let live = tokio::time::timeout(timeout, provider.fetch_supported_models()).await;
    if let Ok(Ok(names)) = live {
        if !names.is_empty() {
            return ModelList::new(&name, ModelSource::Live, names);
        }
    }
    ModelList::new(&name, ModelSource::Known, known_models(&name).await)
}

pub(crate) fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut diagonal = i;
        let mut left = i + 1;
        let mut next = Vec::with_capacity(row.len());
        next.push(left);
        for (cb, above) in b.iter().zip(row.iter().skip(1)) {
            let value = (diagonal + usize::from(ca != cb))
                .min(above + 1)
                .min(left + 1);
            next.push(value);
            diagonal = *above;
            left = value;
        }
        row = next;
    }
    row.last().copied().unwrap_or(0)
}

/// The `count` names closest to `wanted`, closest first; a name that contains
/// what was typed ranks before one that is merely near it.
pub fn closest_names(wanted: &str, names: &[String], count: usize) -> Vec<String> {
    let wanted_lower = wanted.to_lowercase();
    let wanted_chars: Vec<char> = wanted_lower.chars().collect();
    let mut ranked: Vec<(bool, usize, usize, &String)> = names
        .iter()
        .enumerate()
        .map(|(order, name)| {
            let lower = name.to_lowercase();
            let chars: Vec<char> = lower.chars().collect();
            (
                !lower.contains(&wanted_lower),
                edit_distance(&wanted_chars, &chars),
                order,
                name,
            )
        })
        .collect();
    ranked.sort();
    ranked
        .into_iter()
        .take(count)
        .map(|(_, _, _, name)| name.clone())
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SwitchRequest {
    /// `None` keeps the session's provider.
    pub provider: Option<String>,
    /// `None` keeps the current model when the target provider knows it,
    /// otherwise takes the provider's default.
    pub model: Option<String>,
}

pub struct PreparedSwitch {
    provider: Arc<dyn Provider>,
    model_config: ModelConfig,
    pub from_provider: String,
    pub from_model: String,
    pub to_provider: String,
    pub to_model: String,
    pub context_limit: usize,
    /// Warnings to show; none of them stopped the switch.
    pub notes: Vec<String>,
}

impl PreparedSwitch {
    pub fn target(&self) -> String {
        format!("{}/{}", self.to_provider, self.to_model)
    }
}

pub enum Prepared {
    /// Nothing to change; carries what to tell the user.
    Unchanged(String),
    Switch(Box<PreparedSwitch>),
}

/// Why a provider cannot be used, and what to do about it, on one line.
pub fn provider_not_ready(provider: &str, error: &anyhow::Error) -> String {
    format!(
        "{provider} is not ready ({}): run `kaji configure` or set its API key",
        first_line(error)
    )
}

pub fn first_line(error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    text.lines().next().unwrap_or_default().trim().to_string()
}

/// Checks a switch and builds everything it needs, without touching the
/// session. `listed` is a model list already fetched for the target provider
/// (the picker has one); without it the provider is asked here. Every `Err`
/// is one line saying what to do, and the session keeps its model.
pub async fn prepare(
    agent: &Agent,
    session_id: &str,
    request: SwitchRequest,
    listed: Option<ModelList>,
) -> Result<Prepared, String> {
    let current_provider = agent
        .provider()
        .await
        .map_err(|e| format!("the session has no provider yet: {}", first_line(&e)))?;
    let from_provider = current_provider.get_name().to_string();
    let current_config = agent
        .model_config_for_session(session_id)
        .await
        .map_err(|e| format!("cannot read the session's model: {}", first_line(&e)))?;
    let from_model = current_config.model_name.clone();
    let still = format!("the session stays on {from_provider}/{from_model}");

    let to_provider = request
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&from_provider)
        .to_string();
    let entry = kaji::providers::get_from_registry(&to_provider)
        .await
        .map_err(|_| {
            format!("unknown provider '{to_provider}': run `kaji configure` to see the providers kaji supports; {still}")
        })?;
    if to_provider.ends_with("-acp") {
        return Err(format!(
            "an ACP provider cannot be switched to mid-session: start a new session with --provider {to_provider}; {still}"
        ));
    }
    if current_provider.manages_own_context() {
        return Err(format!(
            "{from_provider} keeps its own conversation, so this session cannot change model: start a new session instead"
        ));
    }

    let to_model = match request.model.as_deref().map(str::trim) {
        Some(model) if !model.is_empty() => model.to_string(),
        _ if to_provider == from_provider => from_model.clone(),
        _ => {
            let metadata = entry.metadata();
            if metadata
                .known_models
                .iter()
                .any(|model| model.name == from_model)
            {
                from_model.clone()
            } else {
                metadata.default_model.clone()
            }
        }
    };

    agent
        .check_model_switch(&to_provider, &to_model)
        .map_err(|locked| locked.to_string())?;

    let model_config = super::build_switched_model_config(&to_provider, &to_model, &current_config)
        .map_err(|e| format!("{}; {still}", first_line(&e)))?;
    let model_config = entry
        .normalize_model_config(model_config.clone())
        .unwrap_or(model_config);

    let configured_effort = Config::global().get_kaji_thinking_effort();
    let same_effort = model_config.thinking_effort().or(configured_effort)
        == current_config.thinking_effort().or(configured_effort);
    if to_provider == from_provider && model_config.model_name == from_model && same_effort {
        return Ok(Prepared::Unchanged(format!(
            "already on {from_provider}/{from_model}"
        )));
    }

    let extensions = agent.get_extension_configs().await;
    let provider = kaji::providers::create(&to_provider, extensions)
        .await
        .map_err(|e| format!("{}; {still}", provider_not_ready(&to_provider, &e)))?;
    if provider.manages_own_context() {
        return Err(format!(
            "{to_provider} keeps its own conversation and cannot take over this session: start a new session with --provider {to_provider}; {still}"
        ));
    }

    let mut notes = Vec::new();
    let list = match listed.filter(|list| list.provider == to_provider) {
        Some(list) => list,
        None => list_models(provider.as_ref(), MODEL_LIST_TIMEOUT).await,
    };
    match list.check(&to_model) {
        Ok(Some(warning)) => notes.push(warning),
        Ok(None) => {}
        Err(refusal) => return Err(format!("{refusal}; {still}")),
    }

    let context_limit = model_config.context_limit();
    let current_limit = current_config.context_limit.unwrap_or(0);
    if context_limit < current_limit {
        notes.push(format!(
            "{to_model} has a smaller context window ({context_limit} tokens) than the current model ({current_limit} tokens): you may need /compact"
        ));
    }

    Ok(Prepared::Switch(Box::new(PreparedSwitch {
        provider,
        model_config,
        from_provider,
        from_model,
        to_provider,
        to_model,
        context_limit,
        notes,
    })))
}

/// Puts the prepared provider and model on the session and persists them.
/// The provider applies the session's mode again, as at startup.
pub async fn apply(agent: &Agent, session_id: &str, switch: &PreparedSwitch) -> anyhow::Result<()> {
    agent
        .update_provider(
            Arc::clone(&switch.provider),
            switch.model_config.clone(),
            session_id,
        )
        .await?;
    let mode = agent.kaji_mode().await;
    agent.update_kaji_mode(mode, session_id).await
}

/// An agent on a session served by `openai` at an address that refuses
/// every connection, and a server that lists models over HTTP: enough to
/// switch models without reaching any real provider.
#[cfg(test)]
pub(crate) mod test_support {
    use kaji::agents::{Agent, AgentConfig, KajiPlatform};
    use kaji::config::permission::PermissionManager;
    use kaji::config::{KajiMode, ModelLock};
    use kaji::session::{SessionManager, SessionType};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub struct Fixture {
        _data: tempfile::TempDir,
        pub agent: Arc<Agent>,
        pub session_id: String,
    }

    pub async fn fixture(model: &str, lock: Option<ModelLock>) -> Fixture {
        let data = tempfile::tempdir().expect("temp dir");
        let session_manager = Arc::new(SessionManager::new(data.path().to_path_buf()));
        let session = session_manager
            .create_session(
                data.path().to_path_buf(),
                "switch".to_string(),
                SessionType::User,
                KajiMode::Approve,
            )
            .await
            .expect("session");
        let agent = Agent::with_config(
            AgentConfig::new(
                session_manager,
                Arc::new(PermissionManager::new(data.path().join("permissions"))),
                None,
                KajiMode::Approve,
                true,
                KajiPlatform::KajiCli,
            )
            .with_model_lock(lock),
        );
        let provider = kaji::providers::create("openai", Vec::new())
            .await
            .expect("openai provider");
        agent
            .update_provider(
                provider,
                kaji_providers::model::ModelConfig::new(model),
                &session.id,
            )
            .await
            .expect("first provider");
        Fixture {
            _data: data,
            agent: Arc::new(agent),
            session_id: session.id,
        }
    }

    /// What the session has persisted: provider and model.
    pub async fn persisted(fixture: &Fixture) -> (String, String) {
        let session = fixture
            .agent
            .config
            .session_manager
            .get_session(&fixture.session_id, false)
            .await
            .expect("session");
        (
            session.provider_name.unwrap_or_default(),
            session
                .model_config
                .map(|config| config.model_name)
                .unwrap_or_default(),
        )
    }

    /// Answers every request with an OpenAI-style model list; returns the
    /// base URL to put in `OPENAI_HOST`.
    pub async fn serve_models(models: &[&str]) -> String {
        let body = serde_json::json!({
            "data": models.iter().map(|id| serde_json::json!({"id": id})).collect::<Vec<_>>()
        })
        .to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut request = [0u8; 4096];
                    let _ = stream.read(&mut request).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        format!("http://{address}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn a_live_list_refuses_an_unlisted_model_with_the_three_closest() {
        let list = ModelList::new(
            "openai",
            ModelSource::Live,
            names(&["gpt-4.1", "gpt-4o", "gpt-4o-mini", "o3", "text-embedding-3"]),
        );
        assert_eq!(list.check("gpt-4o"), Ok(None));
        assert_eq!(
            list.check("gpt-4p"),
            Err("openai does not offer 'gpt-4p'; try gpt-4o, gpt-4.1, gpt-4o-mini".to_string())
        );
    }

    #[test]
    fn a_fallback_list_warns_instead_of_refusing() {
        let known = ModelList::new("openai", ModelSource::Known, names(&["gpt-4.1"]));
        assert!(known.check("brand-new").unwrap().is_some());
        assert_eq!(known.check("gpt-4.1"), Ok(None));
        let empty = ModelList::new("custom", ModelSource::Live, Vec::new());
        assert_eq!(empty.source, ModelSource::Unavailable);
        assert!(empty.check("anything").unwrap().is_some());
        assert!(empty.notice().unwrap().contains("type a model id"));
    }

    #[test]
    fn closest_names_prefers_names_containing_what_was_typed() {
        let candidates = names(&["vendor-sonnet-x", "vendor-opus-x", "sonnet-mini", "gpt"]);
        assert_eq!(
            closest_names("sonnet", &candidates, 3),
            names(&["sonnet-mini", "vendor-sonnet-x", "gpt"])
        );
        assert!(closest_names("x", &[], 3).is_empty());
    }

    #[test]
    fn duplicate_and_blank_names_are_dropped() {
        let list = ModelList::new("p", ModelSource::Live, names(&["a", " ", "a", "b"]));
        assert_eq!(list.names, names(&["a", "b"]));
    }

    #[tokio::test]
    async fn a_model_the_provider_does_not_list_is_refused_and_the_session_keeps_its_model() {
        let host = test_support::serve_models(&["gpt-4.1", "gpt-4o", "gpt-4o-mini", "o3"]).await;
        let _env = env_lock::lock_env([
            ("OPENAI_API_KEY", Some("test-key")),
            ("OPENAI_HOST", Some(host.as_str())),
            ("KAJI_DISABLE_KEYRING", Some("1")),
        ]);
        let fixture = test_support::fixture("gpt-4.1", None).await;
        let request = |model: &str| SwitchRequest {
            provider: None,
            model: Some(model.to_string()),
        };

        let refusal =
            match prepare(&fixture.agent, &fixture.session_id, request("gpt-4p"), None).await {
                Err(refusal) => refusal,
                Ok(_) => panic!("an unlisted model must be refused"),
            };
        assert_eq!(
            refusal,
            "openai does not offer 'gpt-4p'; try gpt-4o, gpt-4.1, gpt-4o-mini; the session stays on openai/gpt-4.1"
        );
        assert_eq!(
            test_support::persisted(&fixture).await,
            ("openai".to_string(), "gpt-4.1".to_string())
        );

        let Ok(Prepared::Switch(switch)) =
            prepare(&fixture.agent, &fixture.session_id, request("gpt-4o"), None).await
        else {
            panic!("a listed model is accepted");
        };
        assert!(
            switch
                .notes
                .iter()
                .all(|note| !note.contains("did not list")),
            "{:?}",
            switch.notes
        );
        apply(&fixture.agent, &fixture.session_id, &switch)
            .await
            .expect("applied");
        assert_eq!(
            test_support::persisted(&fixture).await,
            ("openai".to_string(), "gpt-4o".to_string())
        );
    }

    #[tokio::test]
    async fn refusals_leave_the_session_on_its_model() {
        let _env = env_lock::lock_env([
            ("OPENAI_API_KEY", Some("test-key")),
            ("OPENAI_HOST", Some("http://127.0.0.1:9")),
            ("ANTHROPIC_API_KEY", None),
            ("KAJI_DISABLE_KEYRING", Some("1")),
        ]);
        let locked = test_support::fixture(
            "gpt-4.1",
            Some(kaji::config::ModelLock::new(
                Some("openai"),
                Some("gpt-4.1"),
                "/etc/kaji/team.yaml",
            )),
        )
        .await;
        let refusal = prepare(
            &locked.agent,
            &locked.session_id,
            SwitchRequest {
                provider: None,
                model: Some("gpt-4o".to_string()),
            },
            None,
        )
        .await
        .err()
        .expect("the lock refuses");
        assert_eq!(
            refusal,
            "Model is locked to gpt-4.1 by your team settings (/etc/kaji/team.yaml)."
        );

        let open = test_support::fixture("gpt-4.1", None).await;
        for (provider, wanted) in [
            ("anthropic", "anthropic is not ready"),
            ("no-such-provider", "unknown provider 'no-such-provider'"),
        ] {
            let refusal = prepare(
                &open.agent,
                &open.session_id,
                SwitchRequest {
                    provider: Some(provider.to_string()),
                    model: Some("some-model".to_string()),
                },
                None,
            )
            .await
            .err()
            .expect("refused");
            assert!(refusal.starts_with(wanted), "{refusal}");
            assert!(!refusal.contains('\n'), "one line: {refusal}");
            assert!(
                refusal.ends_with("the session stays on openai/gpt-4.1"),
                "{refusal}"
            );
            assert_eq!(
                test_support::persisted(&open).await,
                ("openai".to_string(), "gpt-4.1".to_string())
            );
        }
    }
}
