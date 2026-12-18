use lru::LruCache;
use rmcp::model::Tool;
use std::borrow::Cow;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use tiktoken_rs::CoreBPE;
use tokio::sync::OnceCell;

use crate::conversation::message::Message;

static TOKENIZER: OnceCell<Arc<CoreBPE>> = OnceCell::const_new();

const MAX_TOKEN_CACHE_SIZE: usize = 1_024;

pub struct TokenCounter {
    tokenizer: Arc<CoreBPE>,
    token_cache: Mutex<LruCache<TokenCacheKey, usize>>,
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct TokenCacheKey {
    len: usize,
    hash: [u8; 32],
}

impl TokenCacheKey {
    fn from_text(text: &str) -> Self {
        Self {
            len: text.len(),
            hash: *blake3::hash(text.as_bytes()).as_bytes(),
        }
    }
}

impl TokenCounter {
    pub async fn new() -> Result<Self, String> {
        let tokenizer = get_tokenizer().await?;
        let cache_capacity =
            NonZeroUsize::new(MAX_TOKEN_CACHE_SIZE).expect("token cache capacity must be non-zero");
        Ok(Self {
            tokenizer,
            token_cache: Mutex::new(LruCache::new(cache_capacity)),
        })
    }

    pub fn count_tokens(&self, text: &str) -> usize {
        let cache_key = TokenCacheKey::from_text(text);
        if let Some(count) = self
            .token_cache
            .lock()
            .expect("token cache mutex poisoned")
            .get(&cache_key)
            .copied()
        {
            return count;
        }

        let tokens = self.tokenizer.encode_with_special_tokens(text);
        let count = tokens.len();

        self.token_cache
            .lock()
            .expect("token cache mutex poisoned")
            .put(cache_key, count);
        count
    }

    /// Tools reach the model as their JSON schema, so they are counted as the
    /// OpenAI function definition a provider sends.
    pub fn count_tokens_for_tools(&self, tools: &[Tool]) -> usize {
        tools
            .iter()
            .map(|tool| {
                let sent = serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.input_schema,
                    }
                });
                self.count_tokens(&sent.to_string())
            })
            .sum()
    }

    pub fn count_chat_tokens(
        &self,
        system_prompt: &str,
        messages: &[Message],
        tools: &[Tool],
    ) -> usize {
        let tokens_per_message = 4;
        let mut num_tokens = 0;

        if !system_prompt.is_empty() {
            num_tokens += self.count_tokens(system_prompt) + tokens_per_message;
        }

        for message in messages {
            if !message.metadata.agent_visible {
                continue;
            }
            num_tokens += tokens_per_message;
            num_tokens += counted_texts(message)
                .map(|text| self.count_tokens(&text))
                .sum::<usize>();
        }

        if !tools.is_empty() {
            num_tokens += self.count_tokens_for_tools(tools);
        }

        num_tokens += 3; // Reply primer

        num_tokens
    }

    pub fn count_everything(
        &self,
        system_prompt: &str,
        messages: &[Message],
        tools: &[Tool],
        resources: &[String],
    ) -> usize {
        let mut num_tokens = self.count_chat_tokens(system_prompt, messages, tools);

        if !resources.is_empty() {
            for resource in resources {
                num_tokens += self.count_tokens(resource);
            }
        }
        num_tokens
    }

    pub fn clear_cache(&self) {
        self.token_cache
            .lock()
            .expect("token cache mutex poisoned")
            .clear();
    }

    pub fn cache_size(&self) -> usize {
        self.token_cache
            .lock()
            .expect("token cache mutex poisoned")
            .len()
    }
}

/// The text of each block [`TokenCounter::count_chat_tokens`] counts.
fn counted_texts(message: &Message) -> impl Iterator<Item = Cow<'_, str>> {
    message.content.iter().filter_map(|content| {
        if let Some(text) = content.as_text() {
            Some(Cow::Borrowed(text))
        } else if let Some(tool_request) = content.as_tool_request() {
            let tool_call = tool_request.tool_call.as_ref().ok()?;
            Some(Cow::Owned(format!(
                "{}:{}:{:?}",
                tool_request.id, tool_call.name, tool_call.arguments
            )))
        } else {
            content.as_tool_response_text().map(Cow::Owned)
        }
    })
}

/// Never less than `count_chat_tokens("", messages, &[])`, and computed
/// without the tokenizer, whose first build takes a quarter of a second and
/// tens of megabytes: a BPE token always covers at least one byte, so a text
/// never has more tokens than bytes.
pub fn chat_tokens_upper_bound<'a>(messages: impl IntoIterator<Item = &'a Message>) -> usize {
    const MESSAGE_AND_PRIMER_TOKENS: usize = 7;
    messages
        .into_iter()
        .map(|message| {
            MESSAGE_AND_PRIMER_TOKENS + counted_texts(message).map(|text| text.len()).sum::<usize>()
        })
        .sum()
}

/// Synchronous token estimate using the same tokenizer and encoding call as
/// [`TokenCounter::count_tokens`], for callers that can't await the shared
/// `TokenCounter` (e.g. rendering skill content outside an async context).
/// Building `o200k_base()` costs tens of milliseconds, so on the cold path
/// (nothing has initialized `TOKENIZER` yet — e.g. no prior async
/// `create_token_counter()` call in this process) the freshly-built
/// tokenizer is written back into the shared `OnceCell` via the synchronous
/// `set`, so later calls — sync or async — reuse it instead of rebuilding it
/// every time. `set` losing a race to a concurrent initializer is harmless:
/// this call still returns a correct (locally-built) result, and the shared
/// cell ends up populated by whichever caller won either way.
pub fn count_tokens_sync(text: &str) -> usize {
    let tokenizer = match TOKENIZER.get() {
        Some(tokenizer) => tokenizer.clone(),
        None => {
            let built = Arc::new(
                tiktoken_rs::o200k_base().expect("Failed to initialize o200k_base tokenizer"),
            );
            let _ = TOKENIZER.set(built.clone());
            built
        }
    };
    tokenizer.encode_with_special_tokens(text).len()
}

async fn get_tokenizer() -> Result<Arc<CoreBPE>, String> {
    Ok(TOKENIZER
        .get_or_init(|| async {
            let bpe = tiktoken_rs::o200k_base().expect("Failed to initialize o200k_base tokenizer");
            Arc::new(bpe)
        })
        .await
        .clone())
}

pub async fn create_token_counter() -> Result<TokenCounter, String> {
    TokenCounter::new().await
}

#[cfg(test)]
mod tests {
    use super::*;

    // `TOKENIZER` is a process-global `OnceCell` shared with every other test
    // in this binary, so this can't prove the cold path only rebuilds once
    // in true isolation (another test's `create_token_counter().await` may
    // have already warmed it). It does assert the fix's actual
    // post-condition: after `count_tokens_sync`, the shared cell is
    // populated, and it stays the *same* tokenizer instance across repeated
    // calls (no rebuild-per-call). Before the fix, the fallback branch never
    // wrote back to `TOKENIZER`, so on a cold cell this would have rebuilt a
    // fresh `CoreBPE` on every single call.
    #[test]
    fn count_tokens_sync_populates_and_reuses_the_shared_tokenizer() {
        assert!(count_tokens_sync("warm the shared cache") > 0);
        let first = TOKENIZER
            .get()
            .cloned()
            .expect("cache populated after first call");

        assert!(count_tokens_sync("second call should reuse it") > 0);
        let second = TOKENIZER.get().cloned().expect("cache still populated");

        assert!(
            Arc::ptr_eq(&first, &second),
            "count_tokens_sync must reuse the cached tokenizer, not rebuild it per call"
        );
    }

    /// Measured on real requests: the provider's prompt_tokens matched the
    /// o200k count of the tool JSON as sent (within 1.3%), while the old
    /// per-field heuristic reported 2 135 tokens for 3 952 sent.
    #[tokio::test]
    async fn tools_are_counted_as_the_schema_json_the_provider_receives() {
        let counter = create_token_counter().await.unwrap();
        let schema = serde_json::json!({
            "type": "object",
            "required": ["edits"],
            "properties": {
                "edits": {
                    "type": "array",
                    "description": "Edits to apply in order.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "before": {"type": "string", "description": "Exact text to replace."},
                            "after": {"type": "string", "description": "Replacement text."}
                        }
                    }
                }
            }
        });
        let tool = Tool::new(
            "edit",
            "Apply edits to a file.",
            schema.as_object().unwrap().clone(),
        );
        let sent = kaji_providers::formats::openai::format_tools(std::slice::from_ref(&tool))
            .unwrap()
            .remove(0)
            .to_string();

        assert_eq!(
            counter.count_tokens_for_tools(&[tool]),
            counter.count_tokens(&sent)
        );
    }

    #[tokio::test]
    async fn test_token_caching() {
        let counter = create_token_counter().await.unwrap();

        let text = "This is a test for caching functionality";

        let count1 = counter.count_tokens(text);
        assert_eq!(counter.cache_size(), 1);

        let count2 = counter.count_tokens(text);
        assert_eq!(count1, count2);
        assert_eq!(counter.cache_size(), 1);

        let count3 = counter.count_tokens("Different text");
        assert_eq!(counter.cache_size(), 2);
        assert_ne!(count1, count3);
    }

    #[tokio::test]
    async fn test_cache_management() {
        let counter = create_token_counter().await.unwrap();

        counter.count_tokens("First text");
        counter.count_tokens("Second text");
        counter.count_tokens("Third text");

        assert_eq!(counter.cache_size(), 3);

        counter.clear_cache();
        assert_eq!(counter.cache_size(), 0);

        let count = counter.count_tokens("First text");
        assert!(count > 0);
        assert_eq!(counter.cache_size(), 1);
    }

    #[tokio::test]
    async fn test_concurrent_token_counter_creation() {
        let handles: Vec<_> = (0..10)
            .map(|_| tokio::spawn(async { create_token_counter().await.unwrap() }))
            .collect();

        let counters: Vec<_> = futures::future::join_all(handles)
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        let text = "Test concurrent creation";
        let expected_count = counters[0].count_tokens(text);

        for counter in &counters {
            assert_eq!(counter.count_tokens(text), expected_count);
        }
    }

    #[tokio::test]
    async fn test_cache_eviction_behavior() {
        let counter = create_token_counter().await.unwrap();

        let mut cached_texts = Vec::new();
        for i in 0..=MAX_TOKEN_CACHE_SIZE {
            let text = format!("Test string number {}", i);
            counter.count_tokens(&text);
            cached_texts.push(text);
        }

        assert_eq!(counter.cache_size(), MAX_TOKEN_CACHE_SIZE);

        let recent_text = &cached_texts[cached_texts.len() - 1];
        let start_size = counter.cache_size();

        counter.count_tokens(recent_text);
        assert_eq!(counter.cache_size(), start_size);
    }

    #[tokio::test]
    async fn test_concurrent_cache_operations() {
        let counter = std::sync::Arc::new(create_token_counter().await.unwrap());

        let handles: Vec<_> = (0..20)
            .map(|i| {
                let counter_clone = counter.clone();
                tokio::spawn(async move {
                    let text = format!("Concurrent test {}", i % 5);
                    counter_clone.count_tokens(&text)
                })
            })
            .collect();

        let results: Vec<_> = futures::future::join_all(handles)
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        for result in results {
            assert!(result > 0);
        }

        assert!(counter.cache_size() > 0);
        assert!(counter.cache_size() <= MAX_TOKEN_CACHE_SIZE);
    }

    #[tokio::test]
    async fn the_upper_bound_never_falls_below_the_count() {
        let counter = create_token_counter().await.unwrap();
        let messages = vec![
            Message::user().with_text("Hello, how are you?"),
            Message::user().with_text("日本語のテキスト 🎉 and émojis"),
            Message::assistant().with_tool_request(
                "call_1",
                Ok(
                    rmcp::model::CallToolRequestParams::new("developer__shell").with_arguments(
                        serde_json::json!({"command": "ls -la"})
                            .as_object()
                            .cloned()
                            .unwrap(),
                    ),
                ),
            ),
            Message::user().with_tool_response(
                "call_1",
                Ok(rmcp::model::CallToolResult::success(vec![
                    rmcp::model::ContentBlock::text("total 0\n-rw-r--r-- a.txt"),
                ])),
            ),
            Message::user(),
        ];
        for message in &messages {
            let one = std::slice::from_ref(message);
            assert!(
                chat_tokens_upper_bound(one) >= counter.count_chat_tokens("", one, &[]),
                "{message:?}"
            );
        }
        assert!(
            chat_tokens_upper_bound(&messages) >= counter.count_chat_tokens("", &messages, &[])
        );
    }
}
