use crate::analyzer::Analyzer;
use crate::analyzers::gemini_cli::GeminiCliAnalyzer;
use std::fs::File;
use std::io::Write;
use tempfile::tempdir;

fn write_session(session_dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    std::fs::create_dir_all(session_dir).unwrap();
    let session_path = session_dir.join("session.json");
    let mut file = File::create(&session_path).unwrap();
    file.write_all(body.as_bytes()).unwrap();
    session_path
}

/// Parses a session holding one user prompt and one `gemini` response that
/// records `tokens` (a JSON object), and returns the response message.
///
/// The response is timestamped 2026-10-28T17:00:00Z, when `gemini-4-argon` is
/// on its introductory $2 input / $10 output / $0.10 cached per 1M tokens.
/// The prompt gets an earlier timestamp, as in a real session: both messages
/// derive their `global_hash` from the file path and timestamp, so equal
/// timestamps would make them look like duplicates to global-hash
/// deduplication.
fn parse_one_response(model: &str, tokens: &str) -> crate::types::ConversationMessage {
    let dir = tempdir().unwrap();
    let project_dir = dir.path().join("tmp").join("project-cost").join("chats");
    let body = format!(
        r#"{{
        "sessionId": "sess-cost",
        "projectHash": "proj-cost",
        "startTime": "2026-10-28T16:59:00Z",
        "lastUpdated": "2026-10-28T17:00:00Z",
        "messages": [
            {{"type": "user", "id": "u1", "timestamp": "2026-10-28T16:59:00Z", "content": "Fix the bug"}},
            {{"type": "gemini", "id": "g1", "timestamp": "2026-10-28T17:00:00Z", "content": "Fixed.",
              "model": "{model}", "tokens": {tokens}}}
        ]
    }}"#
    );
    let session_path = write_session(&project_dir, &body);

    GeminiCliAnalyzer::new()
        .parse_sources_parallel(&[crate::analyzer::DataSource { path: session_path }])
        .into_iter()
        .find(|m| m.role == crate::types::MessageRole::Assistant)
        .expect("the gemini response should parse")
}

fn assert_cost(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "cost was {actual}, expected {expected}"
    );
}

/// Costs one response by Google's definitions of the recorded fields:
/// `input` (`promptTokenCount`) already contains the 90K `cached` tokens, so
/// only 10K of it is uncached; thinking tokens are billed at the output rate;
/// tool-use prompt tokens are billed as input. At Gemini 4 Argon's
/// introductory rates:
///
/// ```text
/// uncached input  (100_000 - 90_000 + 500) x $2.00  = $0.021
/// cache reads      90_000                  x $0.10  = $0.009
/// output          (1_000 + 2_000)          x $10.00 = $0.030
///                                             total   $0.060
/// ```
///
/// Billing `input` in full plus thoughts as input, with the cache on top,
/// would report $0.224 for the same response instead.
#[tokio::test]
async fn test_gemini_cli_cost_follows_gemini_api_token_definitions() {
    let msg = parse_one_response(
        "gemini-4-argon",
        r#"{"input": 100000, "output": 1000, "cached": 90000, "thoughts": 2000, "tool": 500, "total": 103500}"#,
    );

    assert_eq!(msg.stats.input_tokens, 10_000);
    assert_eq!(msg.stats.cached_tokens, 90_000);
    assert_eq!(msg.stats.output_tokens, 1_000);
    assert_eq!(msg.stats.reasoning_tokens, 2_000);
    assert_cost(msg.stats.cost, 0.060);
}

/// A 300K-token prompt is past `gemini-3.1-pro-preview`'s 200K long-context
/// threshold even though only 50K of it is uncached, and Google then bills
/// every category at the long-context rates ($4 input / $18 output / $0.40
/// cached per 1M tokens):
///
/// ```text
/// uncached input   50_000 x $4.00  = $0.20
/// cache reads     250_000 x $0.40  = $0.10
/// output           10_000 x $18.00 = $0.18
///                             total  $0.48
/// ```
///
/// Choosing each category's bracket from its own count would bill the 50K
/// uncached input and the 10K output at the short-prompt $2 / $12 rates and
/// report $0.32 instead.
#[tokio::test]
async fn test_gemini_cli_long_prompt_bills_every_category_at_long_context_rates() {
    let msg = parse_one_response(
        "gemini-3.1-pro-preview",
        r#"{"input": 300000, "output": 10000, "cached": 250000, "thoughts": 0, "tool": 0, "total": 310000}"#,
    );

    assert_eq!(msg.stats.input_tokens, 50_000);
    assert_cost(msg.stats.cost, 0.48);
}

/// The bracket is chosen from the whole prompt, which counts each cached
/// token once: a prompt of exactly 200K tokens (150K cached) stays on
/// `gemini-3.1-pro-preview`'s short-prompt rates, and one more token moves the
/// whole request to the long-context rates.
///
/// ```text
/// 200_000 prompt:  50_000 x $2.00 + 150_000 x $0.20 + 1_000 x $12.00 = $0.142
/// 200_001 prompt:  50_001 x $4.00 + 150_000 x $0.40 + 1_000 x $18.00 = $0.278004
/// ```
///
/// Counting the cached tokens a second time when sizing the prompt would push
/// the first request past the threshold as well.
#[tokio::test]
async fn test_gemini_cli_long_context_threshold_counts_cached_tokens_once() {
    let at_threshold = parse_one_response(
        "gemini-3.1-pro-preview",
        r#"{"input": 200000, "output": 1000, "cached": 150000, "thoughts": 0, "tool": 0, "total": 201000}"#,
    );
    assert_cost(at_threshold.stats.cost, 0.142);

    let past_threshold = parse_one_response(
        "gemini-3.1-pro-preview",
        r#"{"input": 200001, "output": 1000, "cached": 150000, "thoughts": 0, "tool": 0, "total": 201001}"#,
    );
    assert_cost(past_threshold.stats.cost, 0.278_004);
}

/// Google bills every token of a request at the long-context rates once its
/// prompt passes 200K tokens. That includes `gemini-2.5-pro`, whose registry
/// tiers are progressive for the per-category calculators. A 250K-token
/// prompt with 10K output therefore costs:
///
/// ```text
/// input   250_000 x $2.50  = $0.625
/// output   10_000 x $15.00 = $0.150
///                     total  $0.775
/// ```
///
/// Applying the tiers progressively (only the input past 200K at $2.50, and
/// output at the short-prompt $10) would report $0.475 and undercharge.
#[tokio::test]
async fn test_gemini_cli_gemini_2_5_pro_long_prompt_bills_all_tokens_at_long_context_rates() {
    let msg = parse_one_response(
        "gemini-2.5-pro",
        r#"{"input": 250000, "output": 10000, "cached": 0, "thoughts": 0, "tool": 0, "total": 260000}"#,
    );

    assert_cost(msg.stats.cost, 0.775);
}

/// The Gemini API never reports more cached tokens than prompt tokens, but a
/// malformed record that does must not underflow: uncached input clamps to
/// zero and the cache reads are still billed (400 x $0.10 per 1M).
#[tokio::test]
async fn test_gemini_cli_cached_count_above_prompt_clamps_input_to_zero() {
    let msg = parse_one_response(
        "gemini-4-argon",
        r#"{"input": 100, "output": 0, "cached": 400, "thoughts": 0, "tool": 0, "total": 100}"#,
    );

    assert_eq!(msg.stats.input_tokens, 0);
    assert_eq!(msg.stats.cached_tokens, 400);
    assert_cost(msg.stats.cost, 0.000_04);
}

#[tokio::test]
async fn test_gemini_cli_reasoning_tokens() {
    let dir = tempdir().unwrap();
    let project_dir = dir.path().join("tmp").join("project-123").join("chats");
    let json_content = r#"{
        "sessionId": "sess-123",
        "projectHash": "proj-hash",
        "startTime": "2025-11-20T10:00:00Z",
        "lastUpdated": "2025-11-20T10:05:00Z",
        "messages": [
            {
                "type": "user",
                "id": "msg-1",
                "timestamp": "2025-11-20T10:00:00Z",
                "content": "Hello"
            },
            {
                "type": "gemini",
                "id": "msg-2",
                "timestamp": "2025-11-20T10:00:05Z",
                "content": "Hi there",
                "model": "gemini-1.5-pro",
                "tokens": {
                    "input": 10,
                    "output": 20,
                    "thoughts": 123,
                    "cached": 5,
                    "tool": 0,
                    "total": 158
                }
            }
        ]
    }"#;
    let session_path = write_session(&project_dir, json_content);

    let analyzer = GeminiCliAnalyzer::new();

    // Use parse_sources_parallel to parse and deduplicate
    let source = crate::analyzer::DataSource { path: session_path };
    let messages = analyzer.parse_sources_parallel(&[source]);

    assert_eq!(messages.len(), 2);

    let assistant_msg = messages
        .iter()
        .find(|m| m.role == crate::types::MessageRole::Assistant)
        .unwrap();
    assert_eq!(assistant_msg.stats.reasoning_tokens, 123);
    // `input` is `promptTokenCount`, which includes the 5 cached tokens, so
    // only 5 of the 10 prompt tokens are reported as (uncached) input.
    assert_eq!(assistant_msg.stats.input_tokens, 5);
    assert_eq!(assistant_msg.stats.cached_tokens, 5);
    assert_eq!(assistant_msg.stats.output_tokens, 20);
}

/// Regression test for issue #137: Gemini CLI switched its `content` field
/// from a plain string to a multi-modal `PartListUnion`. The parser must now
/// accept arrays of `Part` objects for any message type (user, gemini,
/// system, error, info).
#[tokio::test]
async fn test_gemini_cli_content_array_of_parts() {
    let dir = tempdir().unwrap();
    let project_dir = dir.path().join("tmp").join("project-array").join("chats");
    let json_content = r#"{
        "sessionId": "sess-array",
        "projectHash": "proj-hash",
        "startTime": "2025-11-20T10:00:00Z",
        "lastUpdated": "2025-11-20T10:05:00Z",
        "messages": [
            {
                "type": "user",
                "id": "msg-1",
                "timestamp": "2025-11-20T10:00:00Z",
                "content": [
                    {"text": "Summarise this file"}
                ]
            },
            {
                "type": "gemini",
                "id": "msg-2",
                "timestamp": "2025-11-20T10:00:05Z",
                "content": [
                    {"text": "Sure, here's the summary..."}
                ],
                "model": "gemini-2.5-pro",
                "tokens": {
                    "input": 42,
                    "output": 17,
                    "thoughts": 3,
                    "cached": 0,
                    "tool": 0,
                    "total": 62
                }
            }
        ]
    }"#;
    let session_path = write_session(&project_dir, json_content);

    let analyzer = GeminiCliAnalyzer::new();
    let source = crate::analyzer::DataSource { path: session_path };
    let messages = analyzer.parse_sources_parallel(&[source]);

    // Both messages must parse successfully.
    assert_eq!(messages.len(), 2);

    // The user's first-text is used as a session-name fallback. It must survive
    // the array-of-parts shape.
    let user_msg = messages
        .iter()
        .find(|m| m.role == crate::types::MessageRole::User)
        .unwrap();
    assert_eq!(
        user_msg.session_name.as_deref(),
        Some("Summarise this file")
    );

    // Assistant token counts must still be wired up.
    let assistant_msg = messages
        .iter()
        .find(|m| m.role == crate::types::MessageRole::Assistant)
        .unwrap();
    assert_eq!(assistant_msg.stats.input_tokens, 42);
    assert_eq!(assistant_msg.stats.output_tokens, 17);
}

/// A mixed array with non-text parts (e.g. `inlineData`) must still be
/// accepted — unknown part fields are ignored and the text parts contribute
/// to the session-name fallback.
#[tokio::test]
async fn test_gemini_cli_content_mixed_parts() {
    let dir = tempdir().unwrap();
    let project_dir = dir.path().join("tmp").join("project-mixed").join("chats");
    let json_content = r#"{
        "sessionId": "sess-mixed",
        "projectHash": "proj-hash",
        "startTime": "2025-11-20T10:00:00Z",
        "lastUpdated": "2025-11-20T10:05:00Z",
        "messages": [
            {
                "type": "user",
                "id": "msg-1",
                "timestamp": "2025-11-20T10:00:00Z",
                "content": [
                    {"text": "Look at this image: "},
                    {"inlineData": {"mimeType": "image/png", "data": "iVBORw0..."}},
                    {"text": "what is it?"}
                ]
            }
        ]
    }"#;
    let session_path = write_session(&project_dir, json_content);

    let analyzer = GeminiCliAnalyzer::new();
    let source = crate::analyzer::DataSource { path: session_path };
    let messages = analyzer.parse_sources_parallel(&[source]);

    assert_eq!(messages.len(), 1);
    let user_msg = &messages[0];
    assert_eq!(user_msg.role, crate::types::MessageRole::User);
    assert_eq!(
        user_msg.session_name.as_deref(),
        Some("Look at this image: what is it?"),
    );
}

/// `PartListUnion` also allows a single `Part` object (not wrapped in an
/// array). Accept it too.
#[tokio::test]
async fn test_gemini_cli_content_single_part_object() {
    let dir = tempdir().unwrap();
    let project_dir = dir
        .path()
        .join("tmp")
        .join("project-singlepart")
        .join("chats");
    let json_content = r#"{
        "sessionId": "sess-singlepart",
        "projectHash": "proj-hash",
        "startTime": "2025-11-20T10:00:00Z",
        "lastUpdated": "2025-11-20T10:05:00Z",
        "messages": [
            {
                "type": "user",
                "id": "msg-1",
                "timestamp": "2025-11-20T10:00:00Z",
                "content": {"text": "single part hello"}
            }
        ]
    }"#;
    let session_path = write_session(&project_dir, json_content);

    let analyzer = GeminiCliAnalyzer::new();
    let source = crate::analyzer::DataSource { path: session_path };
    let messages = analyzer.parse_sources_parallel(&[source]);

    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0].session_name.as_deref(),
        Some("single part hello"),
    );
}

/// A long user-message text must be truncated to the first 50 chars even when
/// it arrives as an array of parts.
#[tokio::test]
async fn test_gemini_cli_content_array_session_name_truncated() {
    let dir = tempdir().unwrap();
    let project_dir = dir.path().join("tmp").join("project-trunc").join("chats");
    let json_content = r#"{
        "sessionId": "sess-trunc",
        "projectHash": "proj-hash",
        "startTime": "2025-11-20T10:00:00Z",
        "lastUpdated": "2025-11-20T10:05:00Z",
        "messages": [
            {
                "type": "user",
                "id": "msg-1",
                "timestamp": "2025-11-20T10:00:00Z",
                "content": [
                    {"text": "This prompt is definitely longer than fifty characters by design."}
                ]
            }
        ]
    }"#;
    let session_path = write_session(&project_dir, json_content);

    let analyzer = GeminiCliAnalyzer::new();
    let source = crate::analyzer::DataSource { path: session_path };
    let messages = analyzer.parse_sources_parallel(&[source]);

    assert_eq!(messages.len(), 1);
    let name = messages[0].session_name.as_deref().unwrap();
    // 50 chars plus trailing "..."
    assert!(name.ends_with("..."));
    assert_eq!(
        name,
        "This prompt is definitely longer than fifty charac..."
    );
}

/// An empty/missing/null content field should not crash parsing — the
/// message is still recorded (without a session-name fallback from it).
#[tokio::test]
async fn test_gemini_cli_content_missing_or_null() {
    let dir = tempdir().unwrap();
    let project_dir = dir.path().join("tmp").join("project-missing").join("chats");
    let json_content = r#"{
        "sessionId": "sess-missing",
        "projectHash": "proj-hash",
        "startTime": "2025-11-20T10:00:00Z",
        "lastUpdated": "2025-11-20T10:05:00Z",
        "messages": [
            {
                "type": "user",
                "id": "msg-1",
                "timestamp": "2025-11-20T10:00:00Z"
            },
            {
                "type": "user",
                "id": "msg-2",
                "timestamp": "2025-11-20T10:00:01Z",
                "content": null
            },
            {
                "type": "user",
                "id": "msg-3",
                "timestamp": "2025-11-20T10:00:02Z",
                "content": "finally some text"
            }
        ]
    }"#;
    let session_path = write_session(&project_dir, json_content);

    let analyzer = GeminiCliAnalyzer::new();
    let source = crate::analyzer::DataSource { path: session_path };
    let messages = analyzer.parse_sources_parallel(&[source]);

    assert_eq!(messages.len(), 3);
    // The empty/null messages do not contribute a session name; the last one does.
    let names: Vec<_> = messages
        .iter()
        .filter_map(|m| m.session_name.clone())
        .collect();
    assert!(names.iter().any(|n| n == "finally some text"));
}

/// The exact failure case from issue #137: a session containing a user
/// message whose `content` is an array of `{ "text": "..." }` parts.
/// Before the fix this produced:
///   `Serde("invalid type: sequence, expected a string")`.
#[tokio::test]
async fn test_gemini_cli_issue_137_regression() {
    let dir = tempdir().unwrap();
    let project_dir = dir.path().join("tmp").join("project-137").join("chats");
    // Schema reproduced from the issue report.
    let json_content = r#"{
        "sessionId": "sess-137",
        "projectHash": "proj-hash",
        "startTime": "2025-11-20T10:00:00Z",
        "lastUpdated": "2025-11-20T10:05:00Z",
        "messages": [
            {
                "type": "user",
                "id": "u-1",
                "timestamp": "2025-11-20T10:00:00Z",
                "content": [
                    {"text": "my prompt..."}
                ]
            },
            {
                "type": "gemini",
                "id": "g-1",
                "timestamp": "2025-11-20T10:00:05Z",
                "content": "response...",
                "model": "gemini-3-pro",
                "tokens": {
                    "input": 1,
                    "output": 2,
                    "thoughts": 0,
                    "cached": 0,
                    "tool": 0,
                    "total": 3
                }
            }
        ]
    }"#;
    let session_path = write_session(&project_dir, json_content);

    // The parse must succeed — prior to the fix, parse_source() returned Err.
    let analyzer = GeminiCliAnalyzer::new();
    let source = crate::analyzer::DataSource { path: session_path };
    let parsed = analyzer
        .parse_source(&source)
        .expect("issue #137 regression: parse_source must accept array-of-parts content");
    assert_eq!(parsed.len(), 2);
}

#[tokio::test]
async fn test_gemini_cli_warning_messages_are_ignored() {
    let dir = tempdir().unwrap();
    let project_dir = dir.path().join("tmp").join("project-warning").join("chats");
    let json_content = r#"{
        "sessionId": "sess-warning",
        "projectHash": "proj-hash",
        "startTime": "2026-03-20T08:00:00Z",
        "lastUpdated": "2026-03-20T08:05:00Z",
        "messages": [
            {
                "type": "user",
                "id": "u-1",
                "timestamp": "2026-03-20T08:00:00Z",
                "content": [{"text": "run the tests"}]
            },
            {
                "type": "warning",
                "id": "w-1",
                "timestamp": "2026-03-20T08:00:01Z",
                "content": [{"text": "tool output warning"}]
            },
            {
                "type": "gemini",
                "id": "g-1",
                "timestamp": "2026-03-20T08:00:05Z",
                "content": "done",
                "model": "gemini-3-flash-preview",
                "tokens": {
                    "input": 10,
                    "output": 20,
                    "thoughts": 5,
                    "cached": 0,
                    "tool": 0,
                    "total": 35
                }
            }
        ]
    }"#;
    let session_path = write_session(&project_dir, json_content);

    let analyzer = GeminiCliAnalyzer::new();
    let source = crate::analyzer::DataSource { path: session_path };
    let messages = analyzer
        .parse_source(&source)
        .expect("warning message types should not break parsing");

    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, crate::types::MessageRole::User);
    assert_eq!(messages[1].role, crate::types::MessageRole::Assistant);
}

#[test]
fn test_gemini_cli_glob_patterns_include_jsonl() {
    let analyzer = GeminiCliAnalyzer::new();
    let patterns = analyzer.get_data_glob_patterns().join("\n");

    assert!(patterns.contains("*.json"));
    assert!(patterns.contains("*.jsonl"));
}

#[tokio::test]
async fn test_gemini_cli_jsonl_set_messages_snapshot() {
    let dir = tempdir().unwrap();
    let session_dir = dir
        .path()
        .join("tmp")
        .join("project-jsonl-set")
        .join("chats");
    std::fs::create_dir_all(&session_dir).unwrap();
    let session_path = session_dir.join("session.jsonl");
    let jsonl_content = r#"{"sessionId":"sess-jsonl-set","projectHash":"proj-hash","startTime":"2026-06-03T18:12:29.005Z","lastUpdated":"2026-06-03T18:12:29.005Z","kind":"main"}
{"$set":{"messages":[{"id":"u-1","timestamp":"2026-06-03T18:12:35.384Z","type":"user","content":[{"text":"hello from the snapshot"}]},{"id":"g-1","timestamp":"2026-06-03T18:12:38.058Z","type":"gemini","content":"Hi there","thoughts":[],"tokens":{"input":17256,"output":26,"cached":0,"thoughts":133,"tool":0,"total":17415},"model":"gemini-3-flash-preview"}],"lastUpdated":"2026-06-03T18:12:38.058Z"}}
{"$set":{"lastUpdated":"2026-06-03T18:12:38.058Z"}}
"#;
    let mut file = File::create(&session_path).unwrap();
    file.write_all(jsonl_content.as_bytes()).unwrap();

    let analyzer = GeminiCliAnalyzer::new();
    let source = crate::analyzer::DataSource { path: session_path };
    let messages = analyzer
        .parse_source(&source)
        .expect("jsonl $set.messages snapshots should parse successfully");

    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, crate::types::MessageRole::User);
    assert_eq!(
        messages[0].session_name.as_deref(),
        Some("hello from the snapshot")
    );

    let assistant = messages
        .iter()
        .find(|m| m.role == crate::types::MessageRole::Assistant)
        .unwrap();
    assert_eq!(assistant.stats.input_tokens, 17256);
    assert_eq!(assistant.stats.output_tokens, 26);
    assert_eq!(assistant.stats.reasoning_tokens, 133);
}

#[tokio::test]
async fn test_gemini_cli_jsonl_internal_session_context_is_ignored() {
    let dir = tempdir().unwrap();
    let session_dir = dir
        .path()
        .join("tmp")
        .join("project-jsonl-context")
        .join("chats");
    std::fs::create_dir_all(&session_dir).unwrap();
    let session_path = session_dir.join("session.jsonl");
    let jsonl_content = r#"{"sessionId":"sess-jsonl-context","projectHash":"proj-hash","startTime":"2026-06-03T18:12:29.005Z","lastUpdated":"2026-06-03T18:12:29.005Z","kind":"main"}
{"$set":{"messages":[{"id":"context","timestamp":"2026-06-03T18:12:29.005Z","type":"user","content":[{"text":"<session_context>\nThis is the Gemini CLI.\n</session_context>"}]},{"id":"u-1","timestamp":"2026-06-03T18:12:35.384Z","type":"user","content":[{"text":"actual user prompt"}]},{"id":"g-1","timestamp":"2026-06-03T18:12:38.058Z","type":"gemini","content":"Hi there","thoughts":[],"tokens":{"input":10,"output":3,"cached":0,"thoughts":1,"tool":0,"total":14},"model":"gemini-3-flash-preview"}],"lastUpdated":"2026-06-03T18:12:38.058Z"}}
"#;
    let mut file = File::create(&session_path).unwrap();
    file.write_all(jsonl_content.as_bytes()).unwrap();

    let analyzer = GeminiCliAnalyzer::new();
    let source = crate::analyzer::DataSource { path: session_path };
    let messages = analyzer
        .parse_source(&source)
        .expect("jsonl sessions should parse successfully");

    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, crate::types::MessageRole::User);
    assert_eq!(
        messages[0].session_name.as_deref(),
        Some("actual user prompt")
    );
}

#[tokio::test]
async fn test_gemini_cli_jsonl_latest_message_version_wins() {
    let dir = tempdir().unwrap();
    let session_dir = dir
        .path()
        .join("tmp")
        .join("project-jsonl")
        .join("chats")
        .join("9e43d548-335e-4ad0-b797-4f8bce36e08c");
    std::fs::create_dir_all(&session_dir).unwrap();
    let session_path = session_dir.join("06fhku.jsonl");
    let jsonl_content = r#"{"sessionId":"sess-jsonl","projectHash":"proj-hash","startTime":"2026-04-28T16:10:11.637Z","lastUpdated":"2026-04-28T16:10:11.637Z","kind":"main"}
{"id":"u-1","timestamp":"2026-04-28T16:11:14.988Z","type":"user","content":[{"text":"inspect this cache design"}]}
{"$set":{"lastUpdated":"2026-04-28T16:11:14.989Z"}}
{"id":"g-1","timestamp":"2026-04-28T16:11:38.569Z","type":"gemini","content":"first draft","thoughts":[],"tokens":{"input":20,"output":30,"cached":0,"thoughts":4,"tool":0,"total":54},"model":"gemini-3-flash-preview"}
{"$set":{"lastUpdated":"2026-04-28T16:11:38.569Z"}}
{"id":"g-1","timestamp":"2026-04-28T16:11:38.569Z","type":"gemini","content":"final draft","thoughts":[],"tokens":{"input":20,"output":30,"cached":0,"thoughts":4,"tool":0,"total":54},"model":"gemini-3-flash-preview","toolCalls":[{"id":"call-1","name":"run_shell_command","args":{"command":"rg cache"},"result":[]}]}
"#;
    let mut file = File::create(&session_path).unwrap();
    file.write_all(jsonl_content.as_bytes()).unwrap();

    let analyzer = GeminiCliAnalyzer::new();
    let source = crate::analyzer::DataSource {
        path: session_path.clone(),
    };
    let messages = analyzer
        .parse_source(&source)
        .expect("jsonl sessions should parse successfully");

    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, crate::types::MessageRole::User);
    assert_eq!(
        messages[0].session_name.as_deref(),
        Some("inspect this cache design")
    );

    let assistant = messages
        .iter()
        .find(|m| m.role == crate::types::MessageRole::Assistant)
        .unwrap();
    assert_eq!(assistant.stats.input_tokens, 20);
    assert_eq!(assistant.stats.output_tokens, 30);
    assert_eq!(assistant.stats.reasoning_tokens, 4);
    assert_eq!(assistant.stats.tool_calls, 1);
    assert_eq!(assistant.stats.terminal_commands, 1);
    assert!(analyzer.is_valid_data_path(&session_path));
}

#[test]
fn gemini_tool_calls_are_reported_from_jsonl_sessions() {
    let dir = tempdir().unwrap();
    let session_path = dir.path().join("session.jsonl");
    std::fs::write(
        &session_path,
        concat!(
            r#"{"id":"g-1","timestamp":"2026-04-28T16:11:38.569Z","type":"gemini","content":"draft","thoughts":[],"model":"gemini-3-flash-preview","toolCalls":[{"id":"call-1","name":"run_shell_command","args":{"command":"rg cache"},"result":[]},{"name":"read_file","args":{"path":"a.rs"}}]}"#,
            "\n",
        ),
    )
    .unwrap();

    let calls = crate::analyzers::gemini_cli::tool_calls_from_file(&session_path).unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].name, "run_shell_command");
    assert_eq!(calls[0].call_id.as_deref(), Some("call-1"));
    assert_eq!(calls[1].name, "read_file");
    assert_eq!(
        calls[0].conversation_hash,
        crate::utils::hash_text(&session_path.to_string_lossy())
    );
}

#[test]
fn idless_calls_in_one_message_have_distinct_stable_span_ids() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"id":"g-1","timestamp":"2026-04-28T16:11:38.569Z","type":"gemini","model":"gemini-3-flash-preview","toolCalls":[{"name":"read_file","args":{"path":"a.rs"}},{"name":"read_file","args":{"path":"b.rs"}}]}"#,
            "\n",
        ),
    )
    .unwrap();
    let load_ids = || {
        crate::analyzers::gemini_cli::tool_calls_from_file(&path)
            .unwrap()
            .iter()
            .map(|call| {
                crate::otel::ids::tool_span_id("Gemini CLI", &call.conversation_hash, &call.key())
            })
            .collect::<Vec<_>>()
    };
    let ids = load_ids();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    assert_eq!(ids, load_ids());
}

#[test]
fn test_gemini_cli_reply_without_edits_has_no_line_changes() {
    let message = parse_one_response("gemini-4-argon", r#"{"input": 1, "output": 1}"#);

    assert_eq!(message.stats.lines_added, 0);
    assert_eq!(message.stats.lines_deleted, 0);
}

#[test]
fn test_gemini_cli_counts_read_file_and_write_file() {
    let dir = tempdir().unwrap();
    let project_dir = dir.path().join("tmp").join("project-tools").join("chats");
    let body = r#"{
        "sessionId": "sess-tools",
        "projectHash": "proj-tools",
        "startTime": "2026-10-28T16:59:00Z",
        "lastUpdated": "2026-10-28T17:00:00Z",
        "messages": [
            {"type": "gemini", "id": "g1", "timestamp": "2026-10-28T17:00:00Z", "content": "Done.",
              "model": "gemini-4-argon", "tokens": {"input": 1, "output": 1},
              "toolCalls": [
                {"id": "1", "name": "read_file", "args": {"file_path": "src/a.rs"}},
                {"id": "2", "name": "write_file", "args": {"file_path": "src/b.rs", "content": "fn b() {}\n"}},
                {"id": "3", "name": "replace", "args": {"file_path": "src/a.rs", "old_string": "a", "new_string": "b"}}
              ]}
        ]
    }"#;
    let session_path = write_session(&project_dir, body);

    let messages = GeminiCliAnalyzer::new()
        .parse_sources_parallel(&[crate::analyzer::DataSource { path: session_path }]);
    let stats = &messages[0].stats;

    assert_eq!(stats.files_read, 1);
    assert_eq!(stats.lines_read, 100);
    assert_eq!(stats.bytes_read, 8000);
    assert_eq!(stats.files_added, 1);
    assert_eq!(stats.bytes_added, 800);
    assert_eq!(stats.files_edited, 1);
    // 10 for the write, plus the edit's 5 added and 3 deleted.
    assert_eq!(stats.lines_added, 15);
    assert_eq!(stats.lines_deleted, 3);
}
