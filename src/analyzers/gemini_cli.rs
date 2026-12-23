use crate::analyzer::{Analyzer, DataSource};
use crate::contribution_cache::ContributionStrategy;
use crate::models::{ServiceTier, calculate_total_cost_for_service_tier_at};
use crate::types::{Application, ConversationMessage, FileCategory, MessageRole, Stats, ToolCall};
use crate::utils::{deserialize_utc_timestamp, hash_text};
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use simd_json::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

pub struct GeminiCliAnalyzer;

impl GeminiCliAnalyzer {
    pub fn new() -> Self {
        Self
    }

    fn data_dir() -> Option<PathBuf> {
        dirs::home_dir().map(|h| h.join(".gemini").join("tmp"))
    }
}

// Gemini CLI-specific data structures following the plan's simplified flat approach
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiCliSession {
    session_id: String,
    project_hash: String,
    start_time: String,
    last_updated: String,
    messages: Vec<GeminiCliMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum GeminiCliMessage {
    User {
        id: String,
        #[serde(deserialize_with = "deserialize_utc_timestamp")]
        timestamp: DateTime<Utc>,
        #[serde(default)]
        content: Option<GeminiCliContent>,
    },
    Gemini {
        id: String,
        #[serde(deserialize_with = "deserialize_utc_timestamp")]
        timestamp: DateTime<Utc>,
        #[serde(default)]
        content: Option<GeminiCliContent>,
        model: String,
        #[serde(default)]
        thoughts: Vec<simd_json::OwnedValue>,
        tokens: Option<GeminiCliTokens>,
        #[serde(rename = "toolCalls", default)]
        tool_calls: Vec<simd_json::OwnedValue>,
    },
    System {
        id: String,
        #[serde(deserialize_with = "deserialize_utc_timestamp")]
        timestamp: DateTime<Utc>,
        #[serde(default)]
        content: Option<GeminiCliContent>,
    },
    Error {
        id: String,
        #[serde(deserialize_with = "deserialize_utc_timestamp")]
        timestamp: DateTime<Utc>,
        #[serde(default)]
        content: Option<GeminiCliContent>,
    },
    Info {
        id: String,
        #[serde(deserialize_with = "deserialize_utc_timestamp")]
        timestamp: DateTime<Utc>,
        #[serde(default)]
        content: Option<GeminiCliContent>,
    },
    Warning {
        id: String,
        #[serde(deserialize_with = "deserialize_utc_timestamp")]
        timestamp: DateTime<Utc>,
        #[serde(default)]
        content: Option<GeminiCliContent>,
    },
}

/// A single `Part` from Gemini CLI's multi-modal content. Only `text` is
/// consumed by splitrail; any other fields (e.g. `inlineData`, `fileData`,
/// `functionCall`) are silently ignored by serde's default behaviour, which
/// is what we want — the schema is still evolving upstream and we don't want
/// unrecognised part kinds to abort parsing.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct GeminiCliPart {
    #[serde(default)]
    text: Option<String>,
}

/// The `content` field on a Gemini CLI message. Mirrors `PartListUnion` from
/// `@google/genai`: it can be a plain string (legacy format), a single `Part`
/// object, or an array of `Part` objects (current format, since Gemini CLI
/// changed its schema — see issue #137).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum GeminiCliContent {
    Text(String),
    Part(GeminiCliPart),
    Parts(Vec<GeminiCliPart>),
}

impl GeminiCliContent {
    /// Extract a concatenated plain-text representation of the content,
    /// ignoring non-text parts (images, function calls, etc.).
    fn as_text(&self) -> String {
        match self {
            GeminiCliContent::Text(s) => s.clone(),
            GeminiCliContent::Part(p) => p.text.clone().unwrap_or_default(),
            GeminiCliContent::Parts(ps) => {
                let mut out = String::new();
                for p in ps {
                    if let Some(t) = &p.text {
                        out.push_str(t);
                    }
                }
                out
            }
        }
    }
}

/// Token counts Gemini CLI records on each `gemini` message.
///
/// Gemini CLI copies these straight from the Gemini API's `usageMetadata`
/// (`chatRecordingService.ts`, unchanged since session recording began):
/// `input` is `promptTokenCount`, `output` is `candidatesTokenCount`, `cached`
/// is `cachedContentTokenCount`, `thoughts` is `thoughtsTokenCount`, `tool` is
/// `toolUsePromptTokenCount`, and `total` is `totalTokenCount`. The fields
/// therefore carry Google's definitions, which are not disjoint categories:
///
/// - `input` is the whole prompt and already includes the `cached` tokens.
/// - `output` excludes `thoughts`: `total` = `input` + `tool` + `thoughts` +
///   `output`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct GeminiCliTokens {
    #[serde(default)]
    input: u64,
    #[serde(default)]
    output: u64,
    #[serde(default)]
    cached: u64,
    #[serde(default)]
    thoughts: u64,
    #[serde(default)]
    tool: u64,
    #[serde(default)]
    total: u64,
}

impl GeminiCliTokens {
    /// Prompt tokens that were not served from the context cache.
    ///
    /// Saturating, so a malformed record whose `cached` count exceeds its
    /// prompt clamps to zero instead of panicking in debug builds or wrapping
    /// to an absurd token count in release builds.
    fn uncached_input(&self) -> u64 {
        self.input.saturating_sub(self.cached)
    }
}

// Tool extraction and file operation mapping
fn extract_tool_stats(tool_calls: &[simd_json::OwnedValue]) -> Stats {
    let mut stats = Stats::default();

    for tool_call in tool_calls {
        let tool_name = if let Some(tool_name) = tool_call.get("name").and_then(|v| v.as_str()) {
            tool_name
        } else {
            continue;
        };
        match tool_name {
            "read_many_files" => {
                let paths = if let Some(paths) = tool_call
                    .get("args")
                    .and_then(|v| v.get("paths"))
                    .and_then(|v| v.as_array())
                {
                    paths
                } else {
                    continue;
                };
                stats.files_read += paths.len() as u64;

                // Categorize files and estimate composition stats
                for path in paths {
                    let path_str = if let Some(path_str) = path.as_str() {
                        path_str
                    } else {
                        continue;
                    };
                    let ext = std::path::Path::new(path_str)
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("");
                    let category = FileCategory::from_extension(ext);
                    let estimated_lines = 100; // Estimate lines per file
                    match category {
                        FileCategory::SourceCode => stats.code_lines += estimated_lines,
                        FileCategory::Documentation => stats.docs_lines += estimated_lines,
                        FileCategory::Data => stats.data_lines += estimated_lines,
                        FileCategory::Media => stats.media_lines += estimated_lines,
                        FileCategory::Config => stats.config_lines += estimated_lines,
                        FileCategory::Other => stats.other_lines += estimated_lines,
                    }
                }

                // Simple estimation without complex heuristics
                stats.lines_read += (paths.len() as u64) * 100;
                stats.bytes_read += (paths.len() as u64) * 8000;
            }
            "read_file" => {
                stats.files_read += 1;
                stats.lines_read += 100;
                stats.bytes_read += 8000;
            }
            "write_file" => {
                stats.files_added += 1;
                stats.lines_added += 10;
                stats.bytes_added += 800;
            }
            "replace" => {
                stats.files_edited += 1;
                // Simple counting without complex content analysis
                stats.lines_edited += 10; // Conservative estimate
                stats.bytes_edited += 800;
            }
            "run_shell_command" => {
                stats.terminal_commands += 1;
            }
            "list_directory" => {
                // Treat as a lightweight read operation
                stats.files_read += 1;
            }
            _ => {} // Unknown tools - just skip
        }
    }

    // Estimate add/delete splits for edits, only when something was edited.
    if stats.lines_edited > 0 {
        stats.lines_added += (stats.lines_edited / 2).max(1);
        stats.lines_deleted += (stats.lines_edited / 3).max(1);
    }

    stats
}

// Helper function to extract project ID from Gemini CLI file path and hash it
fn extract_and_hash_project_id_gemini_cli(file_path: &Path) -> String {
    // Gemini CLI path format: ~/.gemini/tmp/{PROJECT_ID}/chats/{session}.json
    // Example: "/home/user/.gemini/tmp/project-abc123/chats/session.json"

    let path_components: Vec<_> = file_path.components().collect();
    for (i, component) in path_components.iter().enumerate() {
        if let std::path::Component::Normal(name) = component
            && name.to_str() == Some("tmp")
            && i + 1 < path_components.len()
            && let std::path::Component::Normal(project_id) = &path_components[i + 1]
            && let Some(project_id_str) = project_id.to_str()
        {
            return hash_text(project_id_str);
        }
    }

    hash_text(&file_path.to_string_lossy())
}

/// Prices one Gemini CLI response the way the Gemini API bills it.
///
/// The raw fields overlap (see [`GeminiCliTokens`]), so they are first turned
/// into disjoint billable amounts:
///
/// - Input: the uncached prompt plus the tool-use prompt, at the input rate.
///   Billing `input` in full would charge every cached token twice, once at
///   the input rate and again at the cache rate.
/// - Output: candidates plus thoughts. The Gemini API pricing page bills
///   output "including thinking tokens", so thoughts are output, not input.
/// - Cache reads: `cached`, at the cache rate.
///
/// These go through the whole-request calculator rather than the
/// per-category ones because of long-context brackets. `gemini-3.1-pro-preview`
/// bills input, output, and cache reads at higher rates once the prompt
/// exceeds 200K tokens. The whole-request calculator rebuilds the prompt size
/// from uncached input plus cache reads and prices every category in that one
/// bracket; the per-category calculators would instead pick each bracket from
/// that category's own count, so a long, mostly cached prompt would bill its
/// uncached input and output at short-prompt rates.
///
/// The single bracket is also right for older entries such as
/// `gemini-2.5-pro`, whose registry tiers are progressive for the
/// per-category calculators. Google bills the whole request at the
/// long-context rates ("If a query input context is longer than 200K tokens,
/// all tokens (input and output) are charged at long context rates", Vertex AI
/// pricing), so charging only the tokens past the threshold at the higher
/// rate would undercharge.
fn calculate_gemini_cost(
    tokens: &GeminiCliTokens,
    model_name: &str,
    effective_at: DateTime<Utc>,
) -> f64 {
    calculate_total_cost_for_service_tier_at(
        model_name,
        ServiceTier::Standard,
        tokens.uncached_input().saturating_add(tokens.tool),
        tokens.output.saturating_add(tokens.thoughts),
        0, // Gemini CLI records no cache writes.
        tokens.cached,
        Some(effective_at),
    )
}

fn is_gemini_cli_chat_path(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext == "json" || ext == "jsonl")
        && path
            .ancestors()
            .skip(1)
            .any(|ancestor| ancestor.file_name().is_some_and(|name| name == "chats"))
}

fn is_internal_session_context(content: Option<&GeminiCliContent>) -> bool {
    content
        .map(GeminiCliContent::as_text)
        .is_some_and(|text| text.trim_start().starts_with("<session_context>"))
}

fn messages_from_session(
    file_path: &Path,
    messages: Vec<GeminiCliMessage>,
) -> Vec<ConversationMessage> {
    let project_hash = extract_and_hash_project_id_gemini_cli(file_path);
    let file_path_str = file_path.to_string_lossy();
    let conversation_hash = hash_text(&file_path.to_string_lossy());
    let mut entries = Vec::new();
    let mut fallback_session_name: Option<String> = None;

    for message in messages {
        match message {
            GeminiCliMessage::User {
                id: _,
                timestamp,
                content,
            } => {
                if is_internal_session_context(content.as_ref()) {
                    continue;
                }

                if fallback_session_name.is_none() {
                    let text_str = content
                        .as_ref()
                        .map(GeminiCliContent::as_text)
                        .unwrap_or_default();
                    if !text_str.is_empty() {
                        let truncated = if text_str.chars().count() > 50 {
                            let chars: String = text_str.chars().take(50).collect();
                            format!("{chars}...")
                        } else {
                            text_str
                        };
                        fallback_session_name = Some(truncated);
                    }
                }

                entries.push(ConversationMessage {
                    date: timestamp,
                    application: Application::GeminiCli,
                    project_hash: project_hash.clone(),
                    project_path: None,
                    local_hash: None,
                    global_hash: hash_text(&format!(
                        "{}_{}",
                        file_path_str,
                        timestamp.to_rfc3339()
                    )),
                    conversation_hash: conversation_hash.clone(),
                    model: None,
                    stats: Stats::default(),
                    is_tool_result: false,
                    role: MessageRole::User,
                    uuid: None,
                    session_name: fallback_session_name.clone(),
                });
            }
            GeminiCliMessage::Gemini {
                id: _,
                timestamp,
                content: _,
                model,
                thoughts: _,
                tokens: Some(tokens),
                tool_calls,
            } => {
                let mut stats = extract_tool_stats(&tool_calls);

                // `input` is the whole prompt including the cached part (see
                // `GeminiCliTokens`). Report only the uncached portion, like
                // the Qwen Code and Codex analyzers, so the input and cached
                // columns do not count the same tokens twice.
                stats.input_tokens = tokens.uncached_input();
                stats.output_tokens = tokens.output;
                stats.reasoning_tokens = tokens.thoughts;
                stats.cache_creation_tokens = 0;
                stats.cache_read_tokens = 0;
                stats.cached_tokens = tokens.cached;
                stats.cost = calculate_gemini_cost(&tokens, &model, timestamp);
                stats.tool_calls = tool_calls.len() as u32;

                entries.push(ConversationMessage {
                    application: Application::GeminiCli,
                    model: Some(model),
                    local_hash: None,
                    global_hash: hash_text(&format!(
                        "{}_{}",
                        file_path_str,
                        timestamp.to_rfc3339()
                    )),
                    date: timestamp,
                    project_hash: project_hash.clone(),
                    project_path: None,
                    conversation_hash: conversation_hash.clone(),
                    stats,
                    is_tool_result: false,
                    role: MessageRole::Assistant,
                    uuid: None,
                    session_name: fallback_session_name.clone(),
                });
            }
            _ => {}
        }
    }

    entries
}

// JSON session parsing (not JSONL)
/// Collect per-tool-call records from a Gemini CLI session.
///
/// Gemini records tool calls on the `gemini` message (`toolCalls`) with a name
/// and usually an id, but no separate completion timestamp, so durations are
/// left to the exporter to derive.
pub(crate) fn tool_calls_from_file(file_path: &Path) -> Result<Vec<ToolCall>> {
    let conversation_hash = hash_text(&file_path.to_string_lossy());
    let messages = read_messages_for_tool_calls(file_path)?;
    let mut calls = Vec::new();

    for message in messages {
        let GeminiCliMessage::Gemini {
            id,
            timestamp,
            tool_calls,
            ..
        } = message
        else {
            continue;
        };
        for (index, call) in tool_calls.into_iter().enumerate() {
            let Some(name) = call.get("name").and_then(|value| value.as_str()) else {
                continue;
            };
            let call_id = call
                .get("id")
                .and_then(|value| value.as_str())
                .filter(|id| !id.trim().is_empty())
                .map(str::to_string)
                .or_else(|| Some(format!("splitrail-{id}-{index}")));
            calls.push(ToolCall {
                conversation_hash: conversation_hash.clone(),
                timestamp,
                name: name.to_string(),
                call_id,
                duration_ms: None,
            });
        }
    }

    Ok(calls)
}

fn read_messages_for_tool_calls(file_path: &Path) -> Result<Vec<GeminiCliMessage>> {
    if file_path
        .extension()
        .is_some_and(|extension| extension == "jsonl")
    {
        let content = std::fs::read_to_string(file_path)?;
        let mut message_order = Vec::new();
        let mut latest_messages = HashMap::new();
        for line in content.lines().filter(|line| !line.trim().is_empty()) {
            let mut line_bytes = line.as_bytes().to_vec();
            let value: simd_json::OwnedValue = simd_json::from_slice(&mut line_bytes)?;
            if let Some(messages) = value
                .get("$set")
                .and_then(|set| set.get("messages"))
                .and_then(|messages| messages.as_array())
            {
                for message_value in messages {
                    let mut message_bytes = simd_json::to_vec(message_value)?;
                    let message: GeminiCliMessage = simd_json::from_slice(&mut message_bytes)?;
                    upsert_jsonl_message(&mut message_order, &mut latest_messages, message);
                }
                continue;
            }
            if value.get("type").is_none() || value.get("id").is_none() {
                continue;
            }
            let mut message_bytes = line.as_bytes().to_vec();
            let message: GeminiCliMessage = simd_json::from_slice(&mut message_bytes)?;
            upsert_jsonl_message(&mut message_order, &mut latest_messages, message);
        }
        Ok(message_order
            .into_iter()
            .filter_map(|id| latest_messages.remove(&id))
            .collect())
    } else {
        let session: GeminiCliSession =
            simd_json::from_slice(&mut std::fs::read_to_string(file_path)?.into_bytes())?;
        Ok(session.messages)
    }
}

fn parse_json_session_file(file_path: &Path) -> Result<Vec<ConversationMessage>> {
    let session: GeminiCliSession =
        simd_json::from_slice(&mut std::fs::read_to_string(file_path)?.into_bytes())?;
    Ok(messages_from_session(file_path, session.messages))
}

fn upsert_jsonl_message(
    message_order: &mut Vec<String>,
    latest_messages: &mut HashMap<String, GeminiCliMessage>,
    message: GeminiCliMessage,
) {
    let id = match &message {
        GeminiCliMessage::User { id, .. }
        | GeminiCliMessage::Gemini { id, .. }
        | GeminiCliMessage::System { id, .. }
        | GeminiCliMessage::Error { id, .. }
        | GeminiCliMessage::Info { id, .. }
        | GeminiCliMessage::Warning { id, .. } => id.clone(),
    };

    if !latest_messages.contains_key(&id) {
        message_order.push(id.clone());
    }
    latest_messages.insert(id, message);
}

fn parse_jsonl_session_file(file_path: &Path) -> Result<Vec<ConversationMessage>> {
    let content = std::fs::read_to_string(file_path)?;
    let mut message_order = Vec::new();
    let mut latest_messages = HashMap::new();

    for line in content.lines().filter(|line| !line.trim().is_empty()) {
        let mut line_bytes = line.as_bytes().to_vec();
        let value: simd_json::OwnedValue = simd_json::from_slice(&mut line_bytes)?;

        if let Some(messages) = value
            .get("$set")
            .and_then(|set| set.get("messages"))
            .and_then(|messages| messages.as_array())
        {
            for message_value in messages {
                let mut message_bytes = simd_json::to_vec(message_value)?;
                let message: GeminiCliMessage = simd_json::from_slice(&mut message_bytes)?;
                upsert_jsonl_message(&mut message_order, &mut latest_messages, message);
            }
            continue;
        }

        if value.get("type").is_none() || value.get("id").is_none() {
            continue;
        }

        let mut message_bytes = line.as_bytes().to_vec();
        let message: GeminiCliMessage = simd_json::from_slice(&mut message_bytes)?;
        upsert_jsonl_message(&mut message_order, &mut latest_messages, message);
    }

    let messages = message_order
        .into_iter()
        .filter_map(|id| latest_messages.remove(&id))
        .collect();

    Ok(messages_from_session(file_path, messages))
}

#[async_trait]
impl Analyzer for GeminiCliAnalyzer {
    fn display_name(&self) -> &'static str {
        "Gemini CLI"
    }

    fn parse_tool_calls(&self, sources: &[DataSource]) -> Result<Vec<ToolCall>> {
        Ok(sources
            .par_iter()
            .flat_map(|source| tool_calls_from_file(&source.path).unwrap_or_default())
            .collect())
    }

    fn get_data_glob_patterns(&self) -> Vec<String> {
        let mut patterns = Vec::new();

        if let Some(home_dir) = dirs::home_dir() {
            let home_str = home_dir.to_string_lossy();
            patterns.push(format!("{home_str}/.gemini/tmp/*/chats/*.json"));
            patterns.push(format!("{home_str}/.gemini/tmp/*/chats/*.jsonl"));
        }

        patterns
    }

    fn discover_data_sources(&self) -> Result<Vec<DataSource>> {
        let sources = Self::data_dir()
            .filter(|d| d.is_dir())
            .into_iter()
            .flat_map(|tmp_dir| WalkDir::new(tmp_dir).into_iter())
            .filter_map(|e| e.ok())
            .filter(|e| is_gemini_cli_chat_path(e.path()))
            .map(|e| DataSource {
                path: e.into_path(),
            })
            .collect();

        Ok(sources)
    }

    fn is_available(&self) -> bool {
        Self::data_dir()
            .filter(|d| d.is_dir())
            .into_iter()
            .flat_map(|tmp_dir| WalkDir::new(tmp_dir).into_iter())
            .filter_map(|e| e.ok())
            .any(|e| is_gemini_cli_chat_path(e.path()))
    }

    fn parse_source(&self, source: &DataSource) -> Result<Vec<ConversationMessage>> {
        match source.path.extension().and_then(|ext| ext.to_str()) {
            Some("jsonl") => parse_jsonl_session_file(&source.path),
            _ => parse_json_session_file(&source.path),
        }
    }

    fn parse_sources_parallel(&self, sources: &[DataSource]) -> Vec<ConversationMessage> {
        let all_messages: Vec<ConversationMessage> = sources
            .par_iter()
            .flat_map(|source| self.parse_source(source).unwrap_or_default())
            .collect();
        crate::utils::deduplicate_by_local_hash(all_messages)
    }

    fn get_watch_directories(&self) -> Vec<PathBuf> {
        Self::data_dir()
            .filter(|d| d.is_dir())
            .into_iter()
            .collect()
    }

    fn is_valid_data_path(&self, path: &Path) -> bool {
        is_gemini_cli_chat_path(path)
    }

    fn contribution_strategy(&self) -> ContributionStrategy {
        ContributionStrategy::SingleSession
    }
}
