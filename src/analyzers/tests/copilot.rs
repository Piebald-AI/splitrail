use crate::analyzer::Analyzer;
use crate::analyzers::copilot::*;
use crate::types::MessageRole;
use std::collections::HashSet;
use std::path::PathBuf;

#[test]
fn test_parse_sample_copilot_session() {
    // Test parsing with the sample.json from the tests directory
    let sample_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("analyzers")
        .join("tests")
        .join("source_data")
        .join("copilot.json");

    if !sample_path.exists() {
        // Skip test if sample file doesn't exist
        return;
    }

    let result = super::super::copilot::parse_copilot_session_file(&sample_path);

    match result {
        Ok(messages) => {
            // Verify we got messages
            assert!(
                !messages.is_empty(),
                "Should parse messages from sample file"
            );

            // Check structure: should have alternating user/assistant messages
            for (idx, msg) in messages.iter().enumerate() {
                if idx % 2 == 0 {
                    assert_eq!(
                        msg.role,
                        MessageRole::User,
                        "Even-indexed messages should be user messages"
                    );
                } else {
                    assert_eq!(
                        msg.role,
                        MessageRole::Assistant,
                        "Odd-indexed messages should be assistant messages"
                    );
                }
            }

            // Verify hash uniqueness
            let mut hashes = HashSet::new();
            for msg in &messages {
                assert!(
                    hashes.insert(msg.global_hash.clone()),
                    "All message hashes should be unique"
                );
            }

            // Verify token counts for each message
            // User messages should have 0 tokens
            assert_eq!(
                messages[0].stats.input_tokens, 0,
                "User message 0 should have 0 input tokens"
            );
            assert_eq!(
                messages[0].stats.output_tokens, 0,
                "User message 0 should have 0 output tokens"
            );

            // Assistant message 1
            assert_eq!(
                messages[1].stats.input_tokens, 11257,
                "Assistant message 11257 input tokens"
            );
            assert_eq!(
                messages[1].stats.output_tokens, 678,
                "Assistant message 678 output tokens"
            );
            assert_eq!(
                messages[1].stats.reasoning_tokens, 0,
                "Assistant message 0 reasoning tokens"
            );
            assert_eq!(
                messages[1].stats.cache_creation_tokens, 0,
                "Assistant message 0 cache creation tokens"
            );
            assert_eq!(
                messages[1].stats.cache_read_tokens, 0,
                "Assistant message 0 cache read tokens"
            );
            assert_eq!(
                messages[1].stats.cached_tokens, 0,
                "Assistant message 0 cached tokens"
            );

            // User message 2
            assert_eq!(
                messages[2].stats.input_tokens, 0,
                "User message 2 should have 0 input tokens"
            );
            assert_eq!(
                messages[2].stats.output_tokens, 0,
                "User message 2 should have 0 output tokens"
            );

            // Assistant message 3
            assert_eq!(
                messages[3].stats.input_tokens, 15995,
                "Assistant message 15995 input tokens"
            );
            assert_eq!(
                messages[3].stats.output_tokens, 1002,
                "Assistant message 1003 output tokens"
            );
            assert_eq!(
                messages[3].stats.reasoning_tokens, 0,
                "Assistant message 0 reasoning tokens"
            );
            assert_eq!(
                messages[3].stats.cache_creation_tokens, 0,
                "Assistant message 0 cache creation tokens"
            );
            assert_eq!(
                messages[3].stats.cache_read_tokens, 0,
                "Assistant message 0 cache read tokens"
            );
            assert_eq!(
                messages[3].stats.cached_tokens, 0,
                "Assistant message 0 cached tokens"
            );

            // User message 4
            assert_eq!(
                messages[4].stats.input_tokens, 0,
                "User message 4 should have 0 input tokens"
            );
            assert_eq!(
                messages[4].stats.output_tokens, 0,
                "User message 4 should have 0 output tokens"
            );

            // Assistant message 5
            assert_eq!(
                messages[5].stats.input_tokens, 12590,
                "Assistant message 12590 input tokens"
            );
            assert_eq!(
                messages[5].stats.output_tokens, 1471,
                "Assistant message 1471 output tokens"
            );
            assert_eq!(
                messages[5].stats.reasoning_tokens, 0,
                "Assistant message 0 reasoning tokens"
            );
            assert_eq!(
                messages[5].stats.cache_creation_tokens, 0,
                "Assistant message 0 cache creation tokens"
            );
            assert_eq!(
                messages[5].stats.cache_read_tokens, 0,
                "Assistant message 0 cache read tokens"
            );
            assert_eq!(
                messages[5].stats.cached_tokens, 0,
                "Assistant message 0 cached tokens"
            );
        }
        Err(e) => {
            panic!("Failed to parse sample Copilot session: {}", e);
        }
    }
}

#[test]
fn test_copilot_analyzer_display_name() {
    let analyzer = CopilotAnalyzer::new();
    assert_eq!(analyzer.display_name(), "GitHub Copilot");
}

#[test]
fn test_copilot_glob_patterns() {
    let analyzer = CopilotAnalyzer::new();
    let patterns = analyzer.get_data_glob_patterns();

    // Should have patterns for multiple editors
    assert!(!patterns.is_empty(), "Should have glob patterns defined");

    // Verify patterns include common locations
    let patterns_str = patterns.join(" ");
    assert!(
        patterns_str.contains("chatSessions"),
        "Patterns should include copilot-chat extension"
    );
    assert!(
        !patterns_str.contains(".copilot/session-state"),
        "VS Code Copilot patterns should not include Copilot CLI session-state files"
    );
    assert!(
        !patterns_str.contains("events.jsonl"),
        "VS Code Copilot patterns should not include Copilot CLI event files"
    );
}

#[test]
fn test_parse_empty_copilot_session_without_optional_metadata_fields() {
    let dir = tempfile::tempdir().unwrap();
    let session_path = dir.path().join("empty-session.json");
    std::fs::write(
        &session_path,
        r#"{
            "version": 3,
            "requests": [],
            "sessionId": "b4c76ee0-d6af-4c61-a85b-2b092ebd86fd",
            "creationDate": 1768224201981,
            "lastMessageDate": 1768224201981,
            "hasPendingEdits": false
        }"#,
    )
    .unwrap();

    let messages =
        parse_copilot_session_file(&session_path).expect("empty sessions should parse cleanly");
    assert!(messages.is_empty());
}

#[test]
fn test_parse_copilot_session_log_jsonl() {
    // VS Code 1.109+ stores chat sessions as an append-only mutation log
    // (`chatSessions/<id>.jsonl`): a full session on the first line, then
    // set (1), push (2) and delete (3) entries against paths into it.
    let dir = tempfile::tempdir().unwrap();
    let chat_sessions = dir.path().join("chatSessions");
    std::fs::create_dir(&chat_sessions).unwrap();
    let session_path = chat_sessions.join("session-1.jsonl");

    let lines = [
        r#"{"kind":0,"v":{"version":3,"sessionId":"5f0c1d2e-0000-4000-8000-000000000001","creationDate":1780000000000,"requests":[{"requestId":"request_1","timestamp":1780000000000,"message":{"text":"Rename the helper","parts":[]},"modelId":"copilot/gpt-4o","response":[{"value":"Draft answer that gets replaced"}],"result":{"metadata":{"toolCallResults":{"call_1":{"content":[{"text":"stale tool output"}]}}}}}]}}"#,
        // Replace the first response: truncate to 0 items, then append.
        r#"{"kind":2,"k":["requests",0,"response"],"i":0,"v":[{"value":"Renamed it in two files."}]}"#,
        // Delete the first request's tool results.
        r#"{"kind":3,"k":["requests",0,"result","metadata","toolCallResults"]}"#,
        // A new request arrives before its response.
        r#"{"kind":2,"k":["requests"],"v":[{"requestId":"request_2","timestamp":1780000060000,"message":{"text":"Now add a test","parts":[]},"modelId":"copilot/gpt-4o"}]}"#,
        r#"{"kind":1,"k":["requests",1,"response"],"v":[{"value":"Added one test."}]}"#,
        r#"{"kind":1,"k":["requests",1,"result"],"v":{"metadata":{"toolCallRounds":[{"response":"Looking at the file","toolCalls":[{"name":"read_file","arguments":"{\"path\":\"src/lib.rs\"}"}]}]}}}"#,
        // A request that is still running: no response and no result yet.
        r#"{"kind":2,"k":["requests"],"v":[{"requestId":"request_3","timestamp":1780000120000,"message":{"text":"And update the docs","parts":[]}}]}"#,
        // A line cut off while VS Code was still writing it.
        r#"{"kind":1,"k":["requests",1"#,
    ];
    let content = lines.join("\n") + "\n";
    std::fs::write(&session_path, content).unwrap();

    let analyzer = CopilotAnalyzer::new();
    assert!(analyzer.is_valid_data_path(&session_path));

    let messages =
        parse_copilot_session_file(&session_path).expect("session log files should parse cleanly");
    assert_eq!(messages.len(), 4);
    let roles: Vec<MessageRole> = messages.iter().map(|m| m.role.clone()).collect();
    assert_eq!(
        roles,
        [
            MessageRole::User,
            MessageRole::Assistant,
            MessageRole::User,
            MessageRole::Assistant,
        ]
    );
    let first_hash = &messages[0].conversation_hash;
    assert!(messages.iter().all(|m| &m.conversation_hash == first_hash));

    assert_eq!(
        messages[1].stats.input_tokens,
        count_tokens("Rename the helper")
    );
    assert_eq!(
        messages[1].stats.output_tokens,
        count_tokens("Renamed it in two files.")
    );
    assert_eq!(
        messages[1].model,
        extract_model_from_model_id("copilot/gpt-4o")
    );

    assert_eq!(
        messages[3].stats.input_tokens,
        count_tokens("Now add a test")
    );
    assert_eq!(
        messages[3].stats.output_tokens,
        count_tokens("Added one test.")
            + count_tokens("Looking at the file")
            + count_tokens("read_file")
            + count_tokens(r#"{"path":"src/lib.rs"}"#)
    );
    // The running request neither adds messages nor names the session.
    for message in &messages {
        assert_eq!(message.session_name.as_deref(), Some("Rename the helper"));
    }
}

#[test]
fn copilot_completion_after_a_newer_upload() {
    use crate::config::UploadState;
    let mut state = UploadState::default();
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("chatSessions");
    std::fs::create_dir(&sessions).unwrap();
    let path = sessions.join("slow.jsonl");
    let pending = r#"{"kind":0,"v":{"version":3,"sessionId":"slow","requests":[{"requestId":"r","timestamp":1000,"message":{"text":"Test"},"response":[{"value":"Done"}]}]}}"#;
    std::fs::write(&path, pending).unwrap();
    let mut registry = crate::analyzer::AnalyzerRegistry::new();
    registry.register(CopilotAnalyzer::new());
    let name = "GitHub Copilot";
    registry.reload_file_incremental(name, &path).unwrap();
    assert!(
        registry
            .load_messages_for_upload(&state, None)
            .unwrap()
            .is_empty()
    );

    // Another session uploaded a request dated 1500 while this one was running.
    // Its success mustn't hide the two messages that only now have final usage.
    let fast = sessions.join("fast.jsonl");
    std::fs::write(
        &fast,
        pending
            .replace("slow", "fast")
            .replace("1000", "1500")
            .replace("\"response\"", "\"result\":{},\"response\""),
    )
    .unwrap();
    let newer = parse_copilot_session_file(&fast).unwrap();
    state.record_chunk(&[&newer[0], &newer[1]]);
    assert_eq!(state.last_date_uploaded, 1501);
    let result = r#"{"kind":1,"k":["requests",0,"result"],"v":{}}"#;
    std::fs::write(&path, format!("{pending}\n{result}\n")).unwrap();
    registry.reload_file_incremental(name, &path).unwrap();
    let parsed = parse_copilot_session_file(&path).unwrap();
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].date.timestamp_millis(), 1000);
    let live = registry.load_messages_for_upload(&state, None).unwrap();
    assert_eq!(live.len(), 2);

    // A retry after a restart must include only the half of the pair that didn't
    // reach Cloud, even when the chunk ended between two identical timestamps.
    state.record_chunk(&[&parsed[0]]);
    crate::config::set_test_state_path(dir.path().join("state.toml"));
    state.save().unwrap();
    let restarted = UploadState::load().unwrap();
    assert!(!restarted.needs_upload(&parsed[0]));
    assert!(restarted.needs_upload(&parsed[1]));
    assert!(!restarted.needs_upload(&newer[1]));
    assert_eq!(restarted.last_date_uploaded, 1501);
}

#[test]
fn test_copilot_skips_json_superseded_by_jsonl() {
    // VS Code leaves `<id>.json` behind when it moves a session to `<id>.jsonl`,
    // and reads only the `.jsonl` file after that.
    let dir = tempfile::tempdir().unwrap();
    let chat_sessions = dir.path().join("chatSessions");
    std::fs::create_dir(&chat_sessions).unwrap();
    let flat_path = chat_sessions.join("session-1.json");
    let log_path = chat_sessions.join("session-1.jsonl");
    let flat = r#"{"version":3,"requests":[]}"#;
    std::fs::write(&flat_path, flat).unwrap();

    let analyzer = CopilotAnalyzer::new();
    assert!(analyzer.is_valid_data_path(&flat_path));

    let log = r#"{"kind":0,"v":{"version":3,"requests":[]}}"#;
    std::fs::write(&log_path, log).unwrap();
    assert!(!analyzer.is_valid_data_path(&flat_path));
    assert!(analyzer.is_valid_data_path(&log_path));
}

#[test]
fn test_copilot_incremental_reload_replaces_superseded_json() {
    // The live view caches `<id>.json`; VS Code then writes `<id>.jsonl` for the
    // same session. The session must be counted once, from the `.jsonl` file.
    let dir = tempfile::tempdir().unwrap();
    let chat_sessions = dir.path().join("chatSessions");
    std::fs::create_dir(&chat_sessions).unwrap();
    let flat_path = chat_sessions.join("session-1.json");
    let log_path = chat_sessions.join("session-1.jsonl");
    let session = r#"{"version":3,"sessionId":"session-1","requests":[{"requestId":"request_1","timestamp":1780000000000,"message":{"text":"Rename the helper"},"response":[{"value":"Renamed it."}],"result":{}}]}"#;
    std::fs::write(&flat_path, session).unwrap();

    let mut registry = crate::analyzer::AnalyzerRegistry::new();
    registry.register(CopilotAnalyzer::new());
    let name = "GitHub Copilot";
    registry.reload_file_incremental(name, &flat_path).unwrap();

    let log = format!(r#"{{"kind":0,"v":{session}}}"#);
    std::fs::write(&log_path, log).unwrap();
    registry.reload_file_incremental(name, &log_path).unwrap();

    let view = registry.get_cached_view(name).expect("cached view");
    let view = view.read();
    assert_eq!(view.session_aggregates.len(), 1);
    assert_eq!(
        view.session_aggregates[0].stats.input_tokens,
        count_tokens("Rename the helper")
    );
    drop(view);

    // When the log goes away, a fresh scan uses the original JSON again.
    // The live totals should match without needing another write to that file.
    std::fs::remove_file(&log_path).unwrap();
    assert!(CopilotAnalyzer::new().is_valid_data_path(&flat_path));
    assert!(registry.remove_file_from_cache(name, &log_path));
    let restored = registry.get_cached_view(name).unwrap();
    assert_eq!(restored.read().session_aggregates.len(), 1);
}

#[test]
fn test_copilot_incremental_reload_drops_superseded_json_from_upload_set() {
    let dir = tempfile::tempdir().unwrap();
    let chat_sessions = dir.path().join("chatSessions");
    std::fs::create_dir(&chat_sessions).unwrap();
    let flat_path = chat_sessions.join("session-1.json");
    let log_path = chat_sessions.join("session-1.jsonl");
    let session = r#"{"version":3,"sessionId":"session-1","requests":[]}"#;
    std::fs::write(&flat_path, session).unwrap();

    let mut registry = crate::analyzer::AnalyzerRegistry::new();
    registry.register(CopilotAnalyzer::new());
    let name = "GitHub Copilot";
    registry.reload_file_incremental(name, &flat_path).unwrap();

    let log = format!(r#"{{"kind":0,"v":{session}}}"#);
    std::fs::write(&log_path, log).unwrap();
    registry.reload_file_incremental(name, &log_path).unwrap();

    let dirty = registry.dirty_files_handle();
    assert!(!dirty.contains_key(&flat_path));
    assert!(dirty.contains_key(&log_path));
}

#[test]
fn test_copilot_session_log_without_complete_first_entry_is_empty() {
    // VS Code can be mid-way through writing the first line when the watcher fires.
    // The reload must succeed (with nothing to count yet) instead of failing.
    let dir = tempfile::tempdir().unwrap();
    let chat_sessions = dir.path().join("chatSessions");
    std::fs::create_dir(&chat_sessions).unwrap();
    let log_path = chat_sessions.join("session-1.jsonl");
    let partial = r#"{"kind":0,"v":{"version":3,"#;
    std::fs::write(&log_path, partial).unwrap();

    let messages = parse_copilot_session_file(&log_path).unwrap();
    assert!(messages.is_empty());

    let mut registry = crate::analyzer::AnalyzerRegistry::new();
    registry.register(CopilotAnalyzer::new());
    let name = "GitHub Copilot";
    registry.reload_file_incremental(name, &log_path).unwrap();

    let session = r#"{"version":3,"sessionId":"session-1","requests":[{"requestId":"request_1","timestamp":1780000000000,"message":{"text":"Rename the helper"},"response":[{"value":"Renamed it."}],"result":{}}]}"#;
    let log = format!(r#"{{"kind":0,"v":{session}}}"#);
    std::fs::write(&log_path, log).unwrap();
    registry.reload_file_incremental(name, &log_path).unwrap();

    let view = registry.get_cached_view(name).expect("cached view");
    let view = view.read();
    assert_eq!(view.session_aggregates.len(), 1);
    assert_eq!(
        view.session_aggregates[0].stats.input_tokens,
        count_tokens("Rename the helper")
    );
}
