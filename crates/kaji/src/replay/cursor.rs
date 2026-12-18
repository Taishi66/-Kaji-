//! Le journal v2 d'une session, indexé par clé pour le rejeu.
//!
//! Chaque kind est rangé sous la clé par laquelle la boucle le redemandera —
//! `(turn_seq, call_idx)` pour un appel LLM, `tool_call_id` pour un résultat
//! d'outil, `turn_seq` pour le bloc mémoire et les lectures d'horloge. Jamais
//! d'adressage positionnel : une entrée manquante doit sauter aux yeux, pas
//! décaler silencieusement tout ce qui suit
//! (`docs/superpowers/specs/2026-08-27-event-log-v2-replay-exact-design.md`, S3).

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use kaji_providers::errors::ProviderError;
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;

use crate::conversation::message::Message;
use crate::permission::Permission;
use crate::replay::manifest::ToolManifest;
use crate::session::session_manager::SessionEvent;
use crate::session::SessionManager;
use crate::workflow::events::{
    AgentDone, WorkflowDone, WorkflowRecipeContent, WorkflowStarted, AGENT_DONE, GATE_DECISION,
    WORKFLOW_ARTIFACT, WORKFLOW_CANCELLED, WORKFLOW_DONE, WORKFLOW_RECIPE, WORKFLOW_STARTED,
};
use crate::workflow::gate::GateDecision;
use crate::workflow::state::WorkflowState;

/// Pourquoi une session ne peut pas être rejouée. Chaque cas a sa réponse
/// utilisateur propre — le CLI de rejeu (Task 11) les traduit ; aucune n'est
/// une erreur brute.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReplayUnavailable {
    #[error("session recorded before replay v2 (no log_meta in the journal)")]
    PreV2,

    #[error("journal purged or incomplete: the session is marked not replayable")]
    Purged,

    #[error("journal truncated at turn {0}: the turn has no turn_end")]
    TruncatedAt(i64),
}

/// En-tête du journal : ce qui identifie l'enregistrement et la graine dont
/// l'`IdGen` du rejeu redérive les mêmes ids.
#[derive(Debug, Clone, Deserialize)]
pub struct LogMeta {
    pub kaji_version: String,
    pub schema_version: i32,
    pub idgen_seed: String,
}

/// Un appel LLM enregistré : la requête (par son hash) et la réponse qui lui a
/// été servie. Les deux vivent dans deux events distincts du journal —
/// `llm_request` et `llm_response` — réunis ici sous leur clé commune.
#[derive(Debug, Clone)]
pub struct LlmExchange {
    pub request_hash: String,
    pub chunks: Vec<Value>,
    pub finish: String,
    /// La variante d'erreur exacte, quand l'appel a échoué à l'enregistrement.
    /// Absente d'un journal antérieur au champ `error_kind` : le rejeu retombe
    /// alors sur une erreur d'exécution, comme avant.
    pub error: Option<ProviderError>,
}

/// Le journal v2 d'une session, prêt à être interrogé par clé.
pub struct EventCursor {
    pub tool_inspections:
        HashMap<(i64, u32, String), Vec<crate::tool_inspection::InspectionResult>>,
    pub log_meta: LogMeta,
    pub llm_responses: HashMap<(i64, u32), LlmExchange>,
    pub tool_results: HashMap<String, String>,
    /// Le bloc mémoire splicé dans le prompt système, par appel : la machine à
    /// états resplice avant chaque appel du tour, la boucle legacy une fois par
    /// tour (cf. [`per_call`]).
    pub memory_blocks: HashMap<(i64, u32), String>,
    /// Le bloc `turn-context` (`agents::moim`) de chaque appel : composé d'état
    /// vivant, il entre pourtant dans la requête hachée, et il bouge d'un appel
    /// à l'autre du même tour quand le budget de tours avance.
    pub turn_contexts: HashMap<(i64, u32), String>,
    /// L'environnement d'extensions de chaque appel : outils et fragments de
    /// prompt système qui en dérivent (`replay::manifest`). Adressé par appel
    /// parce qu'il bouge en cours de tour — une extension installée par le
    /// modèle, un hint découvert — sur les deux boucles.
    pub tool_manifests: HashMap<(i64, u32), ToolManifest>,
    /// La réponse rendue par la post-passe `toolshim`, par appel. Les chunks
    /// enregistrés sont ceux d'avant elle, et elle interroge un interpréteur
    /// vivant : le rejeu sert ce message au lieu de la relancer. Vide pour une
    /// session sans `toolshim` — et pour un journal antérieur à ce kind.
    pub toolshim_messages: HashMap<(i64, u32), Message>,
    /// The model cascade's decision for each call, when the cascade ran.
    /// Exact key, like `toolshim_messages`: a call without one ran the
    /// session's model.
    pub model_routes: HashMap<(i64, u32), crate::agents::cascade::RecordedRoute>,
    /// The provider each call went to and whether it kept the signed
    /// reasoning recorded without provenance, read off its `llm_request`.
    /// Absent for a call logged without a provider.
    pub reasoning_scopes: HashMap<(i64, u32), crate::agents::reasoning_scope::ReasoningScope>,
    pub clock_reads: HashMap<i64, Vec<String>>,
    pub condense_turns: HashSet<i64>,
    /// Le résumé que l'appel LLM de compaction a rendu. Cet appel passe par
    /// `Provider::complete`, hors du canal du provider, mais il est adressé par
    /// l'appel devant lequel il a été produit : un tour compacte à l'ouverture
    /// puis, sur `ContextLengthExceeded`, une seconde fois.
    pub condense_summaries: HashMap<(i64, u32), Message>,
    /// Le résumé qui a remplacé une paire d'outils, par `(turn_seq,
    /// tool_call_id)`. Il mute la conversation persistée — la paire devient
    /// invisible à l'agent, le résumé prend sa place — donc le tour suivant en
    /// dépend.
    pub tool_pair_summaries: HashMap<(i64, String), Message>,
    /// Les décisions d'approbation v1 du journal, par `(turn_seq, request_id)`,
    /// réduites à ce que le rejeu en fait : l'outil a-t-il eu le droit de
    /// tourner. Rejouées telles quelles, jamais redemandées à l'utilisateur
    /// (spec S4).
    pub approvals: HashMap<(i64, String), bool>,
    /// What a recorded denial told the model besides the refusal (the user's
    /// reason), by `(turn_seq, request_id)`: it is part of the call's result.
    pub denial_notes: HashMap<(i64, String), String>,
    /// Les décisions des gates de workflow, par nom de stage. Même règle que
    /// les approbations d'outils : servies au rejeu, jamais redemandées. Un
    /// stage n'ouvre sa gate qu'une fois par exécution et une session parente
    /// ne porte qu'un workflow, donc le nom du stage suffit comme clé.
    pub gate_decisions: HashMap<String, GateDecision>,
    /// Les sorties d'agents du workflow, par `(stage, agent)`. Purgeable
    /// (payload volumineux) : absent d'un journal tronqué par la rétention.
    pub workflow_artifacts: HashMap<(String, String), String>,
    /// L'issue enregistrée de chaque agent du workflow, par `(stage, agent)` :
    /// état terminal, session enfant et compteurs. Permanent, contrairement à
    /// la sortie — c'est ce que `ReplayRunner` sert pour rejouer un échec ou
    /// une annulation sans relancer d'agent.
    pub workflow_agents: HashMap<(String, String), AgentDone>,
    /// Le contenu des recettes référencées par la spec, par chemin. Servi au
    /// rejeu à la place du fichier sur disque : le fichier a pu changer depuis
    /// l'enregistrement. Purgeable — un journal amputé refuse de rejouer.
    pub workflow_recipes: HashMap<String, WorkflowRecipeContent>,
    /// La spec du workflow enregistré sur ce tour, quand la session en porte
    /// un. C'est elle que le rejeu redéroule — pas celle du disque.
    pub workflow: Option<WorkflowStarted>,
    /// L'état final enregistré du workflow. Le rejeu compare le sien à
    /// celui-là : sans ce témoin, « rejoué sans divergence » ne serait
    /// vérifiable contre rien. **Oracle de comparaison uniquement** — rien de ce
    /// que le rejeu exécute ne s'en déduit, sinon il se mesurerait à sa propre
    /// entrée.
    pub workflow_final: Option<WorkflowState>,
    /// Un opérateur a annulé ce run : le journal porte un `workflow_cancelled`.
    /// C'est ce qui explique une gate restée sans décision, et rien d'autre —
    /// l'issue `Cancelled` de `workflow_final` ne le dit pas, un simple refus de
    /// gate la produit aussi.
    pub cancelled: bool,
    /// Ce que les hooks de cycle de vie ont rendu, par `(turn_seq, event,
    /// addr)` — `addr` est l'id d'appel d'outil pour `pre_tool_use` et
    /// `post_tool_use`, vide pour les événements de tour. Le rejeu les sert et
    /// n'exécute jamais la commande : le shell d'un hook est de l'état externe
    /// au même titre qu'un outil (spec S6).
    pub hook_outputs: HashMap<(i64, String, String), HookOutput>,
}

/// Une ligne `hook_output` du journal : soit la sortie standard injectée dans le
/// prompt, soit le refus d'un `pre_tool_use`. Jamais les deux — un hook qui a
/// bloqué n'a rien injecté.
#[derive(Debug, Clone, Default)]
pub struct HookOutput {
    pub stdout: Option<String>,
    pub denial: Option<(String, String)>,
}

/// Ce qu'un appel retrouve dans un index adressé par `(turn_seq, call_idx)` :
/// l'entrée de cet appel, ou à défaut la plus récente qui le précède dans le
/// tour. Les deux boucles n'assemblent pas au même rythme — la legacy compose
/// le bloc mémoire et le bloc turn-context une fois par tour, la machine à
/// états avant chaque appel — et chacune doit retrouver ce qu'elle avait sous
/// les yeux au moment de l'appel.
pub fn per_call<T>(index: &HashMap<(i64, u32), T>, turn_seq: i64, call_idx: u32) -> Option<&T> {
    (0..=call_idx)
        .rev()
        .find_map(|candidate| index.get(&(turn_seq, candidate)))
}

fn payload(event: &SessionEvent) -> Option<Value> {
    serde_json::from_str(&event.payload_json).ok()
}

fn turn_seq(event: &SessionEvent, payload: &Value) -> i64 {
    payload
        .get("turn_seq")
        .and_then(Value::as_i64)
        .unwrap_or(event.turn_seq)
}

fn call_key(event: &SessionEvent, payload: &Value) -> Option<(i64, u32)> {
    let call_idx = payload.get("call_idx").and_then(Value::as_u64)?;
    Some((turn_seq(event, payload), call_idx as u32))
}

impl EventCursor {
    /// Comme [`Self::load_until`], sans borne : un tour laissé ouvert est
    /// toujours refusé.
    pub async fn load(session_manager: &SessionManager, session_id: &str) -> Result<Self> {
        Self::load_until(session_manager, session_id, None).await
    }

    /// Charge le journal, en tolérant la troncature quand elle se situe
    /// strictement après `until_turn` : le tour interrompu n'est de toute
    /// façon jamais rejoué si l'appelant borne le rejeu à un tour antérieur
    /// (CLI `kaji replay --until`, message d'erreur de `TruncatedAt` — S3
    /// « replay jusqu'au tour N-1 possible »). `until_turn: None` refuse toute
    /// troncature, comme `load`.
    ///
    /// La troncature se juge sur le **premier** tour non clos du journal, pas
    /// sur le dernier tour de la session : un tour de workflow tué puis
    /// recouvert par des tours d'agent normalement fermés ampute le journal au
    /// milieu, et un rejeu qui l'accepterait sortirait vert sans avoir rejoué
    /// l'orchestration.
    pub async fn load_until(
        session_manager: &SessionManager,
        session_id: &str,
        until_turn: Option<i64>,
    ) -> Result<Self> {
        let events = session_manager.session_events(session_id).await?;

        let log_meta = events
            .iter()
            .find(|event| event.kind == "log_meta")
            .and_then(payload)
            .and_then(|payload| serde_json::from_value::<LogMeta>(payload).ok());
        let Some(log_meta) = log_meta else {
            return Err(ReplayUnavailable::PreV2.into());
        };

        if !session_manager
            .get_session(session_id, false)
            .await?
            .replayable
        {
            return Err(ReplayUnavailable::Purged.into());
        }

        if let Some(interrupted) = session_manager.first_unclosed_turn(session_id).await? {
            let tolerated = until_turn.is_some_and(|until| until < interrupted.turn_seq);
            if !tolerated {
                return Err(ReplayUnavailable::TruncatedAt(interrupted.turn_seq).into());
            }
        }

        let mut cursor = Self {
            tool_inspections: HashMap::new(),
            log_meta,
            llm_responses: HashMap::new(),
            tool_results: HashMap::new(),
            memory_blocks: HashMap::new(),
            turn_contexts: HashMap::new(),
            tool_manifests: HashMap::new(),
            toolshim_messages: HashMap::new(),
            model_routes: HashMap::new(),
            reasoning_scopes: HashMap::new(),
            clock_reads: HashMap::new(),
            condense_turns: HashSet::new(),
            condense_summaries: HashMap::new(),
            tool_pair_summaries: HashMap::new(),
            approvals: HashMap::new(),
            denial_notes: HashMap::new(),
            gate_decisions: HashMap::new(),
            workflow_artifacts: HashMap::new(),
            workflow_agents: HashMap::new(),
            workflow_recipes: HashMap::new(),
            workflow: None,
            workflow_final: None,
            cancelled: false,
            hook_outputs: HashMap::new(),
        };

        // Les deux moitiés d'un échange arrivent dans des events séparés :
        // `llm_request` porte le hash, `llm_response` les chunks. L'ordre du
        // journal les donne dans cet ordre, mais l'index n'en dépend pas.
        let mut hashes: HashMap<(i64, u32), String> = HashMap::new();

        for event in &events {
            let Some(payload) = payload(event) else {
                anyhow::ensure!(
                    event.kind != "tool_inspection",
                    "replay: malformed tool inspection JSON"
                );
                continue;
            };
            match event.kind.as_str() {
                "tool_inspection" => {
                    let call_idx = payload
                        .get("call_idx")
                        .and_then(Value::as_u64)
                        .and_then(|value| u32::try_from(value).ok())
                        .ok_or_else(|| {
                            anyhow::anyhow!("replay: malformed tool inspection call index")
                        })?;
                    let id = payload
                        .get("request_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            anyhow::anyhow!("replay: malformed tool inspection request id")
                        })?;
                    let results =
                        serde_json::from_value::<Vec<crate::tool_inspection::InspectionResult>>(
                            payload.get("results").cloned().unwrap_or(Value::Null),
                        )?;
                    anyhow::ensure!(
                        results.iter().all(|result| result.tool_request_id == id),
                        "replay: tool inspection request id mismatch"
                    );
                    anyhow::ensure!(
                        cursor
                            .tool_inspections
                            .insert((event.turn_seq, call_idx, id.to_string()), results)
                            .is_none(),
                        "replay: duplicate tool inspection for request {id}"
                    );
                }
                "llm_request" => {
                    let (Some(key), Some(hash)) = (
                        call_key(event, &payload),
                        payload.get("request_hash").and_then(Value::as_str),
                    ) else {
                        continue;
                    };
                    hashes.insert(key, hash.to_string());
                    if let Some(provider) = payload.get("provider").and_then(Value::as_str) {
                        cursor.reasoning_scopes.insert(
                            key,
                            crate::agents::reasoning_scope::ReasoningScope {
                                provider: provider.to_string(),
                                keeps_unattributed: payload
                                    .get("keeps_unattributed_reasoning")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true),
                            },
                        );
                    }
                }
                "llm_response" => {
                    let Some(key) = call_key(event, &payload) else {
                        continue;
                    };
                    cursor.llm_responses.insert(
                        key,
                        LlmExchange {
                            request_hash: hashes.get(&key).cloned().unwrap_or_default(),
                            chunks: payload
                                .get("chunks")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default(),
                            finish: payload
                                .get("finish")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            error: payload.get("error_kind").and_then(|kind| {
                                serde_json::from_value::<ProviderError>(kind.clone()).ok()
                            }),
                        },
                    );
                }
                "tool_result" => {
                    let (Some(id), Some(result)) = (
                        payload.get("tool_call_id").and_then(Value::as_str),
                        payload.get("result"),
                    ) else {
                        continue;
                    };
                    cursor
                        .tool_results
                        .insert(id.to_string(), result.to_string());
                }
                "memory_block" => {
                    let (Some(key), Some(block)) = (
                        call_key(event, &payload),
                        payload.get("block").and_then(Value::as_str),
                    ) else {
                        continue;
                    };
                    cursor.memory_blocks.insert(key, block.to_string());
                }
                "turn_context" => {
                    let (Some(key), Some(block)) = (
                        call_key(event, &payload),
                        payload.get("block").and_then(Value::as_str),
                    ) else {
                        continue;
                    };
                    cursor.turn_contexts.insert(key, block.to_string());
                }
                "tool_manifest" => {
                    let (Some(key), Ok(manifest)) = (
                        call_key(event, &payload),
                        serde_json::from_value::<ToolManifest>(payload.clone()),
                    ) else {
                        continue;
                    };
                    cursor.tool_manifests.insert(key, manifest);
                }
                "model_route" => {
                    let (Some(key), Ok(route)) = (
                        call_key(event, &payload),
                        serde_json::from_value::<crate::agents::cascade::RecordedRoute>(
                            payload.clone(),
                        ),
                    ) else {
                        continue;
                    };
                    cursor.model_routes.insert(key, route);
                }
                "toolshim_message" => {
                    let (Some(key), Some(message)) = (
                        call_key(event, &payload),
                        payload.get("message").and_then(|message| {
                            serde_json::from_value::<Message>(message.clone()).ok()
                        }),
                    ) else {
                        continue;
                    };
                    cursor.toolshim_messages.insert(key, message);
                }
                "clock_reads" => {
                    if let Some(reads) = payload.get("reads").and_then(Value::as_array) {
                        let reads = reads
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect();
                        cursor.clock_reads.insert(turn_seq(event, &payload), reads);
                    }
                }
                "condense_triggered" => {
                    cursor.condense_turns.insert(turn_seq(event, &payload));
                }
                "condense_summary" => {
                    let (Some(key), Some(summary)) = (
                        call_key(event, &payload),
                        payload.get("summary").and_then(|summary| {
                            serde_json::from_value::<Message>(summary.clone()).ok()
                        }),
                    ) else {
                        continue;
                    };
                    cursor.condense_summaries.insert(key, summary);
                }
                "tool_pair_summary" => {
                    let (Some(tool_call_id), Some(summary)) = (
                        payload.get("tool_call_id").and_then(Value::as_str),
                        payload.get("summary").and_then(|summary| {
                            serde_json::from_value::<Message>(summary.clone()).ok()
                        }),
                    ) else {
                        continue;
                    };
                    cursor.tool_pair_summaries.insert(
                        (turn_seq(event, &payload), tool_call_id.to_string()),
                        summary,
                    );
                }
                "hook_output" => {
                    let Some(hook_event) = payload.get("event").and_then(Value::as_str) else {
                        continue;
                    };
                    let addr = payload
                        .get("addr")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let reason = payload.get("reason").and_then(Value::as_str);
                    let plugin = payload.get("plugin").and_then(Value::as_str);
                    cursor.hook_outputs.insert(
                        (
                            turn_seq(event, &payload),
                            hook_event.to_string(),
                            addr.to_string(),
                        ),
                        HookOutput {
                            stdout: payload
                                .get("stdout")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            denial: reason.map(|reason| {
                                (reason.to_string(), plugin.unwrap_or("").to_string())
                            }),
                        },
                    );
                }
                "approval" => {
                    let (Some(request_id), Some(permission)) = (
                        payload.get("request_id").and_then(Value::as_str),
                        payload
                            .get("permission")
                            .and_then(|permission| {
                                serde_json::from_value::<Permission>(permission.clone()).ok()
                            })
                            .as_ref()
                            .map(Permission::allows_execution),
                    ) else {
                        continue;
                    };
                    let key = (turn_seq(event, &payload), request_id.to_string());
                    if let Some(note) = payload.get("denial_note").and_then(Value::as_str) {
                        cursor.denial_notes.insert(key.clone(), note.to_string());
                    }
                    cursor.approvals.insert(key, permission);
                }
                GATE_DECISION => {
                    let (Some(stage), Some(decision)) = (
                        payload.get("stage").and_then(Value::as_str),
                        payload.get("decision").and_then(|decision| {
                            serde_json::from_value::<GateDecision>(decision.clone()).ok()
                        }),
                    ) else {
                        continue;
                    };
                    cursor.gate_decisions.insert(stage.to_string(), decision);
                }
                WORKFLOW_ARTIFACT => {
                    let (Some(stage), Some(agent), Some(output)) = (
                        payload.get("stage").and_then(Value::as_str),
                        payload.get("agent").and_then(Value::as_str),
                        payload.get("output").and_then(Value::as_str),
                    ) else {
                        continue;
                    };
                    cursor
                        .workflow_artifacts
                        .insert((stage.to_string(), agent.to_string()), output.to_string());
                }
                AGENT_DONE => {
                    let Ok(done) = serde_json::from_value::<AgentDone>(payload.clone()) else {
                        continue;
                    };
                    cursor
                        .workflow_agents
                        .insert((done.stage.clone(), done.agent.clone()), done);
                }
                WORKFLOW_RECIPE => {
                    let Ok(recipe) = serde_json::from_value::<WorkflowRecipeContent>(payload)
                    else {
                        continue;
                    };
                    cursor.workflow_recipes.insert(recipe.path.clone(), recipe);
                }
                WORKFLOW_STARTED => {
                    cursor.workflow = serde_json::from_value::<WorkflowStarted>(payload).ok();
                }
                WORKFLOW_CANCELLED => {
                    cursor.cancelled = true;
                }
                WORKFLOW_DONE => {
                    cursor.workflow_final = serde_json::from_value::<WorkflowDone>(payload)
                        .ok()
                        .map(|done| done.state);
                }
                _ => {}
            }
        }

        Ok(cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::Tool;

    fn manifest(tool: &str) -> ToolManifest {
        ToolManifest {
            tools: vec![Tool::new(tool.to_string(), "", serde_json::Map::new())],
            ..ToolManifest::default()
        }
    }

    fn tool_of(manifest: Option<&ToolManifest>) -> Option<String> {
        Some(manifest?.tools.first()?.name.to_string())
    }

    /// La règle de péremption vaut pour tout index adressé par appel, manifeste
    /// d'outils compris : l'entrée de l'appel gagne, à défaut la plus récente
    /// qui le précède **dans le tour** — jamais celle d'un autre tour.
    #[test]
    fn a_per_call_index_serves_the_entry_of_the_call_then_the_latest_before_it() {
        let index = HashMap::from([
            ((1, 0), manifest("avant")),
            ((1, 2), manifest("après installation")),
            ((2, 0), manifest("autre tour")),
        ]);

        assert_eq!(
            tool_of(per_call(&index, 1, 0)).as_deref(),
            Some("avant"),
            "l'appel 0 lit son propre manifeste"
        );
        assert_eq!(
            tool_of(per_call(&index, 1, 1)).as_deref(),
            Some("avant"),
            "un appel sans manifeste propre garde celui qui le précède"
        );
        assert_eq!(
            tool_of(per_call(&index, 1, 2)).as_deref(),
            Some("après installation"),
            "l'appel qui a réassemblé lit le manifeste réassemblé, pas celui de l'appel 0"
        );
        assert_eq!(
            per_call(&index, 3, 5).map(|_| ()),
            None,
            "un tour sans entrée n'emprunte pas celle d'un autre"
        );
    }
}
