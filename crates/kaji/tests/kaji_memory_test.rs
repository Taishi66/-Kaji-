kaji_test_support::isolated_home!();

use async_trait::async_trait;
use futures::StreamExt;
use kaji::agents::{Agent, AgentConfig, KajiPlatform, SessionConfig};
use kaji::config::permission::PermissionManager;
use kaji::config::KajiMode;
use kaji::conversation::message::{Message, MessageMetadata};
use kaji::kaji::{
    curation_due, fact_index_path, ingest_turn, journal_turn, latest_user_instruction,
    maybe_spawn_curation, memory_budget_tokens, memory_curation_enabled, migrate_legacy_txt_memory,
    project_facts_dir, run_curation, splice_memory_block, splice_memory_block_within,
    user_facts_dir, SessionMemory, CURATE_DEBOUNCE_SECS, CURATE_MIN_PENDING,
};
use kaji::providers::base::{stream_from_single_message, MessageStream, Provider};
use kaji::session::session_manager::SessionType;
use kaji::session::SessionManager;
use kaji_core::facts::{CreatedBy, Fact, FactIndex, FactStore, FactType};
use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use rmcp::model::Tool;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Temporarily point the memory data dir at a fresh temp root, serialized
/// against the rest of the suite (env_lock keeps one process-wide mutex for
/// env access). A per-test root isolates the shared store between tests.
fn with_root(f: impl FnOnce()) {
    let guard = env_lock::lock_env([(
        "KAJI_PATH_ROOT",
        Some(tempfile::tempdir().unwrap().path().to_str().unwrap()),
    )]);
    f();
    drop(guard);
}

#[test]
fn splice_memory_block_appends_recalled_facts() {
    with_root(|| {
        let workspace = tempfile::tempdir().unwrap();
        {
            let mut mem = SessionMemory::for_project("splice-session", workspace.path());
            mem.remember("Onboarding lives on the PO dashboard", &["po"], None);
        }
        let prompt = "You are KAJI. You have standard PI.";

        let (spliced, _) =
            splice_memory_block(prompt, "some-session", "po dashboard", workspace.path());
        assert!(
            spliced.contains("KAJI memory"),
            "any session recalls facts recorded by another session"
        );
        assert!(spliced.contains("Onboarding lives"));
        assert!(
            spliced.contains("splice-session"),
            "hit tagged with its source"
        );

        let (spliced, _) =
            splice_memory_block(prompt, "splice-session", "po dashboard", workspace.path());
        assert!(spliced.contains("KAJI memory"));
        assert!(spliced.contains("Onboarding lives"));
    })
}

#[test]
fn no_relevant_facts_yields_unchanged_prompt() {
    with_root(|| {
        let workspace = tempfile::tempdir().unwrap();
        let prompt = "You are KAJI.";
        let (spliced, _) = splice_memory_block(
            prompt,
            "empty-session",
            "nothing about this",
            workspace.path(),
        );
        assert_eq!(spliced, prompt);
    })
}

#[test]
fn latest_user_instruction_extracts_recent_text() {
    let messages = vec![
        Message::user().with_text("setup the workspace"),
        Message::assistant().with_text("I'll set that up."),
        Message::user().with_text("now list the todos"),
    ];
    assert_eq!(
        latest_user_instruction(&messages).as_deref(),
        Some("now list the todos")
    );
    assert_eq!(
        latest_user_instruction(&[]),
        None,
        "no user message yields None"
    );
}

#[test]
fn ingest_is_idempotent_and_extracts_entities() {
    with_root(|| {
        let mut mem = SessionMemory::load("ingest-session");
        mem.ingest("Network the raspberry pi and deploy the gateway");
        assert_eq!(mem.recall("raspberry gateway", 5).hits.len(), 1);

        mem.ingest("Network the raspberry pi and deploy the gateway");
        let hits = mem.recall("raspberry gateway", 5);
        assert_eq!(hits.hits.len(), 1, "same body must be deduplicated");
    })
}

#[test]
fn turn_context_events_are_neither_journaled_nor_used_as_the_recall_query() {
    with_root(|| {
        let turn_context = Message::user()
            .with_text("<turn-context>\n<turn-budget>4/8 used</turn-budget>\n</turn-context>")
            .with_metadata(MessageMetadata::agent_only().with_turn_context());
        let messages = vec![
            Message::user().with_text("Fix the flaky heron importer"),
            turn_context,
        ];

        assert_eq!(
            latest_user_instruction(&messages).as_deref(),
            Some("Fix the flaky heron importer")
        );

        let workspace = tempfile::tempdir().unwrap();
        ingest_turn("turn-context-session", workspace.path(), &messages);
        let bodies: Vec<_> = SessionMemory::load("turn-context-session")
            .list()
            .into_iter()
            .map(|entry| entry.body)
            .collect();
        assert_eq!(bodies, ["Fix the flaky heron importer"]);
    })
}

/// A compaction summary carries the user role but is written for the model
/// only: journaling it fed every later prompt with the conversation itself.
#[test]
fn compaction_summaries_are_never_journaled() {
    with_root(|| {
        let workspace = tempfile::tempdir().unwrap();
        let messages = vec![
            Message::user()
                .with_text("Add the done filter")
                .with_metadata(MessageMetadata::user_only()),
            Message::user()
                .with_text("# Conversation Summary\n## User Intent\n- Add the done filter")
                .with_metadata(MessageMetadata::agent_only()),
            Message::user()
                .with_text("Add the done filter")
                .with_metadata(MessageMetadata::agent_only()),
        ];
        ingest_turn("summary-session", workspace.path(), &messages);
        let bodies: Vec<_> = SessionMemory::load("summary-session")
            .list()
            .into_iter()
            .map(|entry| entry.body)
            .collect();
        assert_eq!(bodies, ["Add the done filter"]);
    })
}

/// Without `KAJI_MEMORY_CURATION` nothing the user types is kept between
/// sessions on their behalf.
#[test]
fn turns_are_journaled_only_once_the_user_turns_memory_on() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let messages = [Message::user().with_text("Rotate the staging keys")];

    let guard = env_lock::lock_env([
        ("KAJI_PATH_ROOT", Some(tmp.path().to_str().unwrap())),
        ("KAJI_MEMORY_DIR", None),
        ("KAJI_MEMORY_CURATION", None),
    ]);
    journal_turn("journal-off", &workspace, &messages);
    assert!(SessionMemory::load("journal-off").list().is_empty());
    drop(guard);

    let _guard = env_lock::lock_env([
        ("KAJI_PATH_ROOT", Some(tmp.path().to_str().unwrap())),
        ("KAJI_MEMORY_DIR", None),
        ("KAJI_MEMORY_CURATION", Some("true")),
    ]);
    journal_turn("journal-on", &workspace, &messages);
    assert_eq!(SessionMemory::load("journal-on").list().len(), 1);
}

/// One repository's prompts never reach another's system prompt, and the
/// entries the old code journaled with no project are never injected.
#[test]
fn recall_stays_inside_the_project_and_skips_unscoped_entries() {
    with_scope_root(|root| {
        let repo_a = root.join("repo-a");
        let repo_b = root.join("repo-b");
        std::fs::create_dir_all(repo_a.join(".git")).unwrap();
        std::fs::create_dir_all(repo_a.join("src")).unwrap();
        std::fs::create_dir_all(repo_b.join(".git")).unwrap();
        SessionMemory::for_project("session-a", &repo_a).remember(
            "the heron importer reads the staging bucket",
            &["heron"],
            None,
        );
        SessionMemory::load("old-session").remember(
            "# Conversation Summary heron importer summary",
            &["heron"],
            None,
        );

        let (in_b, _) = splice_memory_block("SYSTEM", "session-b", "heron importer", &repo_b);
        assert_eq!(in_b, "SYSTEM", "repo A's journal stays out of repo B");

        let (in_a, _) = splice_memory_block(
            "SYSTEM",
            "session-a2",
            "heron importer",
            &repo_a.join("src"),
        );
        assert!(
            in_a.contains("the heron importer reads the staging bucket"),
            "a subdirectory of the repository is the same project:\n{in_a}"
        );
        assert!(
            !in_a.contains("Conversation Summary"),
            "an unscoped entry is never injected:\n{in_a}"
        );
    })
}

/// The block holds to its budget: best entries first, the rest left out.
#[test]
fn the_memory_block_holds_to_its_budget() {
    with_scope_root(|root| {
        let working_dir = root.join("budgeted");
        std::fs::create_dir_all(&working_dir).unwrap();
        let mut journal = SessionMemory::for_project("earlier", &working_dir);
        for i in 0..6 {
            journal.remember(
                &format!(
                    "cache note {i}: {}",
                    "the cache keeps entries warm ".repeat(60)
                ),
                &["cache"],
                None,
            );
        }

        let unbounded =
            splice_memory_block_within("SYSTEM", "now", "cache note", &working_dir, 100_000)
                .1
                .expect("a block");
        let budget = 600;
        let (spliced, block) =
            splice_memory_block_within("SYSTEM", "now", "cache note", &working_dir, budget);
        let block = block.expect("one entry still fits");
        let tokens = kaji::token_counter::count_tokens_sync(&format!("\n\n{block}"));
        assert!(tokens <= budget, "{tokens} tokens over a {budget} budget");
        assert!(block.len() < unbounded.len());
        assert!(spliced.ends_with(&block));
        assert_eq!(
            memory_budget_tokens(16_384),
            1_638,
            "a tenth of a 16k window, under the absolute ceiling"
        );
        assert_eq!(memory_budget_tokens(1_000_000), 2_000);
        assert!(
            splice_memory_block_within("SYSTEM", "now", "cache note", &working_dir, 5)
                .1
                .is_none(),
            "nothing fits: nothing is spliced"
        );
    })
}

#[test]
fn ingest_turn_records_user_instructions_without_duplicating() {
    with_root(|| {
        let messages = vec![
            Message::user().with_text("Kick off the onboarding pipeline"),
            Message::assistant().with_text("I've set the pipeline up."),
            Message::user().with_text("Kick off the onboarding pipeline"),
        ];
        let workspace = tempfile::tempdir().unwrap();
        ingest_turn("ingest-turn-session", workspace.path(), &messages);

        let mem = SessionMemory::load("ingest-turn-session");
        let hits = mem.recall("onboarding pipeline", 5);
        assert_eq!(hits.hits.len(), 1, "duplicate instruction stored once");
        assert!(hits.hits[0].body.contains("onboarding"));
    })
}

#[test]
fn session_memory_recall_and_persist() {
    with_root(|| {
        let mut mem = SessionMemory::load("integration-session");
        mem.remember(
            "The onboarding checklist lives on the PO dashboard",
            &["po", "onboarding"],
            None,
        );
        mem.remember(
            "Toggle switched to AIAD mode this session",
            &["aiad", "toggle"],
            None,
        );
        mem.remember(
            "volatile config knob (expired)",
            &["volatile"],
            Some(std::time::Duration::from_secs(1)),
        );

        assert!(mem.should_compact(0.60), "AIAD budget low bound triggers");
        assert!(!mem.should_compact(0.4), "below band no compaction");

        let hits = mem.recall("aiad toggle", 2);
        assert!(hits.hits.iter().any(|h| h.body.contains("AIAD")));
    })
}

#[test]
fn session_memory_reloads_from_disk() {
    with_root(|| {
        {
            let mut mem = SessionMemory::load("persist-session");
            mem.remember("persisted across process restarts", &["persist"], None);
        }
        let mem = SessionMemory::load("persist-session");
        let hits = mem.recall("persist", 1);
        assert_eq!(hits.hits.len(), 1);
        assert!(hits.hits[0].body.contains("persisted"));
    })
}

#[test]
fn recall_prompt_renders_block_with_anchored_context() {
    with_root(|| {
        let mem = SessionMemory::load("prompt-session");
        let empty = mem.recall_prompt("nothing relevant stored", 3);
        assert!(empty.is_none(), "empty store yields no block");

        let mut mem = SessionMemory::load("prompt-block-session");
        mem.remember("goal: ship the toggle", &["goal"], None);
        mem.remember("the toggle fact lives in config.rs", &["toggle"], None);
        mem.remember("outcome: toggle shipped", &["outcome"], None);

        let block = mem.recall_prompt("toggle config", 1).expect("block");
        assert!(block.contains("KAJI memory"));
        assert!(block.contains("toggle fact"));
        assert!(block.contains("opening"));
        assert!(block.contains("resolution"));
    })
}

#[test]
fn session_memory_anchored_view() {
    with_root(|| {
        let mut mem = SessionMemory::load("anchored-session");
        mem.remember("goal: ship the toggle", &["goal"], None);
        mem.remember("filler before", &["filler"], None);
        mem.remember("the toggle fact", &["toggle"], None);
        mem.remember("filler after", &["filler"], None);
        mem.remember("outcome: toggle live", &["outcome"], None);

        let hits = mem.recall("toggle", 1);
        assert_eq!(hits.hits.len(), 1);
        let view = mem.anchored(&hits.hits[0], 2, 1).expect("anchored");
        assert!(view.opening.iter().any(|e| e.body.contains("goal")));
        assert!(view.resolution.iter().any(|e| e.body.contains("outcome")));
        assert_eq!(view.window.len(), 2);
    })
}

/// Migration folds a legacy v1 per-session DB into the shared store, tagged
/// with the source session, and renames the file so it isn't imported twice.
#[test]
fn migration_folds_legacy_session_files_into_shared() {
    with_root(|| {
        let memory_dir = kaji::config::paths::Paths::in_data_dir("kaji/memory");
        std::fs::create_dir_all(&memory_dir).unwrap();
        let legacy_path = memory_dir.join("old-session.db");
        {
            // Create a v1 per-session database (legacy schema without session_id
            // column) using the raw Memory API at the legacy path.
            let mut legacy = kaji_core::memory::Memory::open(&legacy_path).unwrap();
            legacy.remember("legacy fact from an old session", &["legacy"], None);
        }

        // Loading any brand-new session triggers the one-time migration.
        let mem = SessionMemory::load("new-session");
        let hits = mem.recall("legacy fact", 5);
        assert!(hits.hits.iter().any(|h| h.body.contains("legacy")));
        assert!(
            hits.hits.iter().any(|h| h.session_id == "old-session"),
            "imported entries carry their source session"
        );

        // The legacy file was renamed away so re-opening cannot double-import.
        assert!(!legacy_path.exists(), "legacy DB renamed after import");
    })
}

/// Isolate both the data dir and the memory dir override, keeping the temp root
/// alive for the duration of the test so path assertions can reference it.
fn with_scope_root(f: impl FnOnce(&std::path::Path)) {
    let tmp = tempfile::tempdir().unwrap();
    let guard = env_lock::lock_env([
        ("KAJI_PATH_ROOT", Some(tmp.path().to_str().unwrap())),
        ("KAJI_MEMORY_DIR", None),
    ]);
    f(tmp.path());
    drop(guard);
}

#[test]
fn project_facts_dir_uses_git_root_or_data_dir() {
    with_scope_root(|root| {
        let repo = root.join("repo/nested");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(root.join("repo/.git")).unwrap();
        assert_eq!(project_facts_dir(&repo), root.join("repo/.kaji/memory"));

        let outside = root.join("nogit");
        std::fs::create_dir_all(&outside).unwrap();
        let dir = project_facts_dir(&outside);
        assert!(
            dir.starts_with(root.join("data")),
            "outside a repo the project scope falls back to the data dir: {}",
            dir.display()
        );
        assert!(dir.to_string_lossy().contains("projects"));
    })
}

#[test]
fn user_facts_dir_lives_under_the_memory_dir() {
    with_scope_root(|root| {
        assert_eq!(user_facts_dir(), root.join("data/kaji/memory/user"));
    })
}

#[test]
fn curation_due_needs_threshold_and_debounce() {
    with_root(|| {
        let session = "curation-due-session";
        assert!(
            !curation_due(session, 1_000),
            "an empty journal never fires"
        );

        let mut mem = SessionMemory::load(session);
        for i in 0..CURATE_MIN_PENDING {
            mem.ingest(&format!("uncurated decision number {i} about the gateway"));
        }
        drop(mem);

        assert!(
            curation_due(session, 1_000),
            "threshold reached with a cold debounce arms the trigger"
        );
        assert!(
            !curation_due(session, 1_000),
            "the winning caller stamped the debounce; the next turn is a no-op"
        );
        assert!(
            !curation_due(session, 1_000 + CURATE_DEBOUNCE_SECS - 1),
            "still inside the debounce window"
        );
        assert!(
            curation_due(session, 1_000 + CURATE_DEBOUNCE_SECS),
            "past the window an unchanged backlog arms the trigger again"
        );
    })
}

/// Replies with a canned assistant message, standing in for the curator model.
struct ScriptedProvider {
    reply: String,
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn get_name(&self) -> &str {
        "scripted-curator"
    }

    async fn stream(
        &self,
        _model_config: &ModelConfig,
        _system: &str,
        _messages: &[Message],
        _tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        Ok(stream_from_single_message(
            Message::assistant().with_text(self.reply.clone()),
            ProviderUsage::new("scripted".to_string(), Usage::default()),
        ))
    }
}

/// End-to-end through the spawned body of the trigger: a well-formed curator
/// reply writes facts and stamps the batch, a malformed one leaves the journal
/// untouched so the entries replay on the next trigger.
#[tokio::test]
async fn run_curation_writes_facts_and_stamps_only_on_success() {
    let tmp = tempfile::tempdir().unwrap();
    let guard = env_lock::lock_env([
        ("KAJI_PATH_ROOT", Some(tmp.path().to_str().unwrap())),
        ("KAJI_MEMORY_DIR", None),
        ("KAJI_MEMORY_CURATOR_MODEL", Some("main-model")),
    ]);

    let session = "run-curation-session";
    let working_dir = tmp.path().join("workspace");
    std::fs::create_dir_all(&working_dir).unwrap();
    let model_config = ModelConfig::new("main-model");

    let mut mem = SessionMemory::for_project(session, &working_dir);
    for i in 0..CURATE_MIN_PENDING {
        mem.ingest(&format!("journal entry number {i} about the gateway"));
    }
    drop(mem);

    let prose = Arc::new(ScriptedProvider {
        reply: "désolé, voici les faits en prose".to_string(),
    }) as Arc<dyn Provider>;
    run_curation(
        prose,
        "scripted-curator".to_string(),
        model_config.clone(),
        session.to_string(),
        working_dir.clone(),
    )
    .await;

    let facts = FactStore::new(project_facts_dir(&working_dir));
    assert!(facts.list().is_empty(), "a failed run writes no fact");
    assert_eq!(
        SessionMemory::load(session).uncurated(50).len(),
        CURATE_MIN_PENDING,
        "a failed run leaves the whole batch pending for the next trigger"
    );

    let json = Arc::new(ScriptedProvider {
        reply: r#"[{"action":"create","type":"decision","slug":"passerelle","description":"la passerelle écoute sur 8080","body":"le service tourne sur le port 8080"}]"#
            .to_string(),
    }) as Arc<dyn Provider>;
    run_curation(
        json,
        "scripted-curator".to_string(),
        model_config,
        session.to_string(),
        working_dir.clone(),
    )
    .await;

    assert!(
        facts.get(&FactType::Decision, "passerelle").is_some(),
        "a successful run writes the curated fact"
    );
    assert!(
        SessionMemory::load(session).uncurated(50).is_empty(),
        "a successful run stamps the batch as curated"
    );

    drop(guard);
}

/// The end-of-turn trigger spends a model call; without
/// `KAJI_MEMORY_CURATION` it leaves a due journal alone.
#[tokio::test]
async fn the_curation_trigger_stays_off_unless_turned_on() {
    let tmp = tempfile::tempdir().unwrap();
    let guard = env_lock::lock_env([
        ("KAJI_PATH_ROOT", Some(tmp.path().to_str().unwrap())),
        ("KAJI_MEMORY_DIR", None),
        ("KAJI_MEMORY_CURATION", None),
    ]);
    assert!(!memory_curation_enabled());

    let session = "curation-off-session";
    let working_dir = tmp.path().join("workspace");
    std::fs::create_dir_all(&working_dir).unwrap();
    let mut mem = SessionMemory::load(session);
    for i in 0..CURATE_MIN_PENDING {
        mem.ingest(&format!("journal entry number {i} about the proxy"));
    }
    drop(mem);

    maybe_spawn_curation(
        Arc::new(ScriptedProvider {
            reply: "[]".to_string(),
        }),
        "scripted-curator".to_string(),
        ModelConfig::new("main-model"),
        session.to_string(),
        working_dir,
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        SessionMemory::load(session).uncurated(50).len(),
        CURATE_MIN_PENDING,
        "no curation ran: the batch is still pending"
    );
    drop(guard);

    let guard = env_lock::lock_env([("KAJI_MEMORY_CURATION", Some("true"))]);
    assert!(memory_curation_enabled());
    drop(guard);
}

#[test]
fn fact_index_path_stays_outside_the_repo() {
    with_scope_root(|root| {
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();

        let index = fact_index_path(&repo);
        assert!(index.starts_with(root.join("data/kaji/memory/index")));
        assert!(!index.starts_with(&repo), "the index is never versioned");
        assert_eq!(index.extension().and_then(|e| e.to_str()), Some("db"));

        assert_ne!(
            index,
            fact_index_path(&root.join("other")),
            "each working dir gets its own index"
        );
    })
}

fn curated_fact(fact_type: FactType, slug: &str, description: &str, body: &str) -> Fact {
    Fact {
        fact_type,
        slug: slug.to_string(),
        description: description.to_string(),
        date: "2026-08-22".to_string(),
        session: "curator-session".to_string(),
        created_by: CreatedBy::Curator,
        body: body.to_string(),
    }
}

/// Curated facts from both scopes and a raw journal entry all matching the
/// query: the facts lead the block, the raw journal follows, and the system
/// prompt keeps its place at the top.
#[test]
fn splice_prepends_curated_facts_then_raw_journal() {
    with_scope_root(|root| {
        let working_dir = root.join("workspace");
        std::fs::create_dir_all(&working_dir).unwrap();

        FactStore::new(project_facts_dir(&working_dir))
            .write(&curated_fact(
                FactType::Decision,
                "cache-ttl",
                "le cache expire au bout de 60s",
                "le TTL du cache est fixé à 60 secondes",
            ))
            .unwrap();
        FactStore::new(user_facts_dir())
            .write(&curated_fact(
                FactType::Preference,
                "cache-warmup",
                "préchauffer le cache au démarrage",
                "toujours préchauffer le cache avant le premier appel",
            ))
            .unwrap();

        let session = "splice-facts-session";
        ingest_turn(
            session,
            &working_dir,
            &[Message::user().with_text("le cache doit être vidé à la main")],
        );

        let (out, _) = splice_memory_block("SYSTEM", session, "cache ttl", &working_dir);
        assert!(out.starts_with("SYSTEM"), "system prompt stays first");

        let facts_at = out.find("## Memorized facts").expect("curated block");
        let journal_at = out.find("KAJI memory").expect("raw journal block");
        assert!(
            facts_at < journal_at,
            "curated facts lead the block:\n{out}"
        );

        assert!(
            out.contains("\n1. ["),
            "the curated list is numbered from 1:\n{out}"
        );
        assert!(out.contains(
            "[decision] le cache expire au bout de 60s — le TTL du cache est fixé à 60 secondes"
        ));
        assert!(
            out.contains("[preference] préchauffer le cache au démarrage"),
            "both scopes are merged into one ranking:\n{out}"
        );
        assert!(out.contains("vidé à la main"), "raw journal still spliced");
    })
}

/// The instruction being answered is journaled before the recall runs: it must
/// not come back as a memory of itself, only earlier entries may.
#[test]
fn recall_never_returns_the_instruction_it_was_queried_with() {
    with_scope_root(|root| {
        let working_dir = root.join("workspace");
        std::fs::create_dir_all(&working_dir).unwrap();
        SessionMemory::for_project("earlier-session", &working_dir).remember(
            "The heron importer reads the staging bucket",
            &["heron", "importer"],
            None,
        );
        let prompt = "Fix the heron importer";
        ingest_turn(
            "current-session",
            &working_dir,
            &[Message::user().with_text(prompt)],
        );

        let (out, _) = splice_memory_block("SYSTEM", "current-session", prompt, &working_dir);
        assert!(
            out.contains("The heron importer reads the staging bucket"),
            "earlier entries are still recalled:\n{out}"
        );
        assert!(
            !out.contains(&format!("] {prompt}")),
            "the current instruction is already in the conversation:\n{out}"
        );
    })
}

/// Non-regression: with no curated fact in scope the splice is byte-for-byte
/// what `recall_prompt` alone produced before the facts block existed.
#[test]
fn splice_without_facts_behaves_like_before() {
    with_scope_root(|root| {
        let working_dir = root.join("factless");
        std::fs::create_dir_all(&working_dir).unwrap();

        let prompt = "You are KAJI. You have standard PI.";
        assert_eq!(
            splice_memory_block(prompt, "empty-session", "nothing about this", &working_dir).0,
            prompt,
            "nothing stored leaves the prompt untouched"
        );

        {
            let mut mem = SessionMemory::for_project("splice-session", &working_dir);
            mem.remember("Onboarding lives on the PO dashboard", &["po"], None);
        }
        let block = SessionMemory::for_project("some-session", &working_dir)
            .recall_prompt("po dashboard", 3)
            .expect("raw journal block");
        assert_eq!(
            splice_memory_block(prompt, "some-session", "po dashboard", &working_dir).0,
            format!("{prompt}\n\n{block}")
        );
    })
}

/// Move the process into `dir` and back out on drop, so a test can force the
/// process cwd away from the session working dir.
struct Cwd(PathBuf);

impl Cwd {
    fn moved_to(dir: &Path) -> Cwd {
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir).unwrap();
        Cwd(previous)
    }
}

impl Drop for Cwd {
    fn drop(&mut self) {
        std::env::set_current_dir(&self.0).unwrap();
    }
}

/// A resumed session keeps running from whatever dir the process was launched
/// in, which may differ from the session's own working dir. Recall has to read
/// the scope the curator wrote to — the session dir — or every project fact
/// stays invisible for the rest of the session.
#[test]
fn splice_reads_the_session_working_dir_not_the_process_cwd() {
    with_scope_root(|root| {
        let session_dir = root.join("session-dir");
        let process_cwd = root.join("process-cwd");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::create_dir_all(&process_cwd).unwrap();

        FactStore::new(project_facts_dir(&session_dir))
            .write(&curated_fact(
                FactType::Decision,
                "port-du-daemon",
                "le daemon écoute sur le port 7823",
                "le port 7823 est réservé au daemon local",
            ))
            .unwrap();

        let _cwd = Cwd::moved_to(&process_cwd);
        let (out, _) =
            splice_memory_block("SYSTEM", "resumed-session", "daemon port", &session_dir);

        assert!(
            out.contains("[decision] le daemon écoute sur le port 7823"),
            "the fact curated for the session dir is recalled from another cwd:\n{out}"
        );
    })
}

/// The two locked recall constants: at most three facts per turn, each body cut
/// at 300 chars on a char boundary.
#[test]
fn recall_caps_three_facts_and_truncates_long_bodies() {
    with_scope_root(|root| {
        let working_dir = root.join("capped");
        std::fs::create_dir_all(&working_dir).unwrap();

        let store = FactStore::new(project_facts_dir(&working_dir));
        let body = "é".repeat(400);
        for i in 0..5 {
            store
                .write(&curated_fact(
                    FactType::Decision,
                    &format!("cache-{i}"),
                    &format!("décision cache {i}"),
                    &body,
                ))
                .unwrap();
        }

        let (out, _) = splice_memory_block("SYSTEM", "capped-session", "cache", &working_dir);
        assert_eq!(
            out.matches("] décision cache ").count(),
            3,
            "recall stops at three facts:\n{out}"
        );
        assert!(out.contains(&"é".repeat(300)), "300 chars of body survive");
        assert!(
            !out.contains(&"é".repeat(301)),
            "the body is cut at 300 chars:\n{out}"
        );
    })
}

/// Fail-open: an index that can't be opened drops the curated block and leaves
/// the raw journal splice intact — a broken index never costs a turn.
#[test]
fn unopenable_index_drops_facts_and_keeps_the_journal() {
    with_scope_root(|root| {
        let working_dir = root.join("broken-index");
        std::fs::create_dir_all(&working_dir).unwrap();

        FactStore::new(project_facts_dir(&working_dir))
            .write(&curated_fact(
                FactType::Decision,
                "cache-ttl",
                "le cache expire au bout de 60s",
                "le TTL du cache est fixé à 60 secondes",
            ))
            .unwrap();
        std::fs::create_dir_all(fact_index_path(&working_dir)).unwrap();

        let session = "broken-index-session";
        ingest_turn(
            session,
            &working_dir,
            &[Message::user().with_text("le cache doit être vidé à la main")],
        );

        let (out, _) = splice_memory_block("SYSTEM", session, "cache ttl", &working_dir);
        assert!(
            !out.contains("## Memorized facts"),
            "no curated block on a dead index:\n{out}"
        );
        assert!(out.contains("vidé à la main"), "raw journal still spliced");
    })
}

/// One-shot import of the legacy MCP memory extension: each `.txt` category
/// becomes a `reference` fact (project scope locally, user scope globally), the
/// original is renamed `.txt.legacy`, and a second pass imports nothing.
#[test]
fn legacy_txt_categories_become_reference_facts_and_are_renamed() {
    with_scope_root(|root| {
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let local_dir = project_facts_dir(&repo);
        std::fs::create_dir_all(&local_dir).unwrap();
        std::fs::write(local_dir.join("workflow.txt"), "# tag\ndata1\n\ndata2\n").unwrap();

        let global_dir = kaji::config::paths::Paths::in_config_dir("memory");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::write(
            global_dir.join("prefs.txt"),
            "toujours répondre en français\n",
        )
        .unwrap();

        migrate_legacy_txt_memory(&repo);

        let project = FactStore::new(local_dir.clone());
        let fact = project
            .get(&FactType::Reference, "workflow")
            .expect("catégorie locale importée");
        assert_eq!(fact.created_by, CreatedBy::Curator);
        assert!(
            fact.body.contains("[tag] data1"),
            "les tags sont rendus en préfixe de ligne : {}",
            fact.body
        );
        assert!(fact.body.contains("data2"), "{}", fact.body);
        assert!(
            fact.description.contains("2 entries"),
            "{}",
            fact.description
        );

        assert!(local_dir.join("workflow.txt.legacy").exists());
        assert!(!local_dir.join("workflow.txt").exists());

        let user = FactStore::new(user_facts_dir());
        let global_fact = user
            .get(&FactType::Reference, "prefs")
            .expect("catégorie globale importée en scope user");
        assert!(global_fact.body.contains("toujours répondre en français"));
        assert!(global_dir.join("prefs.txt.legacy").exists());

        let mut edited = fact;
        edited.body = "édité après migration".to_string();
        project.write(&edited).unwrap();

        migrate_legacy_txt_memory(&repo);

        assert_eq!(
            project
                .get(&FactType::Reference, "workflow")
                .expect("fait toujours là")
                .body,
            "édité après migration",
            "le second passage ignore les .txt.legacy"
        );
    })
}

/// The legacy extension wrote its `.txt` into the very dir the fact store owns:
/// migration redacts what lands in the project scope and never touches the
/// facts (`*.md`) or the generated index living next to them.
#[test]
fn legacy_txt_migration_redacts_project_scope_and_spares_md_facts() {
    with_scope_root(|root| {
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let facts_dir = project_facts_dir(&repo);
        let store = FactStore::new(facts_dir.clone());
        store
            .write(&curated_fact(
                FactType::Decision,
                "garde",
                "fait déjà curé",
                "corps existant",
            ))
            .unwrap();
        std::fs::write(
            facts_dir.join("secrets.txt"),
            "api_key: sk-123456789012345678\n",
        )
        .unwrap();

        migrate_legacy_txt_memory(&repo);

        let migrated = store
            .get(&FactType::Reference, "secrets")
            .expect("catégorie importée");
        assert!(
            !migrated.body.contains("sk-123456789012345678"),
            "le secret est masqué avant d'atterrir dans le repo : {}",
            migrated.body
        );
        assert!(
            store.get(&FactType::Decision, "garde").is_some(),
            "les faits md existants survivent"
        );
        assert!(facts_dir.join("MEMORY.md").exists());
        assert!(!facts_dir.join("MEMORY.md.legacy").exists());
        assert!(!facts_dir.join("decision-garde.md.legacy").exists());
    })
}

/// A `/remember` note and a legacy `.txt` category can land on the same slug.
/// The user's own fact wins: the import is skipped, and the `.txt` is still
/// renamed so its content stays recoverable next to the fact.
#[test]
fn legacy_txt_import_never_overwrites_a_user_fact() {
    with_scope_root(|root| {
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let facts_dir = project_facts_dir(&repo);
        let store = FactStore::new(facts_dir.clone());

        let mut mine = curated_fact(
            FactType::Reference,
            "workflow",
            "ce que j'ai mémorisé moi-même",
            "corps écrit par l'utilisateur",
        );
        mine.created_by = CreatedBy::User;
        store.write(&mine).unwrap();

        std::fs::write(facts_dir.join("workflow.txt"), "entrée héritée\n").unwrap();

        migrate_legacy_txt_memory(&repo);

        let kept = store
            .get(&FactType::Reference, "workflow")
            .expect("le fait de l'utilisateur reste en place");
        assert_eq!(kept.created_by, CreatedBy::User);
        assert_eq!(kept.body, "corps écrit par l'utilisateur");
        assert!(
            facts_dir.join("workflow.txt.legacy").exists(),
            "le .txt est renommé : son contenu reste récupérable"
        );
        assert!(!facts_dir.join("workflow.txt").exists());
    })
}

/// End-to-end over two sessions, disk only: "session 1" writes a curated fact
/// and rebuilds the index, "session 2" does nothing but splice. No process
/// state is shared between the halves — the fact travels through its md file
/// and the derived index, which is the whole point of a portable memory.
#[test]
fn fact_written_in_session_one_is_recalled_in_session_two() {
    with_scope_root(|root| {
        let working_dir = root.join("two-sessions");
        std::fs::create_dir_all(&working_dir).unwrap();

        let mut fact = curated_fact(
            FactType::Decision,
            "choix-provider",
            "choix du provider : le curateur tourne sur le modèle rapide",
            "session 1 a tranché le choix du provider : la curation passe par le modèle rapide",
        );
        fact.session = "session-one".to_string();

        let project = FactStore::new(project_facts_dir(&working_dir));
        project.write(&fact).unwrap();
        let user = FactStore::new(user_facts_dir());
        FactIndex::open(&fact_index_path(&working_dir))
            .unwrap()
            .rebuild_if_stale(&[("project", &project), ("user", &user)])
            .unwrap();

        let (recalled, _) =
            splice_memory_block("SYS", "session-two", "choix provider", &working_dir);

        assert!(recalled.starts_with("SYS"), "{recalled}");
        assert!(
            recalled.contains(
                "[decision] choix du provider : le curateur tourne sur le modèle rapide \
                 — session 1 a tranché"
            ),
            "session 2 recalls what session 1 left on disk:\n{recalled}"
        );
        assert!(
            !recalled.contains("KAJI memory"),
            "session 2 owns no journal entry: the recall is the curated fact alone:\n{recalled}"
        );
    })
}

/// Records the system prompt of every provider call, standing in for the model
/// so a full turn can be driven on either agent loop.
#[derive(Default)]
struct RecordingProvider {
    system_prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl Provider for RecordingProvider {
    fn get_name(&self) -> &str {
        "recording"
    }

    async fn stream(
        &self,
        _model_config: &ModelConfig,
        system: &str,
        _messages: &[Message],
        _tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        self.system_prompts.lock().unwrap().push(system.to_string());
        Ok(stream_from_single_message(
            Message::assistant().with_text("acquitté"),
            ProviderUsage::new("recording".to_string(), Usage::default()),
        ))
    }
}

/// Marker of the memory splice inside a system prompt: everything from there on
/// is what the two agent loops must agree on.
const FACTS_HEADER: &str = "## Memorized facts";

/// Run one full turn on the loop `state_machine` selects and return the memory
/// block the provider saw, with the generated session id normalized so two runs
/// can be compared byte for byte.
async fn memory_block_seen_by_the_loop(state_machine: Option<&str>) -> String {
    let tmp = tempfile::tempdir().unwrap();
    let _guard = env_lock::lock_env([
        ("KAJI_PATH_ROOT", Some(tmp.path().to_str().unwrap())),
        ("KAJI_MEMORY_DIR", None),
        ("KAJI_STATE_MACHINE", state_machine),
    ]);
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let _cwd = Cwd::moved_to(&workspace);
    let working_dir = std::env::current_dir().unwrap();

    FactStore::new(project_facts_dir(&working_dir))
        .write(&curated_fact(
            FactType::Decision,
            "cache-ttl",
            "le cache expire au bout de 60s",
            "le TTL du cache est fixé à 60 secondes",
        ))
        .unwrap();
    SessionMemory::for_project("earlier-session", &working_dir).remember(
        "le cache doit être vidé à la main",
        &["cache"],
        None,
    );

    let data_dir = tmp.path().join("agent");
    let session_manager = Arc::new(SessionManager::new(data_dir.clone()));
    let agent = Agent::with_config(AgentConfig::new(
        session_manager.clone(),
        Arc::new(PermissionManager::new(data_dir)),
        None,
        KajiMode::default(),
        true,
        KajiPlatform::KajiCli,
    ));
    let session = session_manager
        .create_session(
            working_dir,
            "memory-parity".to_string(),
            SessionType::Hidden,
            KajiMode::default(),
        )
        .await
        .unwrap();
    let provider = Arc::new(RecordingProvider::default());
    agent
        .update_provider(
            provider.clone(),
            ModelConfig::new("mock-model"),
            &session.id,
        )
        .await
        .unwrap();

    let stream = agent
        .reply(
            Message::user().with_text("combien de temps vit le cache ?"),
            SessionConfig {
                id: session.id.clone(),
                schedule_id: None,
                max_turns: Some(2),
                retry_config: None,
            },
            None,
        )
        .await
        .unwrap();
    tokio::pin!(stream);
    while stream.next().await.is_some() {}

    let system = provider
        .system_prompts
        .lock()
        .unwrap()
        .first()
        .cloned()
        .expect("the turn must reach the provider");
    let (_, block) = system.split_once(FACTS_HEADER).unwrap_or_else(|| {
        let tail: String = system
            .chars()
            .skip(system.chars().count().saturating_sub(400))
            .collect();
        panic!("no memory block at the end of the system prompt:\n…{tail}")
    });
    format!("{FACTS_HEADER}{block}").replace(&session.id, "SESSION")
}

/// `/remember` is answered by the command layer on both loops, never by the
/// model: under `KAJI_STATE_MACHINE=1` the note has to land on disk and the
/// provider has to stay untouched, or the note is silently sent to the LLM as a
/// plain prompt and nothing is memorized.
#[tokio::test]
async fn remember_writes_the_fact_without_reaching_the_provider_on_the_state_machine() {
    let tmp = tempfile::tempdir().unwrap();
    let _guard = env_lock::lock_env([
        ("KAJI_PATH_ROOT", Some(tmp.path().to_str().unwrap())),
        ("KAJI_MEMORY_DIR", None),
        ("KAJI_STATE_MACHINE", Some("1")),
    ]);
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let _cwd = Cwd::moved_to(&workspace);
    let working_dir = std::env::current_dir().unwrap();

    let data_dir = tmp.path().join("agent");
    let session_manager = Arc::new(SessionManager::new(data_dir.clone()));
    let agent = Agent::with_config(AgentConfig::new(
        session_manager.clone(),
        Arc::new(PermissionManager::new(data_dir)),
        None,
        KajiMode::default(),
        true,
        KajiPlatform::KajiCli,
    ));
    let session = session_manager
        .create_session(
            working_dir.clone(),
            "remember-state-machine".to_string(),
            SessionType::Hidden,
            KajiMode::default(),
        )
        .await
        .unwrap();
    let provider = Arc::new(RecordingProvider::default());
    agent
        .update_provider(
            provider.clone(),
            ModelConfig::new("mock-model"),
            &session.id,
        )
        .await
        .unwrap();

    let stream = agent
        .reply(
            Message::user().with_text("/remember decision: le cache expire au bout de 60s"),
            SessionConfig {
                id: session.id.clone(),
                schedule_id: None,
                max_turns: Some(2),
                retry_config: None,
            },
            None,
        )
        .await
        .unwrap();
    tokio::pin!(stream);
    while stream.next().await.is_some() {}

    assert!(
        provider.system_prompts.lock().unwrap().is_empty(),
        "/remember costs the turn nothing: the provider must never be called"
    );
    let fact = FactStore::new(project_facts_dir(&working_dir))
        .get(&FactType::Decision, "le-cache-expire-au-bout-de-60s")
        .expect("the state machine writes the /remember note to disk");
    assert_eq!(fact.created_by, CreatedBy::User);
    assert_eq!(fact.session, session.id);
}

/// AGENTS.md parity (spec S6): the legacy loop and the state machine feed the
/// provider the very same memory block for the same turn — same curated facts,
/// same raw journal, same order.
#[tokio::test]
async fn both_agent_loops_splice_the_same_memory_block() {
    let legacy = memory_block_seen_by_the_loop(None).await;
    let state_machine = memory_block_seen_by_the_loop(Some("1")).await;

    assert!(
        legacy.contains("[decision] le cache expire au bout de 60s"),
        "the curated fact must reach the provider:\n{legacy}"
    );
    assert!(
        legacy.contains("KAJI memory") && legacy.contains("vidé à la main"),
        "the raw journal must reach it too:\n{legacy}"
    );
    assert!(
        !legacy.contains("combien de temps vit le cache"),
        "the prompt being answered is not recalled as a memory:\n{legacy}"
    );
    assert_eq!(
        legacy, state_machine,
        "both agent loops must splice the same memory block"
    );
}
