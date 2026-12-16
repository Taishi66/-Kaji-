//! The TUI side of background processes, driven against a real agent in both
//! loops: the model starts two processes, one exits on its own and the
//! transcript says so, the developer follows the other in `/ps` and stops it,
//! and the model then reads that the user stopped it, from where its own
//! reads had left off.

#![cfg(all(feature = "tui", unix))]

kaji_test_support::isolated_home!();

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use kaji::agents::{Agent, AgentConfig, ExtensionConfig, KajiPlatform, SessionConfig};
use kaji::config::permission::PermissionManager;
use kaji::config::KajiMode;
use kaji::conversation::message::{Message, MessageContent};
use kaji::providers::base::{stream_from_single_message, MessageStream, Provider};
use kaji::session::session_manager::SessionType;
use kaji::session::SessionManager;
use kaji_cli::tui::app::{Action, App};
use kaji_cli::tui::statusbar::LiveFigures;
use kaji_cli::tui::{refresh_procs, stop_proc, ui};
use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use rmcp::model::{CallToolRequestParams, JsonObject, Tool};
use rmcp::object;
use tempfile::TempDir;

const TICKER: &str = "echo ready; i=0; while :; do i=$((i+1)); echo tick $i; sleep 0.1; done";
const CRASHER: &str = "echo ready; sleep 3; echo bye; exit 3";

/// Answers its n-th tool-bearing call with the n-th step; an empty tool
/// name ends the turn with plain text.
struct Script {
    steps: Vec<(&'static str, JsonObject)>,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl Provider for Script {
    fn get_name(&self) -> &str {
        "tui-process-fixture"
    }

    async fn stream(
        &self,
        _model: &ModelConfig,
        _system: &str,
        _messages: &[Message],
        tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        let usage = ProviderUsage::new("fixture".into(), Usage::new(Some(10), Some(5), Some(15)));
        if tools.is_empty() {
            return Ok(stream_from_single_message(
                Message::assistant().with_text("processes"),
                usage,
            ));
        }
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        let message = match self.steps.get(index) {
            Some((tool, arguments)) if !tool.is_empty() => Message::assistant().with_tool_request(
                format!("call-{index}"),
                Ok(CallToolRequestParams::new(*tool).with_arguments(arguments.clone())),
            ),
            _ => Message::assistant().with_text("done"),
        };
        Ok(stream_from_single_message(message, usage))
    }
}

struct Session {
    _root: TempDir,
    sessions: Arc<SessionManager>,
    id: String,
    agent: Agent,
}

impl Session {
    async fn new(steps: Vec<(&'static str, JsonObject)>) -> Self {
        let root = TempDir::new().unwrap();
        let sessions = Arc::new(SessionManager::new(root.path().join("sessions")));
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let session = sessions
            .create_session(
                workspace,
                "processes".into(),
                SessionType::User,
                KajiMode::Auto,
            )
            .await
            .unwrap();
        let mut config = AgentConfig::new(
            sessions.clone(),
            Arc::new(PermissionManager::new(root.path().join("permissions"))),
            None,
            KajiMode::Auto,
            true,
            KajiPlatform::KajiCli,
        );
        config.use_login_shell_path = Some(false);
        let agent = Agent::with_config(config);
        agent
            .update_provider(
                Arc::new(Script {
                    steps,
                    calls: AtomicUsize::new(0),
                }),
                ModelConfig::new("fixture"),
                &session.id,
            )
            .await
            .unwrap();
        agent
            .add_extension(
                ExtensionConfig::Platform {
                    name: "developer".into(),
                    description: String::new(),
                    display_name: None,
                    bundled: None,
                    available_tools: Vec::new(),
                },
                &session.id,
            )
            .await
            .unwrap();
        Self {
            _root: root,
            sessions,
            id: session.id,
            agent,
        }
    }

    async fn turn(&self, text: &str) {
        let stream = self
            .agent
            .reply(
                Message::user().with_text(text),
                SessionConfig {
                    id: self.id.clone(),
                    schedule_id: None,
                    max_turns: Some(10),
                    retry_config: None,
                },
                None,
            )
            .await
            .unwrap();
        tokio::pin!(stream);
        tokio::time::timeout(Duration::from_secs(60), async {
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
        })
        .await
        .expect("the turn finishes");
    }

    async fn tool_texts(&self) -> Vec<String> {
        let session = self.sessions.get_session(&self.id, true).await.unwrap();
        session
            .conversation
            .unwrap()
            .messages()
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|content| match content {
                MessageContent::ToolResponse(response) => {
                    response.tool_result.as_ref().ok().map(|result| {
                        result
                            .content
                            .iter()
                            .filter_map(|block| block.as_text().map(|text| text.text.clone()))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                }
                _ => None,
            })
            .collect()
    }

    async fn event_count(&self) -> usize {
        self.sessions.session_events(&self.id).await.unwrap().len()
    }
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn screen(app: &App, width: u16, height: u16) -> String {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| ui::draw(frame, app)).unwrap();
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn transcript(app: &App) -> String {
    app.chat
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn beat_until(app: &mut App, session: &Session, done: impl Fn(&App) -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        refresh_procs(app, &session.agent, &session.id).await;
        if done(app) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "never reached; transcript:\n{}",
            transcript(app)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn next_in(text: &str) -> u64 {
    let start = text.find(" · next ").expect("a next cursor") + " · next ".len();
    text.get(start..)
        .unwrap()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap()
}

async fn assert_the_developer_sees_and_stops_processes(engine: Option<&str>) {
    let _env = env_lock::lock_env([("KAJI_STATE_MACHINE", engine), ("KAJI_SHELL_SANDBOX", None)]);
    let label = format!("engine {engine:?}");
    let session = Session::new(vec![
        (
            "shell",
            object!({ "command": TICKER, "background": true, "wait_for": "^ready$" }),
        ),
        (
            "shell",
            object!({ "command": CRASHER, "background": true, "wait_for": "^ready$" }),
        ),
        ("", JsonObject::new()),
        ("process", object!({ "action": "read", "id": "p1" })),
        ("", JsonObject::new()),
    ])
    .await;
    let mut app = App::new(None);

    session.turn("start a ticker and a crasher").await;
    let unread_from = next_in(&session.tool_texts().await[0]);
    refresh_procs(&mut app, &session.agent, &session.id).await;
    assert_eq!(
        LiveFigures::from_app(&app).procs.as_deref(),
        Some("2 procs"),
        "{label}"
    );

    beat_until(&mut app, &session, |app| {
        transcript(app).contains("process p2 exited 3")
    })
    .await;
    assert!(
        transcript(&app).contains("process p2 exited 3 — echo ready; sleep 3; echo bye"),
        "{label}: {}",
        transcript(&app)
    );
    assert_eq!(
        LiveFigures::from_app(&app).procs.as_deref(),
        Some("1 proc"),
        "{label}"
    );

    app.set_input("/ps");
    assert_eq!(
        app.on_event(&key(KeyCode::Enter)),
        Action::Processes,
        "{label}"
    );
    refresh_procs(&mut app, &session.agent, &session.id).await;
    app.open_procs();
    let list = screen(&app, 80, 20);
    assert!(list.contains("background processes"), "{label}:\n{list}");
    assert!(list.contains("▸ p1   running"), "{label}:\n{list}");
    assert!(list.contains("p2   exited 3"), "{label}:\n{list}");
    assert!(list.contains("bye"), "{label}:\n{list}");

    assert_eq!(
        app.on_event(&key(KeyCode::Enter)),
        Action::ProcessRefresh,
        "{label}"
    );
    beat_until(&mut app, &session, |app| {
        app.procs
            .panel
            .as_ref()
            .and_then(|panel| panel.tail.as_ref())
            .is_some_and(|tail| tail.lines.iter().any(|line| line == "tick 3"))
    })
    .await;
    let tail = screen(&app, 80, 20);
    assert!(
        tail.contains(" p1 · running · echo ready"),
        "{label}:\n{tail}"
    );
    let newest = app
        .procs
        .panel
        .as_ref()
        .and_then(|panel| panel.tail.as_ref())
        .and_then(|tail| tail.lines.back())
        .expect("the tail holds the ticks")
        .clone();
    assert!(
        tail.lines().any(|row| row.contains(&format!("│{newest} "))),
        "{label}: the newest line, {newest:?}, is on screen:\n{tail}"
    );
    assert!(tail.contains("x stop · Esc back"), "{label}:\n{tail}");

    assert_eq!(
        app.on_event(&key(KeyCode::Char('x'))),
        Action::None,
        "{label}"
    );
    assert!(
        screen(&app, 80, 20).contains("stop p1? y: stop it · other key: keep it"),
        "{label}"
    );
    let events_before = session.event_count().await;
    let stop = app.on_event(&key(KeyCode::Char('y')));
    assert_eq!(stop, Action::ProcessStop("p1".to_string()), "{label}");
    stop_proc(&mut app, &session.agent, &session.id, "p1").await;
    beat_until(&mut app, &session, |app| {
        transcript(app).contains("process p1 stopped by you")
    })
    .await;
    assert!(
        transcript(&app).contains("process p1 stopped by you (killed by SIGTERM) — echo ready;"),
        "{label}: {}",
        transcript(&app)
    );
    assert_eq!(
        LiveFigures::from_app(&app).procs,
        None,
        "{label}: hidden at zero"
    );
    assert_eq!(
        session.event_count().await,
        events_before,
        "{label}: the developer's stop journals nothing as the model's"
    );

    session.turn("what happened to the ticker?").await;
    let read = session.tool_texts().await.remove(2);
    assert!(
        read.starts_with("[p1 killed by SIGTERM · stopped by the user · pid "),
        "{label}: {read}"
    );
    assert!(
        read.contains(&format!("lines {unread_from}-")),
        "{label}: the tail did not move the model's cursor: {read}"
    );
}

#[tokio::test]
async fn legacy_engine_the_developer_sees_and_stops_processes() {
    assert_the_developer_sees_and_stops_processes(None).await;
}

#[tokio::test]
async fn state_machine_the_developer_sees_and_stops_processes() {
    assert_the_developer_sees_and_stops_processes(Some("1")).await;
}
