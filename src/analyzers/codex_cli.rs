use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use simd_json::prelude::*;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::analyzer::{Analyzer, DataSource};
use crate::contribution_cache::ContributionStrategy;
use crate::models::{
    PromptTokens, ServiceTier, calculate_total_cost_for_service_tier_at, split_openai_prompt_tokens,
};
use crate::types::{Application, ConversationMessage, MessageRole, Stats, ToolCall};
use crate::utils::{deserialize_utc_timestamp, hash_text, warn_once};

use std::sync::OnceLock;

const DEFAULT_FALLBACK_MODEL: &str = "gpt-5";

static FALLBACK_MODEL: OnceLock<String> = OnceLock::new();

fn codex_home_with_roots(codex_home: Option<&OsStr>, home_dir: Option<&Path>) -> Option<PathBuf> {
    codex_home
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir.map(|home| home.join(".codex")))
}

pub(crate) fn get_fallback_model_with_roots(
    codex_home: Option<&OsStr>,
    home_dir: Option<&Path>,
) -> String {
    codex_home_with_roots(codex_home, home_dir)
        .map(|codex_home| codex_home.join("config.toml"))
        .filter(|p| p.is_file())
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|content| {
            #[derive(Deserialize)]
            struct CodexConfig {
                model: Option<String>,
            }
            toml::from_str::<CodexConfig>(&content)
                .ok()?
                .model
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_FALLBACK_MODEL.to_string())
}

fn get_fallback_model() -> &'static str {
    FALLBACK_MODEL.get_or_init(|| {
        if cfg!(test) {
            DEFAULT_FALLBACK_MODEL.to_string()
        } else {
            let codex_home = std::env::var_os("CODEX_HOME");
            let home_dir = dirs::home_dir();
            get_fallback_model_with_roots(codex_home.as_deref(), home_dir.as_deref())
        }
    })
}

pub struct CodexCliAnalyzer;

impl CodexCliAnalyzer {
    pub fn new() -> Self {
        Self
    }

    fn data_dirs() -> Vec<PathBuf> {
        let codex_home = std::env::var_os("CODEX_HOME");
        let home_dir = dirs::home_dir();
        data_dirs_with_roots(codex_home.as_deref(), home_dir.as_deref())
    }
}

pub(crate) fn data_dirs_with_roots(
    codex_home: Option<&OsStr>,
    home_dir: Option<&Path>,
) -> Vec<PathBuf> {
    codex_home_with_roots(codex_home, home_dir)
        .map(|codex_home| {
            vec![
                codex_home.join("sessions"),
                codex_home.join("archived_sessions"),
            ]
        })
        .unwrap_or_default()
}

/// Session files are plain JSONL, or `*.jsonl.zst` once Codex compresses them.
fn session_file_name(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    Some(name.strip_suffix(".zst").unwrap_or(name))
}

pub(crate) fn is_codex_session_file(path: &Path) -> bool {
    session_file_name(path).is_some_and(|name| name.ends_with(".jsonl"))
}

pub(crate) fn canonical_session_path(file_path: &Path) -> PathBuf {
    // Drop a compression suffix so a session keeps the same identity (and hash)
    // after Codex compresses it in place.
    let Some(file_name) = session_file_name(file_path) else {
        return file_path.to_path_buf();
    };
    let uncompressed_path = file_path.with_file_name(file_name);
    let Some(archive_dir) = file_path
        .ancestors()
        .find(|path| path.file_name() == Some(OsStr::new("archived_sessions")))
    else {
        return uncompressed_path;
    };
    let Some(codex_dir) = archive_dir.parent() else {
        return uncompressed_path;
    };
    let Some(date) = file_name
        .strip_prefix("rollout-")
        .and_then(|rest| rest.get(..10))
        .and_then(|date| chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
    else {
        return uncompressed_path;
    };

    codex_dir
        .join("sessions")
        .join(date.format("%Y").to_string())
        .join(date.format("%m").to_string())
        .join(date.format("%d").to_string())
        .join(file_name)
}

pub(crate) fn discover_data_sources_in(
    data_dirs: impl IntoIterator<Item = PathBuf>,
) -> Vec<DataSource> {
    let mut seen_sessions = HashSet::new();
    data_dirs
        .into_iter()
        .filter(|dir| dir.is_dir())
        .flat_map(|dir| WalkDir::new(dir).into_iter())
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file() && is_codex_session_file(entry.path()))
        .filter(|entry| seen_sessions.insert(canonical_session_path(entry.path())))
        .map(|entry| DataSource {
            path: entry.into_path(),
        })
        .collect()
}

pub(crate) fn is_valid_data_path_in(path: &Path, data_dirs: &[PathBuf]) -> bool {
    path.is_file()
        && is_codex_session_file(path)
        && data_dirs.iter().any(|data_dir| path.starts_with(data_dir))
}

#[async_trait]
impl Analyzer for CodexCliAnalyzer {
    fn display_name(&self) -> &'static str {
        "Codex CLI"
    }

    fn get_data_glob_patterns(&self) -> Vec<String> {
        Self::data_dirs()
            .into_iter()
            .flat_map(|data_dir| {
                let base = data_dir.to_string_lossy().into_owned();
                [
                    format!("{base}/**/*.jsonl"),
                    format!("{base}/**/*.jsonl.zst"),
                ]
            })
            .collect()
    }

    fn discover_data_sources(&self) -> Result<Vec<DataSource>> {
        Ok(discover_data_sources_in(Self::data_dirs()))
    }

    fn is_available(&self) -> bool {
        Self::data_dirs()
            .into_iter()
            .filter(|d| d.is_dir())
            .flat_map(|dir| WalkDir::new(dir).into_iter())
            .filter_map(|e| e.ok())
            .any(|e| e.file_type().is_file() && is_codex_session_file(e.path()))
    }

    fn parse_source(&self, source: &DataSource) -> Result<Vec<ConversationMessage>> {
        // parse_codex_cli_jsonl_file returns (messages, model), we only need messages here
        parse_codex_cli_jsonl_file(&source.path).map(|(msgs, _model)| msgs)
    }

    /// Tool calls are `response_item` entries: a `function_call` (or
    /// `custom_tool_call`) carries the call id and name, and the matching
    /// `*_output` item gives the completion time.
    fn parse_tool_calls(&self, sources: &[DataSource]) -> Result<Vec<ToolCall>> {
        Ok(sources
            .par_iter()
            .flat_map(|source| tool_calls_from_file(&source.path).unwrap_or_default())
            .collect())
    }

    // Codex CLI doesn't need deduplication since each session is separate
    fn parse_sources_parallel(&self, sources: &[DataSource]) -> Vec<ConversationMessage> {
        sources
            .par_iter()
            .flat_map(|source| self.parse_source(source).unwrap_or_default())
            .collect()
    }

    fn get_watch_directories(&self) -> Vec<PathBuf> {
        Self::data_dirs()
            .into_iter()
            .filter(|d| d.is_dir())
            .collect()
    }

    fn is_valid_data_path(&self, path: &Path) -> bool {
        // Must be a .jsonl file under one of the watched Codex data directories.
        is_valid_data_path_in(path, &Self::data_dirs())
    }

    fn contribution_strategy(&self) -> ContributionStrategy {
        ContributionStrategy::SingleSession
    }
}

// CODEX CLI JSONL FILES SCHEMA - NEW WRAPPER FORMAT

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct CodexCliTokenUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cached_input_tokens: u64,
    /// Cache writes, logged by newer Codex CLI builds. Sessions signed in with
    /// ChatGPT always log 0 here; [`prompt_tokens`] fills that zero in.
    #[serde(default)]
    cache_write_input_tokens: u64,
    #[serde(default)]
    reasoning_output_tokens: u64,
    #[serde(default)]
    total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CodexCliTokenCountInfo {
    total_token_usage: Option<CodexCliTokenUsage>,
    last_token_usage: Option<CodexCliTokenUsage>,
    model_context_window: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CodexCliGitInfo {
    commit_hash: Option<String>,
    branch: Option<String>,
    repository_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CodexCliSessionMeta {
    id: String,
    #[serde(deserialize_with = "deserialize_utc_timestamp")]
    timestamp: DateTime<Utc>,
    cwd: Option<String>,
    originator: Option<String>,
    cli_version: Option<String>,
    instructions: Option<String>,
    git: Option<CodexCliGitInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CodexCliMessage {
    #[serde(rename = "type")]
    message_type: String,
    role: Option<String>,
    content: Option<simd_json::OwnedValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CodexCliTurnContext {
    cwd: Option<String>,
    approval_policy: Option<String>,
    model: Option<String>,
    summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CodexCliEventMsg {
    #[serde(rename = "type")]
    event_type: String,
    message: Option<String>,
    text: Option<String>,
    info: Option<CodexCliTokenCountInfo>,
}

// Wrapper structure for all entries
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CodexCliWrapper {
    #[serde(deserialize_with = "deserialize_utc_timestamp")]
    timestamp: DateTime<Utc>,
    #[serde(rename = "type")]
    entry_type: String,
    payload: simd_json::OwnedValue,
}

#[derive(Debug, Clone)]
struct SessionModel {
    name: String,
}

impl SessionModel {
    fn explicit(name: String) -> Self {
        Self { name }
    }

    fn inferred(name: String) -> Self {
        Self { name }
    }
}

fn is_probably_tool_json_text(text: &str) -> bool {
    let trimmed = text.trim_start();
    (trimmed.starts_with('{') || trimmed.starts_with("[{")) && trimmed.contains("\"tool\"")
}

fn is_noise_title_candidate(text: &str) -> bool {
    let trimmed = text.trim_start();
    is_probably_tool_json_text(trimmed)
        || trimmed.starts_with("<recommended_plugins>")
        || trimmed.starts_with("<environment_context>")
        || trimmed.starts_with("# AGENTS.md instructions for")
}

fn record_tool_call(name: &str, stats: &mut Stats) {
    stats.tool_calls = stats.tool_calls.saturating_add(1);
    match name {
        "exec_command" | "exec" | "shell" | "bash" | "local_shell" | "run_terminal_command" => {
            stats.terminal_commands = stats.terminal_commands.saturating_add(1);
        }
        "apply_patch" | "edit" | "edit_file" => {
            stats.files_edited = stats.files_edited.saturating_add(1);
        }
        "read" | "read_file" | "view_file" => {
            stats.files_read = stats.files_read.saturating_add(1);
        }
        "write" | "write_file" | "create_file" => {
            stats.files_added = stats.files_added.saturating_add(1);
        }
        _ => {}
    }
}

/// Returns (messages, detected_session_model_name)
/// Collect per-tool-call records from one Codex session file.
///
/// Compressed sessions (`*.jsonl.zst`) are decoded the same way the message
/// parser decodes them, so live and archived sessions behave identically.
pub(crate) fn tool_calls_from_file(file_path: &Path) -> Result<Vec<ToolCall>> {
    let conversation_hash = hash_text(&canonical_session_path(file_path).to_string_lossy());
    let mut buffer = Vec::new();
    if file_path
        .extension()
        .is_some_and(|extension| extension == "zst")
    {
        let mut decoder = zstd::stream::read::Decoder::new(File::open(file_path)?)?;
        // A truncated tail still decodes its complete records.
        let _ = decoder.read_to_end(&mut buffer);
    } else {
        File::open(file_path)?.read_to_end(&mut buffer)?;
    }

    let mut started: Vec<(String, String, DateTime<Utc>)> = Vec::new();
    let mut finished: std::collections::HashMap<String, DateTime<Utc>> =
        std::collections::HashMap::new();

    for line in buffer.split(|byte| *byte == b'\n') {
        if line.is_empty() || line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let mut line_bytes = line.to_vec();
        let Ok(wrapper) = simd_json::from_slice::<CodexCliWrapper>(&mut line_bytes) else {
            continue;
        };
        if wrapper.entry_type != "response_item" {
            continue;
        }
        let simd_json::OwnedValue::Object(map) = &wrapper.payload else {
            continue;
        };
        let Some(item_type) = map.get("type").and_then(|value| value.as_str()) else {
            continue;
        };
        let Some(call_id) = map.get("call_id").and_then(|value| value.as_str()) else {
            continue;
        };
        match item_type {
            "function_call" | "custom_tool_call" => {
                if let Some(name) = map.get("name").and_then(|value| value.as_str()) {
                    started.push((call_id.to_string(), name.to_string(), wrapper.timestamp));
                }
            }
            "function_call_output" | "custom_tool_call_output" => {
                finished.insert(call_id.to_string(), wrapper.timestamp);
            }
            _ => {}
        }
    }

    let mut seen = HashSet::with_capacity(started.len());
    Ok(started
        .into_iter()
        .filter(|(call_id, _, _)| seen.insert(call_id.clone()))
        .map(|(call_id, name, timestamp)| {
            let duration_ms = finished
                .get(&call_id)
                .map(|finished_at| (*finished_at - timestamp).num_milliseconds().max(0));
            ToolCall {
                conversation_hash: conversation_hash.clone(),
                timestamp,
                name,
                call_id: Some(call_id),
                duration_ms,
            }
        })
        .collect())
}

pub(crate) fn parse_codex_cli_jsonl_file(
    file_path: &Path,
) -> Result<(Vec<ConversationMessage>, Option<String>)> {
    // Pre-allocate for typical session sizes
    let mut entries = Vec::with_capacity(100);
    let file_path_str = file_path.to_string_lossy().into_owned();
    let session_path_str = canonical_session_path(file_path)
        .to_string_lossy()
        .into_owned();

    // Read entire file at once to avoid per-line allocations. Codex compresses
    // closed sessions in place to `*.jsonl.zst`, which is transparently decoded
    // here so both forms parse identically. The local data is never rewritten.
    let mut buffer = Vec::new();
    if file_path
        .extension()
        .is_some_and(|extension| extension == "zst")
    {
        let mut decoder = zstd::stream::read::Decoder::new(File::open(file_path)?)?;
        // A torn or truncated frame still decodes its complete blocks, so keep
        // those messages instead of dropping the whole session.
        if let Err(error) = decoder.read_to_end(&mut buffer) {
            warn_once(format!(
                "WARNING: Codex session {file_path_str} has a truncated compressed tail; parsing {} decoded bytes: {error}",
                buffer.len()
            ));
        }
    } else {
        File::open(file_path)?.read_to_end(&mut buffer)?;
    }

    let mut session_model: Option<SessionModel> = None;
    let mut previous_total_usage: Option<CodexCliTokenUsage> = None;
    // Skipped repeats still advance the hash index, so the hashes of the
    // messages after them do not change and are not uploaded twice.
    let mut skipped_token_counts = 0;
    let mut saw_token_usage = false;
    let mut _turn_context: Option<CodexCliTurnContext> = None;
    let mut current_tool_call_ids: HashSet<String> = HashSet::with_capacity(20);
    let mut current_tool_stats = Stats::default();
    let mut pending_tool_entries = Vec::new();
    let mut session_name: Option<String> = None;
    let mut fallback_session_name: Option<String> = None;
    let mut project_path: Option<String> = None;
    let mut project_hash = String::new();
    let mut has_repository_project_id = false;

    for line in buffer.split(|&b| b == b'\n') {
        // Skip empty lines
        if line.is_empty() || line.iter().all(|&b| b.is_ascii_whitespace()) {
            continue;
        }

        // simd_json needs mutable slice - copy this line only
        let mut line_buf = line.to_vec();
        let wrapper = match simd_json::from_slice::<CodexCliWrapper>(&mut line_buf) {
            Ok(wrapper) => wrapper,
            Err(_) => continue,
        };

        match wrapper.entry_type.as_str() {
            "session_meta" => {
                // Try to parse the payload as session metadata
                let mut payload_bytes = simd_json::to_vec(&wrapper.payload)?;
                if let Ok(session_meta) =
                    simd_json::from_slice::<CodexCliSessionMeta>(&mut payload_bytes)
                {
                    session_model =
                        extract_model_from_value(&wrapper.payload).map(SessionModel::explicit);
                    project_path = session_meta.cwd.as_deref().and_then(normalize_project_path);
                    if let Some(repository_url) = session_meta
                        .git
                        .as_ref()
                        .and_then(|git| git.repository_url.as_deref())
                        .map(str::trim)
                        .filter(|url| !url.is_empty())
                    {
                        project_hash = hash_text(repository_url);
                        has_repository_project_id = true;
                    } else if let Some(path) = project_path.as_deref() {
                        project_hash = hash_text(path);
                    }
                }
            }
            "turn_context" => {
                let mut payload_bytes = simd_json::to_vec(&wrapper.payload)?;
                if let Ok(context) =
                    simd_json::from_slice::<CodexCliTurnContext>(&mut payload_bytes)
                {
                    if let Some(cwd) = context.cwd.as_deref().and_then(normalize_project_path) {
                        if !has_repository_project_id {
                            project_hash = hash_text(&cwd);
                        }
                        project_path = Some(cwd);
                    }
                    if let Some(model_name) = extract_model_from_value(&wrapper.payload) {
                        session_model = Some(SessionModel::explicit(model_name));
                    }
                    if session_name.is_none()
                        && let Some(summary) = context.summary.clone()
                        && !summary.trim().is_empty()
                    {
                        let trimmed = summary.trim();
                        // Skip generic summaries like "auto"
                        if trimmed.to_lowercase() != "auto" {
                            session_name = Some(summary);
                        }
                    }
                    _turn_context = Some(context);
                }
            }
            "response_item" => {
                if let simd_json::OwnedValue::Object(map) = &wrapper.payload
                    && let Some(simd_json::OwnedValue::String(item_type)) = map.get("type")
                    && matches!(item_type.as_str(), "function_call" | "custom_tool_call")
                {
                    let call_id = match map.get("call_id") {
                        Some(simd_json::OwnedValue::String(call_id)) => call_id.clone(),
                        _ => format!(
                            "{}_{}",
                            wrapper.timestamp.to_rfc3339(),
                            current_tool_call_ids.len()
                        ),
                    };
                    if current_tool_call_ids.insert(call_id.clone())
                        && let Some(simd_json::OwnedValue::String(name)) = map.get("name")
                    {
                        let mut stats = Stats::default();
                        record_tool_call(name, &mut stats);
                        record_tool_call(name, &mut current_tool_stats);
                        pending_tool_entries.push(ConversationMessage {
                            application: Application::CodexCli,
                            date: wrapper.timestamp,
                            project_hash: project_hash.clone(),
                            project_path: project_path.clone(),
                            conversation_hash: hash_text(&session_path_str),
                            local_hash: None,
                            global_hash: hash_text(&format!("{session_path_str}_tool_{call_id}")),
                            model: Some(session_model.as_ref().map_or_else(
                                || get_fallback_model().to_string(),
                                |model| model.name.clone(),
                            )),
                            stats,
                            is_tool_result: false,
                            role: MessageRole::Assistant,
                            uuid: None,
                            session_name: session_name
                                .clone()
                                .or_else(|| fallback_session_name.clone()),
                        });
                    }
                    continue;
                }

                let mut payload_bytes = simd_json::to_vec(&wrapper.payload)?;
                if let Ok(message) = simd_json::from_slice::<CodexCliMessage>(&mut payload_bytes)
                    && message.message_type == "message"
                    && let Some(role) = &message.role
                {
                    match role.as_str() {
                        "user" => {
                            if fallback_session_name.is_none()
                                && let Some(content_val) = &message.content
                            {
                                let text_opt = match content_val {
                                    simd_json::OwnedValue::String(s) => {
                                        if s.is_empty() {
                                            None
                                        } else {
                                            Some(s.clone())
                                        }
                                    }
                                    simd_json::OwnedValue::Array(items) => {
                                        let mut result = None;
                                        for item in items.iter() {
                                            if let simd_json::OwnedValue::Object(map) = item {
                                                // Prefer input_text blocks for titles
                                                if let Some(simd_json::OwnedValue::String(kind)) =
                                                    map.get("type")
                                                    && kind == "input_text"
                                                    && let Some(simd_json::OwnedValue::String(text)) =
                                                        map.get("text")
                                                    && !text.is_empty()
                                                    && !is_probably_tool_json_text(text)
                                                {
                                                    result = Some(text.clone());
                                                    break;
                                                }
                                            }
                                        }
                                        result
                                    }
                                    simd_json::OwnedValue::Object(map) => {
                                        if let Some(simd_json::OwnedValue::String(text)) =
                                            map.get("text")
                                        {
                                            if !text.is_empty() && !is_probably_tool_json_text(text)
                                            {
                                                Some(text.clone())
                                            } else {
                                                None
                                            }
                                        } else {
                                            None
                                        }
                                    }
                                    _ => None,
                                };

                                if let Some(text_str) = text_opt
                                    && !is_noise_title_candidate(&text_str)
                                {
                                    let truncated = if text_str.chars().count() > 50 {
                                        let chars: String = text_str.chars().take(50).collect();
                                        format!("{}...", chars)
                                    } else {
                                        text_str
                                    };
                                    fallback_session_name = Some(truncated);
                                }
                            }

                            let effective_name = session_name
                                .clone()
                                .or_else(|| fallback_session_name.clone());

                            entries.push(ConversationMessage {
                                date: wrapper.timestamp,
                                global_hash: hash_text(&format!(
                                    "{}_{}_user_{}",
                                    session_path_str,
                                    wrapper.timestamp.to_rfc3339(),
                                    entries.len() + skipped_token_counts
                                )),
                                local_hash: None,
                                conversation_hash: hash_text(&session_path_str),
                                application: Application::CodexCli,
                                project_hash: project_hash.clone(),
                                project_path: project_path.clone(),
                                model: None,
                                stats: Stats::default(),
                                is_tool_result: false,
                                role: MessageRole::User,
                                uuid: None,
                                session_name: effective_name,
                            });
                        }
                        // Token usage is now emitted immediately when processing token_count
                        // events. We still track assistant messages without additional stats
                        // to avoid double-counting when Codex emits separate reasoning/tool
                        // outputs.
                        "assistant" if !saw_token_usage => {
                            let model_state = session_model.clone().unwrap_or_else(|| {
                                let fallback = SessionModel::inferred(
                                    get_fallback_model().to_string(),
                                );
                                warn_once(format!(
                                    "WARNING: session {file_path_str} missing model metadata; using fallback model {} for cost estimation.",
                                    fallback.name
                                ));
                                session_model = Some(fallback.clone());
                                fallback
                            });

                            entries.push(ConversationMessage {
                                application: Application::CodexCli,
                                model: Some(model_state.name.clone()),
                                global_hash: hash_text(&format!(
                                    "{}_{}_assistant_{}",
                                    session_path_str,
                                    wrapper.timestamp.to_rfc3339(),
                                    entries.len() + skipped_token_counts
                                )),
                                local_hash: None,
                                conversation_hash: hash_text(&session_path_str),
                                date: wrapper.timestamp,
                                project_hash: project_hash.clone(),
                                project_path: project_path.clone(),
                                stats: Stats::default(),
                                is_tool_result: false,
                                role: MessageRole::Assistant,
                                uuid: None,
                                session_name: session_name
                                    .clone()
                                    .or_else(|| fallback_session_name.clone()),
                            });
                        }
                        _ => {}
                    }
                }
            }
            "event_msg" => {
                let mut payload_bytes = simd_json::to_vec(&wrapper.payload)?;
                if let Ok(event) = simd_json::from_slice::<CodexCliEventMsg>(&mut payload_bytes)
                    && event.event_type == "token_count"
                {
                    if let Some(model_name) = extract_model_from_token_event(&wrapper.payload) {
                        session_model = Some(SessionModel::explicit(model_name));
                    }

                    if let Some(info) = event.info {
                        // Around compaction Codex can repeat its cumulative total
                        // after logging a tool call. Only the token counts repeat;
                        // Cloud already knows the tool stats by this event's hash.
                        // Keep that row and timestamp when it carries tool stats,
                        // or the next event could upload the same calls again.
                        let repeats_usage = info.total_token_usage.is_some()
                            && info.total_token_usage == previous_total_usage;
                        if repeats_usage && current_tool_stats.tool_calls == 0 {
                            skipped_token_counts += 1;
                            continue;
                        }

                        let usage = if let Some(last_usage) = info.last_token_usage.clone() {
                            Some(last_usage)
                        } else {
                            info.total_token_usage.clone().map(|total_usage| {
                                subtract_token_usage(&total_usage, previous_total_usage.as_ref())
                            })
                        };

                        if let Some(total_usage) = info.total_token_usage {
                            previous_total_usage = Some(total_usage);
                        }

                        if let Some(token_usage) = usage {
                            let model_state = session_model.clone().unwrap_or_else(|| {
                                let fallback = SessionModel::inferred(
                                    get_fallback_model().to_string(),
                                );
                                warn_once(format!(
                                    "WARNING: session {file_path_str} missing model metadata; using fallback model {} for cost estimation.",
                                    fallback.name
                                ));
                                session_model = Some(fallback.clone());
                                fallback
                            });

                            let mut stats = if repeats_usage {
                                Stats::default()
                            } else {
                                stats_from_usage(&token_usage, &model_state.name, wrapper.timestamp)
                            };
                            stats.tool_calls = current_tool_stats.tool_calls;
                            stats.files_read = current_tool_stats.files_read;
                            stats.files_edited = current_tool_stats.files_edited;
                            stats.files_added = current_tool_stats.files_added;
                            stats.terminal_commands = current_tool_stats.terminal_commands;
                            current_tool_call_ids.clear();
                            current_tool_stats = Stats::default();
                            pending_tool_entries.clear();

                            entries.push(ConversationMessage {
                                application: Application::CodexCli,
                                model: Some(model_state.name.clone()),
                                global_hash: hash_text(&format!(
                                    "{}_{}_token_{}",
                                    session_path_str,
                                    wrapper.timestamp.to_rfc3339(),
                                    entries.len() + skipped_token_counts
                                )),
                                local_hash: None,
                                conversation_hash: hash_text(&session_path_str),
                                date: wrapper.timestamp,
                                project_hash: project_hash.clone(),
                                project_path: project_path.clone(),
                                stats,
                                is_tool_result: false,
                                role: MessageRole::Assistant,
                                uuid: None,
                                session_name: session_name
                                    .clone()
                                    .or_else(|| fallback_session_name.clone()),
                            });

                            saw_token_usage = true;
                        }
                    }
                }
            }
            _ => {
                // Skip other types for now
            }
        }
    }

    entries.extend(pending_tool_entries);

    // Return both messages and the detected session model name
    let detected_model = session_model.map(|m| m.name);
    Ok((entries, detected_model))
}

fn normalize_project_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let portable = trimmed.replace('\\', "/");
    let normalized: PathBuf = Path::new(&portable).components().collect();
    Some(normalized.to_string_lossy().replace('\\', "/"))
}

/// Split a Codex token report into the buckets the cost calculator bills.
///
/// Codex logs OpenAI's usage fields: `input_tokens` is the whole prompt, and
/// `cached_input_tokens` and `cache_write_input_tokens` are parts of it. See
/// [`split_openai_prompt_tokens`] for how a logged write count of 0 is filled
/// in.
fn prompt_tokens(
    usage: &CodexCliTokenUsage,
    model_name: &str,
    effective_at: DateTime<Utc>,
) -> PromptTokens {
    split_openai_prompt_tokens(
        model_name,
        ServiceTier::Standard,
        Some(effective_at),
        usage.input_tokens,
        usage.cached_input_tokens,
        usage.cache_write_input_tokens,
    )
}

fn stats_from_usage(
    usage: &CodexCliTokenUsage,
    model_name: &str,
    effective_at: DateTime<Utc>,
) -> Stats {
    let prompt = prompt_tokens(usage, model_name, effective_at);

    // Codex's output_tokens already include any reasoning tokens, so they are
    // billed as-is; reasoning_tokens is kept for display only.
    let cost = calculate_total_cost_for_service_tier_at(
        model_name,
        ServiceTier::Standard,
        prompt.input,
        usage.output_tokens,
        prompt.cache_write,
        prompt.cache_read,
        Some(effective_at),
    );

    Stats {
        input_tokens: prompt.input,
        output_tokens: usage.output_tokens,
        reasoning_tokens: usage.reasoning_output_tokens,
        cache_creation_tokens: prompt.cache_write,
        cache_read_tokens: prompt.cache_read,
        cached_tokens: prompt.cache_read + prompt.cache_write,
        cost,
        tool_calls: 0,
        ..Default::default()
    }
}

fn subtract_token_usage(
    current: &CodexCliTokenUsage,
    previous: Option<&CodexCliTokenUsage>,
) -> CodexCliTokenUsage {
    let prev_input = previous.map_or(0, |p| p.input_tokens);
    let prev_cached = previous.map_or(0, |p| p.cached_input_tokens);
    let prev_cache_write = previous.map_or(0, |p| p.cache_write_input_tokens);
    let prev_output = previous.map_or(0, |p| p.output_tokens);
    let prev_reasoning = previous.map_or(0, |p| p.reasoning_output_tokens);
    let prev_total = previous.map_or(0, |p| p.total_tokens);

    CodexCliTokenUsage {
        input_tokens: current.input_tokens.saturating_sub(prev_input),
        cached_input_tokens: current.cached_input_tokens.saturating_sub(prev_cached),
        cache_write_input_tokens: current
            .cache_write_input_tokens
            .saturating_sub(prev_cache_write),
        output_tokens: current.output_tokens.saturating_sub(prev_output),
        reasoning_output_tokens: current
            .reasoning_output_tokens
            .saturating_sub(prev_reasoning),
        total_tokens: current.total_tokens.saturating_sub(prev_total),
    }
}

fn extract_model_from_token_event(payload: &simd_json::OwnedValue) -> Option<String> {
    if let simd_json::OwnedValue::Object(map) = payload
        && let Some(info_value) = map.get("info")
    {
        return extract_model_from_value(info_value);
    }
    None
}

fn extract_model_from_value(value: &simd_json::OwnedValue) -> Option<String> {
    extract_model_from_value_rec(value, 0)
}

fn extract_model_from_value_rec(value: &simd_json::OwnedValue, depth: usize) -> Option<String> {
    if depth > 4 {
        return None;
    }

    match value {
        simd_json::OwnedValue::Object(map) => {
            for key in ["model", "model_name", "modelName"] {
                if let Some(simd_json::OwnedValue::String(model)) = map.get(key)
                    && let Some(normalized) = normalize_model_name(model)
                {
                    return Some(normalized);
                }
            }

            for key in ["metadata", "info"] {
                if let Some(nested) = map.get(key)
                    && let Some(model) = extract_model_from_value_rec(nested, depth + 1)
                {
                    return Some(model);
                }
            }

            None
        }
        simd_json::OwnedValue::Array(items) => items
            .iter()
            .find_map(|item| extract_model_from_value_rec(item, depth + 1)),
        _ => None,
    }
}

fn normalize_model_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_project_path;

    #[test]
    fn project_paths_are_normalized_independently_of_host_separators() {
        assert_eq!(
            normalize_project_path(r"C:\work\.\splitrail"),
            Some("C:/work/splitrail".to_string())
        );
        assert_eq!(
            normalize_project_path("/home/user/./splitrail"),
            Some("/home/user/splitrail".to_string())
        );
    }
}
