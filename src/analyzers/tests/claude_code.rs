use crate::analyzer::{Analyzer, DataSource};
use crate::analyzers::claude_code::{
    ClaudeCodeAnalyzer, TokenFingerprint, calculate_cost_from_tokens, claude_projects_dir,
    cleanup_period_warning, deduplicate_grouped_messages, deduplicate_messages,
    extract_and_hash_project_id, extract_and_hash_project_id_in, is_claude_transcript_path,
    merge_message_into, parent_transcript_path, parse_jsonl_file, read_session_title,
    subagent_description, subagent_session_name,
};
use crate::types::{Application, ConversationMessage, MessageRole, Stats};
use chrono::{TimeZone, Utc};
use simd_json::json;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufReader, Cursor};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Test helper: Sequential deduplication using merge_message_into
fn deduplicate_messages_by_local_hash(
    messages: Vec<ConversationMessage>,
) -> Vec<ConversationMessage> {
    let estimated_unique = messages.len() / 2 + 1;
    let mut seen_hashes = HashMap::<String, usize>::with_capacity(estimated_unique);
    let mut seen_token_fingerprints: HashMap<String, HashSet<TokenFingerprint>> =
        HashMap::with_capacity(estimated_unique);
    let mut deduplicated_entries: Vec<ConversationMessage> = Vec::with_capacity(estimated_unique);

    for message in messages {
        if let Some(local_hash) = &message.local_hash {
            let fp = (
                message.stats.input_tokens,
                message.stats.output_tokens,
                message.stats.cache_creation_tokens,
                message.stats.cache_read_tokens,
                message.stats.cached_tokens,
            );

            if let Some(&existing_index) = seen_hashes.get(local_hash) {
                let seen_fps = seen_token_fingerprints
                    .entry(local_hash.clone())
                    .or_default();
                merge_message_into(
                    &mut deduplicated_entries[existing_index],
                    &message,
                    seen_fps,
                    fp,
                );
            } else {
                seen_hashes.insert(local_hash.clone(), deduplicated_entries.len());
                seen_token_fingerprints
                    .entry(local_hash.clone())
                    .or_default()
                    .insert(fp);
                deduplicated_entries.push(message);
            }
        } else {
            deduplicated_entries.push(message);
        }
    }

    deduplicated_entries
}

// Test data for full conversation parsing
static JSONL_DATA: LazyLock<String> = LazyLock::new(|| {
    r#"{"parentUuid":null,"isSidechain":false,"userType":"external","cwd":"D:\\splitrail","sessionId":"502be1cb-cf86-ecce-fe62-89ddec1e7563","version":"1.0.51","type":"user","message":{"role":"user","content":"What is this repo about?"},"uuid":"ba7d3ce9-c931-1a41-836d-a88d85c7aa83","timestamp":"2025-08-02T14:05:11.425Z"}
{"parentUuid":"ba7d3ce9-c931-1a41-836d-a88d85c7aa83","isSidechain":false,"userType":"external","cwd":"D:\\splitrail","sessionId":"502be1cb-cf86-ecce-fe62-89ddec1e7563","version":"1.0.51","message":{"id":"msg_19163d6657d79828b47fd7","type":"message","role":"assistant","model":"claude-sonnet-4-20250514","content":[{"type":"text","text":"Splitrail is a comprehensive agentic AI coding tool usage analyzer written in Rust."}],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":4,"cache_creation_input_tokens":16027,"cache_read_input_tokens":0,"output_tokens":7,"service_tier":"standard"}},"requestId":"req_9d519281655d7bb03077","type":"assistant","uuid":"62b38f0c-18fa-78a3-635f-8b62138ca773","timestamp":"2025-08-02T14:05:17.096Z"}
{"parentUuid":"62b38f0c-18fa-78a3-635f-8b62138ca773","isSidechain":false,"userType":"external","cwd":"D:\\splitrail","sessionId":"502be1cb-cf86-ecce-fe62-89ddec1e7563","version":"1.0.51","message":{"id":"msg_4ed05b6f83dffea6d28e91","type":"message","role":"assistant","model":"claude-sonnet-4-20250514","content":[{"type":"tool_use","id":"toolu_12345","name":"Read","input":{"file_path":"test.rs"}}],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"cache_creation_input_tokens":200,"cache_read_input_tokens":50,"output_tokens":15,"service_tier":"standard"}},"requestId":"req_tool_use_test","type":"assistant","uuid":"tool-use-uuid","timestamp":"2025-08-02T14:05:26.780Z"}
{"parentUuid":"tool-use-uuid","isSidechain":false,"userType":"external","cwd":"D:\\splitrail","sessionId":"502be1cb-cf86-ecce-fe62-89ddec1e7563","version":"1.0.51","type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_12345","type":"tool_result","content":"File contents here"}]},"uuid":"tool-result-uuid","timestamp":"2025-08-02T14:05:30.000Z","toolUseResult":{"type":"text","file":{"filePath":"test.rs","content":"fn main() {}","numLines":1,"startLine":1,"totalLines":1}}}"#.to_string()
});

// Test data with tool operations for extract_tool_stats testing
static TOOL_OPERATIONS_DATA: LazyLock<String> = LazyLock::new(|| {
    r#"{"parentUuid":null,"isSidechain":false,"userType":"external","cwd":"D:\\splitrail","sessionId":"test-session","version":"1.0.51","message":{"id":"msg_edit_test","type":"message","role":"assistant","model":"claude-sonnet-4-20250514","content":[{"type":"tool_use","id":"toolu_edit1","name":"Edit","input":{"file_path":"test.rs","old_string":"old","new_string":"new"}},{"type":"tool_use","id":"toolu_bash1","name":"Bash","input":{"command":"ls -la"}}],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":20,"service_tier":"standard"}},"requestId":"req_multi_tool","type":"assistant","uuid":"multi-tool-uuid","timestamp":"2025-08-02T15:00:00.000Z"}
{"parentUuid":null,"isSidechain":false,"userType":"external","cwd":"D:\\splitrail","sessionId":"test-session","version":"1.0.51","type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_todo_write","type":"tool_result","content":"Todo updated"}]},"uuid":"todo-result-uuid","timestamp":"2025-08-02T15:01:00.000Z","toolUseResult":{"oldTodos":[{"id":"1","title":"Task 1","status":"pending","priority":"high"}],"newTodos":[{"id":"1","title":"Task 1","status":"completed","priority":"high"},{"id":"2","title":"Task 2","status":"in_progress","priority":"medium"}]}}"#.to_string()
});

// Test data for duplicate messages - second message has higher token usage
static DUPLICATE_MESSAGES_DATA: LazyLock<String> = LazyLock::new(|| {
    r#"{"parentUuid":null,"isSidechain":false,"userType":"external","cwd":"D:\\splitrail","sessionId":"dup-session","version":"1.0.51","message":{"id":"msg_duplicate","type":"message","role":"assistant","model":"claude-sonnet-4-20250514","content":[{"type":"text","text":"First message"}],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":20,"output_tokens":5,"service_tier":"standard"}},"requestId":"req_dup_test","type":"assistant","uuid":"dup-uuid-1","timestamp":"2025-08-02T16:00:00.000Z"}
{"parentUuid":null,"isSidechain":false,"userType":"external","cwd":"D:\\splitrail","sessionId":"dup-session","version":"1.0.51","message":{"id":"msg_duplicate","type":"message","role":"assistant","model":"claude-sonnet-4-20250514","content":[{"type":"text","text":"Second message (duplicate)"}],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":15,"cache_creation_input_tokens":150,"cache_read_input_tokens":30,"output_tokens":10,"service_tier":"standard"}},"requestId":"req_dup_test","type":"assistant","uuid":"dup-uuid-2","timestamp":"2025-08-02T16:00:01.000Z"}"#.to_string()
});

#[test]
fn test_deduplicate_messages_resolves_same_local_hash_across_uuids() {
    let mut first = ConversationMessage {
        application: Application::ClaudeCode,
        date: Utc.with_ymd_and_hms(2025, 8, 2, 16, 0, 0).unwrap(),
        project_hash: "project".to_string(),
        project_path: None,
        conversation_hash: "conversation".to_string(),
        local_hash: Some("shared-local-hash".to_string()),
        global_hash: "uuid-a".to_string(),
        model: Some("claude-sonnet-4-20250514".to_string()),
        stats: Stats {
            input_tokens: 10,
            ..Stats::default()
        },
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: Some("uuid-a".to_string()),
        session_name: None,
    };
    let mut second = first.clone();
    second.global_hash = "uuid-b".to_string();
    second.uuid = Some("uuid-b".to_string());
    second.stats.input_tokens = 20;

    // Output is tied at zero here, so the four-field total decides and the second
    // record is kept whole: 20, not 10 + 20.
    let deduplicated = deduplicate_messages(vec![first.clone(), second]);
    assert_eq!(deduplicated.len(), 1);
    assert_eq!(deduplicated[0].stats.input_tokens, 20);

    first.stats.input_tokens = 10;
    let duplicate_fingerprint = deduplicate_messages(vec![first.clone(), first]);
    assert_eq!(duplicate_fingerprint.len(), 1);
    assert_eq!(duplicate_fingerprint[0].stats.input_tokens, 10);
}

#[test]
fn test_streaming_snapshots_do_not_inflate_identical_fields() {
    // The shape a streaming assistant message actually takes on disk: several
    // records under one `(requestId, message.id)` key where only `output_tokens`
    // grows, while the input and cache fields are identical on every record of
    // the group. Two distinct fingerprints per group is the whole of it.
    let partial = ConversationMessage {
        application: Application::ClaudeCode,
        date: Utc.with_ymd_and_hms(2025, 8, 2, 16, 0, 0).unwrap(),
        project_hash: "project".to_string(),
        project_path: None,
        conversation_hash: "conversation".to_string(),
        local_hash: Some("streaming-local-hash".to_string()),
        global_hash: "uuid-partial".to_string(),
        model: Some("claude-sonnet-4-20250514".to_string()),
        stats: Stats {
            input_tokens: 2,
            output_tokens: 4,
            cache_creation_tokens: 53_554,
            cache_read_tokens: 0,
            cached_tokens: 53_554,
            ..Stats::default()
        },
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: Some("uuid-partial".to_string()),
        session_name: None,
    };
    let mut finished = partial.clone();
    finished.global_hash = "uuid-finished".to_string();
    finished.uuid = Some("uuid-finished".to_string());
    finished.stats.output_tokens = 248;

    let deduplicated = deduplicate_messages(vec![partial, finished]);

    // The finished record, whole. Input is not 2 + 2 and cache creation is not
    // 53,554 counted twice.
    assert_eq!(deduplicated.len(), 1);
    assert_eq!(deduplicated[0].stats.input_tokens, 2);
    assert_eq!(deduplicated[0].stats.output_tokens, 248);
    assert_eq!(deduplicated[0].stats.cache_creation_tokens, 53_554);
    assert_eq!(deduplicated[0].stats.cache_read_tokens, 0);
    assert_eq!(deduplicated[0].stats.cached_tokens, 53_554);
}

#[test]
fn test_parse_jsonl_file_basic() {
    let cursor = Cursor::new(JSONL_DATA.clone());
    let mut buf_reader = BufReader::new(cursor);
    let (messages, ..) = parse_jsonl_file(
        Path::new("test.jsonl"),
        &mut buf_reader,
        "proj_hash",
        "conv_hash",
    )
    .unwrap();

    assert_eq!(messages.len(), 4);
    assert!(
        messages
            .iter()
            .all(|message| message.project_path.as_deref() == Some(r"D:\splitrail"))
    );

    // Check first message (user message)
    assert_eq!(messages[0].role, MessageRole::User);
    assert_eq!(messages[0].application, Application::ClaudeCode);
    assert_eq!(messages[0].stats.input_tokens, 0);
    assert_eq!(messages[0].stats.output_tokens, 0);

    // Check assistant message with token usage
    assert_eq!(messages[1].role, MessageRole::Assistant);
    assert_eq!(messages[1].stats.input_tokens, 4);
    assert_eq!(messages[1].stats.cache_creation_tokens, 16027);
    assert_eq!(messages[1].stats.cache_read_tokens, 0);
    assert_eq!(messages[1].stats.output_tokens, 7);
    assert_eq!(
        messages[1].model,
        Some("claude-sonnet-4-20250514".to_string())
    );

    // Check tool use message
    assert_eq!(messages[2].stats.tool_calls, 1);
    assert_eq!(messages[2].stats.files_read, 1);
    assert_eq!(messages[2].stats.input_tokens, 10);
    assert_eq!(messages[2].stats.output_tokens, 15);

    // Check user tool result message
    assert_eq!(messages[3].role, MessageRole::User);
    assert_eq!(messages[3].stats.input_tokens, 0);
    assert_eq!(messages[3].stats.output_tokens, 0);
}

#[test]
fn test_parse_jsonl_file_tool_operations() {
    let cursor = Cursor::new(TOOL_OPERATIONS_DATA.clone());
    let mut buf_reader = BufReader::new(cursor);
    let (messages, ..) = parse_jsonl_file(
        Path::new("tools.jsonl"),
        &mut buf_reader,
        "proj_hash",
        "conv_hash",
    )
    .unwrap();

    assert_eq!(messages.len(), 2);

    // Check multi-tool message
    let multi_tool_msg = &messages[0];
    assert_eq!(multi_tool_msg.stats.tool_calls, 2);
    assert_eq!(multi_tool_msg.stats.files_edited, 1);
    assert_eq!(multi_tool_msg.stats.terminal_commands, 1);

    // Check todo result message
    let todo_msg = &messages[1];
    assert_eq!(todo_msg.role, MessageRole::User);
    assert_eq!(todo_msg.stats.todos_completed, 1);
    assert_eq!(todo_msg.stats.todos_in_progress, 1);
}

#[test]
fn test_extract_and_hash_project_id() {
    let path1 = Path::new("/home/user/.claude/projects/proj123/conversation.jsonl");
    let path2 = Path::new("/home/user/.claude/projects/proj123/other.jsonl");
    let path3 = Path::new("/home/user/.claude/projects/proj456/conversation.jsonl");
    let subagent = Path::new(
        "/home/user/.claude/projects/proj123/conversation/subagents/nested/agent-1.jsonl",
    );
    let nested_projects = Path::new(
        "/home/user/.claude/projects/proj123/conversation/subagents/cache/projects/agent-2.jsonl",
    );

    let hash1 = extract_and_hash_project_id(path1);
    let hash2 = extract_and_hash_project_id(path2);
    let hash3 = extract_and_hash_project_id(path3);
    let subagent_hash = extract_and_hash_project_id(subagent);
    let nested_projects_hash = extract_and_hash_project_id(nested_projects);

    // Main and subagent transcripts under the same project should share a project hash.
    assert_eq!(hash1, hash2);
    assert_eq!(hash1, subagent_hash);
    assert_eq!(hash1, nested_projects_hash);
    // Different projects should have different hashes.
    assert_ne!(hash1, hash3);
    // Hashes should not be empty.
    assert!(!hash1.is_empty());
    assert!(!hash3.is_empty());
}

#[test]
fn test_extract_project_hash_from_custom_projects_dir() {
    let projects = Path::new("/custom/config-root/projects");
    let first = projects.join("project-a/session-1.jsonl");
    let second = projects.join("project-a/session-2/subagents/agent-1.jsonl");
    let other = projects.join("project-b/session-3.jsonl");

    let first_hash = extract_and_hash_project_id_in(projects, &first);
    assert_eq!(
        first_hash,
        extract_and_hash_project_id_in(projects, &second)
    );
    assert_ne!(first_hash, extract_and_hash_project_id_in(projects, &other));
}

#[test]
fn test_claude_transcript_path_classification() {
    let projects = Path::new("/home/user/.claude/projects");

    assert!(is_claude_transcript_path(
        projects,
        &projects.join("project/session.jsonl")
    ));
    assert!(is_claude_transcript_path(
        projects,
        &projects.join("project/session/subagents/agent-1.jsonl")
    ));
    assert!(is_claude_transcript_path(
        projects,
        &projects.join("project/session/subagents/nested/agent-2.jsonl")
    ));

    assert!(!is_claude_transcript_path(
        projects,
        &projects.join("project/session/subagents/agent-1.meta.json")
    ));
    assert!(!is_claude_transcript_path(
        projects,
        &projects.join("project/session/other/agent-1.jsonl")
    ));
    assert!(!is_claude_transcript_path(
        projects,
        &projects.join("project/session.jsonl/extra.jsonl")
    ));
}

#[test]
fn test_claude_projects_dir_respects_config_override() {
    let home = Path::new("/home/user");
    let custom = Path::new("/custom/claude");

    assert_eq!(
        claude_projects_dir(Some(custom.as_os_str()), Some(home)),
        Some(PathBuf::from("/custom/claude/projects"))
    );
    assert_eq!(
        claude_projects_dir(Some(Path::new("").as_os_str()), Some(home)),
        Some(PathBuf::from("/home/user/.claude/projects"))
    );
    assert_eq!(claude_projects_dir(None, None), None);
}

#[test]
fn test_cleanup_period_warning_flags_short_or_missing_retention() {
    let temp_dir = tempfile::tempdir().unwrap();
    let settings = temp_dir.path().join("settings.json");

    // The user file is only one source, so a missing value doesn't prove
    // Claude Code will use its 30-day fallback.
    let warning = cleanup_period_warning(&settings).expect("missing file should warn");
    assert!(warning.contains("cleanupPeriodDays: unset in user settings.json"));

    std::fs::write(&settings, r#"{"model": "opus"}"#).unwrap();
    assert_eq!(cleanup_period_warning(&settings), Some(warning));

    std::fs::write(&settings, r#"{"cleanupPeriodDays": 30}"#).unwrap();
    let warning = cleanup_period_warning(&settings).expect("30 days should warn");
    assert!(warning.contains("cleanupPeriodDays: 30 in user settings.json"));

    for invalid in ["0", "-1", r#""30""#] {
        std::fs::write(&settings, format!(r#"{{"cleanupPeriodDays": {invalid}}}"#)).unwrap();
        let warning = cleanup_period_warning(&settings).expect("invalid value should warn");
        assert!(warning.contains("cleanupPeriodDays: invalid"));
    }

    std::fs::write(&settings, r#"{"cleanupPeriodDays": 99999}"#).unwrap();
    assert_eq!(cleanup_period_warning(&settings), None);

    // Unparseable settings: don't guess.
    std::fs::write(&settings, "{not json").unwrap();
    assert_eq!(cleanup_period_warning(&settings), None);

    // Not a regular file: skip rather than risk a blocking read.
    std::fs::remove_file(&settings).unwrap();
    std::fs::create_dir(&settings).unwrap();
    assert_eq!(cleanup_period_warning(&settings), None);
}

#[test]
fn test_claude_discovery_includes_subagent_transcripts() {
    let temp_dir = tempfile::tempdir().unwrap();
    let projects = temp_dir.path().join("projects");
    let project = projects.join("project");
    let nested_subagents = project.join("session/subagents/nested");
    let unrelated = project.join("session/other");
    fs::create_dir_all(&nested_subagents).unwrap();
    fs::create_dir_all(&unrelated).unwrap();

    let main = project.join("session.jsonl");
    let subagent = nested_subagents.join("agent-1.jsonl");
    let metadata = nested_subagents.join("agent-1.meta.json");
    let unrelated_jsonl = unrelated.join("agent-2.jsonl");
    for path in [&main, &subagent, &metadata, &unrelated_jsonl] {
        fs::write(path, "").unwrap();
    }

    let paths: Vec<_> = ClaudeCodeAnalyzer::new()
        .discover_sources_in(&projects)
        .into_iter()
        .map(|source| source.path)
        .collect();

    // Main transcripts own duplicate accounting records before nested subagent sources.
    assert_eq!(paths, vec![main, subagent]);
}

#[test]
fn test_claude_glob_patterns_include_subagent_transcripts() {
    let analyzer = ClaudeCodeAnalyzer::new();
    let patterns = analyzer.get_data_glob_patterns();

    assert!(analyzer.requires_full_reload_for_source_change());

    assert!(
        patterns
            .iter()
            .any(|pattern| pattern.ends_with("*/*.jsonl"))
    );
    assert!(
        patterns
            .iter()
            .any(|pattern| pattern.ends_with("*/*/subagents/**/*.jsonl"))
    );
}

#[test]
fn test_main_and_subagent_transcripts_add_unique_usage_without_duplicate_inflation() {
    let temp_dir = tempfile::tempdir().unwrap();
    let project = temp_dir.path().join(".claude/projects/project");
    let main = project.join("session.jsonl");
    let subagent = project.join("session/subagents/agent-1.jsonl");
    fs::create_dir_all(subagent.parent().unwrap()).unwrap();

    let duplicate = r#"{"parentUuid":null,"isSidechain":false,"sessionId":"session","message":{"id":"msg-shared","role":"assistant","model":"claude-sonnet-4-20250514","content":[],"usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":20}},"requestId":"req-shared","type":"assistant","uuid":"main-uuid","timestamp":"2025-08-02T15:00:00.000Z"}"#;
    let duplicate_from_subagent = r#"{"parentUuid":null,"isSidechain":true,"sessionId":"session","agentId":"agent-1","message":{"id":"msg-shared","role":"assistant","model":"claude-sonnet-4-20250514","content":[],"usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":20}},"requestId":"req-shared","type":"assistant","uuid":"subagent-duplicate-uuid","timestamp":"2025-08-02T15:00:00.000Z"}"#;
    let unique_subagent = r#"{"parentUuid":null,"isSidechain":true,"sessionId":"session","agentId":"agent-1","message":{"id":"msg-unique","role":"assistant","model":"claude-haiku-4-5-20251001","content":[],"usage":{"input_tokens":5,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":7}},"requestId":"req-unique","type":"assistant","uuid":"subagent-unique-uuid","timestamp":"2025-08-02T15:01:00.000Z"}"#;
    fs::write(&main, duplicate).unwrap();
    fs::write(
        &subagent,
        format!("{duplicate_from_subagent}\n{unique_subagent}"),
    )
    .unwrap();

    let grouped = deduplicate_grouped_messages(
        [&main, &subagent]
            .into_iter()
            .map(|path| {
                (
                    path.to_path_buf(),
                    ClaudeCodeAnalyzer::parse_live_source(&DataSource {
                        path: path.to_path_buf(),
                    })
                    .unwrap(),
                )
            })
            .collect(),
    );
    let messages: Vec<_> = grouped.iter().flat_map(|(_, messages)| messages).collect();

    assert_eq!(grouped[0].1.len(), 1);
    assert_eq!(grouped[1].1.len(), 1);
    assert_eq!(messages.len(), 2);
    assert_eq!(
        messages
            .iter()
            .map(|message| message.stats.output_tokens)
            .sum::<u64>(),
        27
    );
    assert!(
        messages
            .iter()
            .all(|message| { message.project_hash == extract_and_hash_project_id(&main) })
    );
}

#[test]
fn test_deduplicate_messages_by_local_hash() {
    let cursor = Cursor::new(DUPLICATE_MESSAGES_DATA.clone());
    let mut buf_reader = BufReader::new(cursor);
    let (messages, ..) = parse_jsonl_file(
        Path::new("duplicates.jsonl"),
        &mut buf_reader,
        "proj_hash",
        "conv_hash",
    )
    .unwrap();

    // Should have 2 messages before deduplication
    assert_eq!(messages.len(), 2);

    let deduplicated = deduplicate_messages_by_local_hash(messages);

    // Deduplication resolves messages with the same local_hash to one record
    assert_eq!(deduplicated.len(), 1);

    // The second record has the higher output, so it is kept whole: 15, not
    // 10 + 15
    assert_eq!(deduplicated[0].stats.input_tokens, 15);

    // Test with manually created messages that should be deduplicated
    let mut test_messages = Vec::new();

    let base_msg = ConversationMessage {
        global_hash: "global1".to_string(),
        local_hash: Some("local1".to_string()),
        application: Application::ClaudeCode,
        model: Some("test-model".to_string()),
        date: Utc.timestamp_opt(1609459200, 0).unwrap(),
        project_hash: "project1".to_string(),
        project_path: None,
        conversation_hash: "conv1".to_string(),
        stats: Stats {
            input_tokens: 10,
            output_tokens: 5,
            cache_creation_tokens: 2,
            cache_read_tokens: 1,
            cached_tokens: 3,
            ..Default::default()
        },
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: Some("uuid1".to_string()),
        session_name: Some("Session 1".to_string()),
    };

    let duplicate_msg = ConversationMessage {
        global_hash: "global2".to_string(),
        local_hash: Some("local1".to_string()), // Same local hash
        stats: Stats {
            input_tokens: 15, // Higher token counts than base_msg
            output_tokens: 8,
            cache_creation_tokens: 3,
            cache_read_tokens: 2,
            cached_tokens: 5,
            ..Default::default()
        },
        ..base_msg.clone()
    };

    test_messages.push(base_msg);
    test_messages.push(duplicate_msg.clone());

    let deduplicated_test = deduplicate_messages_by_local_hash(test_messages);
    // Selection resolves messages with the same local_hash to one record
    assert_eq!(deduplicated_test.len(), 1);
    // Should keep the first message's metadata and the winning record's tokens
    assert_eq!(deduplicated_test[0].global_hash, "global1");
    // The duplicate has the higher output, so its record is kept whole
    assert_eq!(deduplicated_test[0].stats.input_tokens, 15);
    assert_eq!(deduplicated_test[0].stats.output_tokens, 8);
    assert_eq!(deduplicated_test[0].stats.cached_tokens, 5);
    // Should preserve session name
    assert_eq!(
        deduplicated_test[0].session_name,
        Some("Session 1".to_string())
    );
}

#[test]
fn test_parse_jsonl_file_with_summary() {
    let jsonl_data = r#"{"uuid":"msg-uuid-1","type":"user","message":{"role":"user","content":"Hello"},"timestamp":"2025-01-01T00:00:00Z"}
{"type":"summary","summary":"Test Session Summary","leafUuid":"msg-uuid-1"}"#;

    let cursor = Cursor::new(jsonl_data);
    let mut buf_reader = BufReader::new(cursor);
    let (messages, summaries, ..) = parse_jsonl_file(
        Path::new("summary.jsonl"),
        &mut buf_reader,
        "proj_hash",
        "conv_hash",
    )
    .unwrap();

    assert_eq!(messages.len(), 1);
    assert_eq!(summaries.len(), 1);

    assert_eq!(messages[0].uuid, Some("msg-uuid-1".to_string()));
    assert_eq!(
        summaries.get("msg-uuid-1"),
        Some(&"Test Session Summary".to_string())
    );
}

#[test]
fn test_parse_jsonl_file_fallback_plain_string_content() {
    let jsonl_data = r#"{"uuid":"msg-uuid-1","type":"user","message":{"role":"user","content":"Hello, this is a plain string user message without blocks."},"timestamp":"2025-01-01T00:00:00Z"}"#;

    let cursor = Cursor::new(jsonl_data);
    let mut buf_reader = BufReader::new(cursor);
    let (messages, summaries, _, fallback, _) = parse_jsonl_file(
        Path::new("fallback_plain.jsonl"),
        &mut buf_reader,
        "proj_hash",
        "conv_hash",
    )
    .unwrap();

    assert_eq!(messages.len(), 1);
    assert!(summaries.is_empty());

    // Fallback must always be populated when there is at least one user message
    assert!(fallback.is_some());
    let name = fallback.unwrap();
    assert!(name.starts_with("Hello, this is a plain string user message"));
    assert!(name.ends_with("..."));
    assert_eq!(name.chars().count(), 53); // 50 chars + "..."
}

#[test]
fn test_parse_jsonl_file_fallback_session_name() {
    let jsonl_data = r#"{"uuid":"msg-uuid-1","type":"user","message":{"role":"user","content":[{"type":"text","text":"This is a long user message that should be truncated for the session name fallback."}]},"timestamp":"2025-01-01T00:00:00Z"}"#;

    let cursor = Cursor::new(jsonl_data);
    let mut buf_reader = BufReader::new(cursor);
    let (messages, summaries, _, fallback, _) = parse_jsonl_file(
        Path::new("fallback.jsonl"),
        &mut buf_reader,
        "proj_hash",
        "conv_hash",
    )
    .unwrap();

    assert_eq!(messages.len(), 1);
    assert!(summaries.is_empty());

    // Check fallback name
    assert!(fallback.is_some());
    let name = fallback.unwrap();
    assert!(name.starts_with("This is a long user message"));
    assert!(name.ends_with("..."));
    assert_eq!(name.len(), 53); // 50 chars + "..."
}

#[test]
fn test_parse_jsonl_file_fallback_multibyte() {
    // String with emojis to test multi-byte truncation safety
    // "Hello 🌍! " repeated to exceed 50 chars. Each emoji is 4 bytes.
    let text = "Hello 🌍! ".repeat(10);
    let jsonl_data = format!(
        r#"{{"uuid":"msg-uuid-1","type":"user","message":{{"role":"user","content":[{{"type":"text","text":"{}"}}]}},"timestamp":"2025-01-01T00:00:00Z"}}"#,
        text
    );

    let cursor = Cursor::new(jsonl_data);
    let mut buf_reader = BufReader::new(cursor);
    let (messages, summaries, _, fallback, _) = parse_jsonl_file(
        Path::new("fallback_multibyte.jsonl"),
        &mut buf_reader,
        "proj_hash",
        "conv_hash",
    )
    .unwrap();

    assert_eq!(messages.len(), 1);
    assert!(summaries.is_empty());

    // Check fallback name
    assert!(fallback.is_some());
    let name = fallback.unwrap();
    // Should not panic and should be truncated safely
    assert!(name.ends_with("..."));
    // 50 chars + 3 dots = 53 chars (not bytes)
    assert_eq!(name.chars().count(), 53);
}

#[test]
fn test_calculate_cost_from_tokens() {
    use crate::analyzers::claude_code::Usage;

    let usage = Usage {
        input_tokens: 1000,
        output_tokens: 500,
        cache_creation_input_tokens: 200,
        cache_read_input_tokens: 100,
    };

    let cost = calculate_cost_from_tokens(&usage, "claude-sonnet-4-20250514");

    // Sonnet 4 pricing: $0.003/$0.015 per 1K input/output tokens
    // Cache creation: $0.00375 per 1K tokens, Cache read: $0.0003 per 1K tokens
    let expected_cost = (1000.0 * 0.003 / 1000.0) +  // Input tokens
        (500.0 * 0.015 / 1000.0) +   // Output tokens
        (200.0 * 0.00375 / 1000.0) + // Cache creation
        (100.0 * 0.0003 / 1000.0); // Cache read

    assert!(
        (cost - expected_cost).abs() < 0.0001,
        "Expected cost {expected_cost}, got {cost}"
    );
}

/// Haiku 5.5's long-prompt bracket is chosen from the whole Anthropic prompt
/// (input + cache writes + cache reads). This request is 111K tokens in total
/// but only 61K under a `max(write, read)` reconstruction, so it pins that the
/// analyzer sums the disjoint usage counts the way Claude Code does.
#[test]
fn test_calculate_cost_from_tokens_sums_cache_counts_for_haiku_5_5_bracket() {
    use crate::analyzers::claude_code::Usage;

    let usage = Usage {
        input_tokens: 1_000,
        output_tokens: 1_000,
        cache_creation_input_tokens: 50_000,
        cache_read_input_tokens: 60_000,
    };

    let cost = calculate_cost_from_tokens(&usage, "claude-haiku-5-5");

    // Long-prompt card: $0.50 input, $2.50 output, $0.625 write, $0.05 read.
    let expected_cost =
        (1_000.0 * 0.50 + 1_000.0 * 2.50 + 50_000.0 * 0.625 + 60_000.0 * 0.05) / 1_000_000.0;

    assert!(
        (cost - expected_cost).abs() < 1e-12,
        "Expected cost {expected_cost}, got {cost}"
    );
}

/// The summed prompt size and the inclusive 100K boundary must work together:
/// a prompt of exactly 100,000 tokens split across all three usage counts stays
/// on the short card, and one more cache-read token moves the whole request to
/// the long card. A `max(write, read)` reconstruction would see only ~50K here.
#[test]
fn test_calculate_cost_from_tokens_haiku_5_5_boundary_uses_summed_prompt() {
    use crate::analyzers::claude_code::Usage;

    let usage_at = |cache_read_input_tokens| Usage {
        input_tokens: 1,
        output_tokens: 1_000,
        cache_creation_input_tokens: 50_000,
        cache_read_input_tokens,
    };

    let short = calculate_cost_from_tokens(&usage_at(49_999), "claude-haiku-5-5");
    let long = calculate_cost_from_tokens(&usage_at(50_000), "claude-haiku-5-5");

    let short_expected =
        (1.0 * 0.10 + 1_000.0 * 0.50 + 50_000.0 * 0.125 + 49_999.0 * 0.01) / 1_000_000.0;
    let long_expected =
        (1.0 * 0.50 + 1_000.0 * 2.50 + 50_000.0 * 0.625 + 50_000.0 * 0.05) / 1_000_000.0;

    assert!(
        (short - short_expected).abs() < 1e-12,
        "Expected short-card cost {short_expected}, got {short}"
    );
    assert!(
        (long - long_expected).abs() < 1e-12,
        "Expected long-card cost {long_expected}, got {long}"
    );
}

#[test]
fn test_parse_jsonl_file_uses_sonnet_5_permanent_pricing() {
    let jsonl_data = r#"{"parentUuid":null,"isSidechain":false,"userType":"external","cwd":"/code/test","sessionId":"sonnet-5","version":"2.0.0","message":{"id":"msg_before","type":"message","role":"assistant","model":"claude-sonnet-5","content":[{"type":"text","text":"before"}],"usage":{"input_tokens":1000000,"cache_creation_input_tokens":1000000,"cache_read_input_tokens":1000000,"output_tokens":1000000}},"requestId":"req_before","type":"assistant","uuid":"before-uuid","timestamp":"2026-08-31T23:59:59Z"}
{"parentUuid":null,"isSidechain":false,"userType":"external","cwd":"/code/test","sessionId":"sonnet-5","version":"2.0.0","message":{"id":"msg_after","type":"message","role":"assistant","model":"claude-sonnet-5","content":[{"type":"text","text":"after"}],"usage":{"input_tokens":1000000,"cache_creation_input_tokens":1000000,"cache_read_input_tokens":1000000,"output_tokens":1000000}},"requestId":"req_after","type":"assistant","uuid":"after-uuid","timestamp":"2026-09-01T00:00:00Z"}"#;

    let cursor = Cursor::new(jsonl_data);
    let mut buf_reader = BufReader::new(cursor);
    let (messages, ..) = parse_jsonl_file(
        Path::new("sonnet_5_pricing.jsonl"),
        &mut buf_reader,
        "proj_hash",
        "conv_hash",
    )
    .unwrap();

    assert_eq!(messages.len(), 2);
    assert!((messages[0].stats.cost - 14.7).abs() < 0.0001);
    assert!((messages[1].stats.cost - 14.7).abs() < 0.0001);
}

#[test]
fn test_extract_tool_stats_basic_tools() {
    use crate::analyzers::claude_code::{Content, ContentBlock, extract_tool_stats};

    let content = Content::Blocks(vec![
        ContentBlock::ToolUse {
            id: "tool1".to_string(),
            name: "Read".to_string(),
            input: json!({"file_path": "test.rs"}),
        },
        ContentBlock::ToolUse {
            id: "tool2".to_string(),
            name: "Edit".to_string(),
            input: json!({"file_path": "test.rs", "old_string": "old", "new_string": "new"}),
        },
        ContentBlock::ToolUse {
            id: "tool3".to_string(),
            name: "Bash".to_string(),
            input: json!({"command": "ls -la"}),
        },
    ]);

    let stats = extract_tool_stats(&content, &None);

    assert_eq!(stats.files_read, 1);
    assert_eq!(stats.files_edited, 1);
    assert_eq!(stats.terminal_commands, 1);
    assert_eq!(stats.files_added, 0);
    assert_eq!(stats.file_searches, 0);
}

#[test]
fn test_extract_tool_stats_all_tools() {
    use crate::analyzers::claude_code::{Content, ContentBlock, extract_tool_stats};

    let content = Content::Blocks(vec![
        ContentBlock::ToolUse {
            id: "tool1".to_string(),
            name: "Write".to_string(),
            input: json!({"file_path": "new.rs", "content": "fn main() {}"}),
        },
        ContentBlock::ToolUse {
            id: "tool2".to_string(),
            name: "MultiEdit".to_string(),
            input: json!({"file_path": "test.rs", "edits": []}),
        },
        ContentBlock::ToolUse {
            id: "tool3".to_string(),
            name: "Glob".to_string(),
            input: json!({"pattern": "*.rs"}),
        },
        ContentBlock::ToolUse {
            id: "tool4".to_string(),
            name: "Grep".to_string(),
            input: json!({"pattern": "fn main", "path": "."}),
        },
        ContentBlock::ToolUse {
            id: "tool5".to_string(),
            name: "TodoWrite".to_string(),
            input: json!({"todos": []}),
        },
        ContentBlock::ToolUse {
            id: "tool6".to_string(),
            name: "TodoRead".to_string(),
            input: json!({}),
        },
    ]);

    let stats = extract_tool_stats(&content, &None);

    assert_eq!(stats.files_added, 1);
    assert_eq!(stats.files_edited, 1);
    assert_eq!(stats.file_searches, 1);
    assert_eq!(stats.file_content_searches, 1);
    assert_eq!(stats.todo_writes, 1);
    assert_eq!(stats.todo_reads, 1);
}

#[test]
fn test_extract_tool_stats_with_todo_result() {
    use crate::analyzers::claude_code::{Content, extract_tool_stats};

    let tool_result = json!({
        "oldTodos": [
            {"id": "1", "title": "Task 1", "status": "pending", "priority": "high"},
            {"id": "2", "title": "Task 2", "status": "in_progress", "priority": "medium"},
            {"id": "3", "title": "Task 3", "status": "completed", "priority": "low"}
        ],
        "newTodos": [
            {"id": "1", "title": "Task 1", "status": "completed", "priority": "high"},
            {"id": "2", "title": "Task 2", "status": "in_progress", "priority": "medium"},
            {"id": "3", "title": "Task 3", "status": "completed", "priority": "low"},
            {"id": "4", "title": "Task 4", "status": "pending", "priority": "high"},
            {"id": "5", "title": "Task 5", "status": "in_progress", "priority": "medium"}
        ]
    });

    let content = Content::String(serde_bytes::ByteBuf::new());
    let stats = extract_tool_stats(&content, &Some(tool_result));

    // 2 new todos created (4 and 5)
    assert_eq!(stats.todos_created, 2);
    // 1 todo completed (task 1: pending -> completed)
    assert_eq!(stats.todos_completed, 1);
    // 1 todo moved to in_progress (task 5)
    assert_eq!(stats.todos_in_progress, 1);
}

#[test]
fn test_extract_tool_stats_text_content() {
    use crate::analyzers::claude_code::{Content, extract_tool_stats};

    let content = Content::String(serde_bytes::ByteBuf::new());
    let stats = extract_tool_stats(&content, &None);

    // Should be all zeros for text content
    assert_eq!(stats.files_read, 0);
    assert_eq!(stats.files_edited, 0);
    assert_eq!(stats.files_added, 0);
    assert_eq!(stats.terminal_commands, 0);
    assert_eq!(stats.file_searches, 0);
    assert_eq!(stats.file_content_searches, 0);
    assert_eq!(stats.todo_writes, 0);
    assert_eq!(stats.todo_reads, 0);
}

#[test]
fn test_extract_tool_stats_unknown_tools() {
    use crate::analyzers::claude_code::{Content, ContentBlock, extract_tool_stats};

    let content = Content::Blocks(vec![
        ContentBlock::ToolUse {
            id: "tool1".to_string(),
            name: "UnknownTool".to_string(),
            input: json!({"param": "value"}),
        },
        ContentBlock::ToolUse {
            id: "tool2".to_string(),
            name: "AnotherUnknownTool".to_string(),
            input: json!({}),
        },
    ]);

    let stats = extract_tool_stats(&content, &None);

    // Unknown tools should not increment any counters
    assert_eq!(stats.files_read, 0);
    assert_eq!(stats.files_edited, 0);
    assert_eq!(stats.files_added, 0);
    assert_eq!(stats.terminal_commands, 0);
    assert_eq!(stats.file_searches, 0);
    assert_eq!(stats.file_content_searches, 0);
    assert_eq!(stats.todo_writes, 0);
    assert_eq!(stats.todo_reads, 0);
}

// Test data for agent sub-session that starts with assistant message (no user message)
static AGENT_SESSION_DATA: LazyLock<String> = LazyLock::new(|| {
    r#"{"parentUuid":null,"isSidechain":true,"userType":"external","cwd":"/code/test","sessionId":"agent-test-session","version":"2.0.51","agentId":"test-agent","message":{"model":"claude-sonnet-4-5-20250929","id":"msg_agent_001","type":"message","role":"assistant","content":[{"type":"text","text":"I'll start by exploring the codebase to understand its structure."}],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":3,"cache_creation_input_tokens":0,"cache_read_input_tokens":4263,"output_tokens":8,"service_tier":"standard"}},"requestId":"req_agent_test","type":"assistant","uuid":"agent-uuid-001","timestamp":"2025-11-25T00:19:15.622Z"}
{"parentUuid":"agent-uuid-001","isSidechain":true,"userType":"external","cwd":"/code/test","sessionId":"agent-test-session","version":"2.0.51","agentId":"test-agent","message":{"model":"claude-sonnet-4-5-20250929","id":"msg_agent_002","type":"message","role":"assistant","content":[{"type":"tool_use","id":"toolu_glob_001","name":"Glob","input":{"pattern":"**/*.rs"}}],"stop_reason":"tool_use","stop_sequence":null,"usage":{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":500,"output_tokens":15,"service_tier":"standard"}},"requestId":"req_agent_test2","type":"assistant","uuid":"agent-uuid-002","timestamp":"2025-11-25T00:19:20.000Z"}"#.to_string()
});

#[test]
fn test_parse_agent_session_fallback_name_from_assistant() {
    // Agent sub-sessions start with assistant messages, not user messages.
    // The fallback session name should be extracted from the first message with text content.
    let cursor = Cursor::new(AGENT_SESSION_DATA.clone());
    let mut buf_reader = BufReader::new(cursor);
    let (messages, _, _, fallback_name, _) = parse_jsonl_file(
        Path::new("agent-test.jsonl"),
        &mut buf_reader,
        "proj_hash",
        "conv_hash",
    )
    .unwrap();

    assert_eq!(messages.len(), 2);

    // First message should be assistant
    assert_eq!(messages[0].role, MessageRole::Assistant);

    // Fallback name should be extracted from the first assistant message's text content
    assert!(
        fallback_name.is_some(),
        "Fallback name should be extracted from first assistant message"
    );
    let name = fallback_name.unwrap();
    assert!(
        name.starts_with("I'll start by exploring the codebase"),
        "Fallback name should start with the first message text, got: {}",
        name
    );
}

#[test]
fn test_parse_jsonl_file_prefers_latest_rename_over_ai_title_and_summary() {
    let jsonl_data = r#"{"uuid":"msg-uuid-1","type":"user","message":{"role":"user","content":"Hello"},"timestamp":"2025-01-01T00:00:00Z"}
{"type":"ai-title","aiTitle":"Generated title","sessionId":"session"}
{"type":"summary","summary":"Old summary","leafUuid":"msg-uuid-1"}
{"type":"custom-title","customTitle":"First rename","sessionId":"session"}
{"type":"custom-title","customTitle":"Second rename","sessionId":"session"}"#;

    let (messages, summaries, _, fallback, title) = parse_jsonl_file(
        Path::new("titles.jsonl"),
        Cursor::new(jsonl_data),
        "proj_hash",
        "conv_hash",
    )
    .unwrap();

    assert_eq!(messages.len(), 1);
    assert_eq!(summaries.len(), 1);
    assert_eq!(fallback.as_deref(), Some("Hello"));
    assert_eq!(title.as_deref(), Some("Second rename"));
}

#[test]
fn test_parse_jsonl_file_uses_ai_title_when_rename_is_cleared() {
    let jsonl_data = r#"{"type":"custom-title","customTitle":"Temporary name","sessionId":"session"}
{"type":"ai-title","aiTitle":"First generated","sessionId":"session"}
{"type":"ai-title","aiTitle":"Latest generated","sessionId":"session"}
{"type":"custom-title","customTitle":"  ","sessionId":"session"}"#;

    let (.., title) = parse_jsonl_file(
        Path::new("ai_title.jsonl"),
        Cursor::new(jsonl_data),
        "proj_hash",
        "conv_hash",
    )
    .unwrap();

    assert_eq!(title.as_deref(), Some("Latest generated"));
}

#[test]
fn test_read_session_title_ignores_quoted_title_records() {
    // A tool result that quotes a title record is a user message, not a title.
    let jsonl_data = br#"{"uuid":"u1","type":"user","message":{"role":"user","content":"{\"type\":\"custom-title\",\"customTitle\":\"Quoted\"}"},"timestamp":"2025-01-01T00:00:00Z"}
{"type":"ai-title","aiTitle":"Real title","sessionId":"session"}
"#;

    assert_eq!(
        read_session_title(jsonl_data).as_deref(),
        Some("Real title")
    );
    assert_eq!(read_session_title(b"{\"type\":\"user\"}\n"), None);
}

#[test]
fn test_parent_transcript_path_for_subagents() {
    let project = Path::new("projects").join("project");
    assert_eq!(
        parent_transcript_path(&project.join("session/subagents/agent-1.jsonl")),
        Some(project.join("session.jsonl"))
    );
    assert_eq!(
        parent_transcript_path(&project.join("session/subagents/workflows/agent-2.jsonl")),
        Some(project.join("session.jsonl"))
    );
    assert_eq!(parent_transcript_path(&project.join("session.jsonl")), None);
}

#[test]
fn test_subagent_session_name() {
    assert_eq!(
        subagent_session_name("Combat rework", Some("Explore the combat code")),
        "Combat rework › Explore the combat code"
    );
    assert_eq!(
        subagent_session_name("Combat rework", None),
        "Combat rework (subagent)"
    );
}

#[test]
fn test_live_sources_named_by_session_title_and_subagents_inherit_it() {
    let temp_dir = tempfile::tempdir().unwrap();
    let project = temp_dir.path().join(".claude/projects/project");
    let main = project.join("session.jsonl");
    let subagent = project.join("session/subagents/agent-1.jsonl");
    fs::create_dir_all(subagent.parent().unwrap()).unwrap();

    let main_prompt = r#"{"uuid":"main-uuid","type":"user","sessionId":"session","message":{"role":"user","content":"Continue the combat rework"},"timestamp":"2025-08-02T15:00:00.000Z"}"#;
    let rename = r#"{"type":"custom-title","customTitle":"Combat rework","sessionId":"session"}"#;
    let subagent_prompt = r#"{"uuid":"sub-uuid","type":"user","isSidechain":true,"sessionId":"session","message":{"role":"user","content":"Explore the combat code"},"timestamp":"2025-08-02T15:01:00.000Z"}"#;
    fs::write(&main, format!("{main_prompt}\n{rename}\n")).unwrap();
    fs::write(&subagent, subagent_prompt).unwrap();

    let name_of = |path: &Path| {
        ClaudeCodeAnalyzer::parse_live_source(&DataSource {
            path: path.to_path_buf(),
        })
        .unwrap()[0]
            .session_name
            .clone()
    };

    assert_eq!(name_of(&main).as_deref(), Some("Combat rework"));
    assert_eq!(
        name_of(&subagent).as_deref(),
        Some("Combat rework › Explore the combat code")
    );

    // A later rename of the parent reaches its subagents.
    let second_rename =
        r#"{"type":"custom-title","customTitle":"Combat rework v2","sessionId":"session"}"#;
    fs::write(&main, format!("{main_prompt}\n{rename}\n{second_rename}\n")).unwrap();
    assert_eq!(
        name_of(&subagent).as_deref(),
        Some("Combat rework v2 › Explore the combat code")
    );

    // A subagent's recorded task label beats its first prompt.
    fs::write(
        subagent.with_extension("meta.json"),
        r#"{"agentType":"fork","isFork":true,"description":"Map combat mechanics"}"#,
    )
    .unwrap();
    assert_eq!(
        name_of(&subagent).as_deref(),
        Some("Combat rework v2 › Map combat mechanics")
    );
}

#[test]
fn test_subagent_description_reads_meta_label() {
    let temp_dir = tempfile::tempdir().unwrap();
    let transcript = temp_dir.path().join("agent-1.jsonl");
    assert_eq!(subagent_description(&transcript), None);

    fs::write(
        transcript.with_extension("meta.json"),
        r#"{"agentType":"Explore","description":"  Map level-22 rows  "}"#,
    )
    .unwrap();
    assert_eq!(
        subagent_description(&transcript).as_deref(),
        Some("Map level-22 rows")
    );

    fs::write(
        transcript.with_extension("meta.json"),
        r#"{"agentType":"Explore","description":""}"#,
    )
    .unwrap();
    assert_eq!(subagent_description(&transcript), None);
}

#[test]
fn tool_calls_carry_id_name_and_recorded_duration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let body = concat!(
        r#"{"type":"assistant","uuid":"u1","timestamp":"2026-04-01T10:00:00Z","message":{"role":"assistant","model":"claude-sonnet-4","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}}],"usage":{"input_tokens":10,"output_tokens":2}}}"#,
        "\n",
        r#"{"type":"user","uuid":"u2","timestamp":"2026-04-01T10:00:03Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}}"#,
        "\n",
    );
    fs::write(&path, body).unwrap();

    let calls = crate::analyzers::claude_code::tool_calls_from_file(&path).unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "Bash");
    assert_eq!(calls[0].call_id.as_deref(), Some("toolu_1"));
    assert_eq!(calls[0].duration_ms, Some(3_000));
    assert_eq!(
        calls[0].conversation_hash,
        crate::utils::hash_text(&path.to_string_lossy()),
        "conversation hash must match what parse_source assigns"
    );
}

#[test]
fn tool_calls_without_a_result_have_no_duration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let body = concat!(
        r#"{"type":"assistant","uuid":"u1","timestamp":"2026-04-01T10:00:00Z","message":{"role":"assistant","model":"claude-sonnet-4","content":[{"type":"tool_use","id":"toolu_1","name":"Read","input":{}}],"usage":{"input_tokens":10,"output_tokens":2}}}"#,
        "\n",
    );
    fs::write(&path, body).unwrap();

    let calls = crate::analyzers::claude_code::tool_calls_from_file(&path).unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].duration_ms, None);
}

#[test]
fn duplicate_tool_use_blocks_are_reported_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let line = r#"{"type":"assistant","uuid":"u1","timestamp":"2026-04-01T10:00:00Z","message":{"role":"assistant","model":"claude-sonnet-4","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{}}],"usage":{"input_tokens":10,"output_tokens":2}}}"#;
    fs::write(&path, format!("{line}\n{line}\n")).unwrap();

    let calls = crate::analyzers::claude_code::tool_calls_from_file(&path).unwrap();
    assert_eq!(calls.len(), 1);
}

#[test]
fn tool_results_do_not_start_new_telemetry_turns() {
    let body = concat!(
        r#"{"type":"user","uuid":"prompt","timestamp":"2026-04-01T10:00:00Z","message":{"role":"user","content":"inspect"}}"#,
        "\n",
        r#"{"type":"assistant","uuid":"call","timestamp":"2026-04-01T10:00:01Z","message":{"role":"assistant","model":"claude-sonnet-4","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{}}],"usage":{"input_tokens":10,"output_tokens":2}}}"#,
        "\n",
        r#"{"type":"user","uuid":"result","timestamp":"2026-04-01T10:00:02Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#,
        "\n",
        r#"{"type":"assistant","uuid":"answer","timestamp":"2026-04-01T10:00:03Z","message":{"role":"assistant","model":"claude-sonnet-4","content":"done","usage":{"input_tokens":12,"output_tokens":3}}}"#,
        "\n",
        r#"{"type":"user","uuid":"next","timestamp":"2026-04-01T10:00:04Z","message":{"role":"user","content":"continue"}}"#,
        "\n",
        r#"{"type":"assistant","uuid":"next-answer","timestamp":"2026-04-01T10:00:05Z","message":{"role":"assistant","model":"claude-sonnet-4","content":"done","usage":{"input_tokens":13,"output_tokens":4}}}"#,
        "\n",
    );
    let (messages, ..) = parse_jsonl_file(
        Path::new("session.jsonl"),
        Cursor::new(body),
        "project",
        "conversation",
    )
    .unwrap();
    let turns = crate::otel::spans::build_turns("Claude Code", &messages, &[], false);
    assert_eq!(turns.len(), 2);
    assert_eq!(
        turns[0].spans.len(),
        3,
        "one human prompt, two billed replies"
    );
    assert_eq!(
        turns[1].spans.len(),
        2,
        "the next human prompt starts a new turn"
    );
}
