use rmcp::model::{CallToolResult, Role, Tool};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::conversation::message::{Message, MessageContent, ToolResponse};
use crate::utils::bytes_to_hex;

#[derive(Serialize)]
struct NormalizedRequest<'a> {
    system: &'a str,
    messages: Vec<(Role, Vec<MessageContent>)>,
    tools: Vec<&'a Tool>,
}

/// SHA-256 hex de la requête telle que le provider la reçoit, sous forme
/// normalisée : tout ce qui varie d'un enregistrement à son rejeu sans changer
/// ce que le modèle lit est écarté — `Message::id`, `Message::created`,
/// `MessageMetadata`, le `_meta` de routage des `ToolRequest`, les drapeaux
/// de `CallToolResult` que les providers ne renvoient pas tous, et la
/// provenance des blocs de raisonnement, que le rejeu d'un journal antérieur
/// estampille sans que l'enregistrement l'ait vue.
///
/// Clé de vérification du replay strict : l'écart entre le hash journalisé dans
/// `llm_request` et celui de la requête reconstruite arrête le rejeu
/// (`docs/superpowers/specs/2026-08-27-event-log-v2-replay-exact-design.md`).
///
/// Les outils sont triés par nom pour le seul calcul du hash : `ExtensionManager`
/// les agrège en itérant une `HashMap`, dont l'ordre change d'un processus à
/// l'autre. L'ordre envoyé au provider, lui, n'est pas touché.
pub fn request_hash(system: &str, messages: &[Message], tools: &[Tool]) -> String {
    let mut sorted_tools: Vec<&Tool> = tools.iter().collect();
    sorted_tools.sort_by(|left, right| left.name.cmp(&right.name));
    let normalized = NormalizedRequest {
        system,
        messages: normalized_messages(messages),
        tools: sorted_tools,
    };
    let serialized = serde_json::to_string(&normalized).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(serialized.as_bytes());
    bytes_to_hex(hasher.finalize())
}

/// Même dépouillement de contenu que `TestProvider::hash_input`
/// (`providers/testprovider.rs`) — les deux sont croisés par
/// `normalization_agrees_with_testprovider`.
fn normalized_messages(messages: &[Message]) -> Vec<(Role, Vec<MessageContent>)> {
    messages
        .iter()
        .map(|message| {
            let mut cleaned_content: Vec<_> = message.content.to_vec();

            for content in &mut cleaned_content {
                match content {
                    MessageContent::ToolRequest(ref mut req) => {
                        req.tool_meta = None;
                    }
                    MessageContent::ToolResponse(ToolResponse {
                        tool_result:
                            Ok(
                                ref mut result @ CallToolResult {
                                    is_error: Some(false),
                                    ..
                                },
                            ),
                        ..
                    }) => {
                        result.is_error = None;
                        result.result_type = None;
                    }
                    MessageContent::Thinking(ref mut thinking) => {
                        thinking.provider = None;
                    }
                    MessageContent::RedactedThinking(ref mut redacted) => {
                        redacted.provider = None;
                    }
                    _ => {}
                }
            }
            (message.role.clone(), cleaned_content)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::testprovider::TestProvider;
    use rmcp::model::{CallToolRequestParams, ContentBlock};
    use serde_json::json;

    fn tool_result(flagged: bool) -> CallToolResult {
        let mut result = CallToolResult::success(vec![ContentBlock::text("4")]);
        if !flagged {
            result.is_error = None;
            result.result_type = None;
        }
        result
    }

    fn conversation() -> Vec<Message> {
        vec![
            Message::user().with_text("compute 2 + 2"),
            Message::assistant()
                .with_tool_request("call-1", Ok(CallToolRequestParams::new("calculator__add"))),
            Message::user().with_tool_response("call-1", Ok(tool_result(false))),
        ]
    }

    /// Same conversation, rebuilt the way a replayed turn would produce it:
    /// fresh ids and timestamps, routing `_meta` attached, tool result flagged
    /// by a provider that sets `is_error: Some(false)`.
    fn conversation_with_volatile_fields() -> Vec<Message> {
        let mut messages = vec![
            Message::user().with_text("compute 2 + 2").with_id("msg_a"),
            Message::assistant()
                .with_tool_request_with_metadata(
                    "call-1",
                    Ok(CallToolRequestParams::new("calculator__add")),
                    None,
                    Some(json!({ "kaji_extension": "calculator" })),
                )
                .with_id("msg_b"),
            Message::user()
                .with_tool_response("call-1", Ok(tool_result(true)))
                .with_id("msg_c"),
        ];
        for (offset, message) in messages.iter_mut().enumerate() {
            message.created = 1_700_000_000 + offset as i64;
        }
        messages
    }

    #[test]
    fn hash_is_a_sha256_hex_digest() {
        let hash = request_hash("system", &conversation(), &[]);
        assert_eq!(hash.len(), 64);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn volatile_fields_do_not_move_the_hash() {
        assert_eq!(
            request_hash("system", &conversation(), &[]),
            request_hash("system", &conversation_with_volatile_fields(), &[])
        );
    }

    #[test]
    fn system_prompt_is_part_of_the_request() {
        assert_ne!(
            request_hash("system", &conversation(), &[]),
            request_hash("other system", &conversation(), &[])
        );
    }

    #[test]
    fn tools_are_part_of_the_request() {
        let tools = vec![Tool::new(
            "calculator__add",
            "add two numbers",
            serde_json::Map::new(),
        )];
        assert_ne!(
            request_hash("system", &conversation(), &[]),
            request_hash("system", &conversation(), &tools)
        );
    }

    /// `ExtensionManager` agrège les outils en itérant une `HashMap`, dont le
    /// `RandomState` est réamorcé à chaque processus : l'ordre du processus
    /// d'enregistrement n'est pas celui du processus de rejeu. Le hash doit
    /// donc être insensible à cet ordre.
    #[test]
    fn tool_order_does_not_move_the_hash() {
        let add = Tool::new("calculator__add", "add two numbers", serde_json::Map::new());
        let sub = Tool::new("calculator__sub", "sub two numbers", serde_json::Map::new());
        assert_eq!(
            request_hash("system", &conversation(), &[add.clone(), sub.clone()]),
            request_hash("system", &conversation(), &[sub, add])
        );
    }

    #[test]
    fn message_text_moves_the_hash() {
        let mut altered = conversation();
        altered[0] = Message::user().with_text("compute 2 + 3");
        assert_ne!(
            request_hash("system", &conversation(), &[]),
            request_hash("system", &altered, &[])
        );
    }

    /// Vision (S1) : une image attachée entre dans la requête, donc dans son
    /// hash. Sans ça un rejeu strict accepterait un tour dont l'image aurait
    /// changé — la garantie « rejoué à l'identique » ne tiendrait plus dès
    /// que le message est multimodal.
    #[test]
    fn an_attached_image_is_part_of_the_request_hash() {
        let text_only = vec![Message::user().with_text("décris ça")];
        let with_image = vec![Message::user()
            .with_text("décris ça")
            .with_image("aGVsbG8=", "image/png")];
        let other_image = vec![Message::user()
            .with_text("décris ça")
            .with_image("d29ybGQ=", "image/png")];
        let other_mime = vec![Message::user()
            .with_text("décris ça")
            .with_image("aGVsbG8=", "image/webp")];

        let hash = |messages: &[Message]| request_hash("system", messages, &[]);
        assert_ne!(hash(&text_only), hash(&with_image));
        assert_ne!(hash(&with_image), hash(&other_image));
        assert_ne!(hash(&with_image), hash(&other_mime));
        assert_eq!(
            hash(&with_image),
            hash(&[Message::user()
                .with_text("décris ça")
                .with_image("aGVsbG8=", "image/png")])
        );
    }

    /// Cross-check against the prior art this normalization was lifted from:
    /// `TestProvider::hash_input` keys its recorded scenarios on the same
    /// stripped view of the messages. The two hashes are deliberately
    /// different values (only `request_hash` covers the system prompt and the
    /// tools), so what is asserted here is that they agree on *which*
    /// differences matter — a divergence would mean one of the two strips
    /// drifted.
    #[test]
    fn normalization_agrees_with_testprovider() {
        let stable = conversation();
        let volatile = conversation_with_volatile_fields();
        let mut altered = conversation();
        altered[0] = Message::user().with_text("compute 2 + 3");

        assert_eq!(
            TestProvider::hash_input(&stable),
            TestProvider::hash_input(&volatile)
        );
        assert_eq!(
            request_hash("system", &stable, &[]),
            request_hash("system", &volatile, &[])
        );

        assert_ne!(
            TestProvider::hash_input(&stable),
            TestProvider::hash_input(&altered)
        );
        assert_ne!(
            request_hash("system", &stable, &[]),
            request_hash("system", &altered, &[])
        );
    }
}
