use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::agents::state_machine::event_stream;
use crate::agents::AgentEvent;
use crate::conversation::message::Message;
use crate::replay::idgen::default_idgen;

/// The lock stands for the session store's write lock: the run takes it right
/// after emitting, as `apply` opens its transaction right after a step emits,
/// and the consumer takes it for every event, as the event-log envelope does.
#[tokio::test]
async fn the_consumer_never_handles_an_event_while_the_run_holds_a_lock() {
    let store = Arc::new(Mutex::new(()));
    let run_store = store.clone();
    let stream = event_stream(
        CancellationToken::new(),
        default_idgen(),
        move |emit| async move {
            for text in ["first", "second"] {
                emit.message(Message::assistant().with_text(text)).await;
                let _transaction = run_store.lock().await;
                tokio::task::yield_now().await;
            }
            Ok(())
        },
    );
    tokio::pin!(stream);
    let mut texts = Vec::new();
    while let Some(event) = stream.next().await {
        let AgentEvent::Message(message) = event.unwrap() else {
            panic!("only messages are emitted");
        };
        drop(
            tokio::time::timeout(Duration::from_secs(5), store.lock())
                .await
                .expect("the run must not hold the lock while its event is handled"),
        );
        texts.push(message.as_concat_text());
    }
    assert_eq!(texts, ["first", "second"]);
}

#[tokio::test]
async fn a_failed_run_ends_the_stream_with_its_error_after_its_events() {
    let stream = event_stream(
        CancellationToken::new(),
        default_idgen(),
        |emit| async move {
            emit.message(Message::assistant().with_text("before")).await;
            Err(anyhow::anyhow!("run failed"))
        },
    );
    let events: Vec<_> = stream.collect().await;
    assert!(matches!(&events[0], Ok(AgentEvent::Message(_))));
    assert_eq!(events[1].as_ref().unwrap_err().to_string(), "run failed");
    assert_eq!(events.len(), 2);
}
