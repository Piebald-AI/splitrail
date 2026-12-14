use super::*;
use crate::types::{ConversationMessage, MessageRole, Stats};
use chrono::{TimeZone, Utc};
use std::collections::HashSet;

#[test]
fn test_format_number_comma() {
    let options = NumberFormatOptions {
        use_comma: true,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 2,
    };

    assert_eq!(format_number(1000_u64, &options), "1,000");
    assert_eq!(format_number(1000000_u64, &options), "1,000,000");
    assert_eq!(format_number(123_u64, &options), "123");
}

#[test]
fn test_format_number_human() {
    let options = NumberFormatOptions {
        use_comma: false,
        use_human: true,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 1,
    };

    assert_eq!(format_number(100_u64, &options), "100");
    assert_eq!(format_number(1500_u64, &options), "1.5k");
    assert_eq!(format_number(1_500_000_u64, &options), "1.5m");
    assert_eq!(format_number(1_500_000_000_u64, &options), "1.5b");
    assert_eq!(format_number(1_500_000_000_000_u64, &options), "1.5t");
}

// =============================================================================
// FORMAT_NUMBER_FIT TESTS
// =============================================================================

#[test]
fn test_format_number_fit_preferred_format_fits() {
    // When the preferred format fits within max_width, use it as-is
    let options = NumberFormatOptions {
        use_comma: true,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 1,
    };

    // "1,000" = 5 chars, fits in 12
    assert_eq!(format_number_fit(1000_u64, &options, 12), "1,000");
    // "1,000,000" = 9 chars, fits in 12
    assert_eq!(format_number_fit(1_000_000_u64, &options, 12), "1,000,000");
    // Plain small number
    assert_eq!(format_number_fit(42_u64, &options, 12), "42");
}

#[test]
fn test_format_number_fit_comma_overflow_falls_back_to_human() {
    // Comma-formatted number too wide → falls back to human-readable
    let options = NumberFormatOptions {
        use_comma: true,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 1,
    };

    // "4,294,967,295" = 13 chars, doesn't fit in 12 → fallback to "4.3b" (4 chars)
    assert_eq!(format_number_fit(4_294_967_295_u64, &options, 12), "4.3b");

    // "1,000,000,000" = 13 chars, doesn't fit in 12 → "1.0b" (4 chars)
    assert_eq!(format_number_fit(1_000_000_000_u64, &options, 12), "1.0b");

    // "100,000,000" = 11 chars, fits in 12
    assert_eq!(
        format_number_fit(100_000_000_u64, &options, 12),
        "100,000,000"
    );
}

#[test]
fn test_format_number_fit_narrow_column_forces_compact() {
    // Very narrow column forces most compact representation
    let options = NumberFormatOptions {
        use_comma: true,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 2,
    };

    // In a 6-wide column: "1,000,000" (9 chars) → try human "1.00m" (5 chars) → fits!
    assert_eq!(format_number_fit(1_000_000_u64, &options, 6), "1.00m");

    // In a 4-wide column: "1.00m" (5 chars) → try "1.0m" (4 chars) → fits!
    assert_eq!(format_number_fit(1_000_000_u64, &options, 4), "1.0m");

    // In a 3-wide column: "1.0m" (4 chars) → try "1m" (2 chars) → fits!
    assert_eq!(format_number_fit(1_000_000_u64, &options, 3), "1m");
}

#[test]
fn test_format_number_fit_plain_digits_fallback() {
    // When human format still too wide but plain digits fit
    let options = NumberFormatOptions {
        use_comma: true,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 2,
    };

    // "10,000" = 6 chars; width=5. Human: "10.00k"=6 chars, "10.0k"=5 → fits!
    assert_eq!(format_number_fit(10_000_u64, &options, 5), "10.0k");

    // "1,500" = 5 chars; width=4. Human: "1.50k"=5, "1.5k"=4 → fits!
    assert_eq!(format_number_fit(1_500_u64, &options, 4), "1.5k");
}

#[test]
fn test_format_number_fit_u64_totals() {
    // Large u64 totals that represent aggregated token counts
    let options = NumberFormatOptions {
        use_comma: true,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 1,
    };

    // "48,057,854,897" = 14 chars → "48.1b" = 5 chars, fits in 12
    assert_eq!(format_number_fit(48_057_854_897_u64, &options, 12), "48.1b");

    // "193,069,111" = 11 chars, fits in 12
    assert_eq!(
        format_number_fit(193_069_111_u64, &options, 12),
        "193,069,111"
    );

    // "1,245" = 5 chars, fits in 12
    assert_eq!(format_number_fit(1_245_u64, &options, 12), "1,245");
}

#[test]
fn test_format_number_fit_human_mode_passthrough() {
    // When user already uses human format, it should just work
    let options = NumberFormatOptions {
        use_comma: false,
        use_human: true,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 1,
    };

    assert_eq!(format_number_fit(1_500_000_u64, &options, 12), "1.5m");
    assert_eq!(format_number_fit(1_500_000_000_u64, &options, 12), "1.5b");
}

#[test]
fn test_format_number_fit_plain_mode_overflow() {
    // Plain digits (no commas, no human) overflowing
    let options = NumberFormatOptions {
        use_comma: false,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 1,
    };

    // "106529574" = 9 chars, fits in 12
    assert_eq!(
        format_number_fit(106_529_574_u64, &options, 12),
        "106529574"
    );

    // "106529574" = 9 chars, doesn't fit in 8 → fallback to "106.5m" = 6 chars
    assert_eq!(format_number_fit(106_529_574_u64, &options, 8), "106.5m");
}

#[test]
fn test_format_number_fit_zero() {
    let options = NumberFormatOptions {
        use_comma: true,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 1,
    };
    assert_eq!(format_number_fit(0_u64, &options, 12), "0");
    assert_eq!(format_number_fit(0_u64, &options, 1), "0");
}

#[test]
fn test_format_number_fit_exact_boundary() {
    // Test values that are exactly at the column boundary
    let options = NumberFormatOptions {
        use_comma: false,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 1,
    };

    // "99999999" = 8 chars, fits exactly in 8
    assert_eq!(format_number_fit(99_999_999_u64, &options, 8), "99999999");

    // "100000000" = 9 chars, doesn't fit in 8 → fallback "100.0m" = 6 chars
    assert_eq!(format_number_fit(100_000_000_u64, &options, 8), "100.0m");
}

#[test]
fn test_format_number_plain() {
    let options = NumberFormatOptions {
        use_comma: false,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 2,
    };

    assert_eq!(format_number(1000_u64, &options), "1000");
}

#[test]
fn test_format_date_for_display() {
    assert_eq!(format_date_for_display("unknown"), "Unknown");
    assert_eq!(format_date_for_display("invalid"), "invalid");

    // Test a specific past date
    assert_eq!(format_date_for_display("2023-01-15"), "1/15/2023");

    // Test today's date (dynamic)
    let today = chrono::Local::now().date_naive();
    let today_str = today.format("%Y-%m-%d").to_string();
    let expected = format!("{}/{}/{}*", today.month(), today.day(), today.year());
    assert_eq!(format_date_for_display(&today_str), expected);
}

#[test]
fn test_hash_text() {
    let text = "hello world";
    let hash = hash_text(text);
    assert_eq!(hash.len(), 64); // SHA256 hex string length
    assert_eq!(
        hash,
        "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
    );
}

#[test]
fn upload_cutoff_includes_the_first_unsent_millisecond() {
    let date_base = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
    let date_before = Utc.with_ymd_and_hms(2024, 12, 31, 23, 59, 59).unwrap();
    let date_after = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 1).unwrap();

    let msg_before = ConversationMessage {
        date: date_before,
        application: crate::types::Application::ClaudeCode,
        project_hash: "p".to_string(),
        project_path: None,
        conversation_hash: "c1".to_string(),
        local_hash: None,
        global_hash: "g1".to_string(),
        model: None,
        stats: Stats::default(),
        is_tool_result: false,
        role: MessageRole::User,
        uuid: None,
        session_name: None,
    };

    let msg_after = ConversationMessage {
        date: date_after,
        conversation_hash: "c2".to_string(),
        global_hash: "g2".to_string(),
        ..msg_before.clone()
    };

    let mut state = crate::config::UploadState::default();
    state.last_date_uploaded = date_base.timestamp_millis();
    assert!(!state.needs_upload(&msg_before));
    assert!(state.needs_upload(&msg_after));
    assert!(state.needs_upload(&ConversationMessage {
        date: date_base,
        ..msg_after
    }));
}

#[test]
fn test_aggregate_by_date_basic() {
    let date = Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
    let local_date_str = date
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string();

    let msg = ConversationMessage {
        date,
        application: crate::types::Application::ClaudeCode,
        project_hash: "p".to_string(),
        project_path: None,
        conversation_hash: "c1".to_string(),
        local_hash: None,
        global_hash: "g1".to_string(),
        model: Some("claude-3".to_string()),
        stats: Stats {
            input_tokens: 100,
            cost: 0.01,
            ..Stats::default()
        },
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: None,
        session_name: None,
    };

    let result = aggregate_by_date(&[msg]);

    assert!(result.contains_key(&local_date_str));
    let stats = &result[&local_date_str];
    assert_eq!(stats.ai_messages, 1);
    assert_eq!(stats.conversations, 1);
    assert_eq!(stats.stats.input_tokens, 100);
    assert_eq!(stats.stats.cost(), 0.01);
}

#[test]
fn test_aggregate_by_date_preserves_subcent_costs() {
    let date = Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
    let make_message = |global_hash: &str| ConversationMessage {
        date,
        application: crate::types::Application::ClaudeCode,
        project_hash: "p".to_string(),
        project_path: None,
        conversation_hash: "c1".to_string(),
        local_hash: None,
        global_hash: global_hash.to_string(),
        model: Some("low-cost-model".to_string()),
        stats: Stats {
            cost: 0.004,
            ..Stats::default()
        },
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: None,
        session_name: None,
    };

    let result = aggregate_by_date(&[make_message("g1"), make_message("g2")]);
    let local_date = date
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string();
    let stats = &result[&local_date].stats;

    assert!((stats.cost() - 0.008).abs() < f64::EPSILON);
    assert_eq!(stats.cost_cents, 1);
}

#[test]
fn test_aggregate_by_date_gap_filling() {
    // Create messages 2 days apart
    let date1 = Utc.with_ymd_and_hms(2025, 1, 1, 12, 0, 0).unwrap();
    let date3 = Utc.with_ymd_and_hms(2025, 1, 3, 12, 0, 0).unwrap();

    let msg1 = ConversationMessage {
        date: date1,
        application: crate::types::Application::ClaudeCode,
        project_hash: "p".to_string(),
        project_path: None,
        conversation_hash: "c1".to_string(),
        local_hash: None,
        global_hash: "g1".to_string(),
        model: Some("model".to_string()),
        stats: Stats::default(),
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: None,
        session_name: None,
    };

    let msg3 = ConversationMessage {
        date: date3,
        conversation_hash: "c2".to_string(),
        global_hash: "g2".to_string(),
        ..msg1.clone()
    };

    let result = aggregate_by_date(&[msg1, msg3]);

    let date1_str = date1
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string();
    let date2_str = (date1 + chrono::Duration::days(1))
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string();
    let date3_str = date3
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string();

    assert!(result.contains_key(&date1_str));
    assert!(result.contains_key(&date2_str)); // The gap should be filled
    assert!(result.contains_key(&date3_str));

    assert_eq!(result[&date1_str].ai_messages, 1);
    assert_eq!(result[&date2_str].ai_messages, 0); // Empty stats for gap
    assert_eq!(result[&date3_str].ai_messages, 1);
}

#[test]
fn test_aggregate_by_date_counts_assistant_without_model_as_ai_message() {
    let date = Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
    let local_date_str = date
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string();

    let msg = ConversationMessage {
        date,
        application: crate::types::Application::CopilotCli,
        project_hash: "p".to_string(),
        project_path: None,
        conversation_hash: "c1".to_string(),
        local_hash: None,
        global_hash: "g1".to_string(),
        model: None,
        stats: Stats {
            input_tokens: 42,
            output_tokens: 84,
            ..Stats::default()
        },
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: None,
        session_name: None,
    };

    let result = aggregate_by_date(&[msg]);
    let stats = &result[&local_date_str];

    assert_eq!(stats.user_messages, 0);
    assert_eq!(stats.ai_messages, 1);
    assert_eq!(stats.stats.input_tokens, 42);
    assert_eq!(stats.stats.output_tokens, 84);
    assert!(stats.models.is_empty());
}

#[test]
fn test_filter_zero_cost_messages_empty_input() {
    let messages: Vec<ConversationMessage> = vec![];
    let result = filter_zero_cost_messages(messages);
    assert!(result.is_empty());
}

#[test]
fn test_filter_zero_cost_messages_all_zero_cost() {
    let date = Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

    let msg1 = ConversationMessage {
        date,
        application: crate::types::Application::ClaudeCode,
        project_hash: "p".to_string(),
        project_path: None,
        conversation_hash: "c1".to_string(),
        local_hash: None,
        global_hash: "g1".to_string(),
        model: Some("claude-3".to_string()),
        stats: Stats {
            cost: 0.0,
            ..Stats::default()
        },
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: None,
        session_name: None,
    };

    let msg2 = ConversationMessage {
        conversation_hash: "c2".to_string(),
        global_hash: "g2".to_string(),
        ..msg1.clone()
    };

    let messages = vec![msg1, msg2];
    let result = filter_zero_cost_messages(messages);

    assert_eq!(result.len(), 2);
}

#[test]
fn test_filter_zero_cost_messages_no_zero_cost() {
    let date = Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

    let msg1 = ConversationMessage {
        date,
        application: crate::types::Application::ClaudeCode,
        project_hash: "p".to_string(),
        project_path: None,
        conversation_hash: "c1".to_string(),
        local_hash: None,
        global_hash: "g1".to_string(),
        model: Some("claude-3".to_string()),
        stats: Stats {
            cost: 0.01,
            ..Stats::default()
        },
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: None,
        session_name: None,
    };

    let msg2 = ConversationMessage {
        conversation_hash: "c2".to_string(),
        global_hash: "g2".to_string(),
        stats: Stats {
            cost: 0.05,
            ..Stats::default()
        },
        ..msg1.clone()
    };

    let messages = vec![msg1, msg2];
    let result = filter_zero_cost_messages(messages);

    assert!(result.is_empty());
}

#[test]
fn test_filter_zero_cost_messages_mixed() {
    let date = Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

    let msg_zero = ConversationMessage {
        date,
        application: crate::types::Application::ClaudeCode,
        project_hash: "p".to_string(),
        project_path: None,
        conversation_hash: "c_zero".to_string(),
        local_hash: None,
        global_hash: "g_zero".to_string(),
        model: Some("claude-3".to_string()),
        stats: Stats {
            cost: 0.0,
            input_tokens: 100,
            ..Stats::default()
        },
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: None,
        session_name: None,
    };

    let msg_nonzero = ConversationMessage {
        conversation_hash: "c_nonzero".to_string(),
        global_hash: "g_nonzero".to_string(),
        stats: Stats {
            cost: 0.01,
            input_tokens: 200,
            ..Stats::default()
        },
        ..msg_zero.clone()
    };

    let msg_zero2 = ConversationMessage {
        conversation_hash: "c_zero2".to_string(),
        global_hash: "g_zero2".to_string(),
        stats: Stats {
            cost: 0.0,
            input_tokens: 150,
            ..Stats::default()
        },
        ..msg_zero.clone()
    };

    let messages = vec![msg_zero, msg_nonzero, msg_zero2];
    let result = filter_zero_cost_messages(messages);

    assert_eq!(result.len(), 2);
    assert!(result.iter().all(|m| m.stats.cost == 0.0));
    assert!(result.iter().any(|m| m.conversation_hash == "c_zero"));
    assert!(result.iter().any(|m| m.conversation_hash == "c_zero2"));
}

#[test]
fn test_filter_zero_cost_messages_near_zero() {
    let date = Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

    // Test with very small positive cost (should NOT be filtered as zero)
    let msg_small = ConversationMessage {
        date,
        application: crate::types::Application::ClaudeCode,
        project_hash: "p".to_string(),
        project_path: None,
        conversation_hash: "c_small".to_string(),
        local_hash: None,
        global_hash: "g_small".to_string(),
        model: Some("claude-3".to_string()),
        stats: Stats {
            cost: 1e-9, // Very small but above epsilon (1e-10)
            ..Stats::default()
        },
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: None,
        session_name: None,
    };

    // Test with cost just under epsilon (should be treated as zero)
    let msg_epsilon = ConversationMessage {
        conversation_hash: "c_epsilon".to_string(),
        global_hash: "g_epsilon".to_string(),
        stats: Stats {
            cost: 1e-11, // Below epsilon
            ..Stats::default()
        },
        ..msg_small.clone()
    };

    // Test with exactly zero
    let msg_zero = ConversationMessage {
        conversation_hash: "c_zero".to_string(),
        global_hash: "g_zero".to_string(),
        stats: Stats {
            cost: 0.0,
            ..Stats::default()
        },
        ..msg_small.clone()
    };

    let messages = vec![msg_small, msg_epsilon, msg_zero];
    let result = filter_zero_cost_messages(messages);

    assert_eq!(result.len(), 2);
    assert!(result.iter().any(|m| m.conversation_hash == "c_epsilon"));
    assert!(result.iter().any(|m| m.conversation_hash == "c_zero"));
    assert!(!result.iter().any(|m| m.conversation_hash == "c_small"));
}

#[test]
fn test_filter_zero_cost_messages_negative_cost() {
    let date = Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

    // Test with small negative cost (edge case, abs should still work)
    let msg_neg_small = ConversationMessage {
        date,
        application: crate::types::Application::ClaudeCode,
        project_hash: "p".to_string(),
        project_path: None,
        conversation_hash: "c_neg_small".to_string(),
        local_hash: None,
        global_hash: "g_neg_small".to_string(),
        model: Some("claude-3".to_string()),
        stats: Stats {
            cost: -1e-11, // Negative but within epsilon
            ..Stats::default()
        },
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: None,
        session_name: None,
    };

    // Test with larger negative cost (should NOT be filtered as zero)
    let msg_neg_large = ConversationMessage {
        conversation_hash: "c_neg_large".to_string(),
        global_hash: "g_neg_large".to_string(),
        stats: Stats {
            cost: -0.01,
            ..Stats::default()
        },
        ..msg_neg_small.clone()
    };

    let messages = vec![msg_neg_small, msg_neg_large];
    let result = filter_zero_cost_messages(messages);

    assert_eq!(result.len(), 1);
    assert!(result.iter().any(|m| m.conversation_hash == "c_neg_small"));
}

// =============================================================================
// PARALLEL DEDUPLICATION TESTS
// =============================================================================

#[test]
fn test_deduplicate_by_global_hash() {
    let date = Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

    let msg1 = ConversationMessage {
        date,
        application: crate::types::Application::ClaudeCode,
        project_hash: "p".to_string(),
        project_path: None,
        conversation_hash: "c1".to_string(),
        local_hash: None,
        global_hash: "same_hash".to_string(), // Same hash
        model: Some("model".to_string()),
        stats: Stats::default(),
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: None,
        session_name: None,
    };

    let msg2 = ConversationMessage {
        conversation_hash: "c2".to_string(),
        global_hash: "same_hash".to_string(), // Same hash - should be deduplicated
        ..msg1.clone()
    };

    let msg3 = ConversationMessage {
        conversation_hash: "c3".to_string(),
        global_hash: "different_hash".to_string(), // Different hash
        ..msg1.clone()
    };

    let messages = vec![msg1, msg2, msg3];
    let result = deduplicate_by_global_hash(messages);

    // Should have 2 unique entries (same_hash and different_hash)
    assert_eq!(result.len(), 2);

    let hashes: HashSet<_> = result.iter().map(|m| m.global_hash.as_str()).collect();
    assert!(hashes.contains("same_hash"));
    assert!(hashes.contains("different_hash"));
}

#[test]
fn test_deduplicate_by_local_hash() {
    let date = Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

    let msg1 = ConversationMessage {
        date,
        application: crate::types::Application::ClaudeCode,
        project_hash: "p".to_string(),
        project_path: None,
        conversation_hash: "c1".to_string(),
        local_hash: Some("local_same".to_string()), // Same local hash
        global_hash: "g1".to_string(),
        model: Some("model".to_string()),
        stats: Stats::default(),
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: None,
        session_name: None,
    };

    let msg2 = ConversationMessage {
        local_hash: Some("local_same".to_string()), // Same local hash - deduplicated
        global_hash: "g2".to_string(),
        ..msg1.clone()
    };

    let msg3 = ConversationMessage {
        local_hash: Some("local_different".to_string()), // Different local hash
        global_hash: "g3".to_string(),
        ..msg1.clone()
    };

    let messages = vec![msg1, msg2, msg3];
    let result = deduplicate_by_local_hash(messages);

    // Should have 2 unique entries
    assert_eq!(result.len(), 2);
}

#[test]
fn test_deduplicate_keeps_messages_without_local_hash() {
    let date = Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

    let msg_with_hash = ConversationMessage {
        date,
        application: crate::types::Application::ClaudeCode,
        project_hash: "p".to_string(),
        project_path: None,
        conversation_hash: "c1".to_string(),
        local_hash: Some("local_hash".to_string()),
        global_hash: "g1".to_string(),
        model: Some("model".to_string()),
        stats: Stats::default(),
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: None,
        session_name: None,
    };

    let msg_no_hash1 = ConversationMessage {
        local_hash: None, // No local hash - always keep
        global_hash: "g2".to_string(),
        ..msg_with_hash.clone()
    };

    let msg_no_hash2 = ConversationMessage {
        local_hash: None, // No local hash - always keep
        global_hash: "g3".to_string(),
        ..msg_with_hash.clone()
    };

    let messages = vec![msg_with_hash, msg_no_hash1, msg_no_hash2];
    let result = deduplicate_by_local_hash(messages);

    // All 3 should be kept (1 with hash, 2 without hash)
    assert_eq!(result.len(), 3);
}

// =============================================================================
// FAST_HASH TESTS
// =============================================================================

#[test]
fn test_fast_hash_deterministic() {
    let text = "hello world test string";
    let hash1 = fast_hash(text);
    let hash2 = fast_hash(text);

    assert_eq!(hash1, hash2);
    // Should be 16 hex chars (64-bit hash)
    assert_eq!(hash1.len(), 16);
}

#[test]
fn test_fast_hash_different_inputs() {
    let hash1 = fast_hash("input1");
    let hash2 = fast_hash("input2");
    let hash3 = fast_hash("completely different text");

    assert_ne!(hash1, hash2);
    assert_ne!(hash1, hash3);
    assert_ne!(hash2, hash3);
}
