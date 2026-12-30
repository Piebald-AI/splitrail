//! Contribution caching for incremental updates.
//!
//! Provides memory-efficient caching strategies for different analyzer types:
//! - [`SingleMessageContribution`]: 32 bytes for 1-message-per-file analyzers (OpenCode)
//! - [`SingleSessionContribution`]: ~72 bytes for 1-session-per-file analyzers (most)
//! - [`MultiSessionContribution`]: ~100+ bytes for all-in-one-file analyzers (OpenCode SQLite)

mod multi_session;
mod single_message;
mod single_session;

pub use multi_session::MultiSessionContribution;
pub use single_message::SingleMessageContribution;
pub use single_session::SingleSessionContribution;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use dashmap::DashMap;
use xxhash_rust::xxh3::xxh3_64;

use crate::analyzer::SessionVersion;
use crate::types::{
    AnalyzerStatsView, CompactDate, DailyStats, ModelStats, SessionAggregate,
    SessionPeriodAggregate, TuiStats, resolve_model,
};

fn single_message_model_stats(
    contrib: &SingleMessageContribution,
    stats: TuiStats,
) -> Option<(String, ModelStats)> {
    let model = resolve_model(contrib.model?);
    Some((
        model.to_string(),
        ModelStats {
            model: model.to_string(),
            message_count: 1,
            input_tokens: stats.input_tokens,
            output_tokens: stats.output_tokens,
            reasoning_tokens: stats.reasoning_tokens,
            cached_tokens: stats.cached_tokens,
            cost: stats.cost(),
            tool_calls: stats.tool_calls,
            ..Default::default()
        },
    ))
}

fn merge_period_add<K: Ord + Clone>(
    dst: &mut BTreeMap<K, SessionPeriodAggregate>,
    src: &BTreeMap<K, SessionPeriodAggregate>,
) {
    for (period, activity) in src {
        let daily = dst.entry(period.clone()).or_default();
        daily.message_count = daily.message_count.saturating_add(activity.message_count);
        daily.ai_message_count = daily
            .ai_message_count
            .saturating_add(activity.ai_message_count);
        daily.stats += activity.stats;
        for &(model, count) in activity.models.iter() {
            daily.models.increment(model, count);
        }
        for (model, stats) in &activity.model_stats {
            daily
                .model_stats
                .entry(model.clone())
                .or_insert_with(|| crate::types::ModelStats::new(model.clone()))
                .add_model_stats(stats);
        }
    }
}

fn merge_period_subtract<K: Ord>(
    dst: &mut BTreeMap<K, SessionPeriodAggregate>,
    src: &BTreeMap<K, SessionPeriodAggregate>,
) {
    for (period, activity) in src {
        if let Some(daily) = dst.get_mut(period) {
            daily.message_count = daily.message_count.saturating_sub(activity.message_count);
            daily.ai_message_count = daily
                .ai_message_count
                .saturating_sub(activity.ai_message_count);
            daily.stats -= activity.stats;
            for &(model, count) in activity.models.iter() {
                daily.models.decrement(model, count);
            }
            for (model, stats) in &activity.model_stats {
                if let Some(existing) = daily.model_stats.get_mut(model) {
                    existing.sub_model_stats(stats);
                }
            }
            daily.model_stats.retain(|_, stats| stats.message_count > 0);
        }
    }
    dst.retain(|_, activity| activity.message_count > 0);
}

// ============================================================================
// PathHash - Cache key type
// ============================================================================

/// Newtype wrapper for xxh3 path hashes, used as cache keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PathHash(u64);

impl PathHash {
    /// Hash a path using xxh3 for cache key lookup.
    #[inline]
    pub fn new(path: &Path) -> Self {
        Self(xxh3_64(path.as_os_str().as_encoded_bytes()))
    }
}

/// Newtype wrapper for xxh3 session hashes, used to avoid String allocation for session lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct SessionHash(u64);

impl SessionHash {
    /// Hash a session/conversation ID string using xxh3.
    #[inline]
    pub fn from_str(s: &str) -> Self {
        Self(xxh3_64(s.as_bytes()))
    }
}

// ============================================================================
// ContributionStrategy - Analyzer categorization
// ============================================================================

/// Strategy for caching file contributions based on analyzer data structure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContributionStrategy {
    /// 1 file = 1 message (e.g., OpenCode)
    /// Uses `SingleMessageContribution` (32 bytes per file)
    SingleMessage,

    /// 1 file = 1 session = many messages (e.g., Claude Code, Cline, Copilot)
    /// Uses `SingleSessionContribution` (~72 bytes per file)
    SingleSession,

    /// 1 file = many sessions (e.g., OpenCode with SQLite)
    /// Uses `MultiSessionContribution` (~100+ bytes per file)
    MultiSession,

    /// Like `MultiSession`, for analyzers whose
    /// [`load_changed_sessions`](crate::analyzer::Analyzer::load_changed_sessions)
    /// rereads only the sessions that changed (e.g., Piebald). Caches just each
    /// session's version: the view already holds what the session added to it.
    SessionDatabase,
}

// ============================================================================
// ContributionCache - Unified cache wrapper
// ============================================================================

/// Unified cache for file contributions with strategy-specific storage.
/// Uses three separate DashMaps for type safety and memory efficiency.
pub struct ContributionCache {
    /// Cache for single-message-per-file analyzers (32 bytes per entry)
    single_message: DashMap<PathHash, SingleMessageContribution>,
    /// Cache for single-session-per-file analyzers (~72 bytes per entry)
    single_session: DashMap<PathHash, SingleSessionContribution>,
    /// Cache for multi-session-per-file analyzers (~100+ bytes per entry)
    multi_session: DashMap<PathHash, MultiSessionContribution>,
    /// The version of each session in the view, by session ID, for each database
    /// using [`ContributionStrategy::SessionDatabase`]
    pub session_versions: DashMap<PathHash, HashMap<String, SessionVersion>>,
}

impl Default for ContributionCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ContributionCache {
    /// Create a new empty contribution cache.
    pub fn new() -> Self {
        Self {
            single_message: DashMap::new(),
            single_session: DashMap::new(),
            multi_session: DashMap::new(),
            session_versions: DashMap::new(),
        }
    }

    /// Clear all caches.
    pub fn clear(&self) {
        self.single_message.clear();
        self.single_session.clear();
        self.multi_session.clear();
        self.session_versions.clear();
    }

    /// Shrink all caches to fit.
    pub fn shrink_to_fit(&self) {
        self.single_message.shrink_to_fit();
        self.single_session.shrink_to_fit();
        self.multi_session.shrink_to_fit();
    }

    // --- Single Message operations ---

    /// Insert a single-message contribution.
    #[inline]
    pub fn insert_single_message(&self, key: PathHash, contrib: SingleMessageContribution) {
        self.single_message.insert(key, contrib);
    }

    /// Get a single-message contribution.
    #[inline]
    pub fn get_single_message(&self, key: &PathHash) -> Option<SingleMessageContribution> {
        self.single_message.get(key).map(|r| *r)
    }

    /// Check whether another single-message contribution belongs to a session.
    pub fn contains_single_message_session(&self, session_hash: SessionHash) -> bool {
        self.single_message
            .iter()
            .any(|entry| entry.value().session_hash == session_hash)
    }

    // --- Single Session operations ---

    /// Insert a single-session contribution.
    #[inline]
    pub fn insert_single_session(&self, key: PathHash, contrib: SingleSessionContribution) {
        self.single_session.insert(key, contrib);
    }

    /// Get a single-session contribution.
    #[inline]
    pub fn get_single_session(&self, key: &PathHash) -> Option<SingleSessionContribution> {
        self.single_session.get(key).map(|r| r.clone())
    }

    /// Check whether another single-session contribution belongs to a session.
    pub fn contains_single_session(&self, session_hash: SessionHash) -> bool {
        self.single_session
            .iter()
            .any(|entry| entry.value().session_hash == session_hash)
    }

    // --- Multi Session operations ---

    /// Insert a multi-session contribution.
    #[inline]
    pub fn insert_multi_session(&self, key: PathHash, contrib: MultiSessionContribution) {
        self.multi_session.insert(key, contrib);
    }

    /// Get a multi-session contribution.
    #[inline]
    pub fn get_multi_session(&self, key: &PathHash) -> Option<MultiSessionContribution> {
        self.multi_session.get(key).map(|r| r.clone())
    }

    // --- Strategy-agnostic removal ---

    /// Try to remove a contribution from any cache, returning which type was found.
    /// Returns None if not found in any cache.
    pub fn remove_any(&self, key: &PathHash) -> Option<RemovedContribution> {
        // Nothing to subtract: the caller reloads the whole view when this returns
        // None. Versions left behind would make a database that comes back look
        // already loaded.
        self.session_versions.remove(key);
        if let Some((_, c)) = self.single_message.remove(key) {
            return Some(RemovedContribution::SingleMessage(c));
        }
        if let Some((_, c)) = self.single_session.remove(key) {
            return Some(RemovedContribution::SingleSession(c));
        }
        if let Some((_, c)) = self.multi_session.remove(key) {
            return Some(RemovedContribution::MultiSession(c));
        }
        None
    }
}

/// Result of removing a contribution from the cache.
pub enum RemovedContribution {
    SingleMessage(SingleMessageContribution),
    SingleSession(SingleSessionContribution),
    MultiSession(MultiSessionContribution),
}

// ============================================================================
// AnalyzerStatsView extensions for contribution operations
// ============================================================================

/// What `session` adds to each day's stats.
fn session_days(session: &SessionAggregate) -> impl Iterator<Item = DailyStats> {
    session.daily.iter().map(|(date, activity)| DailyStats {
        date: *date,
        user_messages: activity.message_count - activity.ai_message_count,
        ai_messages: activity.ai_message_count,
        conversations: u32::from(*date == session.date),
        models: activity
            .models
            .iter()
            .map(|&(model, count)| (resolve_model(model).to_string(), count))
            .collect(),
        stats: activity.stats,
        model_stats: activity.model_stats.clone(),
        apps: BTreeMap::new(),
    })
}

impl AnalyzerStatsView {
    /// Drop the sessions whose IDs are in `stale`, then add `fresh`, keeping the
    /// daily stats in step. A session's own daily activity says what it added, so
    /// nothing else has to be remembered to take it out again.
    pub fn replace_sessions(&mut self, stale: &HashSet<String>, fresh: Vec<SessionAggregate>) {
        let (old, mut sessions): (Vec<_>, Vec<_>) = std::mem::take(&mut self.session_aggregates)
            .into_iter()
            .partition(|session| stale.contains(&session.session_id));
        for day in old.iter().flat_map(session_days) {
            // A day left empty stays, like the empty days a full load fills in.
            if let Some(existing) = self.daily_stats.get_mut(&day.date.to_string()) {
                *existing -= &day;
            }
        }
        for day in fresh.iter().flat_map(session_days) {
            *self
                .daily_stats
                .entry(day.date.to_string())
                .or_insert_with(|| DailyStats {
                    date: day.date,
                    ..Default::default()
                }) += &day;
        }
        sessions.extend(fresh);
        sessions.sort_by_key(|session| session.first_timestamp);
        self.num_conversations = sessions.len() as u64;
        self.session_aggregates = sessions;
    }

    /// Add a single-message contribution to this view.
    pub fn add_single_message_contribution(&mut self, contrib: &SingleMessageContribution) {
        // Update daily stats
        let date = contrib.date();
        let date_str = date.to_string();
        let day_stats = self
            .daily_stats
            .entry(date_str)
            .or_insert_with(|| DailyStats {
                date,
                ..Default::default()
            });

        // Single message contributes to AI message count and stats
        if contrib.model.is_some() {
            day_stats.ai_messages += 1;
            day_stats.stats += contrib.to_tui_stats();
        }

        // Find session by hash and update
        if let Some(existing) = self.session_aggregates.iter_mut().find(|s| {
            SingleMessageContribution::hash_session_id(&s.session_id) == contrib.session_hash
        }) {
            let stats = contrib.to_tui_stats();
            existing.stats += stats;
            let daily = existing.daily.entry(date).or_default();
            let hourly = existing.hourly.entry(contrib.hour_key()).or_default();
            daily.message_count = daily.message_count.saturating_add(1);
            hourly.message_count = hourly.message_count.saturating_add(1);
            daily.stats += stats;
            hourly.stats += stats;
            if let Some(model) = contrib.model {
                daily.ai_message_count = daily.ai_message_count.saturating_add(1);
                hourly.ai_message_count = hourly.ai_message_count.saturating_add(1);
                existing.models.increment(model, 1);
                daily.models.increment(model, 1);
                hourly.models.increment(model, 1);
                if let Some((model, model_stats)) = single_message_model_stats(contrib, stats) {
                    hourly
                        .model_stats
                        .entry(model.clone())
                        .or_insert_with(|| ModelStats::new(model))
                        .add_model_stats(&model_stats);
                }
            }
        }
        // Note: We don't create new sessions here - they should already exist from initial load.
    }

    /// Subtract a single-message contribution from this view.
    pub fn subtract_single_message_contribution(&mut self, contrib: &SingleMessageContribution) {
        // Update daily stats
        let date_str = contrib.date().to_string();
        if let Some(day_stats) = self.daily_stats.get_mut(&date_str) {
            if contrib.model.is_some() {
                day_stats.ai_messages = day_stats.ai_messages.saturating_sub(1);
                day_stats.stats -= contrib.to_tui_stats();
            }

            // Remove if empty
            if day_stats.user_messages == 0
                && day_stats.ai_messages == 0
                && day_stats.conversations == 0
            {
                self.daily_stats.remove(&date_str);
            }
        }

        // Find session by hash and subtract
        if let Some(existing) = self.session_aggregates.iter_mut().find(|s| {
            SingleMessageContribution::hash_session_id(&s.session_id) == contrib.session_hash
        }) {
            let stats = contrib.to_tui_stats();
            existing.stats -= stats;
            if let Some(daily) = existing.daily.get_mut(&contrib.date()) {
                daily.message_count = daily.message_count.saturating_sub(1);
                daily.stats -= stats;
                if let Some(model) = contrib.model {
                    daily.ai_message_count = daily.ai_message_count.saturating_sub(1);
                    daily.models.decrement(model, 1);
                }
            }
            if let Some(hourly) = existing.hourly.get_mut(&contrib.hour_key()) {
                hourly.message_count = hourly.message_count.saturating_sub(1);
                hourly.stats -= stats;
                if let Some(model) = contrib.model {
                    hourly.ai_message_count = hourly.ai_message_count.saturating_sub(1);
                    hourly.models.decrement(model, 1);
                    if let Some((model, model_stats)) = single_message_model_stats(contrib, stats)
                        && let Some(existing) = hourly.model_stats.get_mut(&model)
                    {
                        existing.sub_model_stats(&model_stats);
                    }
                    hourly
                        .model_stats
                        .retain(|_, stats| stats.message_count > 0);
                }
            }
            if let Some(model) = contrib.model {
                existing.models.decrement(model, 1);
            }
            existing
                .daily
                .retain(|_, activity| activity.message_count > 0);
            existing
                .hourly
                .retain(|_, activity| activity.message_count > 0);
        }
    }

    /// Add a single-session contribution to this view.
    pub fn add_single_session_contribution(&mut self, contrib: &SingleSessionContribution) {
        // Update daily stats
        for (date, activity) in &contrib.daily {
            let day_stats =
                self.daily_stats
                    .entry(date.to_string())
                    .or_insert_with(|| DailyStats {
                        date: *date,
                        ..Default::default()
                    });
            day_stats.ai_messages += activity.ai_message_count;
            day_stats.stats += activity.stats;
            for &(model, count) in activity.models.iter() {
                *day_stats
                    .models
                    .entry(crate::types::resolve_model(model).to_string())
                    .or_insert(0) += count;
            }
            for (model, stats) in &activity.model_stats {
                day_stats
                    .model_stats
                    .entry(model.clone())
                    .or_insert_with(|| crate::types::ModelStats::new(model.clone()))
                    .add_model_stats(stats);
            }
            if *date != contrib.date {
                day_stats.conversations = day_stats.conversations.saturating_add(1);
            }
        }

        // Find session by hash and update
        if let Some(existing) = self.session_aggregates.iter_mut().find(|s| {
            SingleMessageContribution::hash_session_id(&s.session_id) == contrib.session_hash
        }) {
            existing.project_id = contrib.project_id.clone();
            existing.project_path = contrib.project_path.clone();
            existing.stats += contrib.stats;
            for &(model, count) in contrib.models.iter() {
                existing.models.increment(model, count);
            }
            merge_period_add(&mut existing.daily, &contrib.daily);
            merge_period_add(&mut existing.hourly, &contrib.hourly);
        }
    }

    /// Subtract a single-session contribution from this view.
    pub fn subtract_single_session_contribution(&mut self, contrib: &SingleSessionContribution) {
        // Update daily stats
        for (date, activity) in &contrib.daily {
            let date_str = date.to_string();
            if let Some(day_stats) = self.daily_stats.get_mut(&date_str) {
                day_stats.ai_messages = day_stats
                    .ai_messages
                    .saturating_sub(activity.ai_message_count);
                day_stats.stats -= activity.stats;
                for &(model, count) in activity.models.iter() {
                    let model = crate::types::resolve_model(model);
                    if let Some(existing) = day_stats.models.get_mut(model) {
                        *existing = existing.saturating_sub(count);
                    }
                }
                day_stats.models.retain(|_, count| *count > 0);
                for (model, stats) in &activity.model_stats {
                    if let Some(existing) = day_stats.model_stats.get_mut(model) {
                        existing.sub_model_stats(stats);
                    }
                }
                day_stats
                    .model_stats
                    .retain(|_, stats| stats.message_count > 0);
                if *date != contrib.date {
                    day_stats.conversations = day_stats.conversations.saturating_sub(1);
                }

                if day_stats.user_messages == 0
                    && day_stats.ai_messages == 0
                    && day_stats.conversations == 0
                {
                    self.daily_stats.remove(&date_str);
                }
            }
        }

        // Find session by hash and subtract
        if let Some(existing) = self.session_aggregates.iter_mut().find(|s| {
            SingleMessageContribution::hash_session_id(&s.session_id) == contrib.session_hash
        }) {
            existing.stats -= contrib.stats;
            for &(model, count) in contrib.models.iter() {
                existing.models.decrement(model, count);
            }
            merge_period_subtract(&mut existing.daily, &contrib.daily);
            merge_period_subtract(&mut existing.hourly, &contrib.hourly);
        }
    }

    /// Add a multi-session contribution to this view.
    pub fn add_multi_session_contribution(&mut self, contrib: &MultiSessionContribution) {
        // Add daily stats
        for (date, day_stats) in &contrib.daily_stats {
            *self
                .daily_stats
                .entry(date.clone())
                .or_insert_with(|| DailyStats {
                    date: CompactDate::from_str(date).unwrap_or_default(),
                    ..Default::default()
                }) += day_stats;
        }

        // Add session aggregates - merge if same session_id exists, otherwise append
        for new_session in &contrib.session_aggregates {
            if let Some(existing) = self
                .session_aggregates
                .iter_mut()
                .find(|s| s.session_id == new_session.session_id)
            {
                // Merge into existing session
                existing.stats += new_session.stats;
                for &(model, count) in new_session.models.iter() {
                    existing.models.increment(model, count);
                }
                merge_period_add(&mut existing.daily, &new_session.daily);
                merge_period_add(&mut existing.hourly, &new_session.hourly);
                if new_session.first_timestamp < existing.first_timestamp {
                    existing.first_timestamp = new_session.first_timestamp;
                    existing.date = new_session.date;
                }
                if existing.session_name.is_none() {
                    existing.session_name = new_session.session_name.clone();
                }
            } else {
                // New session
                self.session_aggregates.push(new_session.clone());
            }
        }

        self.num_conversations += contrib.conversation_count;

        // Keep sessions sorted by timestamp
        self.session_aggregates.sort_by_key(|s| s.first_timestamp);
    }

    /// Subtract a multi-session contribution from this view.
    pub fn subtract_multi_session_contribution(&mut self, contrib: &MultiSessionContribution) {
        // Subtract daily stats
        for (date, day_stats) in &contrib.daily_stats {
            if let Some(existing) = self.daily_stats.get_mut(date) {
                *existing -= day_stats;
                // Remove if empty
                if existing.user_messages == 0
                    && existing.ai_messages == 0
                    && existing.conversations == 0
                {
                    self.daily_stats.remove(date);
                }
            }
        }

        // Subtract session stats
        for old_session in &contrib.session_aggregates {
            if let Some(existing) = self
                .session_aggregates
                .iter_mut()
                .find(|s| s.session_id == old_session.session_id)
            {
                existing.stats -= old_session.stats;
                for &(model, count) in old_session.models.iter() {
                    existing.models.decrement(model, count);
                }
                merge_period_subtract(&mut existing.daily, &old_session.daily);
                merge_period_subtract(&mut existing.hourly, &old_session.hourly);
            }
        }

        self.num_conversations = self
            .num_conversations
            .saturating_sub(contrib.conversation_count);
    }
}

#[cfg(test)]
mod tests;
