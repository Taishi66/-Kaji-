//! A session may change model, and provider, at any point: every history one
//! provider family leaves behind must reach every other family's request
//! formatter as a request that formatter's server accepts. Each cell of the
//! matrix is (history produced by family A, scenario) x (formatter of family
//! B): the history goes through the exact outbound path of a call, then
//! through the formatter, then through a strict checker of B's wire. The raw
//! history, before any repair, must also format without panicking.

use std::collections::BTreeSet;
use std::panic::{catch_unwind, AssertUnwindSafe};

use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, ErrorCode, ErrorData};
use serde_json::{json, Value};

use super::wire_check::{
    anthropic_violations, databricks_violations, google_violations, openai_violations,
    responses_violations, snowflake_violations, toolless_violations,
};
use crate::conversation::message::{Message, ProviderMetadata};
use kaji_providers::formats::{anthropic, databricks, openai, openai_responses, snowflake};
use kaji_providers::images::ImageFormat;
use kaji_providers::model::ModelConfig;

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/// Every request formatter a session can switch to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Target {
    Anthropic,
    OpenAiChat,
    OpenAiResponses,
    Google,
    Databricks,
    Snowflake,
    OpenRouter,
    VertexAnthropic,
    VertexGoogle,
    Toolshim,
    #[cfg(feature = "aws-providers")]
    Bedrock,
}

const TARGETS: &[Target] = &[
    Target::Anthropic,
    Target::OpenAiChat,
    Target::OpenAiResponses,
    Target::Google,
    Target::Databricks,
    Target::Snowflake,
    Target::OpenRouter,
    Target::VertexAnthropic,
    Target::VertexGoogle,
    Target::Toolshim,
    #[cfg(feature = "aws-providers")]
    Target::Bedrock,
];

/// Which matrix targets exercise each request format module the crates
/// register. A module missing here fails `every_registered_format_is_in_the_matrix`.
const COVERED_FORMATS: &[(&str, &str)] = &[
    ("anthropic", "Anthropic, VertexAnthropic"),
    ("databricks", "Databricks"),
    ("google", "Google, VertexGoogle"),
    (
        "ollama",
        "OpenAiChat, Toolshim: ollama re-exports the chat completions formatter",
    ),
    ("openai", "OpenAiChat, OpenRouter, Toolshim"),
    ("openai_responses", "OpenAiResponses"),
    ("snowflake", "Snowflake"),
    ("bedrock", "Bedrock (feature aws-providers)"),
    ("gcpvertexai", "VertexAnthropic, VertexGoogle"),
    ("openrouter", "OpenRouter"),
];

impl Target {
    fn provider(self) -> &'static str {
        match self {
            Target::Anthropic => "anthropic",
            Target::OpenAiChat => "openai",
            Target::OpenAiResponses => "chatgpt_codex",
            Target::Google => "google",
            Target::Databricks => "databricks",
            Target::Snowflake => "snowflake",
            Target::OpenRouter => "openrouter",
            Target::VertexAnthropic | Target::VertexGoogle => "gcp_vertex_ai",
            Target::Toolshim => "ollama",
            #[cfg(feature = "aws-providers")]
            Target::Bedrock => "aws_bedrock",
        }
    }

    fn signature(self) -> String {
        signature_of(self.provider())
    }

    fn model(self) -> ModelConfig {
        let vertex = |anthropic: bool| {
            super::gcpvertexai::KNOWN_MODELS
                .iter()
                .find(|model| {
                    super::gcpvertexai::RequestContext::new(model).is_ok_and(|context| {
                        matches!(
                            context.provider(),
                            super::gcpvertexai::ModelProvider::Anthropic
                        ) == anthropic
                            && matches!(
                                context.provider(),
                                super::gcpvertexai::ModelProvider::Anthropic
                                    | super::gcpvertexai::ModelProvider::Google
                            )
                    })
                })
                .map(|model| model.to_string())
                .unwrap_or_default()
        };
        match self {
            Target::VertexAnthropic => ModelConfig::new(&vertex(true)),
            Target::VertexGoogle => ModelConfig::new(&vertex(false)),
            Target::Toolshim => {
                let mut config = ModelConfig::new("local-model");
                config.toolshim = true;
                config
            }
            _ => ModelConfig::new(&format!("{}-model", self.provider())),
        }
    }

    /// Formats `messages` and returns what a strict server of this wire
    /// refuses in the request.
    fn violations(self, messages: &[Message]) -> Vec<String> {
        let model = self.model();
        let built =
            |result: anyhow::Result<Value>, check: &dyn Fn(&Value) -> Vec<String>| match result {
                Ok(request) => check(&request),
                Err(error) => vec![format!("request not built: {error}")],
            };
        let signature = self.signature();
        match self {
            Target::Anthropic => built(
                anthropic::create_request(
                    anthropic::ANTHROPIC_PROVIDER_NAME,
                    &model,
                    "system",
                    messages,
                    &[],
                    anthropic::AnthropicFormatOptions::default(),
                ),
                &|request| anthropic_violations(request, &signature),
            ),
            Target::OpenAiChat => built(
                openai::create_request(&model, "system", messages, &[], &ImageFormat::OpenAi, true)
                    .map_err(Into::into),
                &openai_violations,
            ),
            Target::OpenAiResponses => built(
                openai_responses::create_responses_request(&model, "system", messages, &[])
                    .map_err(Into::into),
                &responses_violations,
            ),
            Target::Google => built(
                super::google::create_request(&model, "system", messages, &[]),
                &google_violations,
            ),
            Target::Databricks => built(
                databricks::create_request(&model, "system", messages, &[], &ImageFormat::OpenAi)
                    .map_err(Into::into),
                &|request| databricks_violations(request, &signature),
            ),
            Target::Snowflake => built(
                snowflake::create_request(&model, "system", messages, &[]),
                &snowflake_violations,
            ),
            Target::OpenRouter => built(
                openai::create_request(&model, "system", messages, &[], &ImageFormat::OpenAi, true)
                    .map(|mut request| {
                        super::openrouter::add_reasoning_details_to_request(&mut request, messages);
                        request
                    })
                    .map_err(Into::into),
                &openai_violations,
            ),
            Target::VertexAnthropic => built(
                super::gcpvertexai::create_request(&model, "system", messages, &[])
                    .map(|(request, _)| request),
                &|request| anthropic_violations(request, &signature),
            ),
            Target::VertexGoogle => built(
                super::gcpvertexai::create_request(&model, "system", messages, &[])
                    .map(|(request, _)| request),
                &google_violations,
            ),
            Target::Toolshim => built(
                openai::create_request(&model, "system", messages, &[], &ImageFormat::OpenAi, true)
                    .map_err(Into::into),
                &toolless_violations,
            ),
            #[cfg(feature = "aws-providers")]
            Target::Bedrock => bedrock_violations(messages, &signature),
        }
    }

    /// The messages of a call, as the agent loops hand them to this target.
    fn outbound(self, history: &[Message]) -> Vec<Message> {
        let (view, _) = crate::agents::reply_parts::provider_view_messages(history);
        if self.model().toolshim {
            crate::providers::toolshim::convert_tool_messages_to_text(view.messages())
                .messages()
                .clone()
        } else {
            view.messages().clone()
        }
    }
}

#[cfg(feature = "aws-providers")]
fn bedrock_violations(messages: &[Message], own_signature: &str) -> Vec<String> {
    use super::bedrock::to_bedrock_message_with_caching;
    use super::wire_check::{converse_violations, ConverseBlock};
    use aws_sdk_bedrockruntime::types as bedrock;

    let built: anyhow::Result<Vec<bedrock::Message>> = messages
        .iter()
        .filter(|message| message.is_agent_visible())
        .map(|message| to_bedrock_message_with_caching(message, false))
        .collect();
    let built = match built {
        Ok(built) => built,
        Err(error) => return vec![format!("request not built: {error}")],
    };
    let read: Vec<(String, Vec<ConverseBlock>)> = built
        .iter()
        .map(|message| {
            let role = match message.role() {
                bedrock::ConversationRole::User => "user",
                bedrock::ConversationRole::Assistant => "assistant",
                _ => "unknown",
            };
            let blocks = message
                .content()
                .iter()
                .map(|block| match block {
                    bedrock::ContentBlock::Text(text) => ConverseBlock::Text(text.clone()),
                    bedrock::ContentBlock::ToolUse(tool_use) => {
                        ConverseBlock::ToolUse(tool_use.tool_use_id().to_string())
                    }
                    bedrock::ContentBlock::ToolResult(result) => {
                        ConverseBlock::ToolResult(result.tool_use_id().to_string())
                    }
                    bedrock::ContentBlock::ReasoningContent(
                        bedrock::ReasoningContentBlock::ReasoningText(text),
                    ) => ConverseBlock::Reasoning(text.signature().map(str::to_string)),
                    _ => ConverseBlock::Other,
                })
                .collect();
            (role.to_string(), blocks)
        })
        .collect();
    converse_violations(&read, own_signature)
}

fn signature_of(provider: &str) -> String {
    format!("{provider}-signature")
}

/// How a provider family writes its turns: tool call ids, reasoning, and
/// provider data riding on a tool call.
#[derive(Clone, Copy, Debug)]
struct Family {
    provider: &'static str,
    id: fn(usize) -> String,
    reasoning: Reasoning,
    call_signature: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reasoning {
    None,
    Unsigned,
    Signed,
    SignedAndRedacted,
}

const FAMILIES: &[Family] = &[
    Family {
        provider: "anthropic",
        id: |n| format!("toolu_01AbCdEfGhIjKlMn{n:02}"),
        reasoning: Reasoning::SignedAndRedacted,
        call_signature: false,
    },
    Family {
        provider: "aws_bedrock",
        id: |n| format!("tooluse_Xy9{n}AbCdEfGh"),
        reasoning: Reasoning::SignedAndRedacted,
        call_signature: false,
    },
    Family {
        provider: "databricks",
        id: |n| format!("toolu_bdrk_{n}"),
        reasoning: Reasoning::Signed,
        call_signature: false,
    },
    Family {
        provider: "openai",
        id: |n| format!("call_{n}aB3dE5fG7hI9jK1"),
        reasoning: Reasoning::None,
        call_signature: false,
    },
    Family {
        provider: "openai_compatible",
        id: |n| format!("functions.calculator__add:{n}"),
        reasoning: Reasoning::Unsigned,
        call_signature: false,
    },
    Family {
        provider: "chatgpt_codex",
        id: |n| format!("call_Rs{n}tUvWxYz0123456789"),
        reasoning: Reasoning::Unsigned,
        call_signature: false,
    },
    Family {
        provider: "google",
        id: |n| format!("3f2b8c1e-4d5a-4b6c-9e7f-00000000000{n}"),
        reasoning: Reasoning::Signed,
        call_signature: true,
    },
    Family {
        provider: "ollama",
        id: |n| format!("a1b2c3d4-e5f6-4a7b-8c9d-0e1f2a3b4c5{n}"),
        reasoning: Reasoning::Unsigned,
        call_signature: false,
    },
];

impl Family {
    fn reasoned(self, message: Message) -> Message {
        let signature = signature_of(self.provider);
        match self.reasoning {
            Reasoning::None => message,
            Reasoning::Unsigned => message.with_thinking("weighing the options", ""),
            Reasoning::Signed => message.with_thinking("weighing the options", signature),
            Reasoning::SignedAndRedacted => message
                .with_thinking("weighing the options", signature)
                .with_redacted_thinking("b3BhcXVlIHJlYXNvbmluZw=="),
        }
    }

    fn assistant(self) -> Message {
        self.reasoned(Message::assistant())
    }

    fn call(self, message: Message, id: &str, amount: i64) -> Message {
        let call = Ok(
            CallToolRequestParams::new("calculator__add").with_arguments(
                json!({ "amount": amount })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            ),
        );
        if self.call_signature {
            let mut metadata = ProviderMetadata::new();
            metadata.insert(
                "thoughtSignature".to_string(),
                json!(signature_of(self.provider)),
            );
            message.with_tool_request_with_metadata(id, call, Some(&metadata), None)
        } else {
            message.with_tool_request(id, call)
        }
    }
}

fn result(id: &str, text: &str) -> Message {
    Message::user().with_tool_response(
        id,
        Ok(CallToolResult::success(vec![ContentBlock::text(text)])),
    )
}

fn error(message: &str) -> ErrorData {
    ErrorData::new(ErrorCode::INTERNAL_ERROR, message.to_string(), None)
}

/// The worst cases a session really accumulates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Scenario {
    ParallelCalls,
    TextAndCall,
    PunctuatedIds,
    EmptyId,
    LongId,
    ReasoningOnlyMessage,
    Images,
    ErrorResult,
    CancelledCall,
    ResultAfterCompaction,
    EmptyAssistant,
    ConsecutiveUsers,
    UnparseableCall,
    UnparseableBesideValidCall,
}

const SCENARIOS: &[Scenario] = &[
    Scenario::ParallelCalls,
    Scenario::TextAndCall,
    Scenario::PunctuatedIds,
    Scenario::EmptyId,
    Scenario::LongId,
    Scenario::ReasoningOnlyMessage,
    Scenario::Images,
    Scenario::ErrorResult,
    Scenario::CancelledCall,
    Scenario::ResultAfterCompaction,
    Scenario::EmptyAssistant,
    Scenario::ConsecutiveUsers,
    Scenario::UnparseableCall,
    Scenario::UnparseableBesideValidCall,
];

impl Scenario {
    fn history(self, family: Family) -> Vec<Message> {
        let id = family.id;
        let single = |call_id: &str| {
            vec![
                family.call(family.assistant(), call_id, 1),
                result(call_id, "1"),
                family.assistant().with_text("added"),
            ]
        };
        let middle = match self {
            Scenario::ParallelCalls => {
                let (a, b, c) = (id(0), id(1), id(2));
                let calls = [a.as_str(), b.as_str(), c.as_str()]
                    .iter()
                    .enumerate()
                    .fold(
                        family.assistant().with_text("adding three"),
                        |m, (n, id)| family.call(m, id, n as i64),
                    );
                vec![
                    calls,
                    Message::user()
                        .with_tool_response(
                            &a,
                            Ok(CallToolResult::success(vec![ContentBlock::text("0")])),
                        )
                        .with_tool_response(
                            &b,
                            Ok(CallToolResult::success(vec![ContentBlock::text("1")])),
                        )
                        .with_tool_response(
                            &c,
                            Ok(CallToolResult::success(vec![ContentBlock::text("2")])),
                        ),
                    family.assistant().with_text("all three added"),
                ]
            }
            Scenario::TextAndCall => vec![
                family.call(family.assistant().with_text("let me add"), &id(0), 1),
                result(&id(0), "1"),
                family.assistant().with_text("added"),
            ],
            Scenario::PunctuatedIds => ["calc.add:0", "ns/tool call#1", "x:y.z"]
                .iter()
                .flat_map(|call_id| single(*call_id))
                .collect(),
            Scenario::EmptyId => single(""),
            Scenario::LongId => single(&format!("call_{}", "Ab9".repeat(40))),
            Scenario::ReasoningOnlyMessage => vec![
                family.assistant(),
                family.assistant().with_text("thought it through"),
            ],
            Scenario::Images => vec![
                Message::user()
                    .with_text("look at this")
                    .with_image(PNG, "image/png"),
                family.call(family.assistant(), &id(0), 1),
                Message::user().with_tool_response(
                    id(0),
                    Ok(CallToolResult::success(vec![
                        ContentBlock::text("screenshot"),
                        ContentBlock::image(PNG.to_string(), "image/png".to_string()),
                    ])),
                ),
                family.assistant().with_text("seen"),
            ],
            Scenario::ErrorResult => vec![
                family.call(family.assistant(), &id(0), 1),
                Message::user().with_tool_response(id(0), Err(error("tool failed"))),
                family.assistant().with_text("it failed"),
            ],
            Scenario::CancelledCall => vec![
                family.call(family.assistant().with_text("adding"), &id(0), 1),
                Message::user().with_text("stop, do something else"),
            ],
            Scenario::ResultAfterCompaction => vec![
                Message::user().with_text("summary of the earlier conversation"),
                result(&id(0), "1"),
                family.assistant().with_text("continuing"),
            ],
            Scenario::EmptyAssistant => vec![
                Message::assistant(),
                Message::assistant().with_text(""),
                Message::user().with_text("hello?"),
            ],
            Scenario::ConsecutiveUsers => vec![
                Message::user().with_text("first"),
                Message::user().with_text("second"),
                family.assistant().with_text("both read"),
            ],
            Scenario::UnparseableCall => vec![
                family
                    .assistant()
                    .with_tool_request(id(0), Err(error("arguments are not JSON"))),
                Message::user().with_tool_response(id(0), Err(error("arguments are not JSON"))),
                family.assistant().with_text("retrying"),
            ],
            Scenario::UnparseableBesideValidCall => vec![
                family.call(
                    family
                        .assistant()
                        .with_tool_request(id(0), Err(error("arguments are not JSON"))),
                    &id(1),
                    1,
                ),
                Message::user()
                    .with_tool_response(id(0), Err(error("arguments are not JSON")))
                    .with_tool_response(
                        id(1),
                        Ok(CallToolResult::success(vec![ContentBlock::text("1")])),
                    ),
                family.assistant().with_text("one of two"),
            ],
        };
        let mut history = vec![Message::user().with_text("start")];
        history.extend(middle);
        history.push(Message::user().with_text("next"));
        history
    }
}

/// Cells still red, each tied to an open defect. Shrinks with every fix;
/// a cell that turns red, or turns green without leaving this list, fails
/// the matrix.
fn known_red(target: Target, family: &Family, scenario: Scenario) -> bool {
    use Scenario::*;
    let signed = matches!(
        family.reasoning,
        Reasoning::Signed | Reasoning::SignedAndRedacted
    );
    let checks_signatures = matches!(
        target,
        Target::Anthropic | Target::VertexAnthropic | Target::Databricks
    );
    #[cfg(feature = "aws-providers")]
    let checks_signatures = checks_signatures || target == Target::Bedrock;
    let foreign_signature = checks_signatures
        && signed
        && family.provider != target.provider()
        && scenario != EmptyAssistant;
    let chat_ids = matches!(target, Target::OpenAiChat | Target::OpenRouter)
        && matches!(scenario, EmptyId | LongId);
    let databricks_ids = target == Target::Databricks && matches!(scenario, EmptyId | LongId);
    let responses_empty_id = target == Target::OpenAiResponses && scenario == EmptyId;
    let responses_unparseable = target == Target::OpenAiResponses
        && matches!(scenario, UnparseableCall | UnparseableBesideValidCall);
    let google_unparseable = matches!(target, Target::Google | Target::VertexGoogle)
        && matches!(scenario, UnparseableCall | UnparseableBesideValidCall);
    #[cfg(feature = "aws-providers")]
    let bedrock_ids = target == Target::Bedrock
        && (matches!(scenario, PunctuatedIds | EmptyId | LongId)
            || family.provider == "openai_compatible"
                && matches!(
                    scenario,
                    ParallelCalls
                        | TextAndCall
                        | Images
                        | ErrorResult
                        | UnparseableCall
                        | UnparseableBesideValidCall
                ));
    #[cfg(not(feature = "aws-providers"))]
    let bedrock_ids = false;
    foreign_signature
        || chat_ids
        || databricks_ids
        || responses_empty_id
        || responses_unparseable
        || google_unparseable
        || bedrock_ids
}

#[test]
fn every_history_reaches_every_formatter_as_an_accepted_request() {
    let mut unexpected = Vec::new();
    let mut cells = 0;
    let mut red = 0;
    for &target in TARGETS {
        for family in FAMILIES {
            for &scenario in SCENARIOS {
                cells += 1;
                let history = scenario.history(*family);
                let raw = catch_unwind(AssertUnwindSafe(|| target.violations(&history)));
                let mut violations = match raw {
                    Ok(_) => Vec::new(),
                    Err(_) => vec!["formatting the raw history panicked".to_string()],
                };
                let outbound = target.outbound(&history);
                match catch_unwind(AssertUnwindSafe(|| target.violations(&outbound))) {
                    Ok(found) => violations.extend(found),
                    Err(_) => violations.push("formatting the outbound history panicked".into()),
                }
                if !violations.is_empty() {
                    red += 1;
                }
                let expected = known_red(target, family, scenario);
                if violations.is_empty() == expected {
                    unexpected.push(format!(
                        "{target:?} <- {} {scenario:?}: {}",
                        family.provider,
                        if expected {
                            "green but listed as known red".to_string()
                        } else {
                            violations.join("; ")
                        }
                    ));
                }
            }
        }
    }
    assert!(
        unexpected.is_empty(),
        "{} of {cells} cells unexpected ({red} red):\n{}",
        unexpected.len(),
        unexpected.join("\n")
    );
}

fn registered_format_modules() -> BTreeSet<String> {
    [
        include_str!("../../../../kaji-provider-types/src/formats.rs"),
        include_str!("mod.rs"),
    ]
    .iter()
    .flat_map(|source| source.lines())
    .filter_map(|line| line.trim().strip_prefix("pub mod "))
    .map(|rest| rest.trim_end_matches(['{', ';', ' ']).trim().to_string())
    .collect()
}

#[test]
fn every_registered_format_is_in_the_matrix() {
    let covered: BTreeSet<String> = COVERED_FORMATS
        .iter()
        .map(|(module, _)| module.to_string())
        .collect();
    let registered = registered_format_modules();
    assert!(
        registered.contains("anthropic") && registered.contains("bedrock"),
        "the format inventory could not be read: {registered:?}"
    );
    assert_eq!(
        registered.difference(&covered).collect::<Vec<_>>(),
        Vec::<&String>::new(),
        "request format modules with no target in the switch matrix"
    );
    assert_eq!(
        covered.difference(&registered).collect::<Vec<_>>(),
        Vec::<&String>::new(),
        "switch matrix entries for format modules that no longer exist"
    );
}
