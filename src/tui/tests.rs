/// Tests for TUI components: table state management, upload progress, date matching, and stats accumulation.
use crate::tui::logic::{
    accumulate_tui_stats, aggregate_daily_stats_by_month, aggregate_daily_stats_by_week,
    aggregate_daily_stats_by_year, aggregate_sessions_from_messages, date_matches_buffer,
    filtered_aggregate_keys,
};
use crate::tui::{
    AggregateViewMode, ModelUsageShareMetric, PeriodFilter, build_display_stats,
    collect_project_summaries, cost_heat, create_upload_progress_callback,
    draw_aggregate_stats_table, filter_analyzer_view_by_model, filter_analyzer_view_by_project,
    filtered_session_count, format_model_usage_shares, format_month_for_display,
    format_week_for_display, format_year_for_display, parse_accent, sessions_for_period,
    show_upload_error, show_upload_success, update_period_filters, update_table_states,
    update_window_offsets, wrap_model_usage_text,
};
use crate::types::{
    AgenticCodingToolStats, AnalyzerStatsView, Application, CompactDate, ConversationMessage,
    DailyStats, MessageRole, ModelCounts, ModelStats, MultiAnalyzerStats, SessionAggregate,
    SessionPeriodAggregate, Stats, TuiStats, intern_model,
};
use chrono::{TimeZone, Utc};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::widgets::TableState;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

#[test]
fn session_detail_includes_sessions_active_after_their_start_date() {
    let make_message = |day, input_tokens| ConversationMessage {
        application: Application::CodexCli,
        date: Utc.with_ymd_and_hms(2026, 7, day, 12, 0, 0).unwrap(),
        project_hash: String::new(),
        project_path: None,
        conversation_hash: "continued-session".into(),
        local_hash: None,
        global_hash: format!("message-{day}"),
        model: Some("gpt-5.6-sol".into()),
        stats: Stats {
            input_tokens,
            ..Stats::default()
        },
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: None,
        session_name: Some("Continued session".into()),
    };
    let sessions = aggregate_sessions_from_messages(
        &[make_message(30, 10), make_message(31, 20)],
        Arc::from("Codex CLI"),
    );
    let view = AnalyzerStatsView {
        daily_stats: BTreeMap::new(),
        session_aggregates: sessions,
        num_conversations: 1,
        analyzer_name: Arc::from("Codex CLI"),
    };

    assert_eq!(
        filtered_session_count(
            &view,
            Some(PeriodFilter::Day(CompactDate::from_parts(2026, 7, 31)))
        ),
        1
    );
    let filtered = sessions_for_period(
        &view.session_aggregates,
        Some(PeriodFilter::Day(CompactDate::from_parts(2026, 7, 31))),
    );
    assert_eq!(filtered[0].stats.input_tokens, 20);
}

#[test]
fn aggregate_sessions_splits_conversation_when_project_changes() {
    let make_message = |project_hash: &str, project_path: &str, input_tokens| ConversationMessage {
        application: Application::CodexCli,
        date: Utc.with_ymd_and_hms(2026, 8, 26, 12, 0, 0).unwrap(),
        project_hash: project_hash.to_string(),
        project_path: Some(project_path.to_string()),
        conversation_hash: "shared-conversation".into(),
        local_hash: None,
        global_hash: format!("{project_hash}-message"),
        model: Some("gpt-5.6-sol".into()),
        stats: Stats {
            input_tokens,
            ..Default::default()
        },
        is_tool_result: false,
        role: MessageRole::Assistant,
        uuid: None,
        session_name: None,
    };
    let messages = [
        make_message("project-a", "/work/a", 10),
        make_message("project-b", "/work/b", 20),
    ];

    let sessions = aggregate_sessions_from_messages(&messages, Arc::from("Codex CLI"));

    assert_eq!(sessions.len(), 2);
    assert!(
        sessions
            .iter()
            .all(|session| session.session_id == "shared-conversation")
    );
    assert!(sessions.iter().any(|session| {
        session.project_id.as_deref() == Some("project-a") && session.stats.input_tokens == 10
    }));
    assert!(sessions.iter().any(|session| {
        session.project_id.as_deref() == Some("project-b") && session.stats.input_tokens == 20
    }));
}

// ============================================================================
// CONFIG-DRIVEN APPEARANCE TESTS
// ============================================================================

#[test]
fn aggregate_view_from_config() {
    assert!(matches!(
        AggregateViewMode::from_config("hour"),
        AggregateViewMode::Hourly
    ));
    assert!(matches!(
        AggregateViewMode::from_config("daily"),
        AggregateViewMode::Daily
    ));
    assert!(matches!(
        AggregateViewMode::from_config("WEEK"),
        AggregateViewMode::Weekly
    ));
    assert!(matches!(
        AggregateViewMode::from_config(" Monthly "),
        AggregateViewMode::Monthly
    ));
    assert!(matches!(
        AggregateViewMode::from_config("year"),
        AggregateViewMode::Yearly
    ));
    assert!(matches!(
        AggregateViewMode::from_config("nonsense"),
        AggregateViewMode::Daily
    ));
}

#[test]
fn accent_color_parsing() {
    assert_eq!(parse_accent("green"), Color::Green);
    assert_eq!(parse_accent("MAGENTA"), Color::Magenta);
    assert_eq!(parse_accent("purple"), Color::Magenta);
    assert_eq!(parse_accent("blue"), Color::Blue);
    assert_eq!(parse_accent("not-a-color"), Color::Cyan); // default
}

#[test]
fn cost_heatmap_scales_with_magnitude() {
    // max == 0 -> green floor
    assert_eq!(cost_heat(50, 0), Color::Green);
    // higher cost -> more red, less green
    if let (Color::Rgb(lr, lg, _), Color::Rgb(hr, hg, _)) =
        (cost_heat(10, 100), cost_heat(100, 100))
    {
        assert!(hr > lr, "redder at higher cost");
        assert!(hg < lg, "less green at higher cost");
    } else {
        panic!("expected Rgb colors");
    }
}

// ============================================================================
// TABLE STATE MANAGEMENT TESTS (tui.rs helpers)
// ============================================================================

fn make_tool_stats(name: &str, has_data: bool) -> AgenticCodingToolStats {
    let mut daily_stats = BTreeMap::new();
    if has_data {
        daily_stats.insert(
            "2025-01-01".to_string(),
            crate::types::DailyStats {
                date: CompactDate::from_str("2025-01-01").unwrap(),
                user_messages: 0,
                ai_messages: 1,
                conversations: 1,
                models: BTreeMap::new(),
                stats: TuiStats {
                    input_tokens: 10,
                    ..TuiStats::default()
                },
                model_stats: BTreeMap::new(),
                apps: BTreeMap::new(),
            },
        );
    }

    AgenticCodingToolStats {
        daily_stats,
        num_conversations: if has_data { 1 } else { 0 },
        messages: vec![],
        analyzer_name: name.to_string(),
    }
}

fn make_daily_stats(
    date: &str,
    input_tokens: u64,
    cost_cents: u32,
    conversations: u32,
) -> DailyStats {
    DailyStats {
        date: CompactDate::from_str(date).unwrap(),
        user_messages: 0,
        ai_messages: conversations,
        conversations,
        models: BTreeMap::from([("model-a".to_string(), conversations)]),
        stats: TuiStats {
            input_tokens,
            cost_cents,
            tool_calls: conversations,
            ..TuiStats::default()
        },
        model_stats: BTreeMap::new(),
        apps: BTreeMap::new(),
    }
}

#[test]
fn test_update_table_states_filters_and_preserves_selection() {
    let stats_with_data = make_tool_stats("with-data", true);
    let stats_without_data = make_tool_stats("without-data", false);

    let multi = MultiAnalyzerStats {
        analyzer_stats: vec![stats_with_data, stats_without_data],
    };
    let multi_view = multi.into_view();

    let mut table_states: Vec<TableState> = Vec::new();
    let mut selected_tab = 0usize;

    update_table_states(&mut table_states, &multi_view, &mut selected_tab);

    // Data tabs include the synthetic All Tools tab plus each analyzer with data.
    assert_eq!(table_states.len(), 2);
    assert_eq!(selected_tab, 0);
    assert_eq!(table_states[0].selected(), Some(0));

    // If selected_tab is out of range, it should be clamped.
    let mut table_states = vec![TableState::default(); 2];
    let mut selected_tab = 10usize;
    let multi2 = MultiAnalyzerStats {
        analyzer_stats: vec![
            make_tool_stats("with-data", true),
            make_tool_stats("without-data", false),
        ],
    };
    let multi_view2 = multi2.into_view();
    update_table_states(&mut table_states, &multi_view2, &mut selected_tab);
    assert_eq!(selected_tab, 1);
}

#[test]
fn test_update_window_offsets_and_period_filters_resize() {
    let mut offsets = vec![5usize];
    let day = CompactDate::from_str("2025-01-01").unwrap();
    let mut filters: Vec<Option<PeriodFilter>> = vec![Some(PeriodFilter::Day(day))];

    let count_two = 2usize;
    update_window_offsets(&mut offsets, &count_two);
    update_period_filters(&mut filters, &count_two);

    assert_eq!(offsets, vec![5, 0]);
    assert_eq!(filters, vec![Some(PeriodFilter::Day(day)), None]);

    let count_one = 1usize;
    update_window_offsets(&mut offsets, &count_one);
    update_period_filters(&mut filters, &count_one);

    assert_eq!(offsets, vec![5]);
    assert_eq!(filters, vec![Some(PeriodFilter::Day(day))]);
}

#[test]
fn aggregate_table_shows_total_tokens_for_each_period_and_footer() {
    let date = "2025-01-01";
    let view = AnalyzerStatsView {
        daily_stats: BTreeMap::from([(
            date.to_string(),
            DailyStats {
                date: CompactDate::from_str(date).unwrap(),
                stats: TuiStats {
                    cached_tokens: 100,
                    input_tokens: 200,
                    output_tokens: 30,
                    reasoning_tokens: 10,
                    ..TuiStats::default()
                },
                ..DailyStats::default()
            },
        )]),
        session_aggregates: Vec::new(),
        num_conversations: 0,
        analyzer_name: Arc::from("Test"),
    };
    let format_options = crate::utils::NumberFormatOptions {
        use_comma: false,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 2,
    };
    let width = 160;
    let mut terminal = Terminal::new(TestBackend::new(width, 8)).unwrap();
    let mut table_state = TableState::default();

    terminal
        .draw(|frame| {
            draw_aggregate_stats_table(
                frame,
                Rect::new(0, 0, width, 8),
                &view,
                &format_options,
                &mut table_state,
                AggregateViewMode::Daily,
                "",
                false,
                false,
                Color::Cyan,
                &HashSet::new(),
                false,
                ModelUsageShareMetric::Tokens,
            );
        })
        .unwrap();

    let rows: Vec<String> = terminal
        .backend()
        .buffer()
        .content
        .chunks(width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect())
        .collect();
    let header = rows.iter().find(|row| row.contains("Total Tks")).unwrap();
    let total_column = header.find("Total Tks").unwrap();
    let period = rows.iter().find(|row| row.contains("1/1/2025")).unwrap();
    let footer = rows.iter().find(|row| row.contains("Total (1d)")).unwrap();
    let period_total = period
        .chars()
        .skip(total_column)
        .take(9)
        .collect::<String>();
    let footer_total = footer
        .chars()
        .skip(total_column)
        .take(9)
        .collect::<String>();
    assert_eq!(period_total.trim(), "330");
    assert_eq!(footer_total.trim(), "330");
}

#[test]
fn aggregate_table_preserves_leading_digit_in_large_tool_total() {
    let mut daily_stats = BTreeMap::new();
    for day in 1..=20 {
        let date = format!("2025-01-{day:02}");
        let mut stats = make_daily_stats(&date, 1, 0, 1);
        stats.stats.tool_calls = if day == 20 { 14_920 } else { 10_000 };
        daily_stats.insert(date, stats);
    }

    let stats = AnalyzerStatsView {
        daily_stats,
        session_aggregates: Vec::new(),
        num_conversations: 20,
        analyzer_name: Arc::from("Test"),
    };
    let format_options = crate::utils::NumberFormatOptions {
        use_comma: false,
        use_human: true,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 2,
    };
    let backend = TestBackend::new(160, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut table_state = TableState::default();

    terminal
        .draw(|frame| {
            draw_aggregate_stats_table(
                frame,
                Rect::new(0, 0, 160, 24),
                &stats,
                &format_options,
                &mut table_state,
                AggregateViewMode::Daily,
                "",
                false,
                false,
                Color::Cyan,
                &HashSet::new(),
                false,
                ModelUsageShareMetric::Tokens,
            );
        })
        .unwrap();

    let rendered = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(
        rendered.contains("204.92k"),
        "rendered table clipped the tool total: {rendered}"
    );
    assert!(
        rendered.contains("───────"),
        "rendered table did not align count separators to their columns: {rendered}"
    );
}

#[test]
fn aggregate_table_highlights_best_value_when_sort_is_reversed() {
    let daily_stats = BTreeMap::from([
        (
            "2025-01-01".to_string(),
            make_daily_stats("2025-01-01", 111, 0, 1),
        ),
        (
            "2025-01-02".to_string(),
            make_daily_stats("2025-01-02", 999, 0, 2),
        ),
    ]);
    let stats = AnalyzerStatsView {
        daily_stats,
        session_aggregates: Vec::new(),
        num_conversations: 3,
        analyzer_name: Arc::from("Test"),
    };
    let format_options = crate::utils::NumberFormatOptions {
        use_comma: false,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 2,
    };
    let width = 150;
    let backend = TestBackend::new(width, 8);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut table_state = TableState::default();
    table_state.select(Some(1));

    terminal
        .draw(|frame| {
            draw_aggregate_stats_table(
                frame,
                Rect::new(0, 0, width, 8),
                &stats,
                &format_options,
                &mut table_state,
                AggregateViewMode::Daily,
                "",
                false,
                true,
                Color::Cyan,
                &HashSet::new(),
                false,
                ModelUsageShareMetric::Tokens,
            );
        })
        .unwrap();

    let buffer = terminal.backend().buffer();
    let best_cell = buffer
        .content
        .chunks(width as usize)
        .find_map(|row| {
            let rendered = row.iter().map(|cell| cell.symbol()).collect::<String>();
            rendered.find("999").and_then(|column| row.get(column))
        })
        .expect("best input token value should be rendered");

    assert_eq!(best_cell.fg, Color::Red);
}

#[test]
fn test_build_display_stats_prepends_all_tools_view() {
    let multi = MultiAnalyzerStats {
        analyzer_stats: vec![
            make_tool_stats("tool-a", true),
            make_tool_stats("tool-b", true),
        ],
    };
    let multi_view = multi.into_view();
    let filtered_stats: Vec<_> = multi_view.analyzer_stats.clone();

    let display_stats = build_display_stats(&filtered_stats);

    assert_eq!(display_stats.len(), 3);

    let all_tools = display_stats[0].read();
    assert_eq!(&*all_tools.analyzer_name, "All Tools");
    assert_eq!(all_tools.num_conversations, 2);
    assert_eq!(
        all_tools
            .daily_stats
            .get("2025-01-01")
            .unwrap()
            .conversations,
        2
    );
}

#[test]
fn test_all_tools_apps_only_include_tools_used_that_day() {
    let empty_day = |date: &str| DailyStats {
        date: CompactDate::from_str(date).unwrap(),
        ..DailyStats::default()
    };

    let mut tool_a = make_tool_stats("tool-a", true);
    tool_a
        .daily_stats
        .insert("2025-01-02".to_string(), empty_day("2025-01-02"));

    let mut tool_b = make_tool_stats("tool-b", true);
    let mut tool_b_activity = tool_b.daily_stats.remove("2025-01-01").unwrap();
    tool_b_activity.date = CompactDate::from_str("2025-01-02").unwrap();
    tool_b
        .daily_stats
        .insert("2025-01-01".to_string(), empty_day("2025-01-01"));
    tool_b
        .daily_stats
        .insert("2025-01-02".to_string(), tool_b_activity);

    let display_stats = build_display_stats(
        &MultiAnalyzerStats {
            analyzer_stats: vec![tool_a, tool_b],
        }
        .into_view()
        .analyzer_stats,
    );
    let all_tools = display_stats[0].read();

    assert_eq!(
        all_tools.daily_stats["2025-01-01"]
            .apps
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        vec!["tool-a"]
    );
    assert_eq!(
        all_tools.daily_stats["2025-01-02"]
            .apps
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        vec!["tool-b"]
    );
}

// ============================================================================
// UPLOAD PROGRESS & MESSAGES (tui.rs helpers)
// ============================================================================

#[test]
fn test_upload_progress_callback_runs_without_panicking() {
    let format_options = crate::utils::NumberFormatOptions {
        use_comma: false,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 2,
    };

    let progress = create_upload_progress_callback(&format_options);
    // First call should trigger dots update based on the timestamp.
    progress(0, 10);
    // Second call with changed progress should update even if not enough time has passed.
    progress(5, 10);
}

#[test]
fn test_show_upload_success_and_error_do_not_panic() {
    let format_options = crate::utils::NumberFormatOptions {
        use_comma: true,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 2,
    };

    show_upload_success(42, &format_options);
    show_upload_error("something went wrong");
}

// ============================================================================
// DATE MATCHING TESTS
// ============================================================================

#[test]
fn test_date_matches_buffer_exact_match() {
    assert!(date_matches_buffer("2025-11-20", "2025-11-20"));
    assert!(date_matches_buffer("2024-01-01", "2024-01-01"));
}

#[test]
fn test_date_matches_buffer_month_names_abbreviated() {
    // Test all month abbreviations
    assert!(date_matches_buffer("2025-01-20", "jan"));
    assert!(date_matches_buffer("2025-02-20", "feb"));
    assert!(date_matches_buffer("2025-03-20", "mar"));
    assert!(date_matches_buffer("2025-04-20", "apr"));
    assert!(date_matches_buffer("2025-05-20", "may"));
    assert!(date_matches_buffer("2025-06-20", "jun"));
    assert!(date_matches_buffer("2025-07-20", "jul"));
    assert!(date_matches_buffer("2025-08-20", "aug"));
    assert!(date_matches_buffer("2025-09-20", "sep"));
    assert!(date_matches_buffer("2025-10-20", "oct"));
    assert!(date_matches_buffer("2025-11-20", "nov"));
    assert!(date_matches_buffer("2025-12-20", "dec"));
}

#[test]
fn test_date_matches_buffer_month_names_full() {
    assert!(date_matches_buffer("2025-11-20", "November"));
    assert!(date_matches_buffer("2025-11-20", "november"));
    assert!(date_matches_buffer("2025-03-15", "March"));
}

#[test]
fn test_date_matches_buffer_partial_numeric() {
    assert!(date_matches_buffer("2025-11-20", "11-20"));
    assert!(date_matches_buffer("2025-11-20", "2025-11"));
    assert!(date_matches_buffer("2025-03-05", "3-5"));
    assert!(date_matches_buffer("2025-12-01", "12-1"));
}

#[test]
fn test_date_matches_buffer_slash_format() {
    assert!(date_matches_buffer("2025-11-20", "11/20"));
    assert!(date_matches_buffer("2025-03-05", "3/5"));
    assert!(date_matches_buffer("2025-12-25", "12/25"));
}

#[test]
fn test_date_matches_buffer_single_month_number() {
    assert!(date_matches_buffer("2025-11-20", "11"));
    assert!(date_matches_buffer("2025-03-15", "3"));
    assert!(date_matches_buffer("2025-01-01", "1"));
}

#[test]
fn test_date_matches_buffer_no_match() {
    assert!(!date_matches_buffer("2025-11-20", "dec"));
    assert!(!date_matches_buffer("2025-11-20", "2024"));
    assert!(!date_matches_buffer("2025-11-20", "12-20"));
    assert!(!date_matches_buffer("2025-11-20", "10-20"));
}

#[test]
fn test_date_matches_buffer_empty_buffer() {
    // Empty buffer should match everything
    assert!(date_matches_buffer("2025-11-20", ""));
    assert!(date_matches_buffer("2024-01-01", ""));
}

#[test]
fn test_date_matches_buffer_month_day_year_format() {
    // M/D/YYYY format
    assert!(date_matches_buffer("2025-11-20", "11/20/2025"));
    assert!(date_matches_buffer("2025-03-05", "3/5/2025"));
}

// ============================================================================
// STATS ACCUMULATION TESTS
// ============================================================================

#[test]
fn test_accumulate_tui_stats_basic() {
    let mut dst = TuiStats::default();
    let src = Stats {
        input_tokens: 100,
        output_tokens: 50,
        cost: 0.01,
        ..Stats::default()
    };

    accumulate_tui_stats(&mut dst, &src);
    assert_eq!(dst.input_tokens, 100);
    assert_eq!(dst.output_tokens, 50);
    assert_eq!(dst.cost(), 0.01);
}

#[test]
fn test_accumulate_tui_stats_multiple_times() {
    let mut dst = TuiStats::default();
    let src = Stats {
        input_tokens: 100,
        output_tokens: 50,
        cost: 0.01,
        ..Stats::default()
    };

    accumulate_tui_stats(&mut dst, &src);
    accumulate_tui_stats(&mut dst, &src);
    assert_eq!(dst.input_tokens, 200);
    assert_eq!(dst.output_tokens, 100);
    assert_eq!(dst.cost(), 0.02);
}

#[test]
fn test_accumulate_tui_stats_preserves_subcent_costs() {
    let mut dst = TuiStats::default();
    let src = Stats {
        cost: 0.004,
        ..Stats::default()
    };

    accumulate_tui_stats(&mut dst, &src);
    accumulate_tui_stats(&mut dst, &src);

    assert!((dst.cost() - 0.008).abs() < f64::EPSILON);
    assert_eq!(dst.cost_cents, 1);
}

#[test]
fn test_tui_stats_keeps_cost_json_contract() {
    let mut stats = TuiStats::default();
    stats.add_cost(0.008);

    let json = simd_json::to_string(&stats).expect("TUI stats should serialize");

    assert!(json.contains(r#""costCents":1"#));
    assert!(!json.contains("costMicros"));
    assert_eq!(std::mem::size_of::<TuiStats>(), 48);
}

#[test]
fn test_accumulate_tui_stats_comprehensive() {
    let mut dst = TuiStats::default();
    let src = Stats {
        input_tokens: 100,
        output_tokens: 50,
        reasoning_tokens: 25,
        cached_tokens: 15,
        cost: 0.01,
        tool_calls: 3,
        // File operation fields exist in Stats but are not accumulated into TuiStats
        ..Stats::default()
    };

    accumulate_tui_stats(&mut dst, &src);
    assert_eq!(dst.input_tokens, 100);
    assert_eq!(dst.output_tokens, 50);
    assert_eq!(dst.reasoning_tokens, 25);
    assert_eq!(dst.cached_tokens, 15);
    assert_eq!(dst.cost(), 0.01);
    assert_eq!(dst.tool_calls, 3);
}

#[test]
fn test_accumulate_tui_stats_zero_values() {
    let mut dst = TuiStats::default();
    let src = Stats::default();

    accumulate_tui_stats(&mut dst, &src);
    assert_eq!(dst.input_tokens, 0);
    assert_eq!(dst.output_tokens, 0);
    assert_eq!(dst.cost(), 0.0);
}

// ============================================================================
// EDGE CASE TESTS
// ============================================================================

#[test]
fn test_date_matches_month_partial_prefix() {
    assert!(date_matches_buffer("2025-05-20", "may")); // May (3 char minimum)
    assert!(date_matches_buffer("2025-05-20", "MAY"));
}

#[test]
fn test_accumulate_tui_stats_preserves_dst_initial_values() {
    let mut dst = TuiStats {
        input_tokens: 50,
        output_tokens: 25,
        cost_cents: 1, // 0.01 dollars
        ..TuiStats::default()
    };
    let src = Stats {
        input_tokens: 50,
        output_tokens: 25,
        cost: 0.01,
        ..Stats::default()
    };

    accumulate_tui_stats(&mut dst, &src);
    assert_eq!(dst.input_tokens, 100);
    assert_eq!(dst.output_tokens, 50);
    assert_eq!(dst.cost(), 0.02);
}

#[test]
fn test_large_tui_stats_accumulation() {
    let mut dst = TuiStats::default();
    for _ in 0..1000 {
        let src = Stats {
            input_tokens: 100,
            output_tokens: 50,
            cost: 0.01,
            ..Stats::default()
        };
        accumulate_tui_stats(&mut dst, &src);
    }

    assert_eq!(dst.input_tokens, 100_000);
    assert_eq!(dst.output_tokens, 50_000);
    assert!((dst.cost() - 10.0).abs() < 0.01);
}

#[test]
fn test_tui_stats_accumulation_exceeds_u32_max() {
    let mut dst = TuiStats::default();
    let src = Stats {
        input_tokens: u32::MAX as u64,
        output_tokens: 1,
        reasoning_tokens: 2,
        cached_tokens: 3,
        ..Stats::default()
    };

    accumulate_tui_stats(&mut dst, &src);
    accumulate_tui_stats(
        &mut dst,
        &Stats {
            input_tokens: 1,
            output_tokens: u32::MAX as u64,
            reasoning_tokens: u32::MAX as u64,
            cached_tokens: u32::MAX as u64,
            ..Stats::default()
        },
    );

    assert_eq!(dst.input_tokens, u32::MAX as u64 + 1);
    assert_eq!(dst.output_tokens, u32::MAX as u64 + 1);
    assert_eq!(dst.reasoning_tokens, u32::MAX as u64 + 2);
    assert_eq!(dst.cached_tokens, u32::MAX as u64 + 3);
}

// ============================================================================
// COMPREHENSIVE DATA INTEGRITY TESTS
// ============================================================================

#[test]
fn test_accumulated_tui_stats_correctness() {
    let mut dst = TuiStats::default();
    let src = Stats {
        input_tokens: 150,
        output_tokens: 75,
        reasoning_tokens: 50,
        cost: 0.025,
        tool_calls: 5,
        // File operation fields not tracked in TuiStats
        ..Stats::default()
    };

    accumulate_tui_stats(&mut dst, &src);
    accumulate_tui_stats(&mut dst, &src);

    // Verify accumulated TUI stats (only the 6 display fields)
    assert_eq!(dst.input_tokens, 300);
    assert_eq!(dst.output_tokens, 150);
    assert_eq!(dst.reasoning_tokens, 100);
    assert_eq!(dst.tool_calls, 10);
    assert!((dst.cost() - 0.05).abs() < 0.01);
}

// ============================================================================
// STATE & NAVIGATION TESTS
// ============================================================================

#[test]
fn test_date_filter_with_january() {
    assert!(date_matches_buffer("2025-01-15", "1"));
    assert!(date_matches_buffer("2025-01-15", "jan"));
    assert!(date_matches_buffer("2025-01-15", "JAN"));
}

#[test]
fn test_filtered_aggregate_keys_skips_empty_periods_when_enabled() {
    let stats = BTreeMap::from([
        (
            "2025-01-01".to_string(),
            make_daily_stats("2025-01-01", 10, 0, 1),
        ),
        (
            "2025-01-02".to_string(),
            make_daily_stats("2025-01-02", 0, 0, 0),
        ),
    ]);

    let keys = filtered_aggregate_keys(&stats, true, false);

    assert_eq!(keys, vec!["2025-01-01".to_string()]);
}

#[test]
fn test_filtered_aggregate_keys_reverses_after_filtering() {
    let stats = BTreeMap::from([
        (
            "2025-01-01".to_string(),
            make_daily_stats("2025-01-01", 10, 0, 1),
        ),
        (
            "2025-01-02".to_string(),
            make_daily_stats("2025-01-02", 0, 0, 0),
        ),
        (
            "2025-01-03".to_string(),
            make_daily_stats("2025-01-03", 20, 0, 2),
        ),
    ]);

    let keys = filtered_aggregate_keys(&stats, true, true);

    assert_eq!(
        keys,
        vec!["2025-01-03".to_string(), "2025-01-01".to_string()]
    );
}

#[test]
fn test_date_filter_exact_day_and_month() {
    assert!(date_matches_buffer("2025-12-25", "12-25"));
    assert!(date_matches_buffer("2025-03-17", "3-17"));
    assert!(date_matches_buffer("2025-12-31", "12/31"));
}

#[test]
fn test_date_filter_year_month() {
    assert!(date_matches_buffer("2025-06-15", "2025-06"));
    assert!(date_matches_buffer("2024-12-01", "2024-12"));
}

#[test]
fn test_date_filter_monthly_keys() {
    assert!(date_matches_buffer("2025-06", "2025-06"));
    assert!(date_matches_buffer("2025-06", "6"));
    assert!(date_matches_buffer("2025-06", "jun"));
    assert!(date_matches_buffer("2025-06", "6/2025"));
    assert!(date_matches_buffer("2025-06", "2025"));
    assert!(date_matches_buffer("2025-06", "2025-06-15"));
    assert!(!date_matches_buffer("2025-06", "6-15"));
}

#[test]
fn test_date_filter_weekly_keys() {
    assert!(date_matches_buffer("2025-W20", "2025-W20"));
    assert!(date_matches_buffer("2025-W20", "W20"));
    assert!(date_matches_buffer("2025-W20", "20"));
    assert!(date_matches_buffer("2025-W20", "2025-05-14"));
    assert!(!date_matches_buffer("2025-W20", "2025-W21"));
}

#[test]
fn test_date_filter_yearly_keys() {
    assert!(date_matches_buffer("2025", "2025"));
    assert!(date_matches_buffer("2025", "2025-06"));
    assert!(date_matches_buffer("2025", "2025-06-15"));
    assert!(!date_matches_buffer("2025", "2024"));
}

#[test]
fn test_aggregate_daily_stats_by_month_rolls_up_days() {
    let mut daily_stats = BTreeMap::new();
    daily_stats.insert(
        "2025-01-02".to_string(),
        make_daily_stats("2025-01-02", 100, 125, 1),
    );
    daily_stats.insert(
        "2025-01-20".to_string(),
        make_daily_stats("2025-01-20", 300, 225, 2),
    );
    daily_stats.insert(
        "2025-02-01".to_string(),
        make_daily_stats("2025-02-01", 50, 75, 1),
    );

    let monthly = aggregate_daily_stats_by_month(&daily_stats);

    assert_eq!(monthly.len(), 2);

    let january = monthly.get("2025-01").unwrap();
    assert_eq!(january.date, CompactDate::from_parts(2025, 1, 1));
    assert_eq!(january.stats.input_tokens, 400);
    assert_eq!(january.stats.cost_cents, 350);
    assert_eq!(january.conversations, 3);
    assert_eq!(january.models.get("model-a"), Some(&3));

    let february = monthly.get("2025-02").unwrap();
    assert_eq!(february.stats.input_tokens, 50);
    assert_eq!(february.stats.cost_cents, 75);
    assert_eq!(february.conversations, 1);
}

#[test]
fn test_aggregate_daily_stats_by_week_rolls_up_iso_weeks() {
    let mut daily_stats = BTreeMap::new();
    daily_stats.insert(
        "2024-12-30".to_string(),
        make_daily_stats("2024-12-30", 100, 100, 1),
    );
    daily_stats.insert(
        "2025-01-05".to_string(),
        make_daily_stats("2025-01-05", 200, 200, 2),
    );
    daily_stats.insert(
        "2025-01-06".to_string(),
        make_daily_stats("2025-01-06", 50, 50, 1),
    );

    let weekly = aggregate_daily_stats_by_week(&daily_stats);

    assert_eq!(weekly.len(), 2);

    let first_week = weekly.get("2025-W01").unwrap();
    assert_eq!(first_week.date, CompactDate::from_parts(2024, 12, 30));
    assert_eq!(first_week.stats.input_tokens, 300);
    assert_eq!(first_week.stats.cost_cents, 300);
    assert_eq!(first_week.conversations, 3);

    let second_week = weekly.get("2025-W02").unwrap();
    assert_eq!(second_week.date, CompactDate::from_parts(2025, 1, 6));
    assert_eq!(second_week.stats.input_tokens, 50);
    assert_eq!(second_week.conversations, 1);
}

#[test]
fn test_aggregate_daily_stats_by_year_rolls_up_years() {
    let mut daily_stats = BTreeMap::new();
    daily_stats.insert(
        "2024-12-31".to_string(),
        make_daily_stats("2024-12-31", 25, 25, 1),
    );
    daily_stats.insert(
        "2025-01-01".to_string(),
        make_daily_stats("2025-01-01", 75, 75, 2),
    );
    daily_stats.insert(
        "2025-12-31".to_string(),
        make_daily_stats("2025-12-31", 125, 125, 3),
    );

    let yearly = aggregate_daily_stats_by_year(&daily_stats);

    assert_eq!(yearly.len(), 2);
    assert_eq!(yearly.get("2024").unwrap().stats.input_tokens, 25);

    let year_2025 = yearly.get("2025").unwrap();
    assert_eq!(year_2025.date, CompactDate::from_parts(2025, 1, 1));
    assert_eq!(year_2025.stats.input_tokens, 200);
    assert_eq!(year_2025.stats.cost_cents, 200);
    assert_eq!(year_2025.conversations, 5);
}

#[test]
fn test_format_month_for_display_formats_month_and_year() {
    assert_eq!(format_month_for_display("invalid"), "invalid");
    assert_eq!(format_month_for_display("2025-02"), "2/2025");
}

#[test]
fn test_format_week_and_year_for_display() {
    assert_eq!(format_week_for_display("1999-W02"), "1999-W02");
    assert_eq!(format_year_for_display("1999"), "1999");
}

#[test]
fn test_date_filter_exclusions() {
    assert!(!date_matches_buffer("2025-01-15", "2"));
    assert!(!date_matches_buffer("2025-01-15", "2025-02"));
    assert!(!date_matches_buffer("2025-12-31", "2024"));
}

#[test]
fn project_summary_and_filter_merge_tools_by_path() {
    let make_message = |session: &str,
                        project_id: &str,
                        project: &str,
                        model: &str,
                        input_tokens: u64|
     -> ConversationMessage {
        ConversationMessage {
            application: Application::CodexCli,
            date: Utc.with_ymd_and_hms(2026, 8, 26, 12, 0, 0).unwrap(),
            project_hash: project_id.to_string(),
            project_path: Some(project.to_string()),
            conversation_hash: session.to_string(),
            local_hash: None,
            global_hash: format!("{session}-{model}"),
            model: Some(model.to_string()),
            stats: Stats {
                input_tokens,
                output_tokens: 10,
                reasoning_tokens: 5,
                cost: 0.25,
                ..Default::default()
            },
            is_tool_result: false,
            role: MessageRole::Assistant,
            uuid: None,
            session_name: None,
        }
    };
    let messages = vec![
        make_message(
            "splitrail-1",
            "splitrail-repository",
            "/old/work/splitrail",
            "gpt-5",
            100,
        ),
        make_message(
            "splitrail-2",
            "splitrail-repository",
            "/work/splitrail",
            "gpt-5.6",
            200,
        ),
        make_message(
            "homelab-1",
            "homelab-repository",
            "/work/homelab",
            "gpt-5",
            50,
        ),
    ];
    let sessions = aggregate_sessions_from_messages(&messages, Arc::from("Codex CLI"));
    let view = AnalyzerStatsView {
        daily_stats: BTreeMap::new(),
        session_aggregates: sessions,
        num_conversations: 3,
        analyzer_name: Arc::from("Codex CLI"),
    };
    let shared = Arc::new(parking_lot::RwLock::new(view.clone()));
    let claude_messages = vec![make_message(
        "splitrail-claude",
        "claude-project-directory",
        "/work/splitrail",
        "claude-sonnet-4",
        75,
    )];
    let claude_view = AnalyzerStatsView {
        daily_stats: BTreeMap::new(),
        session_aggregates: aggregate_sessions_from_messages(
            &claude_messages,
            Arc::from("Claude Code"),
        ),
        num_conversations: 1,
        analyzer_name: Arc::from("Claude Code"),
    };

    let projects =
        collect_project_summaries(&[shared, Arc::new(parking_lot::RwLock::new(claude_view))]);
    assert_eq!(projects.len(), 2, "{projects:#?}");
    assert_eq!(projects[0].name, "work/splitrail");
    assert_eq!(projects[0].sessions, 3);
    assert_eq!(projects[0].total_tokens(), 405);
    assert_eq!(
        projects[0].tools.keys().collect::<Vec<_>>(),
        vec!["Claude Code", "Codex CLI"]
    );
    assert_eq!(projects[0].models.len(), 3);

    let splitrail = projects
        .iter()
        .find(|project| project.ids.contains("splitrail-repository"))
        .unwrap();
    let filtered = filter_analyzer_view_by_project(&view, splitrail);
    assert_eq!(filtered.num_conversations, 2);
    assert_eq!(filtered.session_aggregates.len(), 2);
    let day = filtered.daily_stats.get("2026-08-26").unwrap();
    assert_eq!(day.stats.input_tokens, 300);
    assert_eq!(day.stats.output_tokens, 20);
    assert_eq!(day.conversations, 2);
    assert_eq!(day.model_stats["gpt-5"].input_tokens, 100);
    assert_eq!(day.model_stats["gpt-5.6"].input_tokens, 200);
}

#[test]
fn model_usage_text_wraps_without_dropping_entries() {
    let wrapped = wrap_model_usage_text("model-a 60.0%, model-b 40.0%", 14, Color::Gray.into());

    assert_eq!(wrapped.height(), 2);
    assert_eq!(wrapped.lines[0].to_string(), "model-a 60.0%");
    assert_eq!(wrapped.lines[1].to_string(), "model-b 40.0%");

    let wide_name = wrap_model_usage_text("模型名称 100.0%", 9, Color::Gray.into());
    assert!(wide_name.lines.iter().all(|line| line.width() <= 9));
    assert_eq!(wide_name.lines[0].to_string(), "模型名称 ");
    assert_eq!(wide_name.lines[1].to_string(), "100.0%");
}

#[test]
fn aggregate_table_wraps_model_column_on_narrow_terminal() {
    let view = AnalyzerStatsView {
        daily_stats: BTreeMap::from([(
            "2025-01-01".to_string(),
            DailyStats {
                date: CompactDate::from_str("2025-01-01").unwrap(),
                models: BTreeMap::from([(String::from("模型名称"), 1), (String::from("b"), 1)]),
                ..DailyStats::default()
            },
        )]),
        session_aggregates: Vec::new(),
        num_conversations: 1,
        analyzer_name: Arc::from("test"),
    };
    let format_options = crate::utils::NumberFormatOptions {
        use_comma: false,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 2,
    };
    let backend = TestBackend::new(145, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut table_state = TableState::default();

    terminal
        .draw(|frame| {
            draw_aggregate_stats_table(
                frame,
                Rect::new(0, 0, 145, 12),
                &view,
                &format_options,
                &mut table_state,
                AggregateViewMode::Daily,
                "",
                false,
                false,
                Color::Cyan,
                &HashSet::new(),
                false,
                ModelUsageShareMetric::Tokens,
            );
        })
        .unwrap();

    let rendered = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    for character in ["模", "型", "名", "称"] {
        assert!(rendered.contains(character));
    }
    assert!(rendered.contains("b 50.0%"));
}

/// With enough models, the totals row used to be taller than the table, and
/// selecting it (the End key) blanked every row.
#[test]
fn aggregate_table_shows_recent_days_when_long_totals_are_selected() {
    let day = |date: &str, models: std::ops::Range<usize>| {
        let stats = DailyStats {
            date: CompactDate::from_str(date).unwrap(),
            models: models.map(|i| (format!("model-{i:03}"), 1)).collect(),
            ..DailyStats::default()
        };
        (date.to_string(), stats)
    };
    let view = AnalyzerStatsView {
        // One day alone is too tall for the table, and so are the totals.
        daily_stats: BTreeMap::from([day("2025-01-01", 0..90), day("2025-01-02", 90..91)]),
        session_aggregates: Vec::new(),
        num_conversations: 2,
        analyzer_name: Arc::from("Piebald"),
    };
    let format_options = crate::utils::NumberFormatOptions {
        use_comma: false,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 2,
    };
    let render = |selected| {
        let mut terminal = Terminal::new(TestBackend::new(160, 14)).unwrap();
        let mut table_state = TableState::default().with_selected(selected);
        terminal
            .draw(|frame| {
                draw_aggregate_stats_table(
                    frame,
                    frame.area(),
                    &view,
                    &format_options,
                    &mut table_state,
                    AggregateViewMode::Daily,
                    "",
                    false,
                    false,
                    Color::Cyan,
                    &HashSet::new(),
                    false,
                    ModelUsageShareMetric::Tokens,
                );
            })
            .unwrap();
        terminal.backend().to_string()
    };

    // Rows: two days, the separator, the totals.
    let totals = render(3);
    assert!(totals.contains("Total (2d)"), "{totals}");
    assert!(totals.contains("1/2/2025"), "{totals}");
    assert!(totals.contains('…'), "{totals}");

    let tall_day = render(0);
    assert!(tall_day.contains("1/1/2025"), "{tall_day}");
}

#[test]
fn model_filter_recalculates_stats_and_sessions() {
    let date = CompactDate::from_str("2025-01-01").unwrap();
    let claude_stats = ModelStats {
        model: "claude-sonnet-4".to_string(),
        message_count: 2,
        input_tokens: 100,
        output_tokens: 20,
        reasoning_tokens: 5,
        cached_tokens: 50,
        cost: 1.25,
        tool_calls: 3,
        ..Default::default()
    };
    let gpt_stats = ModelStats {
        model: "gpt-5".to_string(),
        message_count: 1,
        input_tokens: 900,
        output_tokens: 80,
        cost: 4.0,
        tool_calls: 7,
        ..Default::default()
    };
    let daily_stats = BTreeMap::from([(
        date.to_string(),
        DailyStats {
            date,
            user_messages: 4,
            ai_messages: 3,
            conversations: 2,
            models: BTreeMap::from([("claude-sonnet-4".to_string(), 2), ("gpt-5".to_string(), 1)]),
            stats: TuiStats {
                input_tokens: 1_000,
                output_tokens: 100,
                reasoning_tokens: 5,
                cached_tokens: 50,
                cost_cents: 525,
                cost_micros: 5_250_000,
                tool_calls: 10,
            },
            model_stats: BTreeMap::from([
                ("claude-sonnet-4".to_string(), claude_stats),
                ("gpt-5".to_string(), gpt_stats),
            ]),
            ..Default::default()
        },
    )]);

    let make_session = |id: &str, model: &str| SessionAggregate {
        session_id: id.to_string(),
        first_timestamp: Utc.with_ymd_and_hms(2025, 1, 1, 12, 0, 0).unwrap(),
        analyzer_name: Arc::from("Test"),
        stats: TuiStats::default(),
        models: {
            let mut models = ModelCounts::new();
            models.increment(intern_model(model), 1);
            models
        },
        project_id: None,
        project_path: None,
        session_name: None,
        date,
        daily: BTreeMap::new(),
        hourly: BTreeMap::new(),
    };
    let multi_models = {
        let mut models = ModelCounts::new();
        models.increment(intern_model("claude-sonnet-4"), 2);
        models.increment(intern_model("gpt-5"), 1);
        models
    };
    let multi_model_session = SessionAggregate {
        session_id: "multi-model-session".to_string(),
        first_timestamp: Utc.with_ymd_and_hms(2025, 1, 1, 12, 0, 0).unwrap(),
        analyzer_name: Arc::from("Test"),
        stats: TuiStats::default(),
        models: multi_models.clone(),
        project_id: None,
        project_path: None,
        session_name: None,
        date,
        daily: BTreeMap::from([(
            date,
            SessionPeriodAggregate {
                models: multi_models,
                ..Default::default()
            },
        )]),
        hourly: BTreeMap::new(),
    };
    let view = AnalyzerStatsView {
        daily_stats,
        session_aggregates: vec![
            multi_model_session,
            make_session("claude-session", "claude-sonnet-4"),
            make_session("gpt-session", "gpt-5"),
        ],
        num_conversations: 3,
        analyzer_name: Arc::from("Test"),
    };

    let filtered = filter_analyzer_view_by_model(&view, "SONNET");
    let day = filtered.daily_stats.get("2025-01-01").unwrap();

    assert_eq!(day.ai_messages, 2);
    assert_eq!(day.user_messages, 4);
    assert_eq!(day.conversations, 2);
    assert_eq!(day.stats.input_tokens, 100);
    assert_eq!(day.stats.output_tokens, 20);
    assert_eq!(day.stats.cost_cents, 125);
    assert_eq!(day.stats.tool_calls, 3);
    assert_eq!(day.models.len(), 1);
    assert!(day.models.contains_key("claude-sonnet-4"));
    assert_eq!(filtered.num_conversations, 2);
    assert_eq!(
        filtered.session_aggregates[0].session_id,
        "multi-model-session"
    );
    assert_eq!(
        filtered.session_aggregates[0]
            .models
            .get(intern_model("claude-sonnet-4")),
        Some(2)
    );
    assert_eq!(
        filtered.session_aggregates[0]
            .models
            .get(intern_model("gpt-5")),
        None
    );
    assert_eq!(
        filtered.session_aggregates[0]
            .daily
            .get(&date)
            .unwrap()
            .models
            .get(intern_model("gpt-5")),
        None
    );

    let mut incomplete_view = view.clone();
    incomplete_view
        .daily_stats
        .get_mut("2025-01-01")
        .unwrap()
        .model_stats
        .remove("claude-sonnet-4");
    let incomplete_filtered = filter_analyzer_view_by_model(&incomplete_view, "sonnet");
    let incomplete_day = &incomplete_filtered.daily_stats["2025-01-01"];
    assert_eq!(incomplete_day.user_messages, 4);
    assert_eq!(incomplete_day.ai_messages, 2);
    assert_eq!(incomplete_day.stats.input_tokens, 100);
    assert_eq!(incomplete_day.stats.output_tokens, 20);
    assert_eq!(incomplete_day.stats.cost_cents, 125);
    assert_eq!(incomplete_day.stats.tool_calls, 3);
    assert_eq!(
        format_model_usage_shares(
            &view.daily_stats["2025-01-01"].models,
            &view.daily_stats["2025-01-01"].model_stats,
            ModelUsageShareMetric::Tokens,
        ),
        "gpt-5 85.2%, claude-sonnet-4 14.8%"
    );
    assert_eq!(
        format_model_usage_shares(
            &BTreeMap::from([("model-a".to_string(), 2), ("model-b".to_string(), 1)]),
            &BTreeMap::new(),
            ModelUsageShareMetric::Tokens,
        ),
        "model-a 66.7%, model-b 33.3%"
    );
    assert_eq!(
        format_model_usage_shares(
            &view.daily_stats["2025-01-01"].models,
            &view.daily_stats["2025-01-01"].model_stats,
            ModelUsageShareMetric::Cost,
        ),
        "gpt-5 76.2%, claude-sonnet-4 23.8%"
    );

    let format_options = crate::utils::NumberFormatOptions {
        use_comma: false,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 2,
    };
    let backend = TestBackend::new(160, 8);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut table_state = TableState::default();
    terminal
        .draw(|frame| {
            draw_aggregate_stats_table(
                frame,
                Rect::new(0, 0, 160, 8),
                &filtered,
                &format_options,
                &mut table_state,
                AggregateViewMode::Daily,
                "",
                false,
                false,
                Color::Cyan,
                &HashSet::new(),
                false,
                ModelUsageShareMetric::Tokens,
            );
        })
        .unwrap();
    let rendered = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("Models (% by Tokens)"));
    assert!(rendered.contains("claude-sonnet-4 100.0%"));
    assert!(!rendered.contains("gpt-5"));
    assert!(rendered.contains("$1.25"));

    terminal
        .draw(|frame| {
            draw_aggregate_stats_table(
                frame,
                Rect::new(0, 0, 160, 8),
                &filtered,
                &format_options,
                &mut table_state,
                AggregateViewMode::Daily,
                "",
                false,
                false,
                Color::Cyan,
                &HashSet::new(),
                false,
                ModelUsageShareMetric::Cost,
            );
        })
        .unwrap();
    let rendered = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("Models (% by Cost)"));

    let unmatched = filter_analyzer_view_by_model(&view, "gemini");
    assert!(unmatched.daily_stats.is_empty());
    assert!(unmatched.session_aggregates.is_empty());
    assert_eq!(unmatched.num_conversations, 0);
}

#[test]
fn test_tui_stats_accumulation_with_multiple_analyzers() {
    let mut dst = TuiStats::default();
    let src1 = Stats {
        input_tokens: 100,
        output_tokens: 50,
        cost: 0.01,
        tool_calls: 2,
        ..Stats::default()
    };
    let src2 = Stats {
        input_tokens: 200,
        output_tokens: 100,
        cost: 0.02,
        tool_calls: 4,
        ..Stats::default()
    };

    accumulate_tui_stats(&mut dst, &src1);
    accumulate_tui_stats(&mut dst, &src2);

    assert_eq!(dst.input_tokens, 300);
    assert_eq!(dst.output_tokens, 150);
    assert_eq!(dst.tool_calls, 6);
    assert!((dst.cost() - 0.03).abs() < 0.01);
}

const SETTINGS_WARNING: &str =
    "Claude may delete old chats. cleanupPeriodDays: 30 in user settings.json.";

fn render_main_view(
    display_stats: &[crate::types::SharedAnalyzerView],
    settings_warning: Option<&str>,
    viewport: (u16, u16),
    show_header: bool,
) -> String {
    let mut table_states = vec![TableState::default(); display_stats.len()];
    let mut window_offsets = vec![0; display_stats.len()];
    let mut period_filters = vec![None; display_stats.len()];
    let hidden_cols = HashSet::new();
    let mut ui_state = crate::tui::UiState {
        table_states: &mut table_states,
        _scroll_offset: 0,
        selected_tab: 0,
        aggregate_view_mode: AggregateViewMode::Daily,
        stats_view_mode: crate::tui::StatsViewMode::Aggregate,
        session_window_offsets: &mut window_offsets,
        session_period_filters: &mut period_filters,
        date_jump_active: false,
        date_jump_buffer: "",
        model_filter_active: false,
        model_filter: "",
        model_usage_share_metric: ModelUsageShareMetric::Tokens,
        project_name: None,
        sort_reversed: false,
        hide_empty_periods: false,
        show_totals: true,
        quit_pending: false,
        accent: Color::Cyan,
        hidden_cols: &hidden_cols,
        color_costs: false,
        show_header,
        settings_warning,
    };
    let upload_status = Arc::new(parking_lot::Mutex::new(crate::tui::UploadStatus::None));
    let update_status = Arc::new(parking_lot::Mutex::new(
        crate::version_check::UpdateStatus::UpToDate,
    ));
    let format_options = crate::utils::NumberFormatOptions {
        use_comma: false,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 2,
    };
    let mut terminal = Terminal::new(TestBackend::new(viewport.0, viewport.1)).unwrap();
    terminal
        .draw(|frame| {
            crate::tui::draw_ui(
                frame,
                display_stats,
                &format_options,
                &mut ui_state,
                upload_status.clone(),
                update_status.clone(),
            );
        })
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

#[test]
fn settings_warning_is_visible_with_no_data() {
    for show_header in [true, false] {
        let screen = render_main_view(&[], Some(SETTINGS_WARNING), (80, 24), show_header);
        assert!(screen.contains(SETTINGS_WARNING), "{screen}");
        assert!(screen.contains("You don't have any agentic"), "{screen}");
        assert!(screen.contains("Press q to quit"), "{screen}");
    }
    let narrow = render_main_view(&[], Some(SETTINGS_WARNING), (60, 24), true);
    assert!(narrow.contains("Claude may delete old chats."));
    assert!(narrow.contains("cleanupPeriodDays: 30"));
}

#[test]
fn settings_warning_leaves_room_for_the_usage_day() {
    let date = "2025-01-01";
    let mut day = make_daily_stats(date, 100, 1, 1);
    day.models = BTreeMap::from([("claude-opus-4-6".into(), 1)]);
    let view = AnalyzerStatsView {
        daily_stats: BTreeMap::from([(date.into(), day)]),
        session_aggregates: vec![],
        num_conversations: 1,
        analyzer_name: Arc::from("Claude Code"),
    };
    let display = crate::tui::build_display_stats(&[Arc::new(parking_lot::RwLock::new(view))]);
    for show_header in [true, false] {
        // At this size a wrapped models column leaves no spare row under the header.
        let viewport = (128, 24);
        let before = render_main_view(&display, None, viewport, show_header);
        assert!(before.contains("1/1/2025"), "{before}");
        let after = render_main_view(&display, Some(SETTINGS_WARNING), viewport, show_header);
        assert!(after.contains("Claude may delete old chats."), "{after}");
        assert!(after.contains("1/1/2025"), "{after}");
    }
    let no_header = render_main_view(&display, Some(SETTINGS_WARNING), (80, 24), false);
    assert!(no_header.contains("Claude may delete old chats."));
    assert!(no_header.contains("p for projects"));
    assert!(no_header.contains("f to filter models"));
}

#[test]
fn settings_warning_is_shown_in_project_browser() {
    let mut table_state = TableState::default();
    let mut ui_state = crate::tui::ProjectBrowserUiState {
        table_state: &mut table_state,
        filter: "",
        filter_active: false,
        accent: Color::Cyan,
        show_header: true,
        quit_pending: false,
        settings_warning: Some(SETTINGS_WARNING),
    };
    let format_options = crate::utils::NumberFormatOptions {
        use_comma: false,
        use_human: false,
        locale: "en".to_string(),
        currency_symbol: "$".to_string(),
        cost_decimal_places: 2,
        decimal_places: 2,
    };
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| {
            crate::tui::draw_project_browser(frame, &[], &format_options, &mut ui_state);
        })
        .unwrap();
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(screen.contains(SETTINGS_WARNING), "{screen}");
    assert!(screen.contains("No matching projects found"), "{screen}");
}
