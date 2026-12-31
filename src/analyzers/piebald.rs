//! Piebald analyzer - reads usage data from Piebald's SQLite database.
//!
//! <https://piebald.ai>
//!
//! Usage of chats that were permanently deleted from Piebald can survive in a
//! usage archive beside the database, which Splitrail reads together with the
//! live one; see [`usage_archive_path`].

use crate::analyzer::{Analyzer, ChangedSessions, DataSource, SessionVersion};
use crate::contribution_cache::ContributionStrategy;
use crate::models::{
    InputTokenSemantics, PromptTokens, ServiceTier, calculate_total_cost_for_service_tier_at,
    get_model_info, split_openai_prompt_tokens,
};
use crate::types::{Application, ConversationMessage, MessageRole, Stats};
use crate::utils::hash_text;
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub struct PiebaldAnalyzer;

impl PiebaldAnalyzer {
    pub fn new() -> Self {
        Self
    }
}

/// Get the path to Piebald's database file.
///
/// Cross-platform paths:
/// - Linux: $XDG_DATA_HOME/piebald/app.db or ~/.local/share/piebald/app.db
/// - macOS: ~/Library/Application Support/piebald/app.db
/// - Windows: %APPDATA%\piebald\app.db
fn get_piebald_db_path() -> Option<PathBuf> {
    dirs::data_dir().map(|data_dir| data_dir.join("piebald").join("app.db"))
}

/// Appended to a database's file name to name its usage archive, so Piebald's
/// `app.db` keeps the usage of its deleted chats in `app.db.usage-archive`.
const USAGE_ARCHIVE_SUFFIX: &str = ".usage-archive";

/// The usage archive of the Piebald database at `database`: the file beside it
/// named after it, with [`USAGE_ARCHIVE_SUFFIX`] appended.
///
/// This analyzer reads Piebald's database live, and permanently deleting a chat
/// erases its messages together with their token counts. Without an archive, a
/// deleted chat's usage would therefore vanish from every total, and if it had
/// not been uploaded yet it could never reach Splitrail Cloud.
///
/// An archive is a SQLite database in Piebald's own layout that holds only the
/// rows this analyzer reads (chats, messages, generations, tool-call markers, and
/// the profile, project, and `_ksuid_map` rows they reference) for the chats about
/// to be deleted. Because it is parsed by exactly the code that parses `app.db`,
/// an archived turn keeps the identity, date, project, and price it had while its
/// chat was live. Message text and tool output are not needed, so an archive can
/// leave them out.
///
/// The archive lives beside the database, not in Splitrail's own state directory,
/// because it is part of that database's history. Whatever copies, backs up or
/// moves `app.db` with its sidecars (`cp app.db*`, a backup job, a new machine)
/// carries the archive along. A copy of the database parsed elsewhere, such as a
/// test fixture or another installation, brings its own archive or none, and
/// never borrows this machine's. The name cannot collide with SQLite's own
/// sidecars (`-wal`, `-shm`, `-journal`), and Piebald never reads or writes the
/// file. Writers should build it under another name and rename it into place,
/// because it is read whenever the live database is parsed, so a new archive is
/// picked up on the next refresh.
fn usage_archive_path(database: &Path) -> PathBuf {
    let mut name = database.as_os_str().to_os_string();
    name.push(USAGE_ARCHIVE_SUFFIX);
    PathBuf::from(name)
}

/// Append archived turns that `messages`, parsed from the live database, lacks.
/// With `only`, just those chats' turns, by stable ID.
///
/// Turns are matched by `global_hash` (creation time plus stable message ID), the
/// key Splitrail Cloud deduplicates uploads by. A turn that is archived and still
/// live, as every archived turn is until its chat is deleted, is therefore counted
/// once, and it uploads under the same identity after deletion as before. The live
/// copy always wins: it is read first, and it is the newer record if the chat kept
/// working after it was archived.
///
/// No file at `archive` just means nothing has been archived. An archive that
/// cannot be read is reported and skipped. Failing the whole source instead would
/// hide every live Piebald turn because of one bad archive, a worse outcome than
/// leaving the archive uncounted.
fn merge_archive(
    mut messages: Vec<ConversationMessage>,
    archive: &Path,
    only: Option<&HashSet<String>>,
) -> Vec<ConversationMessage> {
    if !archive.is_file() {
        return messages;
    }
    match parse_database(archive, only) {
        Ok(archived) => {
            let mut seen: HashSet<String> = messages
                .iter()
                .map(|message| message.global_hash.clone())
                .collect();
            messages.extend(
                archived
                    .into_iter()
                    .filter(|message| seen.insert(message.global_hash.clone())),
            );
        }
        Err(error) => warn_unreadable_archive(archive, &error),
    }
    messages
}

fn warn_unreadable_archive(archive: &Path, error: &anyhow::Error) {
    crate::utils::warn_once(format!(
        "Skipping unreadable Piebald usage archive {}: {error:#}",
        archive.display()
    ));
}

/// Open Piebald's database in read-only mode.
fn open_piebald_db(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    let conn = Connection::open_with_flags(path, flags)?;

    // Set busy timeout to handle locked database (Piebald might be running)
    conn.busy_timeout(std::time::Duration::from_secs(5))?;

    Ok(conn)
}

/// Represents a chat from Piebald's database.
///
/// Piebald's primary keys were integers until its KSUID migration rewrote them
/// as TEXT. Both are read as strings so one code path serves every layout.
struct PiebaldChat {
    /// Native primary key, used only to join rows within this database.
    id: String,
    /// Identity exposed to Splitrail. See [`PiebaldLayout::stable_id_sql`].
    stable_id: String,
    title: Option<String>,
    model: Option<String>,
    project_directory: Option<String>,
}

/// Represents a message from Piebald's database.
struct PiebaldMessage {
    /// Native primary key, used only to join tool counts.
    id: String,
    /// Identity exposed to Splitrail. See [`PiebaldLayout::stable_id_sql`].
    stable_id: String,
    /// Native key of the owning chat.
    parent_chat_id: String,
    role: String,
    model: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    service_tier: Option<String>,
    openai_protocol: bool,
    created_at: String,
    updated_at: String,
}

/// Build the path projection and joins for the database's workspace layout.
///
/// Older databases and usage archives store `projects.directory` directly. Newer
/// databases keep paths per installation. Only this database's installation may
/// supply a local path: another computer's mapping, or a remote environment's
/// path, would incorrectly group usage with a directory on this computer.
/// Missing mappings leave the path NULL without dropping the chat's usage.
fn project_path_sql(conn: &Connection) -> Result<(String, String)> {
    let (legacy, projects, worktrees, settings, worktree_id, environment_id):
        (bool, bool, bool, bool, bool, bool) = conn.query_row(
        "SELECT
            EXISTS(SELECT 1 FROM pragma_table_info('projects') WHERE name = 'directory'),
            EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'cross_device_project_paths'),
            EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'cross_device_worktree_paths')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'project_worktrees'),
            EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'settings'),
            EXISTS(SELECT 1 FROM pragma_table_info('chats') WHERE name = 'worktree_id'),
            EXISTS(SELECT 1 FROM pragma_table_info('chats') WHERE name = 'environment_id')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
    )?;
    if legacy {
        return Ok((
            "p.directory".into(),
            "LEFT JOIN projects p ON p.id = c.project_id".into(),
        ));
    }
    // Some usage-only archives omit workspace storage. Do not require settings
    // or invent a path in that case; accounting must still include their turns.
    if !projects || !settings {
        return Ok(("NULL".into(), String::new()));
    }
    let mut joins = String::from(
        "LEFT JOIN cross_device_project_paths project_path
            ON project_path.project_id = c.project_id
            AND project_path.installation_id = (
                SELECT value FROM settings WHERE key = 'workspace.installation_id')",
    );
    let mut path = String::from("project_path.path");
    if worktree_id {
        // An explicitly selected checkout must never fall back to its project
        // root: that is a different directory. Validate project ownership too.
        // Usage-only archives may omit either worktree table, so the join is
        // available only when both exist; otherwise preserve usage with NULL.
        let worktree_path = if worktrees {
            joins.push_str(
                " LEFT JOIN project_worktrees path_worktree
                    ON path_worktree.id = c.worktree_id
                    AND path_worktree.project_id = c.project_id
                  LEFT JOIN cross_device_worktree_paths worktree_path
                    ON worktree_path.worktree_id = path_worktree.id
                    AND worktree_path.installation_id = (
                        SELECT value FROM settings WHERE key = 'workspace.installation_id')",
            );
            "worktree_path.path"
        } else {
            "NULL"
        };
        path = format!("CASE WHEN c.worktree_id IS NOT NULL THEN {worktree_path} ELSE {path} END");
    }
    if environment_id {
        // A remote absolute path is not a host filesystem path. Keep its usage,
        // but do not mislabel it with the host's mapping of the same project.
        path = format!(
            "CASE WHEN c.environment_id IS NULL OR c.environment_id = 'local' THEN {path} ELSE NULL END"
        );
    }
    Ok((path, joins))
}

/// Query all chats from the database.
fn query_chats(conn: &Connection, layout: PiebaldLayout) -> Result<Vec<PiebaldChat>> {
    let (stable_id, legacy_join) = layout.stable_id_sql("chats", "c");
    let (project_path, path_joins) = project_path_sql(conn)?;
    let sql = format!(
        "SELECT CAST(c.id AS TEXT), {stable_id}, c.title, c.model, {project_path}
         FROM chats c
         {path_joins}
         {legacy_join}
         ORDER BY c.created_at"
    );
    let mut stmt = conn.prepare(&sql)?;

    // Row errors propagate instead of being filtered out. Every value read here
    // is either TEXT-cast or nullable, so a conversion failure means the schema
    // changed under us. Skipping such rows one at a time is how a whole schema
    // migration once turned all Piebald history into a silent zero.
    let chats = stmt
        .query_map([], |row| {
            Ok(PiebaldChat {
                id: row.get(0)?,
                stable_id: row.get(1)?,
                title: row.get(2)?,
                model: row.get(3)?,
                project_directory: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;

    Ok(chats)
}

/// Where tool calls and per-message usage live: before or after Piebald's
/// typed-message-parts migration.
#[derive(Clone, Copy)]
enum PiebaldSchema {
    Legacy,
    TypedParts,
}

/// Where a message's OpenAI service tier can be recovered from.
#[derive(Clone, Copy)]
enum TierSource {
    /// Each message or generation pins a `generation_configs` row, whose
    /// per-engine override tables record the tier used for that turn.
    GenerationConfig,
    /// Piebald's generation-config fold dropped those configs and the per-turn
    /// `config_id`. Settings now live on profiles. A chat with its own settings
    /// points at a hidden profile it owns, so the chat's profile carries its
    /// effective tier. `message_generations.profile_id` is deliberately not
    /// used: it records the user-visible source profile, not that hidden clone,
    /// and it would miss every chat-specific tier. Per-turn tier history no longer
    /// exists in the database, so a chat's turns are all priced at its current tier,
    /// except where a generation records its own requested tier
    /// ([`PiebaldLayout::has_requested_service_tier`]), which wins for that row.
    /// That is deliberate, with two consequences: changing a profile's tier reprices
    /// earlier turns of every chat on it, including already-uploaded messages
    /// (same `global_hash`, new cost), and a chat that switched profiles is priced
    /// entirely at the one it uses now.
    ProfileSettings,
    /// Databases without any per-engine settings tables store no typed tier. A
    /// tier can reach the provider only as a custom request property on the
    /// profile (`custom_override_fields`, a JSON object), whose top-level keys
    /// Piebald merges into the request body verbatim, replacing anything it set
    /// itself. That object's `service_tier` is therefore exactly the tier that
    /// was requested.
    ///
    /// The chat's own profile is used for the same hidden-clone reason as
    /// [`TierSource::ProfileSettings`], with the same per-turn limitation. A
    /// database that moved here from typed settings did not carry their tiers over
    /// into custom properties, so turns that ran at another tier back then are now
    /// priced at the standard tier, already-uploaded ones included.
    ProfileCustomFields,
    /// None of the sources above exists, so the database records no tier at all
    /// and every turn is priced at the standard tier. A tier only adjusts pricing:
    /// a layout this analyzer does not know must not fail the whole source, which
    /// is what joining a table that is not there would do.
    Unrecorded,
}

/// Every independent schema feature the analyzer must adapt to. Piebald
/// migrates these in separate steps, so they are detected separately rather
/// than inferred from one another or from an application version.
#[derive(Clone, Copy)]
struct PiebaldLayout {
    parts: PiebaldSchema,
    tier_source: TierSource,
    /// Whether `_ksuid_map` exists. Piebald's KSUID migration rewrites integer
    /// primary keys as TEXT KSUIDs and retains this old-to-new map afterwards.
    has_ksuid_map: bool,
    /// Whether generations record the tier their own request asked for
    /// (`message_generations.requested_service_tier` plus
    /// `requested_service_tier_recorded`). Where a row has it, that per-turn fact
    /// replaces whatever [`TierSource`] would infer; see [`requested_tier_sql`].
    has_requested_service_tier: bool,
}

impl PiebaldLayout {
    /// Detect finalized storage rather than an application version. Piebald commits
    /// the additive schema before backfilling tools, so the generation table can
    /// coexist with authoritative legacy calls and an empty execution-context table.
    /// Keep legacy reads until finalization drops the old tool table atomically with
    /// the old message columns. This also covers a failed or in-progress backfill.
    /// SQL failures still propagate rather than being mistaken for an older schema.
    ///
    /// Each tier source is selected only when its own storage exists, never
    /// inferred from another source being absent. Treating "the newer tables are
    /// missing" as "this database is older" is how a database that had moved past
    /// every known source got joined against tables it dropped long before, which
    /// failed every read and hid all Piebald usage. Each pair of OpenAI settings
    /// tables is created and dropped together in one migration transaction, so
    /// checking one table implies the other, and a committed database never holds
    /// both typed sources. Custom properties become the source only once no typed
    /// storage remains, which keeps pricing unchanged for every layout that still
    /// has typed storage.
    fn detect(conn: &Connection) -> Result<Self> {
        let (
            typed_parts,
            profile_settings,
            generation_configs,
            custom_fields,
            has_ksuid_map,
            requested_tier_columns,
        ): (bool, bool, bool, bool, bool, bool) = conn.query_row(
            "SELECT
                 EXISTS(SELECT 1 FROM sqlite_master
                        WHERE type = 'table' AND name = 'message_generations')
                 AND NOT EXISTS(SELECT 1 FROM sqlite_master
                        WHERE type = 'table' AND name = 'message_part_tool_call'),
                 EXISTS(SELECT 1 FROM sqlite_master
                        WHERE type = 'table' AND name = 'profile_settings_openai_responses'),
                 EXISTS(SELECT 1 FROM sqlite_master
                        WHERE type = 'table' AND name = 'override_gen_cfg_data_openai_responses'),
                 EXISTS(SELECT 1 FROM pragma_table_info('profiles')
                        WHERE name = 'custom_override_fields'),
                 EXISTS(SELECT 1 FROM sqlite_master
                        WHERE type = 'table' AND name = '_ksuid_map'),
                 -- Piebald adds both columns in one migration, so the flag column
                 -- stands for the pair.
                 EXISTS(SELECT 1 FROM pragma_table_info('message_generations')
                        WHERE name = 'requested_service_tier_recorded')",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )?;
        Ok(Self {
            parts: if typed_parts {
                PiebaldSchema::TypedParts
            } else {
                PiebaldSchema::Legacy
            },
            tier_source: if profile_settings {
                TierSource::ProfileSettings
            } else if generation_configs {
                TierSource::GenerationConfig
            } else if custom_fields {
                TierSource::ProfileCustomFields
            } else {
                TierSource::Unrecorded
            },
            has_ksuid_map,
            // The columns live on `message_generations`, which only the typed-parts
            // query joins; a legacy layout reads usage from `messages` instead.
            has_requested_service_tier: typed_parts && requested_tier_columns,
        })
    }

    /// Return a SQL expression for the identity Splitrail exposes for `alias`,
    /// plus the join that expression needs (empty when none is needed).
    ///
    /// Rows created before Piebald's KSUID migration keep their old integer ID,
    /// recovered through `_ksuid_map`. That ID feeds `global_hash`, the key Splitrail
    /// Cloud deduplicates uploads by. With the KSUID instead, every historical
    /// message would get a new hash and be uploaded and counted a second time. It
    /// also keeps local hashes and session grouping continuous across the flip.
    /// Rows created after the flip have no mapping and use their KSUID. A KSUID
    /// never collides with an old ID, and `created_at` is hashed alongside anyway.
    fn stable_id_sql(self, table: &str, alias: &str) -> (String, String) {
        let native = format!("CAST({alias}.id AS TEXT)");
        if !self.has_ksuid_map {
            return (native, String::new());
        }
        // `table` and `alias` are fixed literals from this module, never input.
        let map = format!("{alias}_ksuid");
        (
            format!("COALESCE(CAST({map}.old_id AS TEXT), {native})"),
            format!(
                "LEFT JOIN _ksuid_map {map}
                        ON {map}.table_name = '{table}' AND {map}.new_id = {alias}.id"
            ),
        )
    }
}

/// The SQL tier expression for a layout whose generations record their requested
/// tier, given the expression `inferred` that [`TierSource`] would use alone.
///
/// Piebald's engines report the `service_tier` in each request body they send,
/// and the generation stores it with a flag saying it was recorded. That per-turn
/// fact is the reason the columns exist: a profile-based [`TierSource`] prices
/// every turn of a chat at the chat's *current* tier, so switching a chat to
/// priority repriced its earlier standard turns. A recorded row therefore uses its
/// own value, and a NULL there means the request carried no tier (standard), not
/// "unknown". Only rows nobody recorded (written before the columns existed, or by
/// an engine that never sends a tier) fall back to the inference.
///
/// `usage` is the generations alias, a fixed literal from this module.
fn requested_tier_sql(usage: &str, inferred: &str) -> String {
    format!(
        "CASE WHEN {usage}.requested_service_tier_recorded
              THEN {usage}.requested_service_tier
              ELSE {inferred}
         END"
    )
}

/// The provider recorded on this generation identifies its wire protocol. Older
/// Piebald releases stored the engine on the provider. Newer ones moved custom
/// engines into provider_config.generic_config and kept named presets on providers.
fn openai_protocol_sql(
    conn: &Connection,
    usage_table: &str,
    usage: &str,
) -> Result<(String, String)> {
    let (provider_id, preset, legacy_engine, generic_engine): (bool, bool, bool, bool) =
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = 'provider_id'),
                    EXISTS(SELECT 1 FROM pragma_table_info('providers') WHERE name = 'type'),
                    EXISTS(SELECT 1 FROM pragma_table_info('providers') WHERE name = 'engine_type'),
                    EXISTS(SELECT 1 FROM pragma_table_info('provider_config') WHERE name = 'generic_config')",
            [usage_table],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
    if !provider_id || !preset {
        return Ok((String::new(), "0".into()));
    }
    let mut join = format!("LEFT JOIN providers p ON p.id = {usage}.provider_id");
    let named = "p.type IN ('openai_api_key', 'openai_login', 'openai_custom', 'openrouter')";
    let is_openai = if legacy_engine {
        "p.engine_type IN ('openai', 'openai_completions', 'openai_responses')".into()
    } else if generic_engine {
        join.push_str(" LEFT JOIN provider_config pc ON pc.provider_id = p.id");
        format!("CASE WHEN json_valid(pc.generic_config)
                      THEN json_extract(pc.generic_config, '$.engine') IN ('openai_completions', 'openai_responses')
                      ELSE {named} END")
    } else {
        named.into()
    };
    Ok((join, format!("COALESCE(({is_openai}), 0)")))
}

/// Query the messages of the chats in `chat_ids`, a JSON array of native IDs, using
/// the matching layout. Keeps user messages without generation rows while excluding
/// non-conversational context containers.
fn query_messages(
    conn: &Connection,
    layout: PiebaldLayout,
    chat_ids: &str,
) -> Result<Vec<PiebaldMessage>> {
    // Generation metadata is one-to-one with assistant messages, not user
    // messages. Keep the outer join and the original message timestamps so
    // migration does not change deduplication identities or streaming dates.
    let (usage, usage_join, kind_filter) = match layout.parts {
        PiebaldSchema::TypedParts => (
            "g",
            "LEFT JOIN message_generations g ON g.message_id = m.id",
            "AND m.message_kind = 'normal'",
        ),
        PiebaldSchema::Legacy => ("m", "", ""),
    };
    // Each tier source contributes the joins it needs and the expression that
    // reads the tier through them. Only a source `detect` saw is ever joined.
    // For typed settings, Responses take precedence over Completions, as they
    // always have.
    let typed_tier = "COALESCE(responses.service_tier, completions.service_tier)";
    let (tier_joins, service_tier) = match layout.tier_source {
        TierSource::GenerationConfig => (
            format!(
                "LEFT JOIN override_gen_cfg_data_openai_responses responses
                        ON responses.gen_cfg_id = {usage}.config_id
                 LEFT JOIN override_gen_cfg_data_openai_completions completions
                        ON completions.gen_cfg_id = {usage}.config_id"
            ),
            typed_tier,
        ),
        TierSource::ProfileSettings => (
            "LEFT JOIN chats tier_chat ON tier_chat.id = m.parent_chat_id
             LEFT JOIN profile_settings_openai_responses responses
                    ON responses.profile_id = tier_chat.profile_id
             LEFT JOIN profile_settings_openai_completions completions
                    ON completions.profile_id = tier_chat.profile_id"
                .to_string(),
            typed_tier,
        ),
        TierSource::ProfileCustomFields => (
            "LEFT JOIN chats tier_chat ON tier_chat.id = m.parent_chat_id
             LEFT JOIN profiles tier_profile ON tier_profile.id = tier_chat.profile_id"
                .to_string(),
            // Custom properties are free-form, so read them defensively. The JSON
            // functions raise an error on malformed text, and an error here would
            // fail the whole query, so they run only inside a THEN branch, which
            // SQLite evaluates only after its WHEN holds. Nested CASEs make that
            // ordering explicit rather than relying on how an AND is evaluated.
            // Only a JSON string can name a tier: any other value yields NULL
            // (standard pricing) instead of failing the strict TEXT row read.
            "CASE WHEN json_valid(tier_profile.custom_override_fields) THEN
                 CASE json_type(tier_profile.custom_override_fields, '$.service_tier')
                     WHEN 'text' THEN
                         json_extract(tier_profile.custom_override_fields, '$.service_tier')
                 END
             END",
        ),
        TierSource::Unrecorded => (String::new(), "NULL"),
    };
    let service_tier = if layout.has_requested_service_tier {
        requested_tier_sql(usage, service_tier)
    } else {
        service_tier.to_string()
    };
    let usage_table = match layout.parts {
        PiebaldSchema::TypedParts => "message_generations",
        PiebaldSchema::Legacy => "messages",
    };
    let (protocol_join, openai_protocol) = openai_protocol_sql(conn, usage_table, usage)?;
    let (stable_id, legacy_join) = layout.stable_id_sql("messages", "m");
    // Unparented messages are chat or Launchpad drafts, not conversation turns.
    // Their NULL parent never matches a chat ID, so the filter leaves them out.
    let sql = format!(
        "SELECT CAST(m.id AS TEXT), {stable_id}, CAST(m.parent_chat_id AS TEXT), m.role,
                {usage}.model, {usage}.input_tokens, {usage}.output_tokens,
                {usage}.reasoning_tokens, {usage}.cache_read_tokens, {usage}.cache_write_tokens,
                {service_tier} AS service_tier,
                m.created_at, m.updated_at, {openai_protocol}
         FROM messages m
         {usage_join}
         {protocol_join}
         {tier_joins}
         {legacy_join}
         WHERE m.parent_chat_id IN (SELECT value FROM json_each(?1)) {kind_filter}
         ORDER BY m.updated_at"
    );
    let mut stmt = conn.prepare(&sql)?;

    // Strict, as in `query_chats`. IDs are TEXT-cast and usage columns are nullable;
    // `role`, `created_at`, and `updated_at` have been `NOT NULL` since Piebald's
    // initial schema. A failed conversion is therefore a schema change to surface.
    let messages = stmt
        .query_map([chat_ids], |row| {
            Ok(PiebaldMessage {
                id: row.get(0)?,
                stable_id: row.get(1)?,
                parent_chat_id: row.get(2)?,
                role: row.get(3)?,
                model: row.get(4)?,
                input_tokens: row.get(5)?,
                output_tokens: row.get(6)?,
                reasoning_tokens: row.get(7)?,
                cache_read_tokens: row.get(8)?,
                cache_write_tokens: row.get(9)?,
                service_tier: row.get(10)?,
                created_at: row.get(11)?,
                updated_at: row.get(12)?,
                openai_protocol: row.get(13)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;

    Ok(messages)
}

/// Query tool call counts per message of the chats in `chat_ids`, a JSON array.
///
/// Returns counts by the owning message's native ID. Typed tools share one
/// execution-context row per part; counting that row avoids enumerating subtype
/// tables and includes MCP, legacy, invalid, and still-streaming calls without
/// double counting results.
fn query_tool_call_counts(
    conn: &Connection,
    schema: PiebaldSchema,
    chat_ids: &str,
) -> Result<HashMap<String, u32>> {
    let sql = match schema {
        PiebaldSchema::Legacy => {
            "SELECT CAST(mp.parent_chat_message_id AS TEXT), COUNT(*) as tool_call_count
             FROM messages m
             JOIN message_parts mp ON mp.parent_chat_message_id = m.id
             JOIN message_part_tool_call tc ON tc.message_part_id = mp.id
             WHERE m.parent_chat_id IN (SELECT value FROM json_each(?1))
             GROUP BY mp.parent_chat_message_id"
        }
        PiebaldSchema::TypedParts => {
            "SELECT CAST(mp.parent_chat_message_id AS TEXT), COUNT(*) as tool_call_count
             FROM messages m
             JOIN message_parts mp ON mp.parent_chat_message_id = m.id
             JOIN tool_execution_context tc ON tc.message_part_id = mp.id
             WHERE mp.part_type = 'tool'
               AND m.parent_chat_id IN (SELECT value FROM json_each(?1))
             GROUP BY mp.parent_chat_message_id"
        }
    };
    let mut stmt = conn.prepare(sql)?;

    let counts = stmt
        .query_map([chat_ids], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;

    Ok(counts)
}

/// Parse a timestamp string from Piebald's database.
///
/// Piebald stores timestamps in RFC3339 format with timezone (e.g., "2025-12-10T15:55:48.819321712+00:00").
/// Returns None if the timestamp cannot be parsed.
fn parse_timestamp(ts: &str) -> Option<DateTime<Utc>> {
    // Piebald uses RFC3339 format exclusively
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn parse_service_tier(service_tier: Option<&str>) -> ServiceTier {
    match service_tier
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        // OpenAI names its premium low-latency tier `fast`, while older
        // records and Splitrail's provider-neutral enum use `priority`.
        // Treat both spellings as the same billing class so current Astra
        // traffic is not silently charged at the Standard rate.
        Some("fast" | "priority") => ServiceTier::Priority,
        Some("flex") => ServiceTier::Flex,
        Some("batch") => ServiceTier::Batch,
        _ => ServiceTier::Standard,
    }
}

fn model_uses_openai_token_semantics(model: Option<&str>, openai_protocol: bool) -> bool {
    model
        .and_then(get_model_info)
        .is_some_and(|info| match info.input_token_semantics {
            InputTokenSemantics::IncludesCacheRead => true,
            InputTokenSemantics::DependsOnProtocol => openai_protocol,
            InputTokenSemantics::ExcludesCache => false,
        })
}

/// Split a Piebald usage row into the buckets the cost calculator bills.
///
/// Rows for Anthropic-style models already store plain input, cache writes,
/// and cache reads separately. Rows for OpenAI-style models store the whole
/// prompt in `input_tokens`, so they go through [`split_openai_prompt_tokens`],
/// which also fills in the cache writes that ChatGPT-subscription providers
/// report as 0. Callers pass a NULL write count as 0, the same as that zero.
fn prompt_tokens(
    model: Option<&str>,
    openai_semantics: bool,
    service_tier: ServiceTier,
    date: DateTime<Utc>,
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
) -> PromptTokens {
    match model {
        Some(model) if openai_semantics => split_openai_prompt_tokens(
            model,
            service_tier,
            Some(date),
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
        ),
        _ => PromptTokens {
            input: input_tokens,
            cache_write: cache_write_tokens,
            cache_read: cache_read_tokens,
        },
    }
}

fn billable_output_tokens(
    openai_semantics: bool,
    output_tokens: u64,
    reasoning_tokens: u64,
) -> u64 {
    if openai_semantics {
        output_tokens.saturating_add(reasoning_tokens)
    } else {
        output_tokens
    }
}

/// Convert Piebald messages to splitrail's ConversationMessage format.
fn convert_messages(
    chats: &[PiebaldChat],
    messages: Vec<PiebaldMessage>,
    tool_call_counts: &HashMap<String, u32>,
) -> Vec<ConversationMessage> {
    // Build chat lookup map for O(1) access, keyed like `parent_chat_id`: by native ID.
    let chat_map: HashMap<&str, &PiebaldChat> = chats.iter().map(|c| (c.id.as_str(), c)).collect();
    let mut unparseable_timestamps = 0usize;

    let converted: Vec<ConversationMessage> = messages
        .into_iter()
        .filter_map(|msg| {
            // `messages.parent_chat_id` cascades on chat deletion and both queries
            // share one snapshot, so a miss here is not expected in practice.
            let chat = chat_map.get(msg.parent_chat_id.as_str())?;

            // Parse timestamp - use updated_at so that streaming updates are captured
            // (updated_at changes when tokens are added during streaming).
            // Unparseable rows are skipped but counted, so a future timestamp-format
            // change produces a warning rather than another silent drop to zero.
            let Some(date) = parse_timestamp(&msg.updated_at) else {
                unparseable_timestamps += 1;
                return None;
            };

            // Use project path from Piebald's projects table, falling back to "ungrouped" if not set.
            let project_hash = hash_text(chat.project_directory.as_deref().unwrap_or("ungrouped"));

            // Generate globally unique hash using created_at timestamp + message ID.
            // Use created_at (not updated_at) so the hash stays stable across token updates.
            // The timestamp has nanosecond precision which is unique per installation,
            // and combined with the message ID ensures no collisions across users.
            // NOTE: We cannot use just the ID because pre-KSUID IDs were local SQLite
            // autoincrements that start at 1 for every Piebald installation.
            // Stable IDs keep this formula's output unchanged for pre-KSUID rows.
            let conversation_hash = chat.stable_id.clone();
            let global_hash = hash_text(&format!("piebald_{}_{}", msg.created_at, msg.stable_id));

            // Determine role
            let role = match msg.role.to_lowercase().as_str() {
                "user" => MessageRole::User,
                _ => MessageRole::Assistant,
            };

            // Use per-message model (the model that actually generated this response),
            // falling back to chat-level model for older messages that may lack it.
            // Only set for assistant messages.
            let model_str = if role == MessageRole::Assistant {
                msg.model.clone().or_else(|| chat.model.clone())
            } else {
                None
            };

            // Map token stats
            let output_tokens = msg.output_tokens.unwrap_or(0) as u64;
            let reasoning_tokens = msg.reasoning_tokens.unwrap_or(0) as u64;
            let service_tier = parse_service_tier(msg.service_tier.as_deref());
            let openai_semantics =
                model_uses_openai_token_semantics(model_str.as_deref(), msg.openai_protocol);
            let prompt = prompt_tokens(
                model_str.as_deref(),
                openai_semantics,
                service_tier,
                date,
                msg.input_tokens.unwrap_or(0) as u64,
                msg.cache_read_tokens.unwrap_or(0) as u64,
                msg.cache_write_tokens.unwrap_or(0) as u64,
            );

            // Calculate cost using splitrail's model pricing. OpenAI-style reasoning tokens are
            // billed at the output rate, while remaining separate in display stats.
            let billable_output =
                billable_output_tokens(openai_semantics, output_tokens, reasoning_tokens);
            let cost = if let Some(ref model) = model_str {
                calculate_total_cost_for_service_tier_at(
                    model,
                    service_tier,
                    prompt.input,
                    billable_output,
                    prompt.cache_write,
                    prompt.cache_read,
                    Some(date),
                )
            } else {
                0.0
            };

            // Look up tool call count for this message
            let tool_calls = tool_call_counts.get(&msg.id).copied().unwrap_or(0);

            let stats = Stats {
                input_tokens: prompt.input,
                output_tokens,
                reasoning_tokens,
                cache_creation_tokens: prompt.cache_write,
                cache_read_tokens: prompt.cache_read,
                cached_tokens: prompt.cache_read + prompt.cache_write,
                cost,
                tool_calls,
                ..Default::default()
            };

            Some(ConversationMessage {
                application: Application::Piebald,
                date,
                project_hash,
                project_path: chat.project_directory.clone(),
                conversation_hash,
                local_hash: Some(msg.stable_id.clone()),
                global_hash,
                model: model_str,
                stats,
                is_tool_result: false,
                role,
                uuid: Some(msg.stable_id),
                session_name: chat.title.clone(),
            })
        })
        .collect();

    if unparseable_timestamps > 0 {
        eprintln!(
            "WARNING: skipped {unparseable_timestamps} Piebald message(s) with unparseable updated_at timestamps"
        );
    }
    converted
}

/// Collapse duplicate turns across everything parsed, keeping the first copy.
///
/// Identity is `global_hash` (creation time plus stable ID), not the stable ID
/// alone. Before Piebald's KSUID migration, message IDs were SQLite integer row
/// IDs, and unless a table declares `AUTOINCREMENT`, SQLite may give the newest
/// row's ID to the next insert once that row is deleted. A turn kept in an archive
/// and a later live turn can therefore share a stable ID while being different
/// turns, and deduplicating by ID would silently drop the archived one. Genuine
/// copies of one turn share their `global_hash`, so they still collapse. The TUI's
/// incremental updates already deduplicate by `global_hash`, so this also keeps
/// both paths in agreement.
fn deduplicate_turns(messages: Vec<ConversationMessage>) -> Vec<ConversationMessage> {
    crate::utils::deduplicate_by_global_hash(messages)
}

/// The state of every chat that has messages, by stable ID.
///
/// This reads each message's timestamp, but builds no messages, which is what
/// makes a full load slow. `chats` has no cheaper signal: its own timestamps
/// aren't updated while a reply streams in.
fn session_versions(path: &Path) -> Result<HashMap<String, SessionVersion>> {
    let mut conn = open_piebald_db(path)?;
    let tx = conn.transaction()?;
    let layout = PiebaldLayout::detect(&tx)?;
    let kind_filter = match layout.parts {
        PiebaldSchema::TypedParts => "AND message_kind = 'normal'",
        PiebaldSchema::Legacy => "",
    };
    let mut stmt = tx.prepare(&format!(
        "SELECT CAST(parent_chat_id AS TEXT), COUNT(*), MAX(updated_at) FROM messages
         WHERE parent_chat_id IS NOT NULL {kind_filter} GROUP BY parent_chat_id"
    ))?;
    let mut activity: HashMap<String, (u32, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?
        .collect::<rusqlite::Result<_>>()?;

    Ok(query_chats(&tx, layout)?
        .into_iter()
        .filter_map(|chat| {
            let (messages, last_change) = activity.remove(&chat.id)?;
            // Compared as text: a timestamp that can't be parsed only costs its own
            // message, not the chat.
            let version = SessionVersion {
                messages,
                last_change,
                name: chat.title,
                project_path: chat.project_directory,
            };
            Some((chat.stable_id, version))
        })
        .collect())
}

/// How many chats one thread reads at a time. Small enough that a few huge chats
/// don't leave the other threads idle, large enough that opening a connection for
/// each group costs little.
const CHATS_PER_READ: usize = 100;

/// Read the conversation turns of one Piebald database: the live `app.db`, or an
/// archive in the same layout (see [`usage_archive_path`]). With `only`, reads
/// just those chats, by stable ID.
///
/// Building a million messages takes several seconds on one core, so groups of
/// chats are read in parallel. A chat is always read whole by one thread.
fn parse_database(path: &Path, only: Option<&HashSet<String>>) -> Result<Vec<ConversationMessage>> {
    let conn = open_piebald_db(path)?;
    let mut chats = query_chats(&conn, PiebaldLayout::detect(&conn)?)?;
    if let Some(only) = only {
        chats.retain(|chat| only.contains(&chat.stable_id));
    }
    let groups: Vec<Vec<ConversationMessage>> = chats
        .par_chunks(CHATS_PER_READ)
        .map(|chats| parse_chats(path, chats))
        .collect::<Result<_>>()?;
    let mut messages: Vec<_> = groups.into_iter().flatten().collect();
    messages.par_sort_by_key(|message| message.date);
    Ok(messages)
}

/// Read every turn of `chats` over a connection of its own.
fn parse_chats(path: &Path, chats: &[PiebaldChat]) -> Result<Vec<ConversationMessage>> {
    let ids: Vec<&str> = chats.iter().map(|chat| chat.id.as_str()).collect();
    let ids = simd_json::to_string(&ids)?;
    let mut conn = open_piebald_db(path)?;
    // Pin schema detection and these chats' reads to one snapshot. Piebald may
    // migrate or stream new usage while Splitrail is running; mixing snapshots could
    // select a dropped table or combine usage and tool counts from different turns.
    // Other groups may see a slightly newer snapshot, which only means newer usage.
    // This is a deferred read transaction on a read-only connection, never a write.
    let tx = conn.transaction()?;
    let layout = PiebaldLayout::detect(&tx)?;
    let messages = query_messages(&tx, layout, &ids)?;
    let tool_call_counts = query_tool_call_counts(&tx, layout.parts, &ids)?;
    tx.commit()?;
    Ok(convert_messages(chats, messages, &tool_call_counts))
}

#[async_trait]
impl Analyzer for PiebaldAnalyzer {
    fn display_name(&self) -> &'static str {
        "Piebald"
    }

    fn get_data_glob_patterns(&self) -> Vec<String> {
        let mut patterns = Vec::new();

        if let Some(path) = get_piebald_db_path() {
            patterns.push(path.to_string_lossy().to_string());
        }

        patterns
    }

    fn discover_data_sources(&self) -> Result<Vec<DataSource>> {
        if let Some(path) = get_piebald_db_path()
            && path.exists()
        {
            return Ok(vec![DataSource { path }]);
        }
        Ok(Vec::new())
    }

    fn parse_source(&self, source: &DataSource) -> Result<Vec<ConversationMessage>> {
        let messages = parse_database(&source.path, None)?;
        // Archived turns join the live database's own parse instead of arriving
        // as extra sources. The TUI caches one contribution per source file and
        // replaces it when that file changes, so duplicates are only collapsed
        // within a file: a chat that is archived but not yet deleted would be
        // counted twice if its archive were a separate source. For the same
        // reason the watcher only treats `app.db` itself as data: the archive is
        // rewritten right before a deletion, and the deletion changes `app.db`.
        Ok(merge_archive(
            messages,
            &usage_archive_path(&source.path),
            None,
        ))
    }

    /// Changing a chat's profile reprices its older turns only once the chat gets
    /// another message or Splitrail restarts, because a version doesn't cover it.
    fn load_changed_sessions(
        &self,
        source: &DataSource,
        known: &HashMap<String, SessionVersion>,
    ) -> Result<ChangedSessions> {
        let archive = usage_archive_path(&source.path);
        // A deleted chat lives on in the archive. Live chats go in last, so they
        // win for a chat that's in both.
        let mut current = HashMap::new();
        if archive.is_file() {
            match session_versions(&archive) {
                Ok(archived) => current = archived,
                Err(error) => warn_unreadable_archive(&archive, &error),
            }
        }
        current.extend(session_versions(&source.path)?);

        let removed = known
            .keys()
            .filter(|id| !current.contains_key(*id))
            .cloned()
            .collect();
        current.retain(|id, version| known.get(id) != Some(version));
        // Versions are read before messages. A message that arrives in between makes
        // the version look old, so the next refresh rereads the chat.
        let changed: HashSet<String> = current.keys().cloned().collect();
        let messages = if changed.is_empty() {
            Vec::new()
        } else {
            let live = parse_database(&source.path, Some(&changed))?;
            merge_archive(live, &archive, Some(&changed))
        };
        // A chat that came back empty couldn't be read, because the archive is damaged
        // or Piebald changed its IDs in between. Leave it out, so it's tried again.
        let loaded: HashSet<&str> = messages
            .iter()
            .map(|message| message.conversation_hash.as_str())
            .collect();
        current.retain(|id, _| loaded.contains(id.as_str()));
        Ok(ChangedSessions {
            versions: current,
            messages,
            removed,
        })
    }

    fn parse_sources_parallel(&self, sources: &[DataSource]) -> Vec<ConversationMessage> {
        // The shared helper reports a source that fails to parse. Swallowing that
        // error would make an unsupported Piebald schema indistinguishable from
        // having no Piebald usage at all.
        let all_messages: Vec<ConversationMessage> = self
            .parse_sources_parallel_with_paths(sources)
            .into_iter()
            .flat_map(|(_, messages)| messages)
            .collect();
        deduplicate_turns(all_messages)
    }

    fn get_watch_directories(&self) -> Vec<PathBuf> {
        dirs::data_dir()
            .map(|data_dir| data_dir.join("piebald"))
            .filter(|d| d.is_dir())
            .into_iter()
            .collect()
    }

    fn is_valid_data_path(&self, path: &std::path::Path) -> bool {
        // Must be the app.db file
        path.is_file() && path.file_name().is_some_and(|n| n == "app.db")
    }

    // Piebald keeps every chat in one database and can tell which ones changed.
    fn contribution_strategy(&self) -> ContributionStrategy {
        ContributionStrategy::SessionDatabase
    }
}

#[cfg(test)]
#[path = "piebald_schema_tests.rs"]
mod schema_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_display_name() {
        let analyzer = PiebaldAnalyzer::new();
        assert_eq!(analyzer.display_name(), "Piebald");
    }

    #[test]
    fn test_discover_data_sources_no_panic() {
        let analyzer = PiebaldAnalyzer::new();
        let result = analyzer.discover_data_sources();
        assert!(result.is_ok());
    }

    #[test]
    fn test_get_stats_empty_sources() {
        let analyzer = PiebaldAnalyzer::new();
        let result = analyzer.get_stats_with_sources(Vec::new());
        assert!(result.is_ok());
        assert!(result.unwrap().messages.is_empty());
    }

    #[test]
    fn test_parse_service_tier_maps_known_values() {
        assert_eq!(parse_service_tier(Some("priority")), ServiceTier::Priority);
        assert_eq!(parse_service_tier(Some(" FAST ")), ServiceTier::Priority);
        assert_eq!(parse_service_tier(Some(" flex ")), ServiceTier::Flex);
        assert_eq!(parse_service_tier(Some("BATCH")), ServiceTier::Batch);
    }

    #[test]
    fn test_parse_service_tier_defaults_unknown_values_to_standard() {
        assert_eq!(parse_service_tier(None), ServiceTier::Standard);
        assert_eq!(parse_service_tier(Some("")), ServiceTier::Standard);
        assert_eq!(parse_service_tier(Some("scale")), ServiceTier::Standard);
    }

    #[test]
    fn test_convert_messages_uses_service_tier_pricing() {
        let chats = vec![PiebaldChat {
            id: "1".to_string(),
            stable_id: "1".to_string(),
            title: Some("Priority chat".to_string()),
            model: Some("gpt-5.4".to_string()),
            project_directory: Some("/tmp/project".to_string()),
        }];
        let messages = vec![PiebaldMessage {
            id: "10".to_string(),
            stable_id: "10".to_string(),
            parent_chat_id: "1".to_string(),
            role: "assistant".to_string(),
            model: Some("gpt-5.4".to_string()),
            input_tokens: Some(1_000_000),
            output_tokens: Some(1_000_000),
            reasoning_tokens: Some(100_000),
            cache_read_tokens: Some(0),
            cache_write_tokens: Some(0),
            service_tier: Some("priority".to_string()),
            openai_protocol: false,
            created_at: "2026-05-01T12:00:00Z".to_string(),
            updated_at: "2026-05-01T12:00:01Z".to_string(),
        }];
        let tool_call_counts = HashMap::new();

        let converted = convert_messages(&chats, messages, &tool_call_counts);

        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0].project_path.as_deref(), Some("/tmp/project"));
        assert_eq!(converted[0].stats.output_tokens, 1_000_000);
        assert_eq!(converted[0].stats.reasoning_tokens, 100_000);
        assert_eq!(converted[0].stats.cost, 38.0);
    }

    #[test]
    fn test_billable_output_tokens_includes_openai_reasoning() {
        assert_eq!(billable_output_tokens(true, 1_000, 300), 1_300);
    }

    #[test]
    fn test_billable_output_tokens_preserves_anthropic_output() {
        assert_eq!(billable_output_tokens(false, 1_000, 300), 1_000);
    }

    /// Convert one assistant row and return its stats. `input` is Piebald's
    /// raw `input_tokens`, which for OpenAI-style models is the whole prompt.
    fn convert_one_row(
        model: &str,
        updated_at: &str,
        input: i64,
        cache_read: i64,
        cache_write: Option<i64>,
        output: i64,
        reasoning: i64,
    ) -> Stats {
        let chats = vec![PiebaldChat {
            id: "1".to_string(),
            stable_id: "1".to_string(),
            title: None,
            model: Some(model.to_string()),
            project_directory: None,
        }];
        let messages = vec![PiebaldMessage {
            id: "10".to_string(),
            stable_id: "10".to_string(),
            parent_chat_id: "1".to_string(),
            role: "assistant".to_string(),
            model: Some(model.to_string()),
            input_tokens: Some(input),
            output_tokens: Some(output),
            reasoning_tokens: Some(reasoning),
            cache_read_tokens: Some(cache_read),
            cache_write_tokens: cache_write,
            service_tier: None,
            openai_protocol: false,
            created_at: updated_at.to_string(),
            updated_at: updated_at.to_string(),
        }];

        convert_messages(&chats, messages, &HashMap::new())
            .remove(0)
            .stats
    }

    fn split(model: &str, input: u64, cache_read: u64, cache_write: u64) -> PromptTokens {
        let date = parse_timestamp("2026-11-09T16:23:49Z").expect("valid timestamp");
        prompt_tokens(
            Some(model),
            model_uses_openai_token_semantics(Some(model), false),
            ServiceTier::Standard,
            date,
            input,
            cache_read,
            cache_write,
        )
    }

    /// The OpenAI-style split on real Piebald rows: GPT-5 and GPT-5.5 have no
    /// cache-write price, an OpenAI platform-API row reports its write, and a
    /// ChatGPT Pro row reports 0 and gets one derived.
    #[test]
    fn test_prompt_tokens_splits_openai_rows() {
        let no_writes = PromptTokens {
            input: 700,
            cache_write: 0,
            cache_read: 300,
        };
        assert_eq!(split("gpt-5", 1_000, 300, 0), no_writes);
        assert_eq!(split("gpt-5.5", 1_000, 300, 0), no_writes);

        let api_row = PromptTokens {
            input: 3,
            cache_write: 12_783,
            cache_read: 28_999,
        };
        assert_eq!(split("gpt-6.1-sol", 41_785, 28_999, 12_783), api_row);
        // A reported write that differs from the derived one is kept as reported.
        let r = split("gpt-6.1-sol", 1_000, 300, 200);
        assert_eq!((r.input, r.cache_write, r.cache_read), (500, 200, 300));

        let pro_row = PromptTokens {
            input: 3,
            cache_write: 236,
            cache_read: 868_480,
        };
        assert_eq!(split("gpt-6.1-sol", 868_719, 868_480, 0), pro_row);

        // A read larger than the prompt is clamped so the buckets add up.
        let clamped = PromptTokens {
            input: 0,
            cache_write: 0,
            cache_read: 100,
        };
        assert_eq!(split("gpt-5", 100, 300, 0), clamped);
    }

    /// A real Piebald DeepSeek row (through OpenRouter, Nov 26, 2026): input is
    /// the whole prompt with the cache hits inside it, the write count is NULL,
    /// and reasoning is stored apart from output. Only the 1,639 tokens past the
    /// cache are fresh input, and reasoning is billed as output.
    #[test]
    fn test_convert_messages_splits_deepseek_prompt() {
        // Saturday, so DeepSeek's half-price off-peak rate applies all day.
        let stats = convert_one_row(
            "deepseek/deepseek-v4-flash",
            "2026-11-21T12:00:00Z",
            36_711,
            35_072,
            None,
            227,
            468,
        );

        assert_eq!(stats.input_tokens, 1_639);
        assert_eq!(stats.cache_read_tokens, 35_072);
        assert_eq!(stats.cache_creation_tokens, 0);
        // ($0.30 x 1,639 + $0.006 x 35,072 + $1.20 x (227 + 468)) / 1M, halved.
        let expected = (0.30 * 1_639.0 + 0.006 * 35_072.0 + 1.20 * 695.0) / 1_000_000.0 * 0.5;
        assert!(
            (stats.cost - expected).abs() < 1e-12,
            "cost {} != {expected}",
            stats.cost
        );
    }

    #[test]
    fn test_prompt_tokens_preserves_anthropic_buckets() {
        let buckets = PromptTokens {
            input: 700,
            cache_write: 200,
            cache_read: 300,
        };
        assert_eq!(split("claude-sonnet-4-20250514", 700, 300, 200), buckets);
    }

    /// A real OpenAI platform-API row (GPT-6.1 Sol, Nov 1 2026). The reported
    /// write is the uncached prompt minus 3 tokens, so also billing the
    /// uncached prompt as plain input would charge those 12,783 tokens twice.
    #[test]
    fn test_convert_messages_bills_reported_openai_writes_once() {
        let stats = convert_one_row(
            "gpt-6.1-sol",
            "2026-11-01T17:20:39Z",
            41_785,
            28_999,
            Some(12_783),
            0,
            0,
        );

        assert_eq!(stats.input_tokens, 3);
        assert_eq!(stats.cache_creation_tokens, 12_783);
        assert_eq!(stats.cache_read_tokens, 28_999);
        // Short-prompt card: $2 input, $2.50 cache write, $0.10 cache read.
        let expected = (3.0 * 2.0 + 12_783.0 * 2.5 + 28_999.0 * 0.10) / 1_000_000.0;
        assert!((stats.cost - expected).abs() < 1e-9);
    }

    /// A real ChatGPT Pro row (GPT-6.1 Sol, Nov 9 2026) whose backend
    /// reported 0 cache writes. The derived 236-token write prices it as the
    /// API would. The 868,719-token prompt is past 272K, so every bucket uses
    /// the long-context card, and the 112 reasoning tokens bill as output.
    #[test]
    fn test_convert_messages_derives_writes_reported_as_zero() {
        let stats = convert_one_row(
            "gpt-6.1-sol",
            "2026-11-09T16:23:49Z",
            868_719,
            868_480,
            Some(0),
            64,
            112,
        );

        assert_eq!(stats.input_tokens, 3);
        assert_eq!(stats.cache_creation_tokens, 236);
        assert_eq!(stats.cache_read_tokens, 868_480);
        assert_eq!(stats.cached_tokens, 868_716);
        // Long-prompt card: $4 input, $5 cache write, $0.20 cache read, $15 output.
        let expected = (3.0 * 4.0 + 236.0 * 5.0 + 868_480.0 * 0.20 + 176.0 * 15.0) / 1_000_000.0;
        assert!((stats.cost - expected).abs() < 1e-9);
    }

    #[test]
    fn test_parse_timestamp_rfc3339() {
        let ts = "2025-12-10T14:30:00Z";
        let dt = parse_timestamp(ts).expect("should parse RFC3339 format");
        assert_eq!(dt.format("%Y-%m-%d").to_string(), "2025-12-10");
    }

    #[test]
    fn test_parse_timestamp_rfc3339_with_nanoseconds() {
        // This is Piebald's actual timestamp format
        let ts = "2025-12-10T15:55:48.819321712+00:00";
        let dt = parse_timestamp(ts).expect("should parse RFC3339 with nanoseconds");
        assert_eq!(dt.format("%Y-%m-%d").to_string(), "2025-12-10");
    }

    #[test]
    fn test_parse_timestamp_rfc3339_with_offset() {
        let ts = "2025-12-10T08:30:00-07:00";
        let dt = parse_timestamp(ts).expect("should parse RFC3339 with timezone offset");
        assert_eq!(dt.format("%Y-%m-%d").to_string(), "2025-12-10");
    }

    #[test]
    fn test_parse_timestamp_rejects_non_rfc3339() {
        // SQLite format is not supported
        assert!(parse_timestamp("2025-12-10 14:30:00").is_none());
        // Milliseconds without timezone is not supported
        assert!(parse_timestamp("2025-12-10 14:30:00.123").is_none());
        // Invalid format
        assert!(parse_timestamp("invalid-timestamp").is_none());
    }
}
