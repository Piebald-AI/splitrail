//! On-disk fixtures exercise the public read-only parser against both Piebald
//! layouts. The typed fixture deliberately omits the dropped columns and table:
//! retaining them would let accidental legacy queries pass unnoticed.

use super::*;
use tempfile::TempDir;

/// Create equivalent usage histories in either layout. User and metadata-less
/// assistant rows exercise outer joins; a NULL generation model exercises the
/// existing chat-model fallback. Both provider config tables must remain usable.
fn fixture(schema: PiebaldSchema) -> (TempDir, DataSource) {
    let directory = tempfile::tempdir().unwrap();
    let source = DataSource {
        path: directory.path().join("app.db"),
    };
    let conn = Connection::open(&source.path).unwrap();
    conn.execute_batch(
        "CREATE TABLE projects (id INTEGER PRIMARY KEY, directory TEXT);
         CREATE TABLE chats (id INTEGER PRIMARY KEY, title TEXT, model TEXT,
                             project_id INTEGER, created_at TEXT);
         CREATE TABLE messages (id INTEGER PRIMARY KEY, parent_chat_id INTEGER,
                                role TEXT, created_at TEXT, updated_at TEXT);
         CREATE TABLE message_parts (id INTEGER PRIMARY KEY,
                                     parent_chat_message_id INTEGER, part_type TEXT);
         CREATE TABLE override_gen_cfg_data_openai_responses
             (gen_cfg_id INTEGER PRIMARY KEY, service_tier TEXT);
         CREATE TABLE override_gen_cfg_data_openai_completions
             (gen_cfg_id INTEGER PRIMARY KEY, service_tier TEXT);
         INSERT INTO projects VALUES (1, '/tmp/piebald-project');
         INSERT INTO chats VALUES (1, 'Schema compatibility', 'gpt-5.4', 1,
                                   '2026-05-01T12:00:00Z');
         INSERT INTO messages VALUES
             (1, 1, 'user', '2026-05-01T12:00:00Z', '2026-05-01T12:00:00Z'),
             (2, 1, 'assistant', '2026-05-01T12:00:01Z', '2026-05-01T12:00:05Z'),
             (3, 1, 'assistant', '2026-05-01T12:00:02Z', '2026-05-01T12:00:06Z'),
             (4, 1, 'assistant', '2026-05-01T12:00:03Z', '2026-05-01T12:00:07Z');
         INSERT INTO override_gen_cfg_data_openai_responses VALUES (20, 'priority');
         INSERT INTO override_gen_cfg_data_openai_completions VALUES (20, 'flex'), (30, 'flex');
         INSERT INTO message_parts VALUES (1, 2, 'text'), (2, 2, 'tool'),
                                         (3, 2, 'tool'), (4, 3, 'tool');",
    )
    .unwrap();

    let usage_columns = "model TEXT, config_id INTEGER, input_tokens INTEGER,
                         output_tokens INTEGER, reasoning_tokens INTEGER,
                         cache_read_tokens INTEGER, cache_write_tokens INTEGER";
    match schema {
        PiebaldSchema::Legacy => {
            // Splitting this fixed fixture declaration is safe: no user input is SQL.
            for column in usage_columns.split(',') {
                conn.execute_batch(&format!("ALTER TABLE messages ADD COLUMN {column};"))
                    .unwrap();
            }
            conn.execute_batch(
                "UPDATE messages SET model = 'gpt-5.5', config_id = 20,
                     input_tokens = 1000, output_tokens = 200, reasoning_tokens = 30,
                     cache_read_tokens = 100, cache_write_tokens = 50 WHERE id = 2;
                 UPDATE messages SET config_id = 30,
                     input_tokens = 500, output_tokens = 100, reasoning_tokens = 10,
                     cache_read_tokens = 0, cache_write_tokens = 0 WHERE id = 3;
                 CREATE TABLE message_part_tool_call (message_part_id INTEGER PRIMARY KEY);
                 INSERT INTO message_part_tool_call VALUES (2), (3), (4);",
            )
            .unwrap();
        }
        PiebaldSchema::TypedParts => {
            conn.execute_batch(&format!(
                "ALTER TABLE messages ADD COLUMN message_kind TEXT NOT NULL DEFAULT 'normal';
                 CREATE TABLE message_generations (message_id INTEGER PRIMARY KEY, {usage_columns});
                 INSERT INTO message_generations VALUES
                     (2, 'gpt-5.5', 20, 1000, 200, 30, 100, 50),
                     (3, NULL, 30, 500, 100, 10, 0, 0);
                 CREATE TABLE tool_execution_context (message_part_id INTEGER PRIMARY KEY);
                 INSERT INTO tool_execution_context VALUES (2), (3), (4);
                 ALTER TABLE message_parts ADD COLUMN part_subtype TEXT;
                 UPDATE message_parts SET part_subtype = 'read_file' WHERE id = 2;
                 UPDATE message_parts SET part_subtype = 'mcp' WHERE id = 3;
                 UPDATE message_parts SET part_subtype = 'streaming' WHERE id = 4;
                 INSERT INTO messages VALUES
                     (5, 1, 'user', '2026-05-01T12:00:04Z', '2026-05-01T12:00:08Z', 'context_container');
                 INSERT INTO message_parts VALUES (5, 5, 'context', 'agent_rules');"
            ))
            .unwrap();
        }
    }
    (directory, source)
}

/// Assert accounting, provider tier precedence, identity, and zero-usage rows
/// independently of schema parity, so a shared regression cannot pass both sides.
fn assert_history(messages: &[ConversationMessage]) {
    assert_eq!(messages.len(), 4);
    let user = &messages[0];
    assert_eq!(user.role, MessageRole::User);
    assert!(user.model.is_none());
    assert_eq!(user.stats.input_tokens, 0);
    assert_eq!(user.stats.tool_calls, 0);

    let assistant = &messages[1];
    assert_eq!(assistant.model.as_deref(), Some("gpt-5.5"));
    assert_eq!(assistant.stats.input_tokens, 900);
    assert_eq!(assistant.stats.output_tokens, 200);
    assert_eq!(assistant.stats.reasoning_tokens, 30);
    assert_eq!(assistant.stats.cache_read_tokens, 100);
    // GPT-5.5 has no cache-write price, so its 50 reported writes stay in the
    // plain input above (1,000 prompt - 100 read) instead of a write bucket.
    assert_eq!(assistant.stats.cache_creation_tokens, 0);
    assert_eq!(assistant.stats.tool_calls, 2);
    assert_eq!(
        assistant.project_path.as_deref(),
        Some("/tmp/piebald-project")
    );
    assert_eq!(
        assistant.session_name.as_deref(),
        Some("Schema compatibility")
    );
    assert_eq!(
        assistant.date,
        parse_timestamp("2026-05-01T12:00:05Z").unwrap()
    );
    assert_eq!(
        assistant.global_hash,
        hash_text("piebald_2026-05-01T12:00:01Z_2")
    );
    let priority_cost = calculate_total_cost_for_service_tier_at(
        "gpt-5.5",
        ServiceTier::Priority,
        900,
        230,
        0,
        100,
        Some(assistant.date),
    );
    assert!(priority_cost > 0.0);
    assert_eq!(assistant.stats.cost, priority_cost);

    let fallback = &messages[2];
    assert_eq!(fallback.model.as_deref(), Some("gpt-5.4"));
    assert_eq!(fallback.stats.tool_calls, 1);
    let flex_cost = calculate_total_cost_for_service_tier_at(
        "gpt-5.4",
        ServiceTier::Flex,
        500,
        110,
        0,
        0,
        Some(fallback.date),
    );
    assert!(flex_cost > 0.0);
    assert_eq!(fallback.stats.cost, flex_cost);
    assert_eq!(messages[3].stats.input_tokens, 0);
    assert_eq!(messages[3].stats.cost, 0.0);
    assert_eq!(messages[3].stats.tool_calls, 0);
}

#[test]
fn legacy_schema_preserves_usage_and_tools() {
    let (_directory, source) = fixture(PiebaldSchema::Legacy);
    assert_history(&PiebaldAnalyzer::new().parse_source(&source).unwrap());
}

#[test]
fn typed_schema_preserves_usage_and_tools_without_context_containers() {
    let (_directory, source) = fixture(PiebaldSchema::TypedParts);
    assert_history(&PiebaldAnalyzer::new().parse_source(&source).unwrap());
}

#[test]
fn schema_migration_preserves_normalized_history() {
    let (_legacy_directory, legacy) = fixture(PiebaldSchema::Legacy);
    let (_typed_directory, typed) = fixture(PiebaldSchema::TypedParts);
    let analyzer = PiebaldAnalyzer::new();
    let old = analyzer.parse_source(&legacy).unwrap();
    let new = analyzer.parse_source(&typed).unwrap();
    assert_eq!(
        simd_json::to_string(&old).unwrap(),
        simd_json::to_string(&new).unwrap()
    );
}

#[test]
fn broken_typed_schema_is_an_error_not_empty_history_or_legacy_fallback() {
    let (_directory, source) = fixture(PiebaldSchema::TypedParts);
    let conn = Connection::open(&source.path).unwrap();
    // Only this disposable fixture is damaged; production databases are read-only.
    conn.execute_batch("ALTER TABLE message_generations RENAME COLUMN model TO missing_model;")
        .unwrap();
    let error = PiebaldAnalyzer::new().parse_source(&source).unwrap_err();
    assert!(error.to_string().contains("g.model"), "{error}");
}

#[test]
fn additive_schema_keeps_legacy_tools_until_finalization() {
    let (_directory, source) = fixture(PiebaldSchema::Legacy);
    let analyzer = PiebaldAnalyzer::new();
    let before = analyzer.parse_source(&source).unwrap();
    let conn = Connection::open(&source.path).unwrap();
    // Piebald commits these additions before its separate backfill transaction.
    // The copied generations exist, but legacy calls remain authoritative until
    // finalization: the new execution table is still empty if backfill fails.
    conn.execute_batch(
        "CREATE TABLE message_generations AS
             SELECT id AS message_id, model, config_id, input_tokens, output_tokens,
                    reasoning_tokens, cache_read_tokens, cache_write_tokens
             FROM messages WHERE role = 'assistant';
         CREATE TABLE tool_execution_context (message_part_id INTEGER PRIMARY KEY);
         ALTER TABLE messages ADD COLUMN message_kind TEXT NOT NULL DEFAULT 'normal';",
    )
    .unwrap();
    let intermediate = analyzer.parse_source(&source).unwrap();
    assert_history(&intermediate);
    assert_eq!(
        simd_json::to_string(&before).unwrap(),
        simd_json::to_string(&intermediate).unwrap()
    );
}

#[test]
fn minimax_m4_bills_cache_hits_using_the_recorded_protocol() {
    for schema in [PiebaldSchema::Legacy, PiebaldSchema::TypedParts] {
        let (_directory, source) = fixture(schema);
        let conn = Connection::open(&source.path).unwrap();
        let (table, id, providers) = match schema {
            PiebaldSchema::Legacy => ("messages", "id",
                "CREATE TABLE providers (id INTEGER PRIMARY KEY, type TEXT, engine_type TEXT);
                 INSERT INTO providers VALUES (1, 'openai_custom', 'openai_completions'), (2, 'anthropic_custom', 'anthropic');"),
            PiebaldSchema::TypedParts => ("message_generations", "message_id",
                "CREATE TABLE providers (id INTEGER PRIMARY KEY, type TEXT);
                 CREATE TABLE provider_config (provider_id INTEGER PRIMARY KEY, generic_config TEXT);
                 INSERT INTO providers VALUES (1, 'generic'), (2, 'generic');
                 INSERT INTO provider_config VALUES (1, json_object('engine','openai_completions')), (2, json_object('engine','anthropic'));"),
        };
        conn.execute_batch(&format!(
            "{providers}
             ALTER TABLE {table} ADD COLUMN provider_id INTEGER;
             UPDATE {table} SET model = 'MiniMax-M4', output_tokens = 0, reasoning_tokens = 0,
                 cache_read_tokens = 800, cache_write_tokens = 0 WHERE {id} IN (2,3);
             UPDATE {table} SET provider_id = 1, input_tokens = 1200 WHERE {id} = 2;
             UPDATE {table} SET provider_id = 2, input_tokens = 400 WHERE {id} = 3;"
        ))
        .unwrap();
        let turns = PiebaldAnalyzer::new().parse_source(&source).unwrap();
        for turn in &turns[1..=2] {
            assert_eq!(turn.stats.input_tokens, 400);
            assert_eq!(turn.stats.cache_read_tokens, 800);
            assert!((turn.stats.cost - 0.00036).abs() < 1e-12);
        }
    }
}

/// Native KSUIDs for the fixture's legacy integer rows, as `_ksuid_map` records them.
/// Only shape matters to the analyzer: opaque TEXT keys that differ from the old IDs.
const KSUID_CHAT: &str = "38MTL3YQHcJ50adIYMEcBPnRkPH";
const KSUID_MESSAGES: [&str; 5] = [
    "38MTLQWq9LKkm4x1a9khmqx9fnK",
    "38MTLSiqfyJ1zjxQcQJjcNqgYGD",
    "38MTLTqvJmzBcRYqY1qTwdF6mHk",
    "38MTLV3hX7QyNnB2u0w5c5hYxQp",
    "38MTLWbXy3o1nm5u5o2qkkqL0Ps",
];

/// Build the typed-parts history after Piebald's KSUID flip: every key is TEXT and
/// `_ksuid_map` retains the old integers. Generation configs still exist here, as
/// they did between the flip and the later fold, so the full legacy history applies.
fn ksuid_fixture() -> (TempDir, DataSource) {
    let directory = tempfile::tempdir().unwrap();
    let source = DataSource {
        path: directory.path().join("app.db"),
    };
    let conn = Connection::open(&source.path).unwrap();
    let [m1, m2, m3, m4, m5] = KSUID_MESSAGES;
    conn.execute_batch(&format!(
        "CREATE TABLE _ksuid_map (table_name TEXT NOT NULL, old_id INTEGER NOT NULL,
                                  new_id TEXT NOT NULL, PRIMARY KEY (table_name, old_id),
                                  UNIQUE (table_name, new_id));
         CREATE TABLE projects (id TEXT PRIMARY KEY, directory TEXT);
         CREATE TABLE profiles (id TEXT PRIMARY KEY);
         CREATE TABLE chats (id TEXT PRIMARY KEY, title TEXT NOT NULL, model TEXT,
                             project_id TEXT, profile_id TEXT NOT NULL, created_at TEXT);
         CREATE TABLE messages (id TEXT PRIMARY KEY, parent_chat_id TEXT, role TEXT,
                                created_at TEXT, updated_at TEXT,
                                message_kind TEXT NOT NULL DEFAULT 'normal');
         CREATE TABLE message_parts (id TEXT PRIMARY KEY,
                                     parent_chat_message_id TEXT, part_type TEXT,
                                     part_subtype TEXT);
         CREATE TABLE message_generations (message_id TEXT PRIMARY KEY, profile_id TEXT,
                                           config_id TEXT, model TEXT,
                                           input_tokens BIGINT, output_tokens BIGINT,
                                           reasoning_tokens BIGINT, cache_read_tokens BIGINT,
                                           cache_write_tokens BIGINT);
         CREATE TABLE tool_execution_context (message_part_id TEXT PRIMARY KEY);
         CREATE TABLE override_gen_cfg_data_openai_responses
             (gen_cfg_id TEXT PRIMARY KEY, service_tier TEXT);
         CREATE TABLE override_gen_cfg_data_openai_completions
             (gen_cfg_id TEXT PRIMARY KEY, service_tier TEXT);

         INSERT INTO _ksuid_map VALUES ('chats', 1, '{KSUID_CHAT}'),
             ('messages', 1, '{m1}'), ('messages', 2, '{m2}'), ('messages', 3, '{m3}'),
             ('messages', 4, '{m4}'), ('messages', 5, '{m5}');
         INSERT INTO projects VALUES ('38MTKprojectKsuid0000000001', '/tmp/piebald-project');
         INSERT INTO profiles VALUES ('38MTKsourceProfile000000001');
         INSERT INTO chats VALUES ('{KSUID_CHAT}', 'Schema compatibility', 'gpt-5.4',
                                   '38MTKprojectKsuid0000000001',
                                   '38MTKsourceProfile000000001', '2026-05-01T12:00:00Z');
         INSERT INTO messages VALUES
             ('{m1}', '{KSUID_CHAT}', 'user', '2026-05-01T12:00:00Z', '2026-05-01T12:00:00Z', 'normal'),
             ('{m2}', '{KSUID_CHAT}', 'assistant', '2026-05-01T12:00:01Z', '2026-05-01T12:00:05Z', 'normal'),
             ('{m3}', '{KSUID_CHAT}', 'assistant', '2026-05-01T12:00:02Z', '2026-05-01T12:00:06Z', 'normal'),
             ('{m4}', '{KSUID_CHAT}', 'assistant', '2026-05-01T12:00:03Z', '2026-05-01T12:00:07Z', 'normal'),
             ('{m5}', '{KSUID_CHAT}', 'user', '2026-05-01T12:00:04Z', '2026-05-01T12:00:08Z',
              'context_container');
         INSERT INTO message_generations VALUES
             ('{m2}', '38MTKsourceProfile000000001', 'cfg20', 'gpt-5.5', 1000, 200, 30, 100, 50),
             ('{m3}', '38MTKsourceProfile000000001', 'cfg30', NULL, 500, 100, 10, 0, 0);
         INSERT INTO override_gen_cfg_data_openai_responses VALUES ('cfg20', 'priority');
         INSERT INTO override_gen_cfg_data_openai_completions VALUES
             ('cfg20', 'flex'), ('cfg30', 'flex');
         INSERT INTO message_parts VALUES ('p1', '{m2}', 'text', NULL),
             ('p2', '{m2}', 'tool', 'read_file'), ('p3', '{m2}', 'tool', 'mcp'),
             ('p4', '{m3}', 'tool', 'streaming'), ('p5', '{m5}', 'context', 'agent_rules');
         INSERT INTO tool_execution_context VALUES ('p2'), ('p3'), ('p4');"
    ))
    .unwrap();
    (directory, source)
}

/// Apply Piebald's generation-config fold to a KSUID fixture: the per-turn configs
/// and their override tables disappear, and settings move onto profiles. The chat
/// points at a hidden clone carrying its own tier, while generations keep naming
/// the visible source profile, whose settings must not be used.
fn fold_generation_configs(source: &DataSource) {
    // Only this disposable fixture is modified; production databases are read-only.
    let conn = Connection::open(&source.path).unwrap();
    conn.execute_batch(&format!(
        "ALTER TABLE message_generations DROP COLUMN config_id;
         DROP TABLE override_gen_cfg_data_openai_responses;
         DROP TABLE override_gen_cfg_data_openai_completions;
         CREATE TABLE profile_settings_openai_responses
             (profile_id TEXT PRIMARY KEY, service_tier TEXT);
         CREATE TABLE profile_settings_openai_completions
             (profile_id TEXT PRIMARY KEY, service_tier TEXT);
         INSERT INTO profiles VALUES ('38MTKhiddenCloneProfile0001');
         UPDATE chats SET profile_id = '38MTKhiddenCloneProfile0001' WHERE id = '{KSUID_CHAT}';
         INSERT INTO profile_settings_openai_responses VALUES
             ('38MTKhiddenCloneProfile0001', 'priority'),
             ('38MTKsourceProfile000000001', 'flex');
         INSERT INTO profile_settings_openai_completions VALUES
             ('38MTKhiddenCloneProfile0001', 'flex');"
    ))
    .unwrap();
}

#[test]
fn ksuid_flip_preserves_history_and_pre_flip_identities() {
    let (_legacy_directory, legacy) = fixture(PiebaldSchema::Legacy);
    let (_ksuid_directory, ksuid) = ksuid_fixture();
    let analyzer = PiebaldAnalyzer::new();
    let flipped = analyzer.parse_source(&ksuid).unwrap();
    assert_history(&flipped);
    // Byte-identical output, including global hashes, proves pre-flip messages are
    // neither lost nor re-identified, so Splitrail Cloud will not count them twice.
    assert_eq!(
        simd_json::to_string(&analyzer.parse_source(&legacy).unwrap()).unwrap(),
        simd_json::to_string(&flipped).unwrap()
    );
}

#[test]
fn post_flip_rows_use_ksuids_and_drafts_are_ignored() {
    let (_directory, source) = ksuid_fixture();
    let conn = Connection::open(&source.path).unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO messages VALUES
             ('3KSoWEjm2TfxHgblgGUuZQhwtq6', '{KSUID_CHAT}', 'assistant',
              '2026-10-09T15:39:19.371208769+00:00', '2026-10-09T15:39:20+00:00', 'normal'),
             ('3KSoWdraftMessage0000000001', NULL, 'user',
              '2026-10-09T15:40:00+00:00', '2026-10-09T15:40:00+00:00', 'normal');
         INSERT INTO message_generations VALUES ('3KSoWEjm2TfxHgblgGUuZQhwtq6',
             NULL, NULL, 'gpt-5.5', 10, 20, 0, 0, 0);"
    ))
    .unwrap();

    let messages = PiebaldAnalyzer::new().parse_source(&source).unwrap();
    // The NULL-parent draft is not a conversation turn and must not fail the parse.
    assert_eq!(messages.len(), 5);
    let new = messages.last().unwrap();
    assert_eq!(new.uuid.as_deref(), Some("3KSoWEjm2TfxHgblgGUuZQhwtq6"));
    assert_eq!(
        new.global_hash,
        hash_text("piebald_2026-10-09T15:39:19.371208769+00:00_3KSoWEjm2TfxHgblgGUuZQhwtq6")
    );
    // The chat itself was mapped, so its session identity is still the old integer.
    assert_eq!(new.conversation_hash, "1");
    assert_eq!(new.stats.output_tokens, 20);
}

/// Assert that both assistant turns of a [`ksuid_fixture`] history are priced at
/// `tier`. The fixture's models price Standard and Priority differently, so a
/// turn priced at the other one fails here rather than passing by accident. They
/// have no Flex card, so a leaked `flex` prices as Standard and is caught too.
fn assert_turns_priced_at(messages: &[ConversationMessage], tier: ServiceTier) {
    assert_turn_tiers(messages, [tier, tier]);
}

/// Like [`assert_turns_priced_at`], with a separate tier for each assistant turn:
/// the gpt-5.5 turn (`m2`) first, then the gpt-5.4 turn (`m3`).
fn assert_turn_tiers(messages: &[ConversationMessage], tiers: [ServiceTier; 2]) {
    assert_eq!(messages.len(), 4);
    for ((message, model, input, output, write, read), tier) in [
        (&messages[1], "gpt-5.5", 900, 230, 50, 100),
        (&messages[2], "gpt-5.4", 500, 110, 0, 0),
    ]
    .into_iter()
    .zip(tiers)
    {
        let cost_at = |tier| {
            calculate_total_cost_for_service_tier_at(
                model,
                tier,
                input,
                output,
                write,
                read,
                Some(message.date),
            )
        };
        let expected = cost_at(tier);
        assert!(expected > 0.0);
        assert_ne!(
            cost_at(ServiceTier::Standard),
            cost_at(ServiceTier::Priority),
            "{model}"
        );
        assert_eq!(message.stats.cost, expected, "{model} {tier:?}");
    }
}

#[test]
fn folded_generation_configs_take_tier_from_the_chat_profile() {
    let (_directory, source) = ksuid_fixture();
    fold_generation_configs(&source);
    let messages = PiebaldAnalyzer::new().parse_source(&source).unwrap();

    // The fold erased per-turn tiers, so both turns now use the hidden clone's
    // Responses tier. The source profile's `flex` must not leak in.
    assert_turns_priced_at(&messages, ServiceTier::Priority);
    assert_eq!(messages[1].stats.tool_calls, 2);
    assert_eq!(messages[2].stats.tool_calls, 1);
    assert_eq!(
        messages[1].global_hash,
        hash_text("piebald_2026-05-01T12:00:01Z_2")
    );
}

/// The fixture chat's own hidden profile once [`fold_generation_configs`] runs.
const HIDDEN_CLONE: &str = "38MTKhiddenCloneProfile0001";
/// The visible profile that clone came from, which generations still name.
const SOURCE_PROFILE: &str = "38MTKsourceProfile000000001";

/// Apply Piebald's later settings change to a folded fixture: the per-engine
/// settings tables disappear without their typed tiers being carried anywhere,
/// and profiles gain the custom request properties that are now the only way to
/// request a tier.
fn drop_profile_settings_tables(source: &DataSource) {
    // Only this disposable fixture is modified; production databases are read-only.
    let conn = Connection::open(&source.path).unwrap();
    conn.execute_batch(
        "DROP TABLE profile_settings_openai_responses;
         DROP TABLE profile_settings_openai_completions;
         ALTER TABLE profiles ADD COLUMN custom_override_fields TEXT;",
    )
    .unwrap();
}

/// Store `fields` verbatim as a fixture profile's custom request properties.
fn set_custom_fields(source: &DataSource, profile_id: &str, fields: Option<&str>) {
    let conn = Connection::open(&source.path).unwrap();
    conn.execute(
        "UPDATE profiles SET custom_override_fields = ?1 WHERE id = ?2",
        rusqlite::params![fields, profile_id],
    )
    .unwrap();
}

#[test]
fn custom_properties_set_the_tier_once_settings_tables_are_gone() {
    let (_directory, source) = ksuid_fixture();
    fold_generation_configs(&source);
    drop_profile_settings_tables(&source);
    // Piebald merges these top-level keys into the request body, so the hidden
    // clone's `service_tier` is what both turns requested. An unrelated key must
    // not get in the way, and the source profile's `flex` must not leak in.
    set_custom_fields(
        &source,
        HIDDEN_CLONE,
        Some(r#"{"max_tokens": 20, "service_tier": "priority"}"#),
    );
    set_custom_fields(&source, SOURCE_PROFILE, Some(r#"{"service_tier": "flex"}"#));

    let messages = PiebaldAnalyzer::new().parse_source(&source).unwrap();
    assert_turns_priced_at(&messages, ServiceTier::Priority);
    assert_eq!(messages[1].stats.tool_calls, 2);
    assert_eq!(messages[2].stats.tool_calls, 1);
    assert_eq!(
        messages[1].global_hash,
        hash_text("piebald_2026-05-01T12:00:01Z_2")
    );
}

#[test]
fn absent_or_unusable_custom_tiers_price_at_standard_without_failing() {
    let (_directory, source) = ksuid_fixture();
    fold_generation_configs(&source);
    drop_profile_settings_tables(&source);
    let analyzer = PiebaldAnalyzer::new();
    // Custom properties are free-form, and none of these names a tier. None may
    // fail the source either: on malformed JSON, SQLite's JSON functions raise an
    // error that would abort the whole query if they were ever evaluated on it.
    for fields in [
        None,
        Some("{}"),
        Some(r#"{"max_tokens": 20}"#),
        Some("not json"),
        Some(r#"{"service_tier": 5}"#),
        Some(r#"{"service_tier": null}"#),
        Some(r#"{"service_tier": {"name": "priority"}}"#),
        Some(r#"["service_tier", "priority"]"#),
    ] {
        set_custom_fields(&source, HIDDEN_CLONE, fields);
        let messages = analyzer
            .parse_source(&source)
            .unwrap_or_else(|error| panic!("{fields:?}: {error}"));
        assert_turns_priced_at(&messages, ServiceTier::Standard);
    }
}

#[test]
fn databases_recording_no_tier_anywhere_price_at_standard() {
    let (_directory, source) = ksuid_fixture();
    fold_generation_configs(&source);
    // Every tier source this analyzer knows is gone, as in a layout newer than
    // it. Joining one anyway is the regression guarded here: that failed every
    // read with "no such table" and hid all Piebald usage.
    let conn = Connection::open(&source.path).unwrap();
    conn.execute_batch(
        "DROP TABLE profile_settings_openai_responses;
         DROP TABLE profile_settings_openai_completions;",
    )
    .unwrap();

    let messages = PiebaldAnalyzer::new().parse_source(&source).unwrap();
    assert_turns_priced_at(&messages, ServiceTier::Standard);
    assert_eq!(messages[1].stats.tool_calls, 2);
    assert_eq!(messages[2].stats.tool_calls, 1);
}

#[test]
fn unreadable_rows_fail_the_source_instead_of_vanishing() {
    let (_directory, source) = ksuid_fixture();
    let conn = Connection::open(&source.path).unwrap();
    // SQLite's flexible typing lets a BIGINT column hold text. The analyzer must
    // report that as an error; skipping the row would understate usage silently.
    conn.execute_batch(&format!(
        "UPDATE message_generations SET output_tokens = 'not a number'
         WHERE message_id = '{}';",
        KSUID_MESSAGES[1]
    ))
    .unwrap();
    assert!(PiebaldAnalyzer::new().parse_source(&source).is_err());
}

/// Apply Piebald's per-generation tier columns to a fixture that already prices
/// from custom properties. Existing rows take the column defaults, which is how
/// every generation written before the columns existed looks: unrecorded.
fn add_requested_service_tier_columns(source: &DataSource) {
    let conn = Connection::open(&source.path).unwrap();
    conn.execute_batch(
        "ALTER TABLE message_generations ADD COLUMN requested_service_tier TEXT;
         ALTER TABLE message_generations ADD COLUMN requested_service_tier_recorded
             BOOLEAN NOT NULL DEFAULT 0;",
    )
    .unwrap();
}

/// Record that generation `message_id`'s request carried `tier` (`None`: no tier).
fn record_requested_tier(source: &DataSource, message_id: &str, tier: Option<&str>) {
    let conn = Connection::open(&source.path).unwrap();
    conn.execute(
        "UPDATE message_generations
         SET requested_service_tier = ?1, requested_service_tier_recorded = 1
         WHERE message_id = ?2",
        rusqlite::params![tier, message_id],
    )
    .unwrap();
}

/// A fixture on today's Piebald layout whose chat currently requests `priority`.
fn chat_now_on_priority() -> (TempDir, DataSource) {
    let (directory, source) = ksuid_fixture();
    fold_generation_configs(&source);
    drop_profile_settings_tables(&source);
    set_custom_fields(
        &source,
        HIDDEN_CLONE,
        Some(r#"{"service_tier": "priority"}"#),
    );
    add_requested_service_tier_columns(&source);
    (directory, source)
}

/// The case the columns exist for: a chat switched to priority after a standard
/// turn. The chat profile says priority now, but each turn recorded what its own
/// request asked for, so the earlier turn keeps standard pricing.
#[test]
fn recorded_tiers_price_each_turn_as_its_request_asked() {
    let (_directory, source) = chat_now_on_priority();
    record_requested_tier(&source, KSUID_MESSAGES[1], Some("priority"));
    record_requested_tier(&source, KSUID_MESSAGES[2], None);

    let messages = PiebaldAnalyzer::new().parse_source(&source).unwrap();
    assert_turn_tiers(&messages, [ServiceTier::Priority, ServiceTier::Standard]);
    assert_eq!(messages[1].stats.tool_calls, 2);
    assert_eq!(messages[2].stats.tool_calls, 1);
    assert_eq!(
        messages[1].global_hash,
        hash_text("piebald_2026-05-01T12:00:01Z_2")
    );
}

/// A recorded tier also wins in the other direction: a priority turn in a chat
/// that has since gone back to standard keeps its priority price.
#[test]
fn a_recorded_tier_wins_over_a_chat_that_switched_back() {
    let (_directory, source) = chat_now_on_priority();
    set_custom_fields(&source, HIDDEN_CLONE, None);
    record_requested_tier(&source, KSUID_MESSAGES[1], Some("priority"));
    record_requested_tier(&source, KSUID_MESSAGES[2], Some("priority"));

    let messages = PiebaldAnalyzer::new().parse_source(&source).unwrap();
    assert_turns_priced_at(&messages, ServiceTier::Priority);
}

/// Rows nobody recorded (history from before the columns, or an engine that
/// never sends a tier) keep the profile inference, even beside recorded rows.
#[test]
fn unrecorded_generations_fall_back_to_the_chat_profile() {
    let (_directory, source) = chat_now_on_priority();
    let analyzer = PiebaldAnalyzer::new();
    assert_turns_priced_at(
        &analyzer.parse_source(&source).unwrap(),
        ServiceTier::Priority,
    );

    record_requested_tier(&source, KSUID_MESSAGES[2], None);
    assert_turn_tiers(
        &analyzer.parse_source(&source).unwrap(),
        [ServiceTier::Priority, ServiceTier::Standard],
    );
}

// Usage archives of deleted chats. Each test puts an archive beside the typed
// fixture's live database and parses the live database the way the analyzer
// does, so the path rule is exercised along with the merge. `assert_history`
// pins the live history at exactly four turns, so any archived turn that is
// wrongly added (or any live turn lost) fails it.

/// Turn a typed fixture into the archive of another chat that has since been
/// deleted: chat 2 with messages 11-15, otherwise identical to chat 1's usage.
fn renumber_as_deleted_chat(source: &DataSource) {
    let conn = Connection::open(&source.path).unwrap();
    conn.execute_batch(
        "UPDATE chats SET id = 2, title = 'Deleted chat';
         UPDATE messages SET id = id + 10, parent_chat_id = 2;
         UPDATE message_generations SET message_id = message_id + 10;
         UPDATE message_parts SET parent_chat_message_id = parent_chat_message_id + 10;",
    )
    .unwrap();
}

/// Copy `database` into place as the usage archive of `live`.
fn archive_beside(live: &DataSource, database: &Path) {
    std::fs::copy(database, usage_archive_path(&live.path)).unwrap();
}

/// Parse `live` exactly as Splitrail does, archive included.
fn parse_with_archive(live: &DataSource) -> Vec<ConversationMessage> {
    PiebaldAnalyzer::new().parse_source(live).unwrap()
}

/// The archive travels with the database it belongs to, so whatever copies
/// `app.db*` carries it, and a database elsewhere (a fixture, another
/// installation) never reads this machine's archive.
#[test]
fn the_usage_archive_is_the_file_beside_the_database() {
    assert_eq!(
        usage_archive_path(Path::new("/home/someone/.local/share/piebald/app.db")),
        PathBuf::from("/home/someone/.local/share/piebald/app.db.usage-archive"),
    );
}

#[test]
fn archived_chats_keep_their_usage_after_deletion() {
    let (_live_directory, live) = fixture(PiebaldSchema::TypedParts);
    let (_deleted_directory, deleted) = fixture(PiebaldSchema::TypedParts);
    renumber_as_deleted_chat(&deleted);
    archive_beside(&live, &deleted.path);

    let merged = parse_with_archive(&live);

    assert_eq!(merged.len(), 8);
    let (live_turns, archived_turns) = merged.split_at(4);
    assert_history(live_turns);
    // Both databases order turns by `updated_at`, so the pairs line up. An archived
    // turn must be priced, dated, and attributed exactly as it was while live.
    for (live_turn, archived_turn) in live_turns.iter().zip(archived_turns) {
        assert_eq!(archived_turn.conversation_hash, "2");
        assert_eq!(archived_turn.session_name.as_deref(), Some("Deleted chat"));
        assert_eq!(archived_turn.role, live_turn.role);
        assert_eq!(archived_turn.model, live_turn.model);
        assert_eq!(archived_turn.date, live_turn.date);
        assert_eq!(archived_turn.project_hash, live_turn.project_hash);
        assert_eq!(
            archived_turn.stats.input_tokens,
            live_turn.stats.input_tokens
        );
        assert_eq!(
            archived_turn.stats.output_tokens,
            live_turn.stats.output_tokens
        );
        assert_eq!(
            archived_turn.stats.cache_read_tokens,
            live_turn.stats.cache_read_tokens
        );
        assert_eq!(archived_turn.stats.tool_calls, live_turn.stats.tool_calls);
        assert_eq!(archived_turn.stats.cost, live_turn.stats.cost);
        assert_ne!(archived_turn.global_hash, live_turn.global_hash);
    }
}

/// Archiving happens before deletion, so for a while every archived turn is also
/// live, and it must not be counted twice.
#[test]
fn turns_both_live_and_archived_are_counted_once() {
    let (_live_directory, live) = fixture(PiebaldSchema::TypedParts);
    archive_beside(&live, &live.path);

    assert_history(&parse_with_archive(&live));
}

/// A refresh rereads only the chats that changed, whichever way they changed.
#[test]
fn a_refresh_rereads_only_changed_chats() {
    for schema in [PiebaldSchema::Legacy, PiebaldSchema::TypedParts] {
        let (_directory, live) = fixture(schema);
        let execute = |sql| {
            Connection::open(&live.path)
                .unwrap()
                .execute_batch(sql)
                .unwrap()
        };
        execute(
            "INSERT INTO chats VALUES (2, 'Second', NULL, 1, '2026-05-02T12:00:00Z');
             INSERT INTO messages (id, parent_chat_id, role, created_at, updated_at) VALUES
                 (21, 2, 'user', '2026-05-02T12:00:00Z', '2026-05-02T12:00:00Z');",
        );
        // Load what changed since the last call, as (chat, message count) pairs.
        let mut known = HashMap::new();
        let mut refresh = || {
            let changed = PiebaldAnalyzer::new()
                .load_changed_sessions(&live, &known)
                .unwrap();
            let mut loaded: Vec<(String, usize)> = Vec::new();
            for id in changed.versions.keys() {
                let messages = changed.messages.iter();
                let count = messages.filter(|m| m.conversation_hash == *id).count();
                loaded.push((id.clone(), count));
            }
            known.retain(|id, _| !changed.removed.contains(id));
            known.extend(changed.versions);
            loaded.sort();
            (loaded, changed.removed)
        };
        let chat = |id: &str, messages| vec![(id.to_string(), messages)];

        assert_eq!(refresh().0, [chat("1", 4), chat("2", 1)].concat());
        assert_eq!(refresh(), (vec![], vec![]));

        execute("UPDATE messages SET updated_at = '2026-05-03T12:00:00.5Z' WHERE id = 21");
        assert_eq!(refresh(), (chat("2", 1), vec![]));

        execute("UPDATE chats SET title = 'Renamed' WHERE id = 2");
        assert_eq!(refresh(), (chat("2", 1), vec![]));

        // One bad timestamp loses that message, not the chat.
        execute("UPDATE messages SET updated_at = 'x' WHERE id = 2");
        assert_eq!(refresh(), (chat("1", 3), vec![]));

        execute("DELETE FROM messages WHERE id IN (1, 2)");
        assert_eq!(refresh(), (chat("1", 2), vec![]));

        // Piebald archives a chat's usage before deleting it, so nothing changes.
        archive_beside(&live, &live.path);
        execute("DELETE FROM messages WHERE parent_chat_id = 2; DELETE FROM chats WHERE id = 2");
        assert_eq!(refresh(), (vec![], vec![]));

        let archive = usage_archive_path(&live.path);
        std::fs::remove_file(&archive).unwrap();
        assert_eq!(refresh(), (vec![], vec!["2".to_string()]));

        // An archive whose messages can't be read is tried again once it's repaired.
        let (_deleted_directory, deleted) = fixture(PiebaldSchema::TypedParts);
        renumber_as_deleted_chat(&deleted);
        archive_beside(&live, &deleted.path);
        let repair = |sql| {
            Connection::open(&archive)
                .unwrap()
                .execute_batch(sql)
                .unwrap()
        };
        repair("ALTER TABLE tool_execution_context RENAME TO broken");
        assert_eq!(refresh(), (vec![], vec![]));
        repair("ALTER TABLE broken RENAME TO tool_execution_context");
        assert_eq!(refresh(), (chat("2", 4), vec![]));
    }
}

#[test]
fn an_unreadable_archive_is_skipped_without_hiding_live_usage() {
    let (_live_directory, live) = fixture(PiebaldSchema::TypedParts);
    std::fs::write(usage_archive_path(&live.path), b"not a database").unwrap();

    assert_history(&parse_with_archive(&live));
}

/// An archive still being written goes under another name and is renamed into
/// place, so nothing but the exact archive path is ever read: not a `.partial`
/// file, and not another database that happens to sit in the same folder.
#[test]
fn only_the_finished_archive_is_read() {
    let (_live_directory, live) = fixture(PiebaldSchema::TypedParts);
    let (_deleted_directory, deleted) = fixture(PiebaldSchema::TypedParts);
    renumber_as_deleted_chat(&deleted);
    let mut partial = usage_archive_path(&live.path).into_os_string();
    partial.push(".partial");
    std::fs::copy(&deleted.path, &partial).unwrap();
    std::fs::copy(&deleted.path, live.path.with_file_name("other.db")).unwrap();

    assert_history(&parse_with_archive(&live));
}

#[test]
fn a_missing_archive_adds_nothing() {
    let (_live_directory, live) = fixture(PiebaldSchema::TypedParts);
    assert!(!usage_archive_path(&live.path).exists());

    assert_history(&parse_with_archive(&live));
}

/// Integer message IDs (before the KSUID migration) can be reused once the newest
/// row is deleted. The archived turn and the newer live turn that took over its ID
/// are different turns, so both must survive the final deduplication.
#[test]
fn a_reused_message_id_does_not_hide_an_archived_turn() {
    let (_live_directory, live) = fixture(PiebaldSchema::TypedParts);
    let (_deleted_directory, deleted) = fixture(PiebaldSchema::TypedParts);
    renumber_as_deleted_chat(&deleted);
    // The deleted chat's last turn held ID 4 before the live chat's newest turn
    // was given it; only its creation time tells the two apart.
    Connection::open(&deleted.path)
        .unwrap()
        .execute_batch(
            "UPDATE messages SET id = 4, created_at = '2026-04-30T12:00:00Z' WHERE id = 14;",
        )
        .unwrap();
    archive_beside(&live, &deleted.path);

    let turns = deduplicate_turns(parse_with_archive(&live));

    assert_eq!(turns.len(), 8);
    let sharing_id = turns
        .iter()
        .filter(|turn| turn.local_hash.as_deref() == Some("4"))
        .count();
    assert_eq!(sharing_id, 2);
}

/// Move only workspace storage forward, leaving message and pricing fixtures
/// unchanged so the path migration cannot hide an accounting regression.
fn portable_workspace_fixture() -> (TempDir, DataSource) {
    let (directory, source) = ksuid_fixture();
    Connection::open(&source.path)
        .unwrap()
        .execute_batch(
            "ALTER TABLE projects DROP COLUMN directory;
         ALTER TABLE chats ADD COLUMN worktree_id TEXT;
         ALTER TABLE chats ADD COLUMN environment_id TEXT;
         CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT);
         INSERT INTO settings VALUES ('workspace.installation_id', 'this-installation');
         CREATE TABLE cross_device_project_paths (
             project_id TEXT, installation_id TEXT, path TEXT,
             UNIQUE(project_id, installation_id));
         CREATE TABLE project_worktrees (id TEXT PRIMARY KEY, project_id TEXT);
         CREATE TABLE cross_device_worktree_paths (
             worktree_id TEXT, installation_id TEXT, path TEXT,
             UNIQUE(worktree_id, installation_id));
         INSERT INTO cross_device_project_paths VALUES
             ('38MTKprojectKsuid0000000001', 'other-installation', '/other/computer'),
             ('38MTKprojectKsuid0000000001', 'this-installation', '/tmp/piebald-project');
         INSERT INTO project_worktrees VALUES ('checkout', '38MTKprojectKsuid0000000001');
         INSERT INTO cross_device_worktree_paths VALUES
             ('checkout', 'other-installation', '/other/checkout'),
             ('checkout', 'this-installation', '/tmp/checkout');",
        )
        .unwrap();
    (directory, source)
}

#[test]
fn portable_project_paths_preserve_history_and_identities() {
    let (_directory, source) = portable_workspace_fixture();
    assert_history(&PiebaldAnalyzer::new().parse_source(&source).unwrap());
}

/// Missing or foreign workspace bindings must not remove turns, change their
/// token counts, or substitute a different checkout's local path.
#[test]
fn portable_paths_respect_installation_checkout_and_environment() {
    let (_directory, source) = portable_workspace_fixture();
    let conn = Connection::open(&source.path).unwrap();
    // Each mutation keeps the same four real turns. A missing or remote path
    // must clear attribution, never remove usage or borrow another checkout.
    for (change, expected) in [
        (
            "UPDATE chats SET worktree_id = 'checkout'",
            Some("/tmp/checkout"),
        ),
        (
            "DELETE FROM cross_device_worktree_paths WHERE installation_id = 'this-installation'",
            None,
        ),
        (
            "UPDATE chats SET worktree_id = NULL, environment_id = 'ssh-target'",
            None,
        ),
        (
            "UPDATE chats SET environment_id = 'local'",
            Some("/tmp/piebald-project"),
        ),
        (
            "UPDATE chats SET environment_id = NULL; DELETE FROM settings",
            None,
        ),
        (
            "INSERT INTO settings VALUES ('workspace.installation_id', 'unmapped-installation')",
            None,
        ),
        (
            "UPDATE settings SET value = 'this-installation'; UPDATE chats SET worktree_id = 'missing'",
            None,
        ),
        (
            "UPDATE chats SET worktree_id = 'checkout'; UPDATE project_worktrees SET project_id = 'different-project'",
            None,
        ),
        (
            "UPDATE chats SET worktree_id = NULL; DELETE FROM cross_device_project_paths WHERE installation_id = 'this-installation'",
            None,
        ),
        ("UPDATE chats SET project_id = NULL", None),
    ] {
        conn.execute_batch(change).unwrap();
        let messages = PiebaldAnalyzer::new().parse_source(&source).unwrap();
        assert_eq!(messages.len(), 4, "{change}");
        assert!(
            messages
                .iter()
                .all(|message| message.project_path.as_deref() == expected),
            "{change}"
        );
        assert_eq!(messages[1].stats.input_tokens, 900, "{change}");
        assert_eq!(messages[1].stats.tool_calls, 2, "{change}");
    }
}

#[test]
fn portable_paths_without_workspace_metadata_keep_usage() {
    let (_directory, source) = portable_workspace_fixture();
    let conn = Connection::open(&source.path).unwrap();
    conn.execute_batch("DROP TABLE settings; DROP TABLE cross_device_project_paths; DROP TABLE cross_device_worktree_paths;").unwrap();
    let messages = PiebaldAnalyzer::new().parse_source(&source).unwrap();
    assert_eq!(messages.len(), 4);
    assert!(
        messages
            .iter()
            .all(|message| message.project_path.is_none())
    );
}

#[test]
fn portable_paths_merge_legacy_archives_without_changing_turn_identity() {
    let (_directory, source) = portable_workspace_fixture();
    let (_archive_directory, archive) = ksuid_fixture();
    archive_beside(&source, &archive.path);
    assert_history(&PiebaldAnalyzer::new().parse_source(&source).unwrap());
}

/// A trimmed archive may retain either half of workspace storage. Neither
/// incomplete pair may make its conversation history disappear during parsing.
#[test]
fn portable_archives_missing_either_worktree_table_keep_usage() {
    for missing in ["project_worktrees", "cross_device_worktree_paths"] {
        let (_directory, source) = portable_workspace_fixture();
        let conn = Connection::open(&source.path).unwrap();
        // This is a fixed fixture table name, never external SQL input.
        conn.execute_batch(&format!(
            "UPDATE chats SET worktree_id = 'checkout'; DROP TABLE {missing};"
        ))
        .unwrap();
        let messages = PiebaldAnalyzer::new().parse_source(&source).unwrap();
        assert_eq!(messages.len(), 4, "{missing}");
        assert!(
            messages
                .iter()
                .all(|message| message.project_path.is_none()),
            "{missing}"
        );
        assert_eq!(messages[1].stats.input_tokens, 900, "{missing}");
        assert_eq!(messages[1].stats.tool_calls, 2, "{missing}");
    }
}
