//! The KAJI memory recall query must be read off the repaired conversation, as
//! the legacy loop does in `Agent::prepare_reply_context`: `fix_conversation`
//! merges consecutive user messages, so the query spans both of them instead of
//! only the last raw one.

use anyhow::Result;

use super::calculator_extension::{value, ADD};
use super::pipeline::test_pipeline;
use crate::conversation::message::Message;
use crate::kaji::SessionMemory;

#[tokio::test]
async fn recall_query_spans_merged_user_messages_like_the_legacy_loop() -> Result<()> {
    const FACT: &str = "quokka-handoff staging cluster eu-west-3";

    let (pipeline, api) = test_pipeline().await?;
    let working_dir = pipeline.session().await?.working_dir;
    SessionMemory::for_project("memory-parity-fixture", &working_dir).remember(
        FACT,
        &["quokka"],
        None,
    );

    pipeline
        .seed([
            Message::user().with_text("quokka"),
            Message::user().with_text("narwhal"),
        ])
        .await?;
    api.on("narwhal").reply("acknowledged");

    pipeline.resume().await?;

    assert!(
        api.calls()[0].system_contains(FACT),
        "recall must use the merged user text, not the last raw message"
    );

    Ok(())
}

#[tokio::test]
async fn turn_context_events_stay_out_of_memory_and_the_system_prompt() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    api.on("tally the pelican crates").call(ADD, value(1));
    api.on("result: 1").reply("The total is 1");

    pipeline.run(["tally the pelican crates"]).await?;

    let session_id = pipeline.session().await?.id;
    let stored: Vec<_> = SessionMemory::load(&session_id)
        .list()
        .into_iter()
        .filter(|entry| entry.session_id == session_id)
        .map(|entry| entry.body)
        .collect();
    assert!(
        stored.iter().all(|body| !body.contains("<turn-context>")),
        "harness context must not be journaled as a user instruction: {stored:?}"
    );

    // The memory store is shared by the whole test process, so concurrent tests
    // may legitimately change the recalled block: only the turn-context bytes
    // are asserted absent.
    let calls = api.calls();
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .iter()
            .all(|call| !call.system_contains("<current-time>")),
        "turn-context events must not be recalled into the system prompt"
    );

    Ok(())
}
