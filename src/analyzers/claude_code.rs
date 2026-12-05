use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use simd_json::prelude::*;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use crate::analyzer::{Analyzer, DataSource};
use crate::contribution_cache::ContributionStrategy;
use crate::models::calculate_total_cost_for_context_at;
use crate::types::{Application, ConversationMessage, MessageRole, Stats, ToolCall};
use crate::utils::{fast_hash, hash_text};
use walkdir::WalkDir;

// Type alias for parse_jsonl_file return type: messages, summaries, uuids,
// fallback session name (first prompt), and session title (rename or AI title)
type ParseResult = (
    Vec<ConversationMessage>,
    HashMap<String, String>,
    Vec<String>,
    Option<String>,
    Option<String>,
);

/// Parent transcript titles, keyed by path and invalidated by size and mtime,
/// so a session's subagents don't each re-read the parent transcript.
type TitleCacheEntry = (u64, Option<SystemTime>, Option<String>);
static SESSION_TITLES: LazyLock<parking_lot::Mutex<HashMap<PathBuf, TitleCacheEntry>>> =
    LazyLock::new(Default::default);

pub(crate) fn claude_projects_dir(
    config_dir: Option<&OsStr>,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    config_dir
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir.map(|home| home.join(".claude")))
        .map(|config_dir| config_dir.join("projects"))
}

/// Claude Code deletes transcripts older than `cleanupPeriodDays` (30 by default),
/// which takes that history out of Splitrail's stats too.
const RECOMMENDED_CLEANUP_PERIOD_DAYS: u64 = 365;

/// Claude Code's settings.json is a few KB; anything bigger isn't worth reading for a hint.
const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;

/// Returns a warning when the Claude Code settings file at `settings_path` leaves
/// `cleanupPeriodDays` unset or below [`RECOMMENDED_CLEANUP_PERIOD_DAYS`].
///
/// Best effort: a missing file means Claude Code's default applies, but anything we
/// can't read cheaply (not a regular file, too large, read or parse error) is skipped
/// silently so the check can never hold up startup.
pub(crate) fn cleanup_period_warning(settings_path: &Path) -> Option<String> {
    let days = match std::fs::metadata(settings_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return None,
        Ok(meta) if !meta.is_file() || meta.len() > MAX_SETTINGS_BYTES => return None,
        Ok(_) => {
            let mut bytes = std::fs::read(settings_path).ok()?;
            let settings = simd_json::to_owned_value(&mut bytes).ok()?;
            settings.get("cleanupPeriodDays").and_then(|v| v.as_u64())
        }
    };
    if days.is_some_and(|days| days >= RECOMMENDED_CLEANUP_PERIOD_DAYS) {
        return None;
    }
    let current = match days {
        Some(days) => format!("cleanupPeriodDays is {days}"),
        None => "cleanupPeriodDays is not set (default 30)".to_string(),
    };
    Some(format!(
        "Claude Code deletes conversations older than cleanupPeriodDays, so Splitrail \
         loses them too. {current}; set it to at least {RECOMMENDED_CLEANUP_PERIOD_DAYS} \
         in {} to keep your usage history.",
        settings_path.display()
    ))
}

pub struct ClaudeCodeAnalyzer {
    discovery_was_complete: AtomicBool,
}

impl ClaudeCodeAnalyzer {
    pub const DISPLAY_NAME: &str = "Claude Code";

    pub fn new() -> Self {
        Self {
            discovery_was_complete: AtomicBool::new(true),
        }
    }

    fn data_dir() -> Option<PathBuf> {
        let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR");
        let home_dir = dirs::home_dir();
        claude_projects_dir(config_dir.as_deref(), home_dir.as_deref())
    }

    /// See [`cleanup_period_warning`]; silent for users without Claude Code data.
    pub fn settings_warning() -> Option<String> {
        let projects_dir = Self::data_dir().filter(|dir| dir.is_dir())?;
        cleanup_period_warning(&projects_dir.parent()?.join("settings.json"))
    }

    pub(crate) fn discover_sources_in(&self, projects_dir: &Path) -> Vec<DataSource> {
        let mut sources = Vec::new();
        let mut complete = true;
        for entry in WalkDir::new(projects_dir)
            .min_depth(2)
            .into_iter()
            .filter_entry(|entry| is_claude_transcript_tree_path(projects_dir, entry.path()))
        {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    complete = false;
                    crate::utils::warn_once(format!(
                        "Skipping unreadable Claude Code transcript path: {error}"
                    ));
                    continue;
                }
            };
            if entry.file_type().is_file() && is_claude_transcript_path(projects_dir, entry.path())
            {
                sources.push(DataSource {
                    path: entry.into_path(),
                });
            }
        }
        self.discovery_was_complete
            .store(complete, Ordering::Release);
        sources.sort_by(|left, right| {
            left.path
                .components()
                .count()
                .cmp(&right.path.components().count())
                .then_with(|| left.path.cmp(&right.path))
        });
        sources
    }

    pub(crate) fn parse_live_source(source: &DataSource) -> Result<Vec<ConversationMessage>> {
        let project_hash = Self::data_dir()
            .map(|projects_dir| extract_and_hash_project_id_in(&projects_dir, &source.path))
            .unwrap_or_else(|| extract_and_hash_project_id(&source.path));
        let conversation_hash = crate::utils::hash_text(&source.path.to_string_lossy());
        let file = File::open(&source.path)?;
        let (mut messages, summaries, _uuids, fallback, title) =
            parse_jsonl_file(&source.path, file, &project_hash, &conversation_hash)?;
        // A subagent transcript carries no title of its own, so it is named after
        // its parent session plus its task label (or its first prompt) to tell
        // siblings apart.
        let parent = parent_transcript_path(&source.path);
        let label = parent
            .as_ref()
            .and_then(|_| subagent_description(&source.path))
            .or(fallback);
        let name = title
            .or_else(|| summaries.into_iter().next().map(|(_, name)| name))
            .or_else(|| {
                parent
                    .and_then(|parent| cached_session_title(&parent))
                    .map(|parent_title| subagent_session_name(&parent_title, label.as_deref()))
            })
            .or(label);
        if let Some(name) = name {
            for message in &mut messages {
                if message.session_name.is_none() {
                    message.session_name = Some(name.clone());
                }
            }
        }
        Ok(messages)
    }
}

#[async_trait]
impl Analyzer for ClaudeCodeAnalyzer {
    fn display_name(&self) -> &'static str {
        Self::DISPLAY_NAME
    }

    fn get_data_glob_patterns(&self) -> Vec<String> {
        let mut patterns = Vec::new();

        if let Some(projects_dir) = Self::data_dir() {
            let projects_str = projects_dir.to_string_lossy();
            patterns.push(format!("{projects_str}/*/*.jsonl"));
            patterns.push(format!("{projects_str}/*/*/subagents/**/*.jsonl"));
        }

        patterns
    }

    fn discover_data_sources(&self) -> Result<Vec<DataSource>> {
        Ok(Self::data_dir()
            .filter(|directory| directory.is_dir())
            .map(|projects_dir| self.discover_sources_in(&projects_dir))
            .unwrap_or_default())
    }

    fn parse_source(&self, source: &DataSource) -> Result<Vec<ConversationMessage>> {
        let conversation_hash = crate::utils::hash_text(&source.path.to_string_lossy());
        let messages = Self::parse_live_source(source)?;
        Ok(deduplicate_messages(
            super::claude_code_history::merge_session(messages, &conversation_hash),
        ))
    }

    /// Tool calls come from `tool_use` blocks, and their duration from the
    /// matching `tool_result`: Claude Code writes the result as a later user
    /// message that references the call's id.
    fn parse_tool_calls(&self, sources: &[DataSource]) -> Result<Vec<ToolCall>> {
        use rayon::prelude::*;
        Ok(sources
            .par_iter()
            .flat_map(|source| tool_calls_from_file(&source.path).unwrap_or_default())
            .collect())
    }

    fn parse_sources_parallel_with_paths(
        &self,
        sources: &[DataSource],
    ) -> Vec<(PathBuf, Vec<ConversationMessage>)> {
        let grouped = sources
            .par_iter()
            .map(|source| match Self::parse_live_source(source) {
                Ok(messages) => (source.path.clone(), messages),
                Err(error) => {
                    eprintln!(
                        "Failed to parse {} source {:?}: {}",
                        self.display_name(),
                        source.path,
                        error
                    );
                    (source.path.clone(), Vec::new())
                }
            })
            .collect();
        deduplicate_grouped_messages(super::claude_code_history::merge_grouped(
            grouped,
            self.discovery_was_complete.load(Ordering::Acquire),
        ))
    }

    // Claude Code has complex cross-file deduplication, so we override get_stats_with_sources
    fn get_stats_with_sources(
        &self,
        sources: Vec<DataSource>,
    ) -> Result<crate::types::AgenticCodingToolStats> {
        let messages: Vec<ConversationMessage> = deduplicate_messages(
            self.parse_sources_parallel_with_paths(&sources)
                .into_iter()
                .flat_map(|(_, messages)| messages)
                .collect(),
        );

        // Aggregate stats
        let mut daily_stats = crate::utils::aggregate_by_date(&messages);
        daily_stats.retain(|date, _| date != "unknown");
        let num_conversations = daily_stats
            .values()
            .map(|stats| stats.conversations as u64)
            .sum();

        Ok(crate::types::AgenticCodingToolStats {
            daily_stats,
            num_conversations,
            messages,
            analyzer_name: self.display_name().to_string(),
        })
    }

    fn remove_source_state(&self, path: &Path) -> Result<()> {
        super::claude_code_history::remove_session(&crate::utils::hash_text(
            &path.to_string_lossy(),
        ))
    }

    fn get_watch_directories(&self) -> Vec<PathBuf> {
        Self::data_dir()
            .filter(|d| d.is_dir())
            .into_iter()
            .collect()
    }

    fn is_valid_data_path(&self, path: &Path) -> bool {
        path.is_file()
            && Self::data_dir()
                .is_some_and(|projects_dir| is_claude_transcript_path(&projects_dir, path))
    }

    fn is_available(&self) -> bool {
        Self::data_dir()
            .filter(|directory| directory.is_dir())
            .is_some_and(|projects_dir| {
                WalkDir::new(&projects_dir)
                    .min_depth(2)
                    .into_iter()
                    .filter_entry(|entry| {
                        is_claude_transcript_tree_path(&projects_dir, entry.path())
                    })
                    .filter_map(Result::ok)
                    .any(|entry| {
                        entry.file_type().is_file()
                            && is_claude_transcript_path(&projects_dir, entry.path())
                    })
            })
    }

    fn contribution_strategy(&self) -> ContributionStrategy {
        ContributionStrategy::SingleSession
    }

    fn requires_full_reload_for_source_change(&self) -> bool {
        true
    }
}

// Claude Code specific implementation functions

type DedupEntry = (usize, ConversationMessage, HashSet<TokenFingerprint>);

pub(crate) fn deduplicate_grouped_messages(
    grouped: Vec<(PathBuf, Vec<ConversationMessage>)>,
) -> Vec<(PathBuf, Vec<ConversationMessage>)> {
    let mut result: Vec<_> = grouped
        .iter()
        .map(|(path, _)| (path.clone(), Vec::new()))
        .collect();
    let mut deduplicated: HashMap<String, (usize, usize, HashSet<TokenFingerprint>)> =
        HashMap::new();

    for (source_index, (_, messages)) in grouped.into_iter().enumerate() {
        for message in messages {
            let Some(local_hash) = message.local_hash.clone() else {
                result[source_index].1.push(message);
                continue;
            };
            let fingerprint = (
                message.stats.input_tokens,
                message.stats.output_tokens,
                message.stats.cache_creation_tokens,
                message.stats.cache_read_tokens,
                message.stats.cached_tokens,
            );

            if let Some((owner_source, owner_message, seen_fingerprints)) =
                deduplicated.get_mut(&local_hash)
            {
                merge_message_into(
                    &mut result[*owner_source].1[*owner_message],
                    &message,
                    seen_fingerprints,
                    fingerprint,
                );
            } else {
                let owner_message = result[source_index].1.len();
                result[source_index].1.push(message);
                deduplicated.insert(
                    local_hash,
                    (source_index, owner_message, HashSet::from([fingerprint])),
                );
            }
        }
    }

    result
}

pub(crate) fn deduplicate_messages(messages: Vec<ConversationMessage>) -> Vec<ConversationMessage> {
    let mut dedup_map: HashMap<String, DedupEntry> = HashMap::with_capacity(messages.len());
    let mut no_hash_messages = Vec::new();

    for (order, message) in messages.into_iter().enumerate() {
        let Some(local_hash) = message.local_hash.clone() else {
            no_hash_messages.push((order, message));
            continue;
        };
        let fingerprint = (
            message.stats.input_tokens,
            message.stats.output_tokens,
            message.stats.cache_creation_tokens,
            message.stats.cache_read_tokens,
            message.stats.cached_tokens,
        );
        dedup_map
            .entry(local_hash)
            .and_modify(|(_, existing, seen_fingerprints)| {
                merge_message_into(existing, &message, seen_fingerprints, fingerprint);
            })
            .or_insert_with(|| {
                let mut seen_fingerprints = HashSet::new();
                seen_fingerprints.insert(fingerprint);
                (order, message, seen_fingerprints)
            });
    }

    let mut result: Vec<_> = dedup_map
        .into_values()
        .map(|(order, message, _)| (order, message))
        .chain(no_hash_messages)
        .collect();
    result.sort_by_key(|(order, _)| *order);
    result.into_iter().map(|(_, message)| message).collect()
}

fn is_claude_transcript_tree_path(projects_dir: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(projects_dir) else {
        return false;
    };
    let components: Vec<_> = relative.components().collect();

    matches!(components.as_slice(), [] | [_] | [_, _])
        || matches!(components.as_slice(), [_, _, subagents, ..] if subagents.as_os_str() == "subagents")
}

pub(crate) fn is_claude_transcript_path(projects_dir: &Path, path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "jsonl")
        && is_claude_transcript_tree_path(projects_dir, path)
        && path
            .strip_prefix(projects_dir)
            .is_ok_and(|relative| relative.components().count() >= 2)
}

// Helper function to extract project ID from Claude Code file path and hash it
pub fn extract_and_hash_project_id(file_path: &Path) -> String {
    // Claude Code path formats:
    // ~/.claude/projects/{PROJECT_ID}/{conversation_uuid}.jsonl
    // ~/.claude/projects/{PROJECT_ID}/{conversation_uuid}/subagents/**/agent-{AGENT_ID}.jsonl
    let components: Vec<_> = file_path.components().collect();
    let project_id = components.windows(3).find_map(|components| {
        (components[0].as_os_str() == ".claude" && components[1].as_os_str() == "projects")
            .then(|| components[2].as_os_str().to_str())
            .flatten()
    });

    project_id
        .map(hash_text)
        .unwrap_or_else(|| hash_text(&file_path.to_string_lossy()))
}

pub(crate) fn extract_and_hash_project_id_in(projects_dir: &Path, file_path: &Path) -> String {
    file_path
        .strip_prefix(projects_dir)
        .ok()
        .and_then(|relative| relative.components().next())
        .and_then(|project_id| project_id.as_os_str().to_str())
        .map(hash_text)
        .unwrap_or_else(|| extract_and_hash_project_id(file_path))
}

// CLAUDE CODE JSONL FILES SCHEMA

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")] // Inconsistently, this data is snake_case in the JSONL files.
pub enum ContentBlock {
    ToolUse {
        id: String,
        name: String,
        input: simd_json::OwnedValue, // e.g. "toolu_01K7hbuwktKtti8mQb1wH2q8"
    },
    ToolResult {
        tool_use_id: String, // e.g. "toolu_01K7hbuwktKtti8mQb1wH2q8"
        #[serde(default)]
        content: Option<Content>, // e.g. "Found 4 files\nC:\\..." — absent for empty results
    },
    Text {
        text: serde_bytes::ByteBuf,
    },
    Thinking {
        thinking: serde_bytes::ByteBuf,
        signature: String,
    },
    Image {
        source: ImageSource,
    },
    // Catch-all for unknown/new content block types (e.g. tool_reference, redacted_thinking)
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Content {
    String(serde_bytes::ByteBuf),
    Blocks(Vec<ContentBlock>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ImageSource {
    Base64 { media_type: String, data: String },
}

/// Deserializes a JSON value as u64, treating null as 0.
/// Needed because some providers (e.g. OpenRouter) send `null` for token counts
/// instead of omitting the field, and `#[serde(default)]` only handles missing fields.
fn deserialize_u64_or_null<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u64>::deserialize(deserializer)?.unwrap_or(0))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default, deserialize_with = "deserialize_u64_or_null")]
    pub input_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_u64_or_null")]
    pub output_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_u64_or_null")]
    pub cache_creation_input_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_u64_or_null")]
    pub cache_read_input_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
// This does NOT get renamed to camelCase, inconsistently enough.
struct Message {
    id: Option<String>,
    r#type: Option<String>, // "message"
    role: Option<String>,   // "assistant" or "user"
    model: Option<String>,  // e.g. "claude-sonnet-4-20250514"
    content: Option<Content>,
    stop_reason: Option<String>,
    stop_sequence: Option<String>,
    usage: Option<Usage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeCodeSummaryEntry {
    summary: String,
    leaf_uuid: String,
}

/// Written when the user renames a session; the latest one is the current name.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeCodeCustomTitleEntry {
    custom_title: String,
}

/// Claude Code's generated title for a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeCodeAiTitleEntry {
    ai_title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeCodeFileHistorySnapshotEntry {
    #[serde(flatten)]
    fields: simd_json::OwnedValue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeCodeProgressEntry {
    #[serde(flatten)]
    fields: simd_json::OwnedValue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeCodeMessageEntry {
    r#type: Option<String>,      // "assistant" or "user"
    parent_uuid: Option<String>, // e.g. "773f9fdc-51ed-41cc-b107-19e5418bcf13"
    is_sidechain: Option<bool>,
    user_type: Option<String>,  // e.g. "external"
    cwd: Option<String>,        // e.g. "C:\test"
    session_id: Option<String>, // e.g. "92a07d6b-b12d-40d7-b184-aa04762ba0d6"
    version: Option<String>,    // e.g. "1.0.61"
    message: Option<Message>,
    tool_use_result: Option<simd_json::OwnedValue>, // For user messages only.
    request_id: Option<String>,                     // e.g. "req_0191C3ttfWOg3zRCDNdSFGv3"
    uuid: String,                                   // e.g. "a6ae4765-8274-4d00-8433-4fb28f4b387b"
    timestamp: DateTime<Utc>,                       // e.g. "2025-07-12T22:12:00.572Z"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeCodeQueueOperationEntry {
    operation: String, // "enqueue" or "dequeue"
    timestamp: DateTime<Utc>,
    #[allow(dead_code)]
    content: Option<simd_json::OwnedValue>, // Can be array of content blocks or string
    session_id: String,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ClaudeCodeEntry {
    #[serde(alias = "summary")]
    Summary(ClaudeCodeSummaryEntry),
    #[serde(rename = "custom-title")]
    CustomTitle(ClaudeCodeCustomTitleEntry),
    #[serde(rename = "ai-title")]
    AiTitle(ClaudeCodeAiTitleEntry),
    #[serde(rename = "file-history-snapshot")]
    FileHistorySnapshot(ClaudeCodeFileHistorySnapshotEntry),
    #[serde(alias = "user", alias = "assistant", alias = "system")]
    Message(ClaudeCodeMessageEntry),
    #[serde(rename = "queue-operation")]
    QueueOperation(ClaudeCodeQueueOperationEntry),
    #[serde(rename = "progress")]
    Progress(ClaudeCodeProgressEntry),
    // Catch-all for unknown/new entry types (e.g. last-prompt)
    #[serde(other)]
    Other,
}

pub mod tool_schema {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct TodoWriteInputTodo {
        pub id: String,       // e.g. "1"
        pub title: String,    // e.g. "Explore current directory structure"
        pub status: String,   // e.g. "completed"
        pub priority: String, // e.g. "high"
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[allow(dead_code)]
    pub struct TodoWriteInput {
        pub todos: Vec<TodoWriteInputTodo>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[allow(dead_code)]
    pub struct TodoWriteResultTodo {
        pub content: String,
        pub status: String,
        pub priority: String,
        pub id: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct TodoWriteResult {
        pub old_todos: Vec<TodoWriteInputTodo>,
        pub new_todos: Vec<TodoWriteInputTodo>,
    }
}

pub fn extract_tool_stats(
    message_content: &Content,
    tool_use_result: &Option<simd_json::OwnedValue>,
) -> Stats {
    let mut stats = Stats::default();

    if let Content::Blocks(blocks) = message_content {
        for block in blocks {
            let tool_name = match block {
                ContentBlock::ToolUse { name, .. } => name,
                _ => continue,
            };

            match tool_name.as_str() {
                "Read" => stats.files_read += 1,
                "Edit" | "MultiEdit" => stats.files_edited += 1,
                "Write" => stats.files_added += 1,
                "Bash" => stats.terminal_commands += 1,
                "Glob" => stats.file_searches += 1,
                "Grep" => stats.file_content_searches += 1,
                "TodoWrite" => stats.todo_writes += 1,
                "TodoRead" => stats.todo_reads += 1,
                _ => {}
            }
        }
    }

    if let Some(tool_result) = &tool_use_result
        && let Ok(todo_write_result) =
            simd_json::serde::from_owned_value::<tool_schema::TodoWriteResult>(tool_result.clone())
    {
        let old_todos = todo_write_result.old_todos;
        let new_todos = todo_write_result.new_todos;

        if new_todos.len() > old_todos.len() {
            let created = (new_todos.len() - old_todos.len()) as u64;
            stats.todos_created += created;
        }

        let old_completed = old_todos
            .iter()
            .filter(|todo| todo.status == "completed")
            .count();
        let new_completed = new_todos
            .iter()
            .filter(|todo| todo.status == "completed")
            .count();

        if new_completed > old_completed {
            let completed = (new_completed - old_completed) as u64;
            stats.todos_completed += completed;
        }

        let old_in_progress = old_todos
            .iter()
            .filter(|todo| todo.status == "in_progress")
            .count();
        let new_in_progress = new_todos
            .iter()
            .filter(|todo| todo.status == "in_progress")
            .count();

        if new_in_progress > old_in_progress {
            let in_progress = (new_in_progress - old_in_progress) as u64;
            stats.todos_in_progress += in_progress;
        }
    }

    stats
}

#[cfg(test)]
pub fn calculate_cost_from_tokens(usage: &Usage, model_name: &str) -> f64 {
    calculate_total_cost_for_context_at(
        model_name,
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_creation_input_tokens,
        usage.cache_read_input_tokens,
        anthropic_prompt_tokens(usage),
        None,
    )
}

/// Total prompt size of one Anthropic Messages API request.
///
/// Anthropic reports `input_tokens`, `cache_creation_input_tokens`, and
/// `cache_read_input_tokens` as disjoint slices of the prompt, so their sum is
/// the whole prompt. Claude Code selects long-prompt rate cards (Haiku 5.5's
/// above-100K bracket) from exactly this sum. The shared calculator's default
/// reconstruction, `input + max(write, read)`, exists for sources whose read
/// and write counts can overlap; using it here would undercount a request such
/// as 1K input + 60K read + 50K write and price it at the short-prompt rate.
fn anthropic_prompt_tokens(usage: &Usage) -> u64 {
    usage
        .input_tokens
        .saturating_add(usage.cache_creation_input_tokens)
        .saturating_add(usage.cache_read_input_tokens)
}

pub fn calculate_cost_from_tokens_at(
    usage: &Usage,
    model_name: &str,
    effective_at: DateTime<Utc>,
) -> f64 {
    // Claude Code transcripts carry no service tier, so standard pricing is
    // the only applicable rate card; the context-aware entry point is the
    // standard-tier calculator that accepts an explicit prompt size.
    calculate_total_cost_for_context_at(
        model_name,
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_creation_input_tokens,
        usage.cache_read_input_tokens,
        anthropic_prompt_tokens(usage),
        Some(effective_at),
    )
}

/// Collect per-tool-call records from one Claude Code transcript.
///
/// Only identity and timing: the call id, the tool name, and — when the result
/// message is present — a real duration. Arguments and results stay out of
/// telemetry.
pub(crate) fn tool_calls_from_file(path: &Path) -> Result<Vec<ToolCall>> {
    let conversation_hash = hash_text(&path.to_string_lossy());
    let mut buffer = Vec::new();
    File::open(path)?.read_to_end(&mut buffer)?;

    let mut started: Vec<(String, String, DateTime<Utc>)> = Vec::new();
    let mut finished: HashMap<String, DateTime<Utc>> = HashMap::new();

    for line in buffer.split(|byte| *byte == b'\n') {
        if line.is_empty() || line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let mut line_bytes = line.to_vec();
        let Ok(ClaudeCodeEntry::Message(message)) =
            simd_json::from_slice::<ClaudeCodeEntry>(&mut line_bytes)
        else {
            continue;
        };
        let Some(Content::Blocks(blocks)) = message
            .message
            .as_ref()
            .and_then(|message| message.content.clone())
        else {
            continue;
        };
        for block in blocks {
            match block {
                ContentBlock::ToolUse { id, name, .. } => {
                    started.push((id, name, message.timestamp));
                }
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    finished.insert(tool_use_id, message.timestamp);
                }
                _ => {}
            }
        }
    }

    let mut seen = HashSet::with_capacity(started.len());
    Ok(started
        .into_iter()
        .filter(|(id, _, _)| seen.insert(id.clone()))
        .map(|(id, name, timestamp)| {
            let duration_ms = finished
                .get(&id)
                .map(|finished_at| (*finished_at - timestamp).num_milliseconds().max(0));
            ToolCall {
                conversation_hash: conversation_hash.clone(),
                timestamp,
                name,
                call_id: Some(id),
                duration_ms,
            }
        })
        .collect())
}

pub fn parse_jsonl_file<R: Read>(
    path: &Path,
    mut reader: R,
    project_hash: &str,
    conversation_hash: &str,
) -> Result<ParseResult> {
    // Pre-allocate collections based on typical file sizes
    let estimated_messages = 50;
    let mut messages = Vec::with_capacity(estimated_messages);
    let mut summaries = HashMap::with_capacity(10);
    let mut all_uuids = Vec::with_capacity(estimated_messages);
    let mut fallback_session_name = None;
    let mut custom_title = None;
    let mut ai_title = None;

    let mut current_model = None;
    let mut current_project_path = None;

    // Read entire file at once to avoid per-line allocations
    let mut buffer = Vec::new();
    reader.read_to_end(&mut buffer)?;

    for (i, line) in buffer.split(|&b| b == b'\n').enumerate() {
        // Skip empty lines
        if line.is_empty() || line.iter().all(|&b| b.is_ascii_whitespace()) {
            continue;
        }

        // simd_json needs mutable slice - copy this line only
        let mut line_buf = line.to_vec();
        let parsed_line = simd_json::from_slice::<ClaudeCodeEntry>(&mut line_buf);
        match parsed_line {
            Ok(ClaudeCodeEntry::Summary(summary)) => {
                summaries.insert(summary.leaf_uuid, summary.summary);
            }
            Ok(ClaudeCodeEntry::CustomTitle(entry)) => {
                record_title(&mut custom_title, &entry.custom_title);
            }
            Ok(ClaudeCodeEntry::AiTitle(entry)) => {
                record_title(&mut ai_title, &entry.ai_title);
            }
            Ok(ClaudeCodeEntry::Message(entry)) => {
                if let Some(cwd) = entry.cwd.as_deref().and_then(normalize_project_path) {
                    current_project_path = Some(cwd);
                }
                // Track all UUIDs for summary linking, even if we skip the message
                all_uuids.push(entry.uuid.clone());

                let model = entry.message.as_ref().and_then(|m| m.model.clone());
                if let Some(m) = &model {
                    current_model = Some(m.clone());
                }

                let timestamp = entry.timestamp;
                let tool_use_result = entry.tool_use_result;
                let request_id = entry.request_id;
                let uuid = Some(entry.uuid);

                // Skip synthetic messages (internal reasoning/planning)
                if !matches!(model.as_deref(), Some("<synthetic>")) {
                    let content = entry.message.as_ref().and_then(|m| m.content.clone());
                    let usage = entry.message.as_ref().and_then(|m| m.usage.clone());
                    let role = entry.message.as_ref().and_then(|m| m.role.clone());
                    let message_id = entry.message.as_ref().and_then(|m| m.id.clone());

                    let mut msg = ConversationMessage {
                        global_hash: hash_text(&format!(
                            "{}_{}",
                            conversation_hash,
                            uuid.as_ref().unwrap_or(&"".to_string())
                        )),
                        local_hash: None,
                        application: Application::ClaudeCode,
                        model: model.clone(),
                        date: timestamp,
                        project_hash: project_hash.to_string(),
                        project_path: current_project_path.clone(),
                        conversation_hash: conversation_hash.to_string(),
                        stats: Stats::default(), // Will be filled below
                        is_tool_result: role.as_deref() == Some("user")
                            && matches!(&content, Some(Content::Blocks(blocks))
                                if !blocks.is_empty() && blocks.iter().all(|block| matches!(block, ContentBlock::ToolResult { .. }))),
                        role: match role.as_deref() {
                            Some("user") => MessageRole::User,
                            _ => MessageRole::Assistant,
                        },
                        uuid,
                        session_name: None, // Will be populated later
                    };

                    // Always extract tool stats from content if present
                    if let Some(content_val) = &content {
                        msg.stats = extract_tool_stats(content_val, &tool_use_result);
                        msg.stats.tool_calls = match content_val {
                            Content::Blocks(blocks) => blocks
                                .iter()
                                .filter(|c| matches!(c, ContentBlock::ToolUse { .. }))
                                .count()
                                as u32,
                            _ => 0,
                        };
                    }

                    if let Some(usage_val) = usage {
                        let model_name = model
                            .as_ref()
                            .unwrap_or(&current_model.clone().unwrap_or_default())
                            .to_owned();

                        msg.stats.input_tokens = usage_val.input_tokens;
                        msg.stats.output_tokens = usage_val.output_tokens;
                        msg.stats.cache_creation_tokens = usage_val.cache_creation_input_tokens;
                        msg.stats.cache_read_tokens = usage_val.cache_read_input_tokens;
                        msg.stats.cached_tokens = usage_val.cache_creation_input_tokens
                            + usage_val.cache_read_input_tokens;
                        msg.stats.cost =
                            calculate_cost_from_tokens_at(&usage_val, &model_name, timestamp);

                        if let Some(request_id) = request_id
                            && let Some(message_id) = message_id
                        {
                            msg.local_hash = Some(fast_hash(&format!("{request_id}_{message_id}")));
                        }
                    } else {
                        // If no usage, it's likely a user message
                        msg.role = MessageRole::User;
                    }

                    // Capture fallback session name from the first user message
                    // or first assistant message (for agent sub-sessions that start with assistant)
                    if fallback_session_name.is_none()
                        && let Some(content_val) = &content
                    {
                        // Extract user-visible text from either blocks or string content
                        let text_opt: Option<String> = match content_val {
                            Content::Blocks(blocks) => {
                                let mut result = None;
                                for block in blocks {
                                    if let ContentBlock::Text { text } = block {
                                        let text_str = String::from_utf8_lossy(text);
                                        result = Some(text_str.to_string());
                                        break;
                                    }
                                }
                                result
                            }
                            Content::String(bytes) => {
                                let text_str = String::from_utf8_lossy(bytes);
                                Some(text_str.to_string())
                            }
                        };

                        if let Some(text_str) = text_opt {
                            let truncated = if text_str.chars().count() > 50 {
                                let chars: String = text_str.chars().take(50).collect();
                                format!("{}...", chars)
                            } else {
                                text_str
                            };
                            fallback_session_name = Some(truncated);
                        }
                    }

                    messages.push(msg);
                }
            }
            Err(e) => {
                crate::utils::warn_once(format!(
                    "Skipping invalid entry in {} line {}: {}",
                    path.display(),
                    i + 1,
                    e
                ));
                continue;
            }
            _ => continue, // Skip other entry types like FileHistorySnapshot, QueueOperation, Progress
        };
    }

    Ok((
        messages,
        summaries,
        all_uuids,
        fallback_session_name,
        custom_title.or(ai_title),
    ))
}

/// Keep the latest title; an empty one clears an earlier rename.
fn record_title(slot: &mut Option<String>, title: &str) {
    let title = title.trim();
    *slot = (!title.is_empty()).then(|| title.to_string());
}

/// A transcript's title — the latest rename, else the latest generated title —
/// read without parsing its messages. Claude Code writes title records as
/// top-level `{"type":"custom-title",...}` lines, so other lines are skipped
/// by prefix, including tool output that merely quotes such a record.
pub(crate) fn read_session_title(bytes: &[u8]) -> Option<String> {
    let mut custom_title = None;
    let mut ai_title = None;
    for line in bytes.split(|&b| b == b'\n') {
        if !line.starts_with(br#"{"type":"custom-title""#)
            && !line.starts_with(br#"{"type":"ai-title""#)
        {
            continue;
        }
        let mut line_buf = line.to_vec();
        match simd_json::from_slice::<ClaudeCodeEntry>(&mut line_buf) {
            Ok(ClaudeCodeEntry::CustomTitle(entry)) => {
                record_title(&mut custom_title, &entry.custom_title)
            }
            Ok(ClaudeCodeEntry::AiTitle(entry)) => record_title(&mut ai_title, &entry.ai_title),
            _ => {}
        }
    }
    custom_title.or(ai_title)
}

/// The title of the transcript at `path`, cached until the file changes.
fn cached_session_title(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    let (len, modified) = (metadata.len(), metadata.modified().ok());
    if let Some((cached_len, cached_modified, title)) = SESSION_TITLES.lock().get(path)
        && (*cached_len, *cached_modified) == (len, modified)
    {
        return title.clone();
    }
    let title = std::fs::read(path)
        .ok()
        .and_then(|bytes| read_session_title(&bytes));
    SESSION_TITLES
        .lock()
        .insert(path.to_path_buf(), (len, modified, title.clone()));
    title
}

/// A subagent transcript lives at `<project>/<session id>/subagents/**/<agent>.jsonl`;
/// its parent session's transcript is `<project>/<session id>.jsonl`.
pub(crate) fn parent_transcript_path(path: &Path) -> Option<PathBuf> {
    let subagents = path
        .ancestors()
        .skip(1)
        .find(|ancestor| ancestor.file_name() == Some(OsStr::new("subagents")))?;
    let session_dir = subagents.parent()?;
    let mut file_name = session_dir.file_name()?.to_os_string();
    file_name.push(".jsonl");
    Some(session_dir.parent()?.join(file_name))
}

pub(crate) fn subagent_session_name(parent_title: &str, label: Option<&str>) -> String {
    match label {
        Some(label) => format!("{parent_title} › {label}"),
        None => format!("{parent_title} (subagent)"),
    }
}

#[derive(Deserialize)]
struct SubagentMeta {
    description: Option<String>,
}

/// The task label Claude Code records for a subagent in `<agent>.meta.json`
/// beside its transcript, e.g. `"description":"Map level-22 rows to mechanics"`.
pub(crate) fn subagent_description(transcript: &Path) -> Option<String> {
    let mut bytes = std::fs::read(transcript.with_extension("meta.json")).ok()?;
    let meta = simd_json::from_slice::<SubagentMeta>(&mut bytes).ok()?;
    let description = meta.description?.trim().to_string();
    (!description.is_empty()).then_some(description)
}

fn normalize_project_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let normalized: PathBuf = Path::new(trimmed).components().collect();
    Some(normalized.to_string_lossy().into_owned())
}

// Type alias for token fingerprint
pub type TokenFingerprint = (u64, u64, u64, u64, u64);

/// Merge stats from `src` into `dst` based on fingerprint comparison.
/// If the fingerprint was already seen, uses max() for non-token stats (redundant duplicate).
/// If it's a new fingerprint, uses sum() for all stats (split message).
pub fn merge_message_into(
    dst: &mut ConversationMessage,
    src: &ConversationMessage,
    seen_fps: &mut HashSet<TokenFingerprint>,
    src_fp: TokenFingerprint,
) {
    // Preserve session name
    if dst.session_name.is_none() && src.session_name.is_some() {
        dst.session_name = src.session_name.clone();
    }

    // Tool and todo counters are per-message totals restated on every record of
    // the group rather than per-record increments, so the largest value seen is
    // the count for the message.
    dst.stats.tool_calls = dst.stats.tool_calls.max(src.stats.tool_calls);
    dst.stats.files_read = dst.stats.files_read.max(src.stats.files_read);
    dst.stats.files_edited = dst.stats.files_edited.max(src.stats.files_edited);
    dst.stats.files_added = dst.stats.files_added.max(src.stats.files_added);
    dst.stats.terminal_commands = dst.stats.terminal_commands.max(src.stats.terminal_commands);
    dst.stats.file_searches = dst.stats.file_searches.max(src.stats.file_searches);
    dst.stats.file_content_searches = dst
        .stats
        .file_content_searches
        .max(src.stats.file_content_searches);
    dst.stats.todo_writes = dst.stats.todo_writes.max(src.stats.todo_writes);
    dst.stats.todo_reads = dst.stats.todo_reads.max(src.stats.todo_reads);
    dst.stats.todos_created = dst.stats.todos_created.max(src.stats.todos_created);
    dst.stats.todos_completed = dst.stats.todos_completed.max(src.stats.todos_completed);
    dst.stats.todos_in_progress = dst.stats.todos_in_progress.max(src.stats.todos_in_progress);

    // Records sharing a key are one message written several times while it
    // streamed, not separate work. The streaming protocol delivers usage as
    // cumulative snapshots of a single billed request: `message_delta` carries
    // running totals for the message and the final event is the bill. Only
    // `output_tokens` grows between snapshots; the input and cache fields are
    // identical on every record of the group, so adding them would count the
    // same tokens once per snapshot.
    //
    // That is the assumption to revisit first if these numbers ever look wrong.
    // It holds because no writer path emits two separately billable chunks under
    // one key. If one ever does, those chunks need distinguishing from a
    // streaming snapshot rather than being summed blindly.
    //
    // Keep the more complete record whole instead of combining fields. A
    // per-field maximum would assemble a record that was never written, and
    // `cost` is derived from those fields, so the resulting cost would
    // correspond to no observation.
    if seen_fps.insert(src_fp) && replaces_existing(&dst.stats, &src.stats) {
        dst.stats.input_tokens = src.stats.input_tokens;
        dst.stats.output_tokens = src.stats.output_tokens;
        dst.stats.cache_creation_tokens = src.stats.cache_creation_tokens;
        dst.stats.cache_read_tokens = src.stats.cache_read_tokens;
        dst.stats.cached_tokens = src.stats.cached_tokens;

        // Each record was already priced at its own timestamp, so take the
        // winner's cost rather than repricing its tokens at `dst.date`.
        dst.stats.cost = src.stats.cost;
    }
}

/// Whether `candidate` is the more complete record of a streaming group.
///
/// Higher `output_tokens` wins, since that is the only field that grows between
/// snapshots of one message. A tie falls back to the four-field total so the
/// choice stays deterministic instead of depending on traversal order, which is
/// not defined across files. `cached_tokens` is left out of that total because it
/// is derived from the two cache fields and would count them twice.
fn replaces_existing(current: &Stats, candidate: &Stats) -> bool {
    if candidate.output_tokens != current.output_tokens {
        return candidate.output_tokens > current.output_tokens;
    }

    token_total(candidate) > token_total(current)
}

fn token_total(stats: &Stats) -> u64 {
    stats.input_tokens + stats.output_tokens + stats.cache_creation_tokens + stats.cache_read_tokens
}
