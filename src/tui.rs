pub mod logic;
#[cfg(test)]
mod tests;

use crate::config::TuiConfig;
use crate::models::is_model_estimated;
use crate::types::{
    AnalyzerStatsView, CompactDate, DailyStats, ModelCounts, ModelStats, MultiAnalyzerStatsView,
    SharedAnalyzerView, TuiStats, resolve_model,
};
use crate::utils::{
    NumberFormatOptions, format_date_for_display, format_number, format_number_fit,
};
use crate::watcher::{FileWatcher, RealtimeStatsManager, WatcherEvent};
use anyhow::Result;
use chrono::{Datelike, Local, NaiveDate};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::style::{Print, ResetColor, SetForegroundColor};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use crossterm::{ExecutableCommand, execute};
use logic::{
    SessionAggregate, aggregate_daily_stats_by_month, aggregate_daily_stats_by_week,
    aggregate_daily_stats_by_year, aggregate_session_stats_by_hour, date_matches_buffer,
    filtered_aggregate_keys, has_data_shared, is_empty_period,
};
use parking_lot::Mutex;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState, Tabs};
use ratatui::{Frame, Terminal};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Write, stdout};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};

#[derive(Debug, Clone)]
pub enum UploadStatus {
    None,
    Uploading {
        current: usize,
        total: usize,
        dots: usize,
    },
    Uploaded,
    Failed(String), // Include error message
    MissingApiToken,
    MissingServerUrl,
    MissingConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AggregateViewMode {
    Hourly,
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelUsageShareMetric {
    Tokens,
    Cost,
}

impl ModelUsageShareMetric {
    fn toggle(self) -> Self {
        match self {
            Self::Tokens => Self::Cost,
            Self::Cost => Self::Tokens,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Tokens => "Tokens",
            Self::Cost => "Cost",
        }
    }
}

impl AggregateViewMode {
    /// Parse the configured startup view (tui.default_view).
    fn from_config(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "hourly" | "hour" => Self::Hourly,
            "weekly" | "week" => Self::Weekly,
            "monthly" | "month" => Self::Monthly,
            "yearly" | "year" => Self::Yearly,
            _ => Self::Daily,
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Daily => Self::Weekly,
            Self::Weekly => Self::Monthly,
            Self::Monthly => Self::Yearly,
            Self::Yearly => Self::Hourly,
            Self::Hourly => Self::Daily,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeriodFilter {
    Hour { date: CompactDate, hour: u8 },
    Day(CompactDate),
    Week { iso_year: i32, iso_week: u32 },
    Month { year: u16, month: u8 },
    Year { year: u16 },
}

impl PeriodFilter {
    fn from_period_key(period: &str, aggregate_view_mode: AggregateViewMode) -> Option<Self> {
        match aggregate_view_mode {
            AggregateViewMode::Hourly => {
                let (date, hour) = period.split_once('T')?;
                Some(Self::Hour {
                    date: CompactDate::from_str(date)?,
                    hour: hour.parse().ok()?,
                })
            }
            AggregateViewMode::Daily => CompactDate::from_str(period).map(Self::Day),
            AggregateViewMode::Weekly => {
                let (year, week) = period.split_once("-W")?;
                Some(Self::Week {
                    iso_year: year.parse().ok()?,
                    iso_week: week.parse().ok()?,
                })
            }
            AggregateViewMode::Monthly => {
                let mut parts = period.split('-');
                Some(Self::Month {
                    year: parts.next()?.parse().ok()?,
                    month: parts.next()?.parse().ok()?,
                })
            }
            AggregateViewMode::Yearly => Some(Self::Year {
                year: period.parse().ok()?,
            }),
        }
    }

    fn matches_compact_date(self, date: CompactDate) -> bool {
        match self {
            Self::Hour {
                date: hour_date, ..
            } => hour_date == date,
            Self::Day(day) => day == date,
            Self::Week { iso_year, iso_week } => compact_date_to_naive(date)
                .map(|date| {
                    let week = date.iso_week();
                    week.year() == iso_year && week.week() == iso_week
                })
                .unwrap_or(false),
            Self::Month { year, month } => date.year() == year && date.month() == month,
            Self::Year { year } => date.year() == year,
        }
    }

    fn matches_hour_key(self, key: &str) -> bool {
        match self {
            Self::Hour { date, hour } => key == format!("{date}T{hour:02}"),
            _ => key
                .get(..10)
                .and_then(CompactDate::from_str)
                .is_some_and(|date| self.matches_compact_date(date)),
        }
    }

    fn display_key(self) -> String {
        match self {
            Self::Hour { date, hour } => format!("{date}T{hour:02}"),
            Self::Day(day) => day.to_string(),
            Self::Week { iso_year, iso_week } => format!("{iso_year:04}-W{iso_week:02}"),
            Self::Month { year, month } => format!("{year:04}-{month:02}"),
            Self::Year { year } => format!("{year:04}"),
        }
    }

    fn view_mode(self) -> AggregateViewMode {
        match self {
            Self::Hour { .. } => AggregateViewMode::Hourly,
            Self::Day(_) => AggregateViewMode::Daily,
            Self::Week { .. } => AggregateViewMode::Weekly,
            Self::Month { .. } => AggregateViewMode::Monthly,
            Self::Year { .. } => AggregateViewMode::Yearly,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatsViewMode {
    Aggregate,
    Session,
}

enum AggregateStatsData<'a> {
    Borrowed(&'a BTreeMap<String, DailyStats>),
    Owned(BTreeMap<String, DailyStats>),
}

impl AggregateStatsData<'_> {
    fn as_map(&self) -> &BTreeMap<String, DailyStats> {
        match self {
            Self::Borrowed(stats) => stats,
            Self::Owned(stats) => stats,
        }
    }
}

fn get_aggregate_stats<'a>(
    view: &'a AnalyzerStatsView,
    aggregate_view_mode: AggregateViewMode,
) -> AggregateStatsData<'a> {
    match aggregate_view_mode {
        AggregateViewMode::Hourly => AggregateStatsData::Owned(aggregate_session_stats_by_hour(
            &view.session_aggregates,
            view.analyzer_name.as_ref() == "All Tools",
        )),
        AggregateViewMode::Daily => AggregateStatsData::Borrowed(&view.daily_stats),
        AggregateViewMode::Weekly => {
            AggregateStatsData::Owned(aggregate_daily_stats_by_week(&view.daily_stats))
        }
        AggregateViewMode::Monthly => {
            AggregateStatsData::Owned(aggregate_daily_stats_by_month(&view.daily_stats))
        }
        AggregateViewMode::Yearly => {
            AggregateStatsData::Owned(aggregate_daily_stats_by_year(&view.daily_stats))
        }
    }
}

fn aggregate_total_rows(
    view: &AnalyzerStatsView,
    aggregate_view_mode: AggregateViewMode,
    hide_empty_periods: bool,
) -> usize {
    let visible_rows = filtered_aggregate_keys(
        get_aggregate_stats(view, aggregate_view_mode).as_map(),
        hide_empty_periods,
        false,
    )
    .len();
    visible_rows + 2
}

fn find_matching_aggregate_index(
    view: &AnalyzerStatsView,
    aggregate_view_mode: AggregateViewMode,
    buffer: &str,
    hide_empty_periods: bool,
    sort_reversed: bool,
) -> Option<usize> {
    let aggregate_stats = get_aggregate_stats(view, aggregate_view_mode);
    filtered_aggregate_keys(aggregate_stats.as_map(), hide_empty_periods, sort_reversed)
        .into_iter()
        .enumerate()
        .find(|(_, period)| date_matches_buffer(period, buffer))
        .map(|(index, _)| index)
}

fn aggregate_key_at(
    view: &AnalyzerStatsView,
    aggregate_view_mode: AggregateViewMode,
    index: usize,
    hide_empty_periods: bool,
    sort_reversed: bool,
) -> Option<String> {
    let aggregate_stats = get_aggregate_stats(view, aggregate_view_mode);
    filtered_aggregate_keys(aggregate_stats.as_map(), hide_empty_periods, sort_reversed)
        .into_iter()
        .nth(index)
}

fn filtered_session_count(view: &AnalyzerStatsView, period_filter: Option<PeriodFilter>) -> usize {
    period_filter
        .map(|filter| {
            view.session_aggregates
                .iter()
                .filter(|session| {
                    if matches!(filter, PeriodFilter::Hour { .. }) {
                        session
                            .hourly
                            .keys()
                            .any(|hour| filter.matches_hour_key(hour))
                    } else if session.daily.is_empty() {
                        filter.matches_compact_date(session.date)
                    } else {
                        session
                            .daily
                            .keys()
                            .any(|date| filter.matches_compact_date(*date))
                    }
                })
                .count()
        })
        .unwrap_or_else(|| view.session_aggregates.len())
}

fn sessions_for_period(
    sessions: &[SessionAggregate],
    period_filter: Option<PeriodFilter>,
) -> Vec<SessionAggregate> {
    let Some(filter) = period_filter else {
        return sessions.to_vec();
    };

    sessions
        .iter()
        .filter_map(|session| {
            if matches!(filter, PeriodFilter::Hour { .. }) {
                let mut filtered = SessionAggregate {
                    session_id: session.session_id.clone(),
                    first_timestamp: session.first_timestamp,
                    analyzer_name: Arc::clone(&session.analyzer_name),
                    stats: TuiStats::default(),
                    models: ModelCounts::new(),
                    project_id: session.project_id.clone(),
                    project_path: session.project_path.clone(),
                    session_name: session.session_name.clone(),
                    date: session.date,
                    daily: BTreeMap::new(),
                    hourly: BTreeMap::new(),
                };
                let activity = session
                    .hourly
                    .iter()
                    .find(|(hour, _)| filter.matches_hour_key(hour))?;
                filtered.stats = activity.1.stats;
                filtered.models = activity.1.models.clone();
                return Some(filtered);
            }

            if session.daily.is_empty() {
                return filter
                    .matches_compact_date(session.date)
                    .then(|| session.clone());
            }

            let mut filtered = SessionAggregate {
                session_id: session.session_id.clone(),
                first_timestamp: session.first_timestamp,
                analyzer_name: Arc::clone(&session.analyzer_name),
                stats: TuiStats::default(),
                models: ModelCounts::new(),
                project_id: session.project_id.clone(),
                project_path: session.project_path.clone(),
                session_name: session.session_name.clone(),
                date: session.date,
                daily: BTreeMap::new(),
                hourly: BTreeMap::new(),
            };

            let mut has_activity = false;
            for (date, activity) in &session.daily {
                if !filter.matches_compact_date(*date) {
                    continue;
                }
                has_activity = true;
                filtered.stats += activity.stats;
                for &(model, count) in activity.models.iter() {
                    filtered.models.increment(model, count);
                }
            }

            has_activity.then_some(filtered)
        })
        .collect()
}

fn model_name_matches(model: &str, filter: &str) -> bool {
    model.to_lowercase().contains(filter)
}

fn filter_model_counts(models: &ModelCounts, filter: &str) -> ModelCounts {
    let mut filtered = ModelCounts::new();
    for &(model, count) in models.iter() {
        if model_name_matches(resolve_model(model), filter) {
            filtered.increment(model, count);
        }
    }
    filtered
}

fn tui_stats_from_model_stats(stats: &ModelStats) -> TuiStats {
    let mut tui_stats = TuiStats {
        input_tokens: stats.input_tokens,
        output_tokens: stats.output_tokens,
        reasoning_tokens: stats.reasoning_tokens,
        cached_tokens: stats.cached_tokens,
        tool_calls: stats.tool_calls,
        ..Default::default()
    };
    tui_stats.set_cost(stats.cost);
    tui_stats
}

fn filter_session_period_by_model(
    activity: &mut crate::types::SessionPeriodAggregate,
    filter: &str,
) -> bool {
    let original_models = activity.models.clone();
    let original_stats = activity.stats;
    let original_ai_messages = activity.ai_message_count;
    let original_user_messages = activity.message_count.saturating_sub(original_ai_messages);
    activity.models = filter_model_counts(&activity.models, filter);
    activity
        .model_stats
        .retain(|model, _| model_name_matches(model, filter));
    activity.ai_message_count = activity.models.iter().map(|(_, count)| count).sum();
    activity.stats = TuiStats::default();
    for model_stats in activity.model_stats.values() {
        activity.stats += tui_stats_from_model_stats(model_stats);
    }

    let all_models_match = original_models
        .iter()
        .all(|(model, _)| model_name_matches(resolve_model(*model), filter));
    let modeled_messages: u32 = original_models.iter().map(|(_, count)| count).sum();
    if modeled_messages == original_ai_messages && all_models_match {
        activity.ai_message_count = original_ai_messages;
        activity.stats = original_stats;
    }
    activity.message_count = original_user_messages.saturating_add(activity.ai_message_count);

    activity.models.iter().next().is_some() || !activity.model_stats.is_empty()
}

fn filter_analyzer_view_by_model(
    view: &AnalyzerStatsView,
    model_filter: &str,
) -> AnalyzerStatsView {
    let filter = model_filter.trim().to_lowercase();
    if filter.is_empty() {
        return view.clone();
    }

    let session_aggregates: Vec<_> = view
        .session_aggregates
        .iter()
        .filter(|session| {
            session
                .models
                .iter()
                .any(|(model, _)| model_name_matches(resolve_model(*model), &filter))
        })
        .cloned()
        .map(|mut session| {
            session
                .hourly
                .retain(|_, activity| filter_session_period_by_model(activity, &filter));
            if session.daily.is_empty() {
                session.models = filter_model_counts(&session.models, &filter);
            } else {
                session.daily.retain(|_, activity| {
                    activity.models = filter_model_counts(&activity.models, &filter);
                    activity.models.iter().next().is_some()
                });

                session.models = ModelCounts::new();
                for activity in session.daily.values() {
                    for &(model, count) in activity.models.iter() {
                        session.models.increment(model, count);
                    }
                }
            }
            session
        })
        .collect();

    let mut daily_stats = BTreeMap::new();
    for (date, day_stats) in &view.daily_stats {
        let mut filtered_day = DailyStats {
            date: day_stats.date,
            user_messages: day_stats.user_messages,
            apps: day_stats.apps.clone(),
            ..Default::default()
        };

        for (model, count) in &day_stats.models {
            if model_name_matches(model, &filter) {
                filtered_day.models.insert(model.clone(), *count);
            }
        }
        filtered_day.ai_messages = filtered_day.models.values().copied().sum();

        for (model, model_stats) in &day_stats.model_stats {
            if !model_name_matches(model, &filter) {
                continue;
            }

            if !day_stats.models.contains_key(model) {
                filtered_day.ai_messages = filtered_day
                    .ai_messages
                    .saturating_add(model_stats.message_count);
            }
            filtered_day.stats += tui_stats_from_model_stats(model_stats);
            filtered_day
                .model_stats
                .insert(model.clone(), model_stats.clone());
        }

        if !filtered_day.models.is_empty() || !filtered_day.model_stats.is_empty() {
            let model_message_count: u32 = day_stats.models.values().copied().sum();
            let has_unmodeled_messages = model_message_count != day_stats.ai_messages;
            let all_models_match = day_stats
                .models
                .keys()
                .chain(day_stats.model_stats.keys())
                .all(|model| model_name_matches(model, &filter));
            let missing_models: Vec<_> = day_stats
                .models
                .keys()
                .filter(|model| !day_stats.model_stats.contains_key(*model))
                .collect();

            if !has_unmodeled_messages && all_models_match {
                filtered_day.ai_messages = day_stats.ai_messages;
                filtered_day.stats = day_stats.stats;
            } else if !has_unmodeled_messages
                && !missing_models.is_empty()
                && missing_models
                    .iter()
                    .all(|model| model_name_matches(model, &filter))
            {
                let mut unaccounted_stats = day_stats.stats;
                for model_stats in day_stats.model_stats.values() {
                    unaccounted_stats -= tui_stats_from_model_stats(model_stats);
                }
                filtered_day.stats += unaccounted_stats;
            }

            daily_stats.insert(date.clone(), filtered_day);
        }
    }

    for session in &session_aggregates {
        let dates: Vec<_> = if session.daily.is_empty() {
            vec![session.date]
        } else {
            session.daily.keys().copied().collect()
        };
        for date in dates {
            let date_str = date.to_string();
            let original_day = view.daily_stats.get(&date_str);
            let day_stats = daily_stats.entry(date_str).or_insert_with(|| DailyStats {
                date,
                apps: original_day
                    .map(|stats| stats.apps.clone())
                    .unwrap_or_default(),
                ..Default::default()
            });
            day_stats.conversations = day_stats.conversations.saturating_add(1);
        }
    }

    AnalyzerStatsView {
        daily_stats,
        num_conversations: session_aggregates.len() as u64,
        session_aggregates,
        analyzer_name: Arc::clone(&view.analyzer_name),
    }
}

fn filter_stats_by_model(
    stats: &[SharedAnalyzerView],
    model_filter: &str,
) -> Vec<SharedAnalyzerView> {
    if model_filter.trim().is_empty() {
        return stats.to_vec();
    }

    stats
        .iter()
        .map(|stats| {
            let filtered = filter_analyzer_view_by_model(&stats.read(), model_filter);
            Arc::new(parking_lot::RwLock::new(filtered))
        })
        .collect()
}

#[derive(Debug, Clone, Default)]
struct ProjectSummary {
    ids: BTreeSet<String>,
    path: String,
    paths: BTreeSet<String>,
    name: String,
    stats: TuiStats,
    sessions: u64,
    tools: BTreeMap<String, u32>,
    models: BTreeMap<String, u32>,
}

impl ProjectSummary {
    fn primary_id(&self) -> &str {
        self.ids
            .iter()
            .next()
            .map(String::as_str)
            .unwrap_or_default()
    }

    fn includes_session(&self, session: &SessionAggregate) -> bool {
        session
            .project_id
            .as_deref()
            .is_some_and(|id| self.ids.contains(id))
            || session
                .project_path
                .as_deref()
                .is_some_and(|path| self.paths.contains(path))
    }

    fn merge(&mut self, other: Self, path_exists: &mut HashMap<String, bool>) {
        self.ids.extend(other.ids);
        self.paths.extend(other.paths);
        self.stats += other.stats;
        self.sessions = self.sessions.saturating_add(other.sessions);
        for (tool, count) in other.tools {
            *self.tools.entry(tool).or_insert(0) += count;
        }
        for (model, count) in other.models {
            *self.models.entry(model).or_insert(0) += count;
        }
        self.prefer_path(&other.path, path_exists);
    }

    fn prefer_path(&mut self, candidate: &str, path_exists: &mut HashMap<String, bool>) {
        let current_exists = *path_exists
            .entry(self.path.clone())
            .or_insert_with(|| Path::new(&self.path).exists());
        let candidate_exists = *path_exists
            .entry(candidate.to_string())
            .or_insert_with(|| Path::new(candidate).exists());
        if (candidate_exists && !current_exists)
            || (candidate_exists == current_exists && candidate < self.path.as_str())
        {
            self.path = candidate.to_string();
            self.name = project_display_name(candidate);
        }
    }

    fn total_tokens(&self) -> u64 {
        self.stats
            .input_tokens
            .saturating_add(self.stats.output_tokens)
            .saturating_add(self.stats.cached_tokens)
    }

    fn matches(&self, filter: &str) -> bool {
        let filter = filter.trim().to_lowercase();
        filter.is_empty()
            || self.name.to_lowercase().contains(&filter)
            || self.path.to_lowercase().contains(&filter)
            || self
                .paths
                .iter()
                .any(|path| path.to_lowercase().contains(&filter))
            || self
                .tools
                .keys()
                .any(|tool| tool.to_lowercase().contains(&filter))
            || self
                .models
                .keys()
                .any(|model| model.to_lowercase().contains(&filter))
    }
}

fn project_display_name(path: &str) -> String {
    let path = Path::new(path);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.to_str().unwrap_or_default());
    path.parent()
        .and_then(Path::file_name)
        .and_then(|parent| parent.to_str())
        .filter(|parent| !parent.is_empty())
        .map(|parent| format!("{parent}/{name}"))
        .unwrap_or_else(|| name.to_string())
}

fn collect_project_summaries(stats: &[SharedAnalyzerView]) -> Vec<ProjectSummary> {
    let mut projects: Vec<ProjectSummary> = Vec::new();
    let mut path_exists = HashMap::new();

    for stats in stats {
        let view = stats.read();
        for session in &view.session_aggregates {
            let Some(path) = session.project_path.as_deref() else {
                continue;
            };
            let project_id = session.project_id.as_deref().unwrap_or(path);
            let mut matching: Vec<_> = projects
                .iter()
                .enumerate()
                .filter_map(|(index, project)| {
                    (project.ids.contains(project_id) || project.paths.contains(path))
                        .then_some(index)
                })
                .collect();
            let mut project = ProjectSummary {
                path: path.to_string(),
                name: project_display_name(path),
                ..Default::default()
            };
            for index in matching.drain(..).rev() {
                project.merge(projects.remove(index), &mut path_exists);
            }
            project.ids.insert(project_id.to_string());
            project.paths.insert(path.to_string());
            project.prefer_path(path, &mut path_exists);
            project.stats += session.stats;
            project.sessions = project.sessions.saturating_add(1);
            *project
                .tools
                .entry(view.analyzer_name.to_string())
                .or_insert(0) += 1;
            for &(model, count) in session.models.iter() {
                *project
                    .models
                    .entry(resolve_model(model).to_string())
                    .or_insert(0) += count;
            }
            projects.push(project);
        }
    }

    let mut display_name_counts = BTreeMap::new();
    for project in &projects {
        *display_name_counts
            .entry(project.name.clone())
            .or_insert(0u32) += 1;
    }
    for project in &mut projects {
        if display_name_counts.get(&project.name).copied().unwrap_or(0) > 1 {
            let hash = crate::utils::hash_text(&project.path);
            project.name = format!("{} [{}]", project.name, &hash[..6]);
        }
    }
    projects.sort_by(|left, right| {
        right
            .total_tokens()
            .cmp(&left.total_tokens())
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.path.cmp(&right.path))
    });
    projects
}

fn filter_analyzer_view_by_project(
    view: &AnalyzerStatsView,
    project: &ProjectSummary,
) -> AnalyzerStatsView {
    let session_aggregates: Vec<_> = view
        .session_aggregates
        .iter()
        .filter(|session| project.includes_session(session))
        .cloned()
        .collect();
    let mut daily_stats: BTreeMap<String, DailyStats> = BTreeMap::new();

    for session in &session_aggregates {
        for (date, activity) in &session.daily {
            let day = daily_stats
                .entry(date.to_string())
                .or_insert_with(|| DailyStats {
                    date: *date,
                    ..Default::default()
                });
            day.user_messages = day.user_messages.saturating_add(
                activity
                    .message_count
                    .saturating_sub(activity.ai_message_count),
            );
            day.ai_messages = day.ai_messages.saturating_add(activity.ai_message_count);
            day.stats += activity.stats;
            if *date == session.date {
                day.conversations = day.conversations.saturating_add(1);
            }
            for &(model, count) in activity.models.iter() {
                *day.models
                    .entry(resolve_model(model).to_string())
                    .or_insert(0) += count;
            }
            for (model, stats) in &activity.model_stats {
                day.model_stats
                    .entry(model.clone())
                    .or_insert_with(|| ModelStats::new(model.clone()))
                    .add_model_stats(stats);
            }
        }
    }

    AnalyzerStatsView {
        daily_stats,
        num_conversations: session_aggregates.len() as u64,
        session_aggregates,
        analyzer_name: Arc::clone(&view.analyzer_name),
    }
}

fn apply_stats_filters(
    stats: &[SharedAnalyzerView],
    project: Option<&ProjectSummary>,
    model_filter: &str,
) -> Vec<SharedAnalyzerView> {
    let project_filtered = match project {
        Some(project) => stats
            .iter()
            .filter_map(|stats| {
                let filtered = filter_analyzer_view_by_project(&stats.read(), project);
                (!filtered.session_aggregates.is_empty())
                    .then(|| Arc::new(parking_lot::RwLock::new(filtered)))
            })
            .collect(),
        None => stats.to_vec(),
    };
    filter_stats_by_model(&project_filtered, model_filter)
}

fn clamp_table_selection(table_state: &mut TableState, total_rows: usize) {
    if total_rows == 0 {
        table_state.select(None);
        return;
    }

    let selected = table_state.selected().unwrap_or(0);
    table_state.select(Some(selected.min(total_rows.saturating_sub(1))));
}

fn compact_date_to_naive(date: CompactDate) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(date.year() as i32, date.month() as u32, date.day() as u32)
}

fn format_month_for_display(month_key: &str) -> String {
    if month_key == "unknown" {
        return "Unknown".to_string();
    }

    let mut parts = month_key.split('-');
    let Some(year) = parts.next().and_then(|part| part.parse::<i32>().ok()) else {
        return month_key.to_string();
    };
    let Some(month) = parts.next().and_then(|part| part.parse::<u32>().ok()) else {
        return month_key.to_string();
    };

    if parts.next().is_some() {
        return month_key.to_string();
    }

    let formatted = format!("{month}/{year}");
    let today = Local::now().date_naive();

    if today.year() == year && today.month() == month {
        format!("{formatted}*")
    } else {
        formatted
    }
}

fn format_week_for_display(week_key: &str) -> String {
    if week_key == "unknown" {
        return "Unknown".to_string();
    }

    let Some((year, week)) = week_key.split_once("-W") else {
        return week_key.to_string();
    };
    let Some(year) = year.parse::<i32>().ok() else {
        return week_key.to_string();
    };
    let Some(week) = week.parse::<u32>().ok() else {
        return week_key.to_string();
    };

    let formatted = format!("{year}-W{week:02}");
    let current_week = Local::now().date_naive().iso_week();

    if current_week.year() == year && current_week.week() == week {
        format!("{formatted}*")
    } else {
        formatted
    }
}

fn format_year_for_display(year_key: &str) -> String {
    if year_key == "unknown" {
        return "Unknown".to_string();
    }

    let Some(year) = year_key.parse::<i32>().ok() else {
        return year_key.to_string();
    };

    if Local::now().year() == year {
        format!("{year}*")
    } else {
        year.to_string()
    }
}

fn format_aggregate_period_for_display(
    period: &str,
    aggregate_view_mode: AggregateViewMode,
) -> String {
    match aggregate_view_mode {
        AggregateViewMode::Hourly => {
            let Some((date, hour)) = period.split_once('T') else {
                return period.to_string();
            };
            format!("{} {hour}:00", format_date_for_display(date))
        }
        AggregateViewMode::Daily => format_date_for_display(period),
        AggregateViewMode::Weekly => format_week_for_display(period),
        AggregateViewMode::Monthly => format_month_for_display(period),
        AggregateViewMode::Yearly => format_year_for_display(period),
    }
}

struct UiState<'a> {
    table_states: &'a mut [TableState],
    _scroll_offset: usize,
    selected_tab: usize,
    aggregate_view_mode: AggregateViewMode,
    stats_view_mode: StatsViewMode,
    session_window_offsets: &'a mut [usize],
    session_period_filters: &'a mut [Option<PeriodFilter>],
    date_jump_active: bool,
    date_jump_buffer: &'a str,
    model_filter_active: bool,
    model_filter: &'a str,
    model_usage_share_metric: ModelUsageShareMetric,
    project_name: Option<&'a str>,
    sort_reversed: bool,
    hide_empty_periods: bool,
    show_totals: bool,
    quit_pending: bool,
    accent: Color,
    hidden_cols: &'a std::collections::HashSet<String>,
    color_costs: bool,
    show_header: bool,
    settings_warning: Option<&'a str>,
}

struct ProjectBrowserUiState<'a> {
    table_state: &'a mut TableState,
    filter: &'a str,
    filter_active: bool,
    accent: Color,
    show_header: bool,
    quit_pending: bool,
    settings_warning: Option<&'a str>,
}

/// Build the tab data shown in the TUI, prepending a synthetic "All Tools"
/// view ahead of the individual analyzer tabs.
pub(crate) fn build_display_stats(
    filtered_stats: &[SharedAnalyzerView],
) -> Vec<SharedAnalyzerView> {
    if filtered_stats.is_empty() {
        return Vec::new();
    }

    let mut combined_daily_stats = BTreeMap::new();
    let mut combined_sessions = Vec::new();
    let mut combined_conversations = 0u64;

    for stats in filtered_stats {
        let view = stats.read();
        combined_conversations += view.num_conversations;
        let app_name = view.analyzer_name.to_string();

        for (key, day_stats) in &view.daily_stats {
            let entry = combined_daily_stats
                .entry(key.clone())
                .or_insert_with(|| DailyStats {
                    date: day_stats.date,
                    ..DailyStats::default()
                });
            *entry += day_stats;
            // Record which app contributed this period (for the Apps column).
            if !is_empty_period(day_stats) {
                *entry.apps.entry(app_name.clone()).or_insert(0) += 1;
            }
        }

        combined_sessions.extend(view.session_aggregates.iter().cloned().map(|mut session| {
            let base_name = session
                .session_name
                .clone()
                .unwrap_or_else(|| session.session_id.clone());
            session.session_name = Some(format!("[{}] {}", session.analyzer_name, base_name));
            session
        }));
    }

    combined_sessions.sort_by_key(|session| session.first_timestamp);

    let mut display_stats = Vec::with_capacity(filtered_stats.len() + 1);
    display_stats.push(Arc::new(parking_lot::RwLock::new(AnalyzerStatsView {
        daily_stats: combined_daily_stats,
        session_aggregates: combined_sessions,
        num_conversations: combined_conversations,
        analyzer_name: Arc::from("All Tools"),
    })));
    display_stats.extend(filtered_stats.iter().cloned());
    display_stats
}

/// Column width for all token count columns (Cached, Input, Output, Total, Reasoning).
///
/// Width of 12 accommodates:
/// - All u32 per-day values without commas (max 10 digits: "4294967295")
/// - Most comma-formatted values (up to "999,999,999" = 11 chars)
/// - Most u64 total values without commas (up to 999 billion = 12 digits)
///
/// Values that still overflow (e.g. u64 totals with comma format) are handled
/// by `format_number_fit` which falls back to human-readable format.
const TOKEN_COL_WIDTH: u16 = 12;

/// Column width for conversation and tool-call counts.
///
/// Human-readable totals can require seven characters (for example, "204.92k").
/// Keeping both count columns at this width prevents right-aligned totals from
/// being clipped on the left.
const COUNT_COL_WIDTH: u16 = 7;

const APPS_COL_MIN_WIDTH: usize = 4;
const APPS_COL_MAX_WIDTH: usize = 32;
const MODELS_COL_MIN_WIDTH: usize = 6;
const MODELS_COL_MAX_WIDTH: usize = 48;

#[allow(clippy::too_many_arguments)]
pub fn run_tui(
    stats_receiver: watch::Receiver<MultiAnalyzerStatsView>,
    format_options: &NumberFormatOptions,
    tui_config: TuiConfig,
    upload_status: Arc<Mutex<UploadStatus>>,
    update_status: Arc<Mutex<crate::version_check::UpdateStatus>>,
    settings_warning: Option<String>,
    file_watcher: FileWatcher,
    mut stats_manager: RealtimeStatsManager,
) -> Result<()> {
    enable_raw_mode()?;
    stdout().execute(EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout());
    let mut terminal = Terminal::new(backend)?;

    let mut selected_tab = 0;
    let mut scroll_offset = 0;
    let mut aggregate_view_mode = AggregateViewMode::from_config(&tui_config.default_view);
    let mut stats_view_mode = StatsViewMode::Aggregate;

    let (watcher_tx, mut watcher_rx) = mpsc::unbounded_channel::<WatcherEvent>();

    tokio::spawn(async move {
        while let Some(event) = watcher_rx.recv().await {
            if let Err(e) = stats_manager.handle_watcher_event(event).await {
                eprintln!("Error handling watcher event: {e}");
            }
        }
        // Persist cache when TUI exits
        stats_manager.persist_cache();
    });

    let result = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(run_app(
            &mut terminal,
            stats_receiver,
            format_options,
            tui_config,
            &mut selected_tab,
            &mut scroll_offset,
            &mut aggregate_view_mode,
            &mut stats_view_mode,
            upload_status,
            update_status,
            settings_warning,
            file_watcher,
            watcher_tx,
        ))
    });

    disable_raw_mode()?;
    terminal.backend_mut().execute(LeaveAlternateScreen)?;
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_app(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    mut stats_receiver: watch::Receiver<MultiAnalyzerStatsView>,
    format_options: &NumberFormatOptions,
    tui_config: TuiConfig,
    selected_tab: &mut usize,
    scroll_offset: &mut usize,
    aggregate_view_mode: &mut AggregateViewMode,
    stats_view_mode: &mut StatsViewMode,
    upload_status: Arc<Mutex<UploadStatus>>,
    update_status: Arc<Mutex<crate::version_check::UpdateStatus>>,
    settings_warning: Option<String>,
    file_watcher: FileWatcher,
    watcher_tx: mpsc::UnboundedSender<WatcherEvent>,
) -> Result<()> {
    let mut table_states: Vec<TableState> = Vec::new();
    let mut session_window_offsets: Vec<usize> = Vec::new();
    let mut session_period_filters: Vec<Option<PeriodFilter>> = Vec::new();
    let mut date_jump_active = false;
    let mut date_jump_buffer = String::new();
    let mut model_filter_active = false;
    let mut model_filter = String::new();
    let mut model_filter_before_edit = String::new();
    let mut model_usage_share_metric = ModelUsageShareMetric::Tokens;
    let mut project_browser_active = false;
    let mut project_filter_active = false;
    let mut project_filter = String::new();
    let mut project_filter_before_edit = String::new();
    let mut selected_project: Option<ProjectSummary> = None;
    let mut project_table_state = TableState::default();
    project_table_state.select(Some(0));
    let mut sort_reversed = tui_config.reverse_sort_default;
    let mut hide_empty_periods = tui_config.hide_empty_periods;
    let mut show_totals = true;
    let mut quit_pending = false;
    // Appearance settings (constant for the session).
    let accent = parse_accent(&tui_config.accent_color);
    let color_costs = tui_config.color_costs;
    let show_header = tui_config.show_header;
    let hidden_cols: std::collections::HashSet<String> = tui_config
        .hidden_columns
        .iter()
        .map(|s| match s.trim().to_lowercase().as_str() {
            "inp" => "input".to_string(),
            "outp" => "output".to_string(),
            "reasoning" => "reason".to_string(),
            "conversations" | "conv" => "convs".to_string(),
            other => other.to_string(),
        })
        .collect();
    let mut current_stats = stats_receiver.borrow().clone();

    // Initialize table states for current stats
    update_table_states(&mut table_states, &current_stats, selected_tab);
    update_window_offsets(&mut session_window_offsets, &table_states.len());
    update_period_filters(&mut session_period_filters, &table_states.len());

    let mut needs_redraw = true;
    let mut last_upload_status = {
        let status = upload_status.lock();
        format!("{:?}", *status)
    };
    let mut last_update_status = {
        let status = update_status.lock();
        format!("{:?}", *status)
    };
    let mut dots_counter = 0; // Counter for dots animation (advance every 5 frames = 500ms)

    // Filter analyzer stats to only include those with data - calculate once and update when stats change
    // SharedAnalyzerView = Arc<RwLock<AnalyzerStatsView>> - clone is cheap (just Arc pointer)
    let mut available_stats: Vec<SharedAnalyzerView> = current_stats
        .analyzer_stats
        .iter()
        .filter(|stats| has_data_shared(stats))
        .cloned()
        .collect();
    let mut project_summaries = collect_project_summaries(&available_stats);
    let mut visible_projects: Vec<ProjectSummary> = project_summaries
        .iter()
        .filter(|project| project.matches(&project_filter))
        .cloned()
        .collect();
    let mut filtered_stats =
        apply_stats_filters(&available_stats, selected_project.as_ref(), &model_filter);
    let mut display_stats = build_display_stats(&filtered_stats);

    // Open on the configured default tab (matched by tool name; empty or
    // "All Tools" keeps the combined first tab).
    if !tui_config.default_tab.trim().is_empty()
        && let Some(idx) = display_stats.iter().position(|v| {
            v.read()
                .analyzer_name
                .as_ref()
                .eq_ignore_ascii_case(tui_config.default_tab.trim())
        })
    {
        *selected_tab = idx;
    }

    loop {
        // Check for update status changes
        let current_update_status = {
            let status = update_status.lock();
            format!("{:?}", *status)
        };
        if current_update_status != last_update_status {
            last_update_status = current_update_status;
            needs_redraw = true;
        }

        // Check for stats updates
        if stats_receiver.has_changed()? {
            current_stats = stats_receiver.borrow_and_update().clone();
            // Recalculate filtered stats only when stats change
            available_stats = current_stats
                .analyzer_stats
                .iter()
                .filter(|stats| has_data_shared(stats))
                .cloned()
                .collect();
            project_summaries = collect_project_summaries(&available_stats);
            visible_projects = project_summaries
                .iter()
                .filter(|project| project.matches(&project_filter))
                .cloned()
                .collect();
            clamp_table_selection(&mut project_table_state, visible_projects.len());
            filtered_stats =
                apply_stats_filters(&available_stats, selected_project.as_ref(), &model_filter);
            display_stats = build_display_stats(&filtered_stats);
            update_table_states(&mut table_states, &current_stats, selected_tab);
            update_window_offsets(&mut session_window_offsets, &table_states.len());
            update_period_filters(&mut session_period_filters, &table_states.len());

            needs_redraw = true;
        }

        // Check for file watcher events; hand off processing so UI thread stays responsive
        while let Some(watcher_event) = file_watcher.try_recv() {
            let _ = watcher_tx.send(watcher_event);
        }

        // Check if upload status has changed or advance dots animation
        let current_upload_status = {
            let mut status = upload_status.lock();
            // Advance dots animation for uploading status every 500ms (5 frames at 100ms)
            if let UploadStatus::Uploading {
                current: _,
                total: _,
                dots,
            } = &mut *status
            {
                // Always animate dots during upload
                dots_counter += 1;
                if dots_counter >= 5 {
                    *dots = (*dots + 1) % 4;
                    dots_counter = 0;
                    needs_redraw = true;
                }
            } else {
                // Reset counter when not uploading
                dots_counter = 0;
            }
            format!("{:?}", *status)
        };
        if current_upload_status != last_upload_status {
            last_upload_status = current_upload_status;
            needs_redraw = true;
        }

        // Only redraw if something has changed
        if needs_redraw {
            terminal.draw(|frame| {
                if project_browser_active {
                    let mut project_ui_state = ProjectBrowserUiState {
                        table_state: &mut project_table_state,
                        filter: &project_filter,
                        filter_active: project_filter_active,
                        accent,
                        show_header,
                        quit_pending,
                        settings_warning: settings_warning.as_deref(),
                    };
                    draw_project_browser(
                        frame,
                        &visible_projects,
                        format_options,
                        &mut project_ui_state,
                        &update_status.lock(),
                    );
                    return;
                }
                let selected_project_name = selected_project
                    .as_ref()
                    .map(|project| project.name.as_str());
                let mut ui_state = UiState {
                    table_states: &mut table_states,
                    _scroll_offset: *scroll_offset,
                    selected_tab: *selected_tab,
                    aggregate_view_mode: *aggregate_view_mode,
                    stats_view_mode: *stats_view_mode,
                    session_window_offsets: &mut session_window_offsets,
                    session_period_filters: &mut session_period_filters,
                    date_jump_active,
                    date_jump_buffer: &date_jump_buffer,
                    model_filter_active,
                    model_filter: &model_filter,
                    model_usage_share_metric,
                    project_name: selected_project_name,
                    sort_reversed,
                    hide_empty_periods,
                    show_totals,
                    quit_pending,
                    accent,
                    hidden_cols: &hidden_cols,
                    color_costs,
                    show_header,
                    settings_warning: settings_warning.as_deref(),
                };
                draw_ui(
                    frame,
                    &display_stats,
                    format_options,
                    &mut ui_state,
                    upload_status.clone(),
                    update_status.clone(),
                );
            })?;
            needs_redraw = false;
        }

        // Use a timeout to allow periodic refreshes for upload status updates
        if let Ok(event_available) = event::poll(Duration::from_millis(100)) {
            if !event_available {
                continue;
            }

            // Handle different event types
            let key = match event::read()? {
                Event::Key(key) if key.is_press() => key,
                Event::Resize(_, _) => {
                    // Terminal was resized, trigger redraw
                    needs_redraw = true;
                    continue;
                }
                _ => continue,
            };

            // Handle quitting. Esc is intentionally *not* a quit key; it acts as
            // a context-aware "go back"/cancel below.
            if !model_filter_active
                && !project_filter_active
                && matches!(key.code, KeyCode::Char('q'))
            {
                if tui_config.confirm_quit && !quit_pending {
                    quit_pending = true;
                    needs_redraw = true;
                    continue;
                }
                break;
            }
            // Any other key cancels a pending quit confirmation.
            if quit_pending {
                quit_pending = false;
                needs_redraw = true;
            }

            // Handle update notification dismissal
            if dismisses_update_notice(
                &key,
                model_filter_active,
                project_browser_active,
                project_filter_active,
            ) {
                let mut status = update_status.lock();
                if matches!(
                    *status,
                    crate::version_check::UpdateStatus::Available { .. }
                ) {
                    *status = crate::version_check::UpdateStatus::Dismissed;
                    needs_redraw = true;
                }
            }

            if project_filter_active {
                let mut filter_changed = false;
                match key.code {
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        project_filter.clear();
                        filter_changed = true;
                    }
                    KeyCode::Char(c)
                        if !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        project_filter.push(c);
                        filter_changed = true;
                    }
                    KeyCode::Backspace => {
                        project_filter.pop();
                        filter_changed = true;
                    }
                    KeyCode::Enter => {
                        project_filter = project_filter.trim().to_string();
                        project_filter_active = false;
                        filter_changed = true;
                    }
                    KeyCode::Esc => {
                        project_filter.clone_from(&project_filter_before_edit);
                        project_filter_active = false;
                        filter_changed = true;
                    }
                    _ => {}
                }

                if filter_changed {
                    visible_projects = project_summaries
                        .iter()
                        .filter(|project| project.matches(&project_filter))
                        .cloned()
                        .collect();
                    clamp_table_selection(&mut project_table_state, visible_projects.len());
                }
                needs_redraw = true;
                continue;
            }

            if project_browser_active {
                match key.code {
                    KeyCode::Char('/') => {
                        project_filter_before_edit.clone_from(&project_filter);
                        project_filter_active = true;
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        project_filter.clear();
                        visible_projects = project_summaries.clone();
                        clamp_table_selection(&mut project_table_state, visible_projects.len());
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        let selected = project_table_state.selected().unwrap_or(0);
                        if selected + 1 < visible_projects.len() {
                            project_table_state.select(Some(selected + 1));
                        }
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        let selected = project_table_state.selected().unwrap_or(0);
                        project_table_state.select(Some(selected.saturating_sub(1)));
                    }
                    KeyCode::Home => project_table_state.select(Some(0)),
                    KeyCode::End => {
                        project_table_state.select(visible_projects.len().checked_sub(1))
                    }
                    KeyCode::Enter => {
                        if let Some(project) = project_table_state
                            .selected()
                            .and_then(|index| visible_projects.get(index))
                        {
                            selected_project = Some(project.clone());
                            filtered_stats = apply_stats_filters(
                                &available_stats,
                                selected_project.as_ref(),
                                &model_filter,
                            );
                            display_stats = build_display_stats(&filtered_stats);
                            *selected_tab = 0;
                            *stats_view_mode = StatsViewMode::Aggregate;
                            table_states
                                .iter_mut()
                                .for_each(|state| state.select(Some(0)));
                            session_window_offsets.fill(0);
                            session_period_filters.fill(None);
                            project_browser_active = false;
                        }
                    }
                    KeyCode::Char('p') => project_browser_active = false,
                    KeyCode::Esc => {
                        project_browser_active = false;
                        if selected_project.take().is_some() {
                            filtered_stats =
                                apply_stats_filters(&available_stats, None, &model_filter);
                            display_stats = build_display_stats(&filtered_stats);
                            *selected_tab = 0;
                        }
                    }
                    _ => {}
                }
                needs_redraw = true;
                continue;
            }

            if model_filter_active {
                let mut filter_changed = false;
                match key.code {
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        model_filter.clear();
                        filter_changed = true;
                    }
                    KeyCode::Char(c)
                        if !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        model_filter.push(c);
                        filter_changed = true;
                    }
                    KeyCode::Backspace => {
                        model_filter.pop();
                        filter_changed = true;
                    }
                    KeyCode::Enter => {
                        model_filter = model_filter.trim().to_string();
                        model_filter_active = false;
                        filter_changed = true;
                    }
                    KeyCode::Esc => {
                        model_filter.clone_from(&model_filter_before_edit);
                        model_filter_active = false;
                        filter_changed = true;
                    }
                    _ => {}
                }

                if filter_changed {
                    filtered_stats = apply_stats_filters(
                        &available_stats,
                        selected_project.as_ref(),
                        &model_filter,
                    );
                    display_stats = build_display_stats(&filtered_stats);
                    session_window_offsets.fill(0);
                }
                needs_redraw = true;
                continue;
            }

            if matches!(key.code, KeyCode::Char('p')) {
                project_browser_active = true;
                let selected_index = selected_project.as_ref().and_then(|selected| {
                    visible_projects
                        .iter()
                        .position(|project| project.primary_id() == selected.primary_id())
                });
                project_table_state
                    .select(selected_index.or_else(|| (!visible_projects.is_empty()).then_some(0)));
                needs_redraw = true;
                continue;
            }

            // Only handle navigation keys if we have data (`display_stats` is non-empty).
            if display_stats.is_empty() {
                continue;
            }

            if date_jump_active {
                match key.code {
                    KeyCode::Char(c) if c.is_ascii_alphanumeric() || c == '-' || c == '/' => {
                        date_jump_buffer.push(c);
                        // Auto-jump to first matching date or month.
                        if let Some(current_stats) = display_stats.get(*selected_tab)
                            && let Some(table_state) = table_states.get_mut(*selected_tab)
                        {
                            let stats = current_stats.read();
                            if let Some(index) = find_matching_aggregate_index(
                                &stats,
                                *aggregate_view_mode,
                                &date_jump_buffer,
                                hide_empty_periods,
                                sort_reversed,
                            ) {
                                table_state.select(Some(index));
                            }
                        }
                        needs_redraw = true;
                    }
                    KeyCode::Backspace => {
                        date_jump_buffer.pop();
                        // Re-evaluate match after backspace
                        if let Some(current_stats) = display_stats.get(*selected_tab)
                            && let Some(table_state) = table_states.get_mut(*selected_tab)
                        {
                            let stats = current_stats.read();
                            if let Some(index) = find_matching_aggregate_index(
                                &stats,
                                *aggregate_view_mode,
                                &date_jump_buffer,
                                hide_empty_periods,
                                sort_reversed,
                            ) {
                                table_state.select(Some(index));
                            }
                        }
                        needs_redraw = true;
                    }
                    KeyCode::Enter | KeyCode::Esc => {
                        date_jump_active = false;
                        date_jump_buffer.clear();
                        needs_redraw = true;
                    }
                    _ => {}
                }
                continue;
            }

            match key.code {
                KeyCode::Left | KeyCode::Char('h') if *selected_tab > 0 => {
                    *selected_tab -= 1;

                    if let StatsViewMode::Session = *stats_view_mode
                        && let Some(table_state) = table_states.get_mut(*selected_tab)
                        && let Some(view) = display_stats.get(*selected_tab)
                    {
                        let view = view.read();
                        let target_len = filtered_session_count(
                            &view,
                            session_period_filters.get(*selected_tab).copied().flatten(),
                        );
                        if target_len > 0 {
                            table_state.select(Some(target_len.saturating_sub(1)));
                        }
                    }

                    needs_redraw = true;
                }
                KeyCode::Right | KeyCode::Char('l')
                    if *selected_tab < display_stats.len().saturating_sub(1) =>
                {
                    *selected_tab += 1;

                    if let StatsViewMode::Session = *stats_view_mode
                        && let Some(table_state) = table_states.get_mut(*selected_tab)
                        && let Some(view) = display_stats.get(*selected_tab)
                    {
                        let view = view.read();
                        let target_len = filtered_session_count(
                            &view,
                            session_period_filters.get(*selected_tab).copied().flatten(),
                        );
                        if target_len > 0 {
                            table_state.select(Some(target_len.saturating_sub(1)));
                        }
                    }

                    needs_redraw = true;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(table_state) = table_states.get_mut(*selected_tab)
                        && let Some(selected) = table_state.selected()
                    {
                        match *stats_view_mode {
                            StatsViewMode::Aggregate => {
                                if let Some(current_stats) = display_stats.get(*selected_tab) {
                                    let view = current_stats.read();
                                    let data_rows = aggregate_total_rows(
                                        &view,
                                        *aggregate_view_mode,
                                        hide_empty_periods,
                                    )
                                    .saturating_sub(2);
                                    let last_row = if data_rows > 0 { data_rows + 1 } else { 1 };

                                    if selected < last_row {
                                        table_state.select(Some(
                                            if data_rows > 0
                                                && selected == data_rows.saturating_sub(1)
                                            {
                                                selected + 2
                                            } else {
                                                selected + 1
                                            },
                                        ));
                                        needs_redraw = true;
                                    }
                                }
                            }
                            StatsViewMode::Session => {
                                let filtered_len = display_stats
                                    .get(*selected_tab)
                                    .map(|view| {
                                        let v = view.read();
                                        filtered_session_count(
                                            &v,
                                            session_period_filters
                                                .get(*selected_tab)
                                                .copied()
                                                .flatten(),
                                        )
                                    })
                                    .unwrap_or(0);

                                if filtered_len > 0 && selected < filtered_len.saturating_add(1) {
                                    // sessions: 0..len-1, separator: len, totals: len+1
                                    table_state.select(Some(
                                        if selected == filtered_len.saturating_sub(1) {
                                            selected + 2
                                        } else {
                                            selected + 1
                                        },
                                    ));
                                    needs_redraw = true;
                                }
                            }
                        }
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if let Some(table_state) = table_states.get_mut(*selected_tab)
                        && let Some(selected) = table_state.selected()
                        && selected > 0
                    {
                        match *stats_view_mode {
                            StatsViewMode::Aggregate => {
                                if let Some(current_stats) = display_stats.get(*selected_tab) {
                                    let view = current_stats.read();
                                    let data_rows = aggregate_total_rows(
                                        &view,
                                        *aggregate_view_mode,
                                        hide_empty_periods,
                                    )
                                    .saturating_sub(2);
                                    table_state.select(Some(selected.saturating_sub(
                                        if data_rows > 0 && selected == data_rows + 1 {
                                            2
                                        } else {
                                            1
                                        },
                                    )));
                                    needs_redraw = true;
                                }
                            }
                            StatsViewMode::Session => {
                                let filtered_len = display_stats
                                    .get(*selected_tab)
                                    .map(|view| {
                                        let v = view.read();
                                        filtered_session_count(
                                            &v,
                                            session_period_filters
                                                .get(*selected_tab)
                                                .copied()
                                                .flatten(),
                                        )
                                    })
                                    .unwrap_or(0);

                                // sessions: 0..len-1, separator: len, totals: len+1
                                table_state.select(Some(selected.saturating_sub(
                                    if selected == filtered_len.saturating_add(1) {
                                        2
                                    } else {
                                        1
                                    },
                                )));
                                needs_redraw = true;
                            }
                        }
                    }
                }
                KeyCode::Home => {
                    if let Some(table_state) = table_states.get_mut(*selected_tab) {
                        table_state.select(Some(0));
                        needs_redraw = true;
                    }
                }
                KeyCode::End => {
                    if let Some(table_state) = table_states.get_mut(*selected_tab) {
                        match *stats_view_mode {
                            StatsViewMode::Aggregate => {
                                if let Some(current_stats) = display_stats.get(*selected_tab) {
                                    let view = current_stats.read();
                                    let total_rows = aggregate_total_rows(
                                        &view,
                                        *aggregate_view_mode,
                                        hide_empty_periods,
                                    );
                                    table_state.select(Some(total_rows.saturating_sub(1)));
                                    needs_redraw = true;
                                }
                            }
                            StatsViewMode::Session => {
                                let filtered_len = display_stats
                                    .get(*selected_tab)
                                    .map(|view| {
                                        let v = view.read();
                                        filtered_session_count(
                                            &v,
                                            session_period_filters
                                                .get(*selected_tab)
                                                .copied()
                                                .flatten(),
                                        )
                                    })
                                    .unwrap_or(0);

                                if filtered_len > 0 {
                                    let total_rows = filtered_len + 2;
                                    table_state.select(Some(total_rows.saturating_sub(1)));
                                    needs_redraw = true;
                                }
                            }
                        }
                    }
                }
                KeyCode::PageDown => {
                    if let Some(table_state) = table_states.get_mut(*selected_tab)
                        && let Some(selected) = table_state.selected()
                    {
                        match *stats_view_mode {
                            StatsViewMode::Aggregate => {
                                if let Some(current_stats) = display_stats.get(*selected_tab) {
                                    let view = current_stats.read();
                                    let total_rows = aggregate_total_rows(
                                        &view,
                                        *aggregate_view_mode,
                                        hide_empty_periods,
                                    );
                                    let new_selected =
                                        (selected + 10).min(total_rows.saturating_sub(1));
                                    table_state.select(Some(new_selected));
                                    needs_redraw = true;
                                }
                            }
                            StatsViewMode::Session => {
                                let filtered_len = display_stats
                                    .get(*selected_tab)
                                    .map(|view| {
                                        let v = view.read();
                                        filtered_session_count(
                                            &v,
                                            session_period_filters
                                                .get(*selected_tab)
                                                .copied()
                                                .flatten(),
                                        )
                                    })
                                    .unwrap_or(0);

                                if filtered_len > 0 {
                                    let total_rows = filtered_len + 2;
                                    let new_selected =
                                        (selected + 10).min(total_rows.saturating_sub(1));
                                    table_state.select(Some(new_selected));
                                    needs_redraw = true;
                                }
                            }
                        }
                    }
                }
                KeyCode::PageUp => {
                    if let Some(table_state) = table_states.get_mut(*selected_tab)
                        && let Some(selected) = table_state.selected()
                    {
                        let new_selected = selected.saturating_sub(10);
                        table_state.select(Some(new_selected));
                        needs_redraw = true;
                    }
                }
                KeyCode::Char('/') => {
                    if let StatsViewMode::Aggregate = *stats_view_mode {
                        date_jump_active = true;
                        date_jump_buffer.clear();
                        needs_redraw = true;
                    }
                }
                KeyCode::Char('f') => {
                    model_filter_before_edit.clone_from(&model_filter);
                    model_filter_active = true;
                    needs_redraw = true;
                }
                KeyCode::Char('c') if matches!(*stats_view_mode, StatsViewMode::Aggregate) => {
                    model_usage_share_metric = model_usage_share_metric.toggle();
                    needs_redraw = true;
                }
                KeyCode::Char('m') => {
                    *aggregate_view_mode = aggregate_view_mode.next();

                    if matches!(*stats_view_mode, StatsViewMode::Session) {
                        *stats_view_mode = StatsViewMode::Aggregate;
                    }

                    date_jump_active = false;
                    date_jump_buffer.clear();

                    if let Some(current_stats) = display_stats.get(*selected_tab)
                        && let Some(table_state) = table_states.get_mut(*selected_tab)
                    {
                        let view = current_stats.read();
                        clamp_table_selection(
                            table_state,
                            aggregate_total_rows(&view, *aggregate_view_mode, hide_empty_periods),
                        );
                    }

                    needs_redraw = true;
                }
                KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    *stats_view_mode = match *stats_view_mode {
                        StatsViewMode::Aggregate => {
                            session_period_filters[*selected_tab] = None;
                            StatsViewMode::Session
                        }
                        StatsViewMode::Session => StatsViewMode::Aggregate,
                    };

                    date_jump_active = false;
                    date_jump_buffer.clear();

                    if let StatsViewMode::Session = *stats_view_mode
                        && let Some(table_state) = table_states.get_mut(*selected_tab)
                        && let Some(view) = display_stats.get(*selected_tab)
                    {
                        let v = view.read();
                        if !v.session_aggregates.is_empty() {
                            let target_len = filtered_session_count(
                                &v,
                                session_period_filters.get(*selected_tab).copied().flatten(),
                            );
                            if target_len > 0 {
                                table_state.select(Some(target_len.saturating_sub(1)));
                            }
                        }
                    }

                    needs_redraw = true;
                }
                // Esc acts as a context-aware "go back": from the period
                // drill-down (session) view it returns to the aggregate view.
                // At the top-level aggregate view it does nothing (date-jump
                // cancellation is handled earlier, before this match).
                KeyCode::Esc => {
                    if let StatsViewMode::Session = *stats_view_mode {
                        *stats_view_mode = StatsViewMode::Aggregate;
                        date_jump_active = false;
                        date_jump_buffer.clear();
                        needs_redraw = true;
                    } else if selected_project.is_some() {
                        project_browser_active = true;
                        needs_redraw = true;
                    }
                }
                KeyCode::Enter => {
                    if let StatsViewMode::Aggregate = *stats_view_mode
                        && let Some(current_stats) = display_stats.get(*selected_tab)
                        && let Some(table_state) = table_states.get_mut(*selected_tab)
                        && let Some(selected_idx) = table_state.selected()
                    {
                        let view = current_stats.read();
                        if selected_idx
                            < aggregate_total_rows(&view, *aggregate_view_mode, hide_empty_periods)
                                .saturating_sub(2)
                        {
                            let period_filter = aggregate_key_at(
                                &view,
                                *aggregate_view_mode,
                                selected_idx,
                                hide_empty_periods,
                                sort_reversed,
                            )
                            .and_then(|key| {
                                PeriodFilter::from_period_key(&key, *aggregate_view_mode)
                            });

                            if let Some(period_filter) = period_filter {
                                session_period_filters[*selected_tab] = Some(period_filter);
                                *stats_view_mode = StatsViewMode::Session;
                                session_window_offsets[*selected_tab] = 0;
                                table_state.select(Some(0));
                                needs_redraw = true;
                            }
                        }
                    }
                }
                KeyCode::Char('r') => {
                    sort_reversed = !sort_reversed;
                    needs_redraw = true;
                }
                KeyCode::Char('e') => {
                    hide_empty_periods = !hide_empty_periods;
                    if matches!(*stats_view_mode, StatsViewMode::Aggregate)
                        && let Some(current_stats) = display_stats.get(*selected_tab)
                        && let Some(table_state) = table_states.get_mut(*selected_tab)
                    {
                        let view = current_stats.read();
                        clamp_table_selection(
                            table_state,
                            aggregate_total_rows(&view, *aggregate_view_mode, hide_empty_periods),
                        );
                    }
                    needs_redraw = true;
                }
                KeyCode::Char('s') => {
                    show_totals = !show_totals;
                    needs_redraw = true;
                }
                _ => {}
            }
        }
    }

    Ok(())
}

fn draw_ui(
    frame: &mut Frame,
    display_stats: &[SharedAnalyzerView],
    format_options: &NumberFormatOptions,
    ui_state: &mut UiState,
    upload_status: Arc<Mutex<UploadStatus>>,
    update_status: Arc<Mutex<crate::version_check::UpdateStatus>>,
) {
    let has_data = !display_stats.is_empty();
    let tool_stats = if has_data { &display_stats[1..] } else { &[] };

    // Check if we have an error to determine help area height
    let has_error = matches!(*upload_status.lock(), UploadStatus::Failed(_));

    let banner_lines = build_banner_lines(
        frame.area().width,
        &update_status.lock(),
        ui_state.settings_warning,
    );
    let show_banner = !banner_lines.is_empty();

    // Adjust layout based on whether we have data and update banner
    let (chunks, chunk_offset) = if has_data {
        if show_banner {
            let mut constraints = vec![
                Constraint::Length(if ui_state.show_header { 3 } else { 0 }), // Header
                Constraint::Length(banner_lines.len() as u16),                // Banner(s)
                Constraint::Length(1),                                        // Tabs
                Constraint::Min(3),                                           // Main table
            ];
            if ui_state.show_totals {
                constraints.push(Constraint::Length(9)); // Summary stats
            }
            constraints.push(Constraint::Length(if has_error { 4 } else { 2 })); // Help text
            (
                Layout::vertical(constraints).split(frame.area()),
                1, // Offset for banner
            )
        } else {
            let mut constraints = vec![
                Constraint::Length(if ui_state.show_header { 3 } else { 0 }), // Header
                Constraint::Length(1),                                        // Tabs
                Constraint::Min(3),                                           // Main table
            ];
            if ui_state.show_totals {
                constraints.push(Constraint::Length(9)); // Summary stats
            }
            constraints.push(Constraint::Length(if has_error { 4 } else { 2 })); // Help text
            (
                Layout::vertical(constraints).split(frame.area()),
                0, // No offset
            )
        }
    } else if show_banner {
        (
            Layout::vertical([
                Constraint::Length(if ui_state.show_header { 3 } else { 0 }), // Header
                Constraint::Length(banner_lines.len() as u16),                // Banner(s)
                Constraint::Min(3),                                           // No-data message
                Constraint::Length(1),                                        // Help text
            ])
            .split(frame.area()),
            1, // Offset for banner
        )
    } else {
        (
            Layout::vertical([
                Constraint::Length(if ui_state.show_header { 3 } else { 0 }), // Header
                Constraint::Min(3),                                           // No-data message
                Constraint::Length(1),                                        // Help text
            ])
            .split(frame.area()),
            0, // No offset
        )
    };

    // Header
    let header = Paragraph::new(Text::from(vec![
        Line::styled(
            "AGENTIC DEVELOPMENT TOOL ACTIVITY ANALYSIS",
            Style::default()
                .fg(ui_state.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Line::styled(
            "==========================================",
            Style::default()
                .fg(ui_state.accent)
                .add_modifier(Modifier::BOLD),
        ),
    ]));
    frame.render_widget(header, chunks[0]);

    // Banner(s) (if showing)
    if show_banner {
        frame.render_widget(Paragraph::new(banner_lines), chunks[1]);
    }

    if has_data {
        // Tabs
        let tab_titles: Vec<Line> = display_stats
            .iter()
            .map(|stats| {
                let s = stats.read();
                Line::from(format!(" {} ({}) ", s.analyzer_name, s.num_conversations))
            })
            .collect();

        let tabs = Tabs::new(tab_titles)
            .select(ui_state.selected_tab)
            // .style(Style::default().add_modifier(Modifier::DIM))
            .highlight_style(Style::default().fg(Color::Black).bg(ui_state.accent))
            .padding("", "")
            .divider(" | ");

        frame.render_widget(tabs, chunks[1 + chunk_offset]);

        // Get current analyzer stats
        if let Some(current_stats) = display_stats.get(ui_state.selected_tab)
            && let Some(current_table_state) = ui_state.table_states.get_mut(ui_state.selected_tab)
        {
            // Draw main table - hold read lock only for this scope
            let has_estimated_models = {
                let view = current_stats.read();
                match ui_state.stats_view_mode {
                    StatsViewMode::Aggregate => {
                        let (_, has_estimated) = draw_aggregate_stats_table(
                            frame,
                            chunks[2 + chunk_offset],
                            &view,
                            format_options,
                            current_table_state,
                            ui_state.aggregate_view_mode,
                            if ui_state.date_jump_active {
                                ui_state.date_jump_buffer
                            } else {
                                ""
                            },
                            ui_state.hide_empty_periods,
                            ui_state.sort_reversed,
                            ui_state.accent,
                            ui_state.hidden_cols,
                            ui_state.color_costs,
                            ui_state.model_usage_share_metric,
                        );
                        has_estimated
                    }
                    StatsViewMode::Session => {
                        draw_session_stats_table(
                            frame,
                            chunks[2 + chunk_offset],
                            &view.session_aggregates,
                            format_options,
                            current_table_state,
                            &mut ui_state.session_window_offsets[ui_state.selected_tab],
                            ui_state.session_period_filters[ui_state.selected_tab],
                            ui_state.sort_reversed,
                        );
                        false // Session view doesn't track estimated models yet
                    }
                }
            }; // Read lock on current_stats released here BEFORE draw_summary_stats

            // Summary stats - pass all filtered stats for aggregation (only if visible)
            // When in Session mode with a day filter, only show totals for that day
            // NOTE: This acquires its own read locks, so we must not hold any above
            let help_chunk_offset = if ui_state.show_totals {
                let period_filter = match ui_state.stats_view_mode {
                    StatsViewMode::Session => ui_state
                        .session_period_filters
                        .get(ui_state.selected_tab)
                        .copied()
                        .flatten(),
                    StatsViewMode::Aggregate => None,
                };
                draw_summary_stats(
                    frame,
                    chunks[3 + chunk_offset],
                    tool_stats,
                    format_options,
                    period_filter,
                );
                4 + chunk_offset
            } else {
                3 + chunk_offset
            };

            // Help text for data view with upload status
            let help_area = chunks[help_chunk_offset];

            // Split help area horizontally: help text on left, upload status on right
            let help_chunks = Layout::horizontal([
                Constraint::Fill(1),    // Help text takes remaining space
                Constraint::Length(30), // Fixed space for upload status
            ])
            .split(help_area);

            let base_help_text = match ui_state.stats_view_mode {
                StatsViewMode::Aggregate => {
                    let jump_label = match ui_state.aggregate_view_mode {
                        AggregateViewMode::Hourly => "hour jump",
                        AggregateViewMode::Daily => "date jump",
                        AggregateViewMode::Weekly => "week jump",
                        AggregateViewMode::Monthly => "month jump",
                        AggregateViewMode::Yearly => "year jump",
                    };

                    format!(
                        "Use ←/→ or h/l to switch tabs • ↑/↓ or j/k to navigate • p for projects • f to filter models • c for model share ({}) • r to reverse sort • e to toggle empty periods • s to toggle summary • / for {jump_label} • m to cycle hour/day/week/month/year • Enter to drill into period • Ctrl+T for all sessions • q to quit",
                        ui_state.model_usage_share_metric.label()
                    )
                }
                StatsViewMode::Session => {
                    "Use ←/→ or h/l to switch tabs • ↑/↓ or j/k to navigate • p for projects • f to filter models • r to reverse sort • e to toggle empty periods • s to toggle summary • m to cycle hour/day/week/month/year • Esc or Ctrl+T for aggregate view • q to quit".to_string()
                }
            };

            let help_text = if ui_state.model_filter_active {
                format!(
                    "Model filter: {}_  •  Enter to apply  •  Esc to cancel  •  Ctrl+U to clear",
                    ui_state.model_filter
                )
            } else if ui_state.quit_pending {
                "Quit splitrail?  Press q again to confirm  •  any other key to cancel".to_string()
            } else if !ui_state.model_filter.is_empty() {
                let filter_help = format!(
                    "Model filter: {}  •  f to edit  •  {}",
                    ui_state.model_filter, base_help_text
                );
                if has_estimated_models {
                    format!("{filter_help} • * = estimated pricing")
                } else {
                    filter_help
                }
            } else if has_estimated_models {
                format!("{} • * = estimated pricing", base_help_text)
            } else {
                base_help_text
            };

            let help_text = if let Some(project_name) = ui_state.project_name {
                format!("Project: {project_name} • {help_text}")
            } else {
                help_text
            };

            let help_style = if ui_state.quit_pending {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().add_modifier(Modifier::DIM)
            };
            let help = Paragraph::new(help_text)
                .style(help_style)
                .wrap(ratatui::widgets::Wrap { trim: true });
            frame.render_widget(help, help_chunks[0]);

            // Upload status on right side
            let status = upload_status.lock();
            let (status_text, status_style) = match &*status {
                UploadStatus::None => (String::new(), Style::default()),
                UploadStatus::Uploading {
                    current,
                    total,
                    dots,
                } => {
                    let dots_str = match dots % 4 {
                        0 => "   ",
                        1 => ".  ",
                        2 => ".. ",
                        _ => "...",
                    };
                    (
                        format!(
                            "Uploading {}/{} messages{}",
                            format_number(*current as u64, format_options),
                            format_number(*total as u64, format_options),
                            dots_str
                        ),
                        Style::default().add_modifier(Modifier::DIM),
                    )
                }
                UploadStatus::Uploaded => (
                    "✓ Uploaded successfully".to_string(),
                    Style::default().fg(Color::Green),
                ),
                UploadStatus::Failed(error) => {
                    (format!("✕ {error}"), Style::default().fg(Color::Red))
                }
                UploadStatus::MissingApiToken => (
                    "No API token for uploading".to_string(),
                    Style::default().fg(Color::Yellow),
                ),
                UploadStatus::MissingServerUrl => (
                    "No server URL for uploading".to_string(),
                    Style::default().fg(Color::Yellow),
                ),
                UploadStatus::MissingConfig => (
                    "Upload config incomplete".to_string(),
                    Style::default().fg(Color::Yellow),
                ),
            };
            drop(status); // Release lock before rendering

            if !status_text.is_empty() {
                let status_widget = Paragraph::new(status_text)
                    .style(status_style)
                    .alignment(ratatui::layout::Alignment::Right)
                    .wrap(ratatui::widgets::Wrap { trim: true });
                frame.render_widget(status_widget, help_chunks[1]);
            }
        }
    } else {
        // No data message
        let no_data_message = Paragraph::new(Text::styled(
            "You don't have any agentic development tool data.  Once you start using Claude Code / Codex CLI / Gemini CLI / Qwen Code / Cline / Roo Code / Kilo Code / GitHub Copilot / GitHub Copilot CLI / OpenCode / Pi Agent, you'll see some data here.",
            Style::default().add_modifier(Modifier::DIM),
        ));
        frame.render_widget(no_data_message, chunks[1 + chunk_offset]);

        // Help text for no-data view
        let help =
            Paragraph::new("Press q to quit").style(Style::default().add_modifier(Modifier::DIM));
        frame.render_widget(help, chunks[2 + chunk_offset]);
    }
}

fn draw_project_browser(
    frame: &mut Frame,
    projects: &[ProjectSummary],
    format_options: &NumberFormatOptions,
    ui_state: &mut ProjectBrowserUiState,
    update_status: &crate::version_check::UpdateStatus,
) {
    let banner_lines =
        build_banner_lines(frame.area().width, update_status, ui_state.settings_warning);
    let chunks = Layout::vertical([
        Constraint::Length(if ui_state.show_header { 3 } else { 0 }),
        Constraint::Length(banner_lines.len() as u16),
        Constraint::Min(3),
        Constraint::Length(2),
    ])
    .split(frame.area());

    if ui_state.show_header {
        frame.render_widget(
            Paragraph::new(Text::from(vec![
                Line::styled(
                    "PROJECT ACTIVITY",
                    Style::default()
                        .fg(ui_state.accent)
                        .add_modifier(Modifier::BOLD),
                ),
                Line::styled(
                    "================",
                    Style::default()
                        .fg(ui_state.accent)
                        .add_modifier(Modifier::BOLD),
                ),
            ])),
            chunks[0],
        );
    }

    if !banner_lines.is_empty() {
        frame.render_widget(Paragraph::new(banner_lines), chunks[1]);
    }

    if projects.is_empty() {
        frame.render_widget(
            Paragraph::new("No matching projects found")
                .style(Style::default().add_modifier(Modifier::DIM)),
            chunks[2],
        );
    } else {
        let rows = projects.iter().map(|project| {
            let tools = project.tools.keys().cloned().collect::<Vec<_>>().join(", ");
            let models = project
                .models
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            Row::new(vec![
                Cell::new(project.name.clone()),
                Cell::new(format_number_fit(
                    project.total_tokens(),
                    format_options,
                    11,
                )),
                Cell::new(format!(
                    "{}{:.prec$}",
                    format_options.currency_symbol,
                    project.stats.cost(),
                    prec = format_options.cost_decimal_places
                )),
                Cell::new(format_number(project.sessions, format_options)),
                Cell::new(tools),
                Cell::new(models),
            ])
        });
        let header = Row::new(["Project", "Tokens", "Cost", "Sessions", "Tools", "Models"])
            .style(Style::default().add_modifier(Modifier::BOLD));
        let table = Table::new(
            rows,
            [
                Constraint::Length(24),
                Constraint::Length(11),
                Constraint::Length(9),
                Constraint::Length(8),
                Constraint::Length(12),
                Constraint::Min(12),
            ],
        )
        .header(header)
        .highlight_symbol("→ ")
        .row_highlight_style(Style::default().fg(Color::Black).bg(ui_state.accent));
        frame.render_stateful_widget(table, chunks[2], ui_state.table_state);
    }

    let help = if ui_state.filter_active {
        format!(
            "Project filter: {}_  •  Enter to apply  •  Esc to cancel",
            ui_state.filter
        )
    } else if ui_state.quit_pending {
        "Quit splitrail?  Press q again to confirm  •  any other key to cancel".to_string()
    } else if ui_state.filter.is_empty() {
        "↑/↓ or j/k to navigate • Enter to open project • / to filter • Esc to return • q to quit"
            .to_string()
    } else {
        format!(
            "Project filter: {}  •  ↑/↓ or j/k to navigate • Enter to open • / to edit • Ctrl+U to clear • Esc to return",
            ui_state.filter
        )
    };
    frame.render_widget(
        Paragraph::new(help)
            .style(Style::default().add_modifier(Modifier::DIM))
            .wrap(ratatui::widgets::Wrap { trim: true }),
        chunks[3],
    );
}

#[allow(clippy::too_many_arguments)]
/// Parse the configured accent color name into a ratatui Color.
fn parse_accent(s: &str) -> Color {
    match s.trim().to_lowercase().as_str() {
        "green" => Color::Green,
        "magenta" | "purple" => Color::Magenta,
        "blue" => Color::Blue,
        "red" => Color::Red,
        "yellow" => Color::Yellow,
        "white" => Color::White,
        "light_cyan" | "lightcyan" => Color::LightCyan,
        "light_green" | "lightgreen" => Color::LightGreen,
        _ => Color::Cyan,
    }
}

/// Heatmap color for a cost cell: low -> green, mid -> yellow, high -> red.
fn cost_heat(cents: u32, max: u32) -> Color {
    if max == 0 {
        return Color::Green;
    }
    let t = (cents as f64 / max as f64).clamp(0.0, 1.0);
    let r = (90.0 + t * (235.0 - 90.0)) as u8;
    let g = (200.0 - t * (200.0 - 80.0)) as u8;
    let b = (110.0 - t * (110.0 - 70.0)) as u8;
    Color::Rgb(r, g, b)
}

fn format_model_usage_shares(
    models: &BTreeMap<String, u32>,
    model_stats: &BTreeMap<String, ModelStats>,
    metric: ModelUsageShareMetric,
) -> String {
    let mut usage: BTreeMap<&str, u64> = models
        .keys()
        .map(|model| (model.as_str(), 0))
        .chain(model_stats.keys().map(|model| (model.as_str(), 0)))
        .collect();

    match metric {
        ModelUsageShareMetric::Tokens => {
            for (model, stats) in model_stats {
                usage.insert(
                    model,
                    stats
                        .input_tokens
                        .saturating_add(stats.output_tokens)
                        .saturating_add(stats.cached_tokens),
                );
            }

            let total_tokens = usage.values().copied().sum::<u64>();
            let has_complete_token_stats =
                models.keys().all(|model| model_stats.contains_key(model));
            if total_tokens == 0 || !has_complete_token_stats {
                for (model, model_usage) in &mut usage {
                    *model_usage = models
                        .get(*model)
                        .copied()
                        .or_else(|| model_stats.get(*model).map(|stats| stats.message_count))
                        .map(u64::from)
                        .unwrap_or(0);
                }
            }
        }
        ModelUsageShareMetric::Cost => {
            for (model, stats) in model_stats {
                usage.insert(model, TuiStats::cost_micros_from_dollars(stats.cost));
            }
        }
    }
    let total_usage = usage.values().copied().sum::<u64>();

    let mut shares: Vec<_> = usage.into_iter().collect();
    shares.sort_by(|(left_model, left_usage), (right_model, right_usage)| {
        right_usage
            .cmp(left_usage)
            .then_with(|| left_model.cmp(right_model))
    });

    shares
        .into_iter()
        .map(|(model, model_usage)| {
            let display_model = if is_model_estimated(model) {
                format!("{model}*")
            } else {
                model.to_string()
            };
            let percentage = if total_usage == 0 {
                0.0
            } else {
                model_usage as f64 / total_usage as f64 * 100.0
            };
            format!("{display_model} {percentage:.1}%")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Wrap model shares to the available column width without dropping any text.
/// Model entries stay together when possible and are hard-wrapped only when a
/// single entry is wider than the column.
fn terminal_text_width(text: &str) -> usize {
    Line::from(text).width()
}

fn split_terminal_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0;

    for character in text.chars() {
        let character_width = terminal_text_width(&character.to_string());
        if !current.is_empty() && current_width + character_width > width {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        }
        current.push(character);
        current_width += character_width;
    }

    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Whether a key press dismisses the update notice. Plain `u` works in the
/// main view and the project browser; while a filter is being edited `u` is
/// literal text, and in the project browser Ctrl+U clears the filter instead.
fn dismisses_update_notice(
    key: &KeyEvent,
    model_filter_active: bool,
    project_browser_active: bool,
    project_filter_active: bool,
) -> bool {
    matches!(key.code, KeyCode::Char('u'))
        && !model_filter_active
        && !project_filter_active
        && !(project_browser_active && key.modifiers.contains(KeyModifiers::CONTROL))
}

/// Banner lines: update notice and/or the Claude Code retention warning.
/// Each notice is word-wrapped to the terminal width so the banner chunk
/// can be sized from the real row count; a notice that fits keeps one row.
fn build_banner_lines(
    width: u16,
    update_status: &crate::version_check::UpdateStatus,
    settings_warning: Option<&str>,
) -> Vec<Line<'static>> {
    let mut notices: Vec<(String, Style)> = Vec::new();
    if let crate::version_check::UpdateStatus::Available { latest, current } = update_status {
        notices.push((
            format!("New version available: {current} -> {latest} (press 'u' to dismiss)"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(warning) = settings_warning {
        notices.push((
            format!("Warning: {warning}"),
            Style::default().fg(Color::Yellow),
        ));
    }
    let banner_width = usize::from(width).saturating_sub(1);
    notices
        .into_iter()
        .flat_map(|(text, style)| {
            wrap_banner_text(&text, banner_width)
                .into_iter()
                .map(move |row| Line::styled(format!(" {row}"), style))
        })
        .collect()
}

/// Word-wrap a banner notice to `width` columns, hard-wrapping only words
/// wider than the line. Always returns at least one row.
fn wrap_banner_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();

    for word in text.split(' ') {
        let candidate = if current.is_empty() {
            word.to_string()
        } else {
            format!("{current} {word}")
        };
        if terminal_text_width(&candidate) <= width {
            current = candidate;
            continue;
        }
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
        }
        let mut word_lines = split_terminal_text(word, width);
        current = word_lines.pop().unwrap_or_default();
        lines.extend(word_lines);
    }

    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

fn wrap_model_usage_text(text: &str, width: usize, style: Style) -> Text<'static> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();

    for entry in text.split(", ").filter(|entry| !entry.is_empty()) {
        let candidate = if current.is_empty() {
            entry.to_string()
        } else {
            format!("{current}, {entry}")
        };

        if terminal_text_width(&candidate) <= width {
            current = candidate;
            continue;
        }

        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
        }

        if terminal_text_width(entry) <= width {
            current = entry.to_string();
            continue;
        }

        let mut entry_lines = split_terminal_text(entry, width);
        current = entry_lines.pop().unwrap_or_default();
        lines.extend(entry_lines);
    }

    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }

    Text::from(
        lines
            .into_iter()
            .map(|line| Line::styled(line, style))
            .collect::<Vec<_>>(),
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_aggregate_stats_table(
    frame: &mut Frame,
    area: Rect,
    stats: &AnalyzerStatsView,
    format_options: &NumberFormatOptions,
    table_state: &mut TableState,
    aggregate_view_mode: AggregateViewMode,
    date_filter: &str,
    hide_empty_periods: bool,
    sort_reversed: bool,
    accent: Color,
    hidden: &std::collections::HashSet<String>,
    color_costs: bool,
    model_usage_share_metric: ModelUsageShareMetric,
) -> (usize, bool) {
    let period_header = match aggregate_view_mode {
        AggregateViewMode::Hourly => "Hour",
        AggregateViewMode::Daily => "Date",
        AggregateViewMode::Weekly => "Week",
        AggregateViewMode::Monthly => "Month",
        AggregateViewMode::Yearly => "Year",
    };
    let period_width = if aggregate_view_mode == AggregateViewMode::Hourly {
        17
    } else {
        11
    };

    let aggregate_stats = get_aggregate_stats(stats, aggregate_view_mode);
    let aggregate_stats = aggregate_stats.as_map();
    let visible_periods =
        filtered_aggregate_keys(aggregate_stats, hide_empty_periods, sort_reversed);
    clamp_table_selection(table_state, visible_periods.len() + 2);

    // The Apps column is only meaningful in the combined "All Tools" view, where
    // each period records which tools contributed. On single-tool tabs it is
    // always empty, so collapse it entirely instead of reserving a blank gap.
    let has_apps = aggregate_stats.values().any(|s| !s.apps.is_empty());
    let show = |c: &str| {
        if c == "apps" && !has_apps {
            return false;
        }
        !hidden.contains(c)
    };
    let model_usage_header = format!("Models (% by {})", model_usage_share_metric.label());

    // Find best values for highlighting
    // TODO: Let's refactor this.

    let mut best_cost_cents: u32 = 0;
    let mut best_cost_period = None;
    let mut best_cached_tokens: u64 = 0;
    let mut best_cached_tokens_period = None;
    let mut best_input_tokens: u64 = 0;
    let mut best_input_tokens_period = None;
    let mut best_output_tokens: u64 = 0;
    let mut best_output_tokens_period = None;
    let mut best_total_tokens: u64 = 0;
    let mut best_total_tokens_period = None;
    let mut best_reasoning_tokens: u64 = 0;
    let mut best_reasoning_tokens_period = None;
    let mut best_conversations = 0;
    let mut best_conversations_period = None;
    let mut best_tool_calls: u32 = 0;
    let mut best_tool_calls_period = None;

    for (period, period_stats) in aggregate_stats {
        if best_cost_period.is_none() || period_stats.stats.cost_cents > best_cost_cents {
            best_cost_cents = period_stats.stats.cost_cents;
            best_cost_period = Some(period.as_str());
        }
        if best_cached_tokens_period.is_none()
            || period_stats.stats.cached_tokens > best_cached_tokens
        {
            best_cached_tokens = period_stats.stats.cached_tokens;
            best_cached_tokens_period = Some(period.as_str());
        }
        if best_input_tokens_period.is_none() || period_stats.stats.input_tokens > best_input_tokens
        {
            best_input_tokens = period_stats.stats.input_tokens;
            best_input_tokens_period = Some(period.as_str());
        }
        if best_output_tokens_period.is_none()
            || period_stats.stats.output_tokens > best_output_tokens
        {
            best_output_tokens = period_stats.stats.output_tokens;
            best_output_tokens_period = Some(period.as_str());
        }
        let total_tokens = period_stats.stats.cached_tokens
            + period_stats.stats.input_tokens
            + period_stats.stats.output_tokens;
        if best_total_tokens_period.is_none() || total_tokens > best_total_tokens {
            best_total_tokens = total_tokens;
            best_total_tokens_period = Some(period.as_str());
        }
        if best_reasoning_tokens_period.is_none()
            || period_stats.stats.reasoning_tokens > best_reasoning_tokens
        {
            best_reasoning_tokens = period_stats.stats.reasoning_tokens;
            best_reasoning_tokens_period = Some(period.as_str());
        }
        if best_conversations_period.is_none() || period_stats.conversations > best_conversations {
            best_conversations = period_stats.conversations;
            best_conversations_period = Some(period.as_str());
        }
        if best_tool_calls_period.is_none() || period_stats.stats.tool_calls > best_tool_calls {
            best_tool_calls = period_stats.stats.tool_calls;
            best_tool_calls_period = Some(period.as_str());
        }
    }

    // Resolve text column widths before building rows. This lets model cells
    // wrap to the final width instead of being clipped after the table is laid
    // out.
    let mut max_apps_width = APPS_COL_MIN_WIDTH;
    let mut max_models_width = MODELS_COL_MIN_WIDTH.max(terminal_text_width(&model_usage_header));
    let mut width_total_models = BTreeMap::new();
    let mut width_total_model_stats = BTreeMap::new();
    let mut width_all_apps = std::collections::BTreeSet::new();
    for period in &visible_periods {
        if !date_filter.is_empty() && !date_matches_buffer(period, date_filter) {
            continue;
        }
        let period_stats = aggregate_stats
            .get(period)
            .expect("visible period key must exist in aggregate stats");
        let models = format_model_usage_shares(
            &period_stats.models,
            &period_stats.model_stats,
            model_usage_share_metric,
        );
        max_models_width = max_models_width.max(terminal_text_width(&models));
        for (model, count) in &period_stats.models {
            *width_total_models.entry(model.clone()).or_insert(0) += count;
        }
        for (model, stats) in &period_stats.model_stats {
            width_total_model_stats
                .entry(model.clone())
                .or_insert_with(|| ModelStats::new(model.clone()))
                .add_model_stats(stats);
        }

        let mut apps_vec: Vec<String> = period_stats.apps.keys().cloned().collect();
        apps_vec.sort();
        max_apps_width = max_apps_width.max(terminal_text_width(&apps_vec.join(", ")));
        width_all_apps.extend(period_stats.apps.keys().cloned());
    }

    let width_all_apps_text = width_all_apps.into_iter().collect::<Vec<_>>().join(", ");
    let width_all_models_text = format_model_usage_shares(
        &width_total_models,
        &width_total_model_stats,
        model_usage_share_metric,
    );
    let mut apps_column_width = max_apps_width
        .max(terminal_text_width(&width_all_apps_text))
        .clamp(APPS_COL_MIN_WIDTH, APPS_COL_MAX_WIDTH);
    let mut models_column_width = max_models_width
        .max(terminal_text_width(&width_all_models_text))
        .clamp(MODELS_COL_MIN_WIDTH, MODELS_COL_MAX_WIDTH);

    let mut fixed_width = 1usize + period_width as usize + 10 + TOKEN_COL_WIDTH as usize;
    let mut column_count = 4usize;
    for (column, width) in [
        ("cached", TOKEN_COL_WIDTH),
        ("input", TOKEN_COL_WIDTH),
        ("output", TOKEN_COL_WIDTH),
        ("reason", TOKEN_COL_WIDTH),
        ("convs", COUNT_COL_WIDTH),
        ("tools", COUNT_COL_WIDTH),
    ] {
        if show(column) {
            fixed_width += width as usize;
            column_count += 1;
        }
    }
    column_count += usize::from(show("apps")) + usize::from(show("models"));
    let column_spacing = column_count.saturating_sub(1) * 2;
    let available_text_width = (area.width as usize)
        .saturating_sub(fixed_width)
        .saturating_sub(column_spacing);
    let desired_text_width = if show("apps") { apps_column_width } else { 0 }
        + if show("models") {
            models_column_width
        } else {
            0
        };
    let mut overflow = desired_text_width.saturating_sub(available_text_width);
    if show("apps") {
        let shrink = overflow.min(apps_column_width.saturating_sub(APPS_COL_MIN_WIDTH));
        apps_column_width -= shrink;
        overflow -= shrink;
    }
    if show("models") && overflow > 0 {
        let shrink = overflow.min(models_column_width.saturating_sub(MODELS_COL_MIN_WIDTH));
        models_column_width -= shrink;
    }

    let mut rows = Vec::new();
    let mut total_cost_cents: u64 = 0;
    let mut total_cached: u64 = 0;
    let mut total_input: u64 = 0;
    let mut total_output: u64 = 0;
    let mut total_reasoning: u64 = 0;
    let mut total_tool_calls: u64 = 0;
    let mut total_conversations: u64 = 0;
    let mut total_models = BTreeMap::new();
    let mut total_model_stats = BTreeMap::new();
    let mut all_apps = std::collections::BTreeSet::new();

    for (i, period) in visible_periods.iter().enumerate() {
        let period_stats = aggregate_stats
            .get(period)
            .expect("visible period key must exist in aggregate stats");
        // Filter rows based on date search
        if !date_filter.is_empty() && !date_matches_buffer(period, date_filter) {
            continue;
        }

        total_cost_cents += period_stats.stats.cost_cents as u64;
        total_cached += period_stats.stats.cached_tokens;
        total_input += period_stats.stats.input_tokens;
        total_output += period_stats.stats.output_tokens;
        total_reasoning += period_stats.stats.reasoning_tokens;
        total_tool_calls += period_stats.stats.tool_calls as u64;
        total_conversations += period_stats.conversations as u64;

        for (model, count) in &period_stats.models {
            *total_models.entry(model.clone()).or_insert(0) += count;
        }
        for (model, stats) in &period_stats.model_stats {
            total_model_stats
                .entry(model.clone())
                .or_insert_with(|| ModelStats::new(model.clone()))
                .add_model_stats(stats);
        }
        let models = format_model_usage_shares(
            &period_stats.models,
            &period_stats.model_stats,
            model_usage_share_metric,
        );

        let mut apps_vec: Vec<String> = period_stats.apps.keys().cloned().collect();
        apps_vec.sort();
        let apps = apps_vec.join(", ");
        all_apps.extend(period_stats.apps.keys().cloned());

        // Check if this is an empty row
        let is_empty_row = is_empty_period(period_stats);

        // Create styled cells with colors matching original implementation
        let period_text = format_aggregate_period_for_display(period, aggregate_view_mode);
        let period_cell = if is_empty_row {
            Line::from(Span::styled(
                period_text,
                Style::default().add_modifier(Modifier::DIM),
            ))
        } else {
            Line::from(Span::raw(period_text))
        };

        let cost_str = format!(
            "{}{:.prec$}",
            format_options.currency_symbol,
            period_stats.stats.cost(),
            prec = format_options.cost_decimal_places
        );
        let cost_style = if is_empty_row {
            Style::default().add_modifier(Modifier::DIM)
        } else if color_costs {
            Style::default().fg(cost_heat(period_stats.stats.cost_cents, best_cost_cents))
        } else if best_cost_period == Some(period.as_str()) {
            Style::default().fg(Color::Red)
        } else {
            Style::default().fg(Color::Yellow)
        };
        let cost_cell = Line::from(Span::styled(cost_str, cost_style)).right_aligned();

        let tw = TOKEN_COL_WIDTH as usize;

        let cached_cell = if is_empty_row {
            Line::from(Span::styled(
                format_number_fit(period_stats.stats.cached_tokens, format_options, tw),
                Style::default().add_modifier(Modifier::DIM),
            ))
        } else if best_cached_tokens_period == Some(period.as_str()) {
            Line::from(Span::styled(
                format_number_fit(period_stats.stats.cached_tokens, format_options, tw),
                Style::default().fg(Color::Red),
            ))
        } else {
            Line::from(Span::styled(
                format_number_fit(period_stats.stats.cached_tokens, format_options, tw),
                Style::default().add_modifier(Modifier::DIM),
            ))
        }
        .right_aligned();

        let input_cell = if is_empty_row {
            Line::from(Span::styled(
                format_number_fit(period_stats.stats.input_tokens, format_options, tw),
                Style::default().add_modifier(Modifier::DIM),
            ))
        } else if best_input_tokens_period == Some(period.as_str()) {
            Line::from(Span::styled(
                format_number_fit(period_stats.stats.input_tokens, format_options, tw),
                Style::default().fg(Color::Red),
            ))
        } else {
            Line::from(Span::raw(format_number_fit(
                period_stats.stats.input_tokens,
                format_options,
                tw,
            )))
        }
        .right_aligned();

        let output_cell = if is_empty_row {
            Line::from(Span::styled(
                format_number_fit(period_stats.stats.output_tokens, format_options, tw),
                Style::default().add_modifier(Modifier::DIM),
            ))
        } else if best_output_tokens_period == Some(period.as_str()) {
            Line::from(Span::styled(
                format_number_fit(period_stats.stats.output_tokens, format_options, tw),
                Style::default().fg(Color::Red),
            ))
        } else {
            Line::from(Span::raw(format_number_fit(
                period_stats.stats.output_tokens,
                format_options,
                tw,
            )))
        }
        .right_aligned();

        let total_tokens = period_stats.stats.cached_tokens
            + period_stats.stats.input_tokens
            + period_stats.stats.output_tokens;
        let total_cell = if is_empty_row {
            Line::from(Span::styled(
                format_number_fit(total_tokens, format_options, tw),
                Style::default().add_modifier(Modifier::DIM),
            ))
        } else if best_total_tokens_period == Some(period.as_str()) {
            Line::from(Span::styled(
                format_number_fit(total_tokens, format_options, tw),
                Style::default().fg(Color::Red),
            ))
        } else {
            Line::from(Span::raw(format_number_fit(
                total_tokens,
                format_options,
                tw,
            )))
        }
        .right_aligned();

        let reasoning_cell = if is_empty_row {
            Line::from(Span::styled(
                format_number_fit(period_stats.stats.reasoning_tokens, format_options, tw),
                Style::default().add_modifier(Modifier::DIM),
            ))
        } else if best_reasoning_tokens_period == Some(period.as_str()) {
            Line::from(Span::styled(
                format_number_fit(period_stats.stats.reasoning_tokens, format_options, tw),
                Style::default().fg(Color::Red),
            ))
        } else {
            Line::from(Span::raw(format_number_fit(
                period_stats.stats.reasoning_tokens,
                format_options,
                tw,
            )))
        }
        .right_aligned();

        let conv_cell = if is_empty_row {
            Line::from(Span::styled(
                format_number(period_stats.conversations as u64, format_options),
                Style::default().add_modifier(Modifier::DIM),
            ))
        } else if best_conversations_period == Some(period.as_str()) {
            Line::from(Span::styled(
                format_number(period_stats.conversations as u64, format_options),
                Style::default().fg(Color::Red),
            ))
        } else {
            Line::from(Span::raw(format_number(
                period_stats.conversations as u64,
                format_options,
            )))
        }
        .right_aligned();

        let tool_cell = if is_empty_row {
            Line::from(Span::styled(
                format_number(period_stats.stats.tool_calls as u64, format_options),
                Style::default().add_modifier(Modifier::DIM),
            ))
        } else if best_tool_calls_period == Some(period.as_str()) {
            Line::from(Span::styled(
                format_number(period_stats.stats.tool_calls as u64, format_options),
                Style::default().fg(Color::Red),
            ))
        } else {
            Line::from(Span::styled(
                format_number(period_stats.stats.tool_calls as u64, format_options),
                Style::default().fg(Color::Green),
            ))
        }
        .right_aligned();

        let models_cell = wrap_model_usage_text(
            &models,
            models_column_width,
            Style::default().add_modifier(Modifier::DIM),
        );
        let row_height = models_cell.height().clamp(1, u16::MAX as usize) as u16;

        let apps_cell = Line::from(Span::styled(
            apps,
            Style::default().add_modifier(Modifier::DIM),
        ));

        // Create arrow indicator for currently selected row
        let arrow_cell = if table_state.selected() == Some(i) {
            Line::from(Span::styled(
                "→",
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ))
        } else {
            Line::from(Span::raw(""))
        };

        let mut row_cells = vec![
            Cell::new(arrow_cell),
            Cell::new(period_cell),
            Cell::new(cost_cell),
        ];
        if show("cached") {
            row_cells.push(Cell::new(cached_cell));
        }
        if show("input") {
            row_cells.push(Cell::new(input_cell));
        }
        if show("output") {
            row_cells.push(Cell::new(output_cell));
        }
        row_cells.push(Cell::new(total_cell));
        if show("reason") {
            row_cells.push(Cell::new(reasoning_cell));
        }
        if show("convs") {
            row_cells.push(Cell::new(conv_cell));
        }
        if show("tools") {
            row_cells.push(Cell::new(tool_cell));
        }
        if show("apps") {
            row_cells.push(Cell::new(apps_cell));
        }
        if show("models") {
            row_cells.push(Cell::new(models_cell));
        }
        rows.push(Row::new(row_cells).height(row_height));
    }

    // Summarize models and apps from the same visible periods as the numeric totals.
    let has_estimated_models = total_models
        .keys()
        .chain(total_model_stats.keys())
        .any(|model| is_model_estimated(model));
    let all_apps_text = all_apps.into_iter().collect::<Vec<_>>().join(", ");
    let all_models_text =
        format_model_usage_shares(&total_models, &total_model_stats, model_usage_share_metric);

    let mut header_cells = vec![
        Cell::new(""),
        Cell::new(period_header),
        Cell::new(Text::from("Cost").right_aligned()),
    ];
    if show("cached") {
        header_cells.push(Cell::new(Text::from("Cached Tks").right_aligned()));
    }
    if show("input") {
        header_cells.push(Cell::new(Text::from("Inp Tks").right_aligned()));
    }
    if show("output") {
        header_cells.push(Cell::new(Text::from("Outp Tks").right_aligned()));
    }
    header_cells.push(Cell::new(Text::from("Total Tks").right_aligned()));
    if show("reason") {
        header_cells.push(Cell::new(Text::from("Reason Tks").right_aligned()));
    }
    if show("convs") {
        header_cells.push(Cell::new(Text::from("Convs").right_aligned()));
    }
    if show("tools") {
        header_cells.push(Cell::new(Text::from("Tools").right_aligned()));
    }
    if show("apps") {
        header_cells.push(Cell::new("Apps"));
    }
    if show("models") {
        header_cells.push(Cell::new(wrap_model_usage_text(
            &model_usage_header,
            models_column_width,
            Style::default().add_modifier(Modifier::BOLD),
        )));
    }
    let header_height = if show("models") {
        wrap_model_usage_text(&model_usage_header, models_column_width, Style::default()).height()
    } else {
        1
    };
    let header = Row::new(header_cells)
        .style(Style::default().add_modifier(Modifier::BOLD))
        .height(header_height.clamp(1, u16::MAX as usize) as u16);

    // Add separator row before totals
    let token_sep = "─".repeat(TOKEN_COL_WIDTH as usize);
    let dim = |s: String| {
        Line::from(Span::styled(
            s,
            Style::default().add_modifier(Modifier::DIM),
        ))
    };
    let mut sep_cells = vec![
        dim(String::new()),
        dim("─".repeat(period_width as usize)),
        dim("──────────".into()),
    ];
    if show("cached") {
        sep_cells.push(dim(token_sep.clone()));
    }
    if show("input") {
        sep_cells.push(dim(token_sep.clone()));
    }
    if show("output") {
        sep_cells.push(dim(token_sep.clone()));
    }
    sep_cells.push(dim(token_sep.clone()));
    if show("reason") {
        sep_cells.push(dim(token_sep.clone()));
    }
    let count_sep = "─".repeat(COUNT_COL_WIDTH as usize);
    if show("convs") {
        sep_cells.push(dim(count_sep.clone()));
    }
    if show("tools") {
        sep_cells.push(dim(count_sep));
    }
    if show("apps") {
        sep_cells.push(dim("─".repeat(apps_column_width)));
    }
    if show("models") {
        sep_cells.push(dim("─".repeat(models_column_width)));
    }
    rows.push(Row::new(sep_cells));

    // Add totals row
    let total_cost = total_cost_cents as f64 / 100.0;
    let tw = TOKEN_COL_WIDTH as usize;
    let mut totals_cells = vec![
        // Arrow indicator for totals row when selected
        Cell::new(if table_state.selected() == Some(rows.len()) {
            Line::from(Span::styled(
                "→",
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ))
        } else {
            Line::from(Span::raw(""))
        }),
        Cell::new(Line::from(Span::styled(
            match aggregate_view_mode {
                AggregateViewMode::Hourly => format!("Total ({}h)", visible_periods.len()),
                AggregateViewMode::Daily => format!("Total ({}d)", visible_periods.len()),
                AggregateViewMode::Weekly => format!("Total ({}w)", visible_periods.len()),
                AggregateViewMode::Monthly => format!("Total ({}m)", visible_periods.len()),
                AggregateViewMode::Yearly => format!("Total ({}y)", visible_periods.len()),
            },
            Style::default().add_modifier(Modifier::BOLD),
        ))),
        Cell::new(
            Line::from(Span::styled(
                format!(
                    "{}{total_cost:.prec$}",
                    format_options.currency_symbol,
                    prec = format_options.cost_decimal_places
                ),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ))
            .right_aligned(),
        ),
    ];
    if show("cached") {
        totals_cells.push(Cell::new(
            Line::from(Span::styled(
                format_number_fit(total_cached, format_options, tw),
                Style::default()
                    .add_modifier(Modifier::DIM)
                    .add_modifier(Modifier::BOLD),
            ))
            .right_aligned(),
        ));
    }
    if show("input") {
        totals_cells.push(Cell::new(
            Line::from(Span::styled(
                format_number_fit(total_input, format_options, tw),
                Style::default().add_modifier(Modifier::BOLD),
            ))
            .right_aligned(),
        ));
    }
    if show("output") {
        totals_cells.push(Cell::new(
            Line::from(Span::styled(
                format_number_fit(total_output, format_options, tw),
                Style::default().add_modifier(Modifier::BOLD),
            ))
            .right_aligned(),
        ));
    }
    totals_cells.push(Cell::new(
        Line::from(Span::styled(
            format_number_fit(
                total_cached + total_input + total_output,
                format_options,
                tw,
            ),
            Style::default().add_modifier(Modifier::BOLD),
        ))
        .right_aligned(),
    ));
    if show("reason") {
        totals_cells.push(Cell::new(
            Line::from(Span::styled(
                format_number_fit(total_reasoning, format_options, tw),
                Style::default().add_modifier(Modifier::BOLD),
            ))
            .right_aligned(),
        ));
    }
    if show("convs") {
        totals_cells.push(Cell::new(
            Line::from(Span::styled(
                format_number(total_conversations, format_options),
                Style::default().add_modifier(Modifier::BOLD),
            ))
            .right_aligned(),
        ));
    }
    if show("tools") {
        totals_cells.push(Cell::new(
            Line::from(Span::styled(
                format_number(total_tool_calls, format_options),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ))
            .right_aligned(),
        ));
    }
    if show("apps") {
        totals_cells.push(Cell::new(Line::from(Span::styled(
            all_apps_text,
            Style::default().add_modifier(Modifier::DIM),
        ))));
    }
    if show("models") {
        totals_cells.push(Cell::new(wrap_model_usage_text(
            &all_models_text,
            models_column_width,
            Style::default().add_modifier(Modifier::DIM),
        )));
    }
    let total_row_height = if show("models") {
        wrap_model_usage_text(&all_models_text, models_column_width, Style::default()).height()
    } else {
        1
    };
    rows.push(Row::new(totals_cells).height(total_row_height.clamp(1, u16::MAX as usize) as u16));

    // Save the row count before moving rows into the table
    let total_rows = rows.len();

    let mut widths = vec![
        Constraint::Length(1), // Arrow
        Constraint::Length(period_width),
        Constraint::Length(10), // Cost
    ];
    if show("cached") {
        widths.push(Constraint::Length(TOKEN_COL_WIDTH));
    }
    if show("input") {
        widths.push(Constraint::Length(TOKEN_COL_WIDTH));
    }
    if show("output") {
        widths.push(Constraint::Length(TOKEN_COL_WIDTH));
    }
    widths.push(Constraint::Length(TOKEN_COL_WIDTH));
    if show("reason") {
        widths.push(Constraint::Length(TOKEN_COL_WIDTH));
    }
    if show("convs") {
        widths.push(Constraint::Length(COUNT_COL_WIDTH));
    }
    if show("tools") {
        widths.push(Constraint::Length(COUNT_COL_WIDTH));
    }
    if show("apps") {
        widths.push(Constraint::Length(apps_column_width as u16));
    }
    if show("models") {
        widths.push(Constraint::Length(models_column_width as u16));
    }
    let table = Table::new(rows, widths)
        .header(header)
        .block(Block::default().title(""))
        .row_highlight_style(Style::default().fg(accent))
        .flex(Flex::Start)
        .column_spacing(2);

    frame.render_stateful_widget(table, area, table_state);

    // Return the total number of rows in the table and whether there are estimated models
    (total_rows, has_estimated_models)
}

#[allow(clippy::too_many_arguments)]
fn draw_session_stats_table(
    frame: &mut Frame,
    area: Rect,
    sessions: &[SessionAggregate],
    format_options: &NumberFormatOptions,
    table_state: &mut TableState,
    window_offset: &mut usize,
    period_filter: Option<PeriodFilter>,
    sort_reversed: bool,
) {
    let header = Row::new(vec![
        Cell::new(""),
        Cell::new("Session"),
        Cell::new("Started"),
        Cell::new(Text::from("Cost").right_aligned()),
        Cell::new(Text::from("Cached Tks").right_aligned()),
        Cell::new(Text::from("Inp Tks").right_aligned()),
        Cell::new(Text::from("Outp Tks").right_aligned()),
        Cell::new(Text::from("Reason Tks").right_aligned()),
        Cell::new(Text::from("Tools").right_aligned()),
        Cell::new("Models"),
    ])
    .style(Style::default().add_modifier(Modifier::BOLD))
    .height(1);

    let filtered_sessions: Vec<SessionAggregate> = {
        let mut sessions = sessions_for_period(sessions, period_filter);
        if sort_reversed {
            sessions.reverse();
        }
        sessions
    };

    let total_session_rows = filtered_sessions.len();
    // Total rows in the table body: sessions + optional separator + totals row
    let total_rows = if total_session_rows > 0 {
        total_session_rows + 2
    } else {
        1 // Only totals row when there are no sessions
    };

    let selected_global = table_state
        .selected()
        .unwrap_or(0)
        .min(total_rows.saturating_sub(1));

    // Estimate how many rows fit: header takes 1 row, keep the rest for body.
    let max_body_rows = area.height.saturating_sub(1).max(1) as usize;

    // Render only a window that keeps the selection visible; maintain offset unless we hit edges.
    let mut window_start = if total_rows > 0 {
        (*window_offset).min(total_rows.saturating_sub(1))
    } else {
        0
    };

    if total_rows > max_body_rows {
        if selected_global < window_start {
            window_start = selected_global;
        } else if selected_global >= window_start + max_body_rows {
            window_start = selected_global + 1 - max_body_rows;
        }
    } else {
        window_start = 0;
    }

    *window_offset = window_start;
    let window_end = (window_start + max_body_rows).min(total_rows);

    let mut rows = Vec::new();

    // Recompute bests/totals for the filtered subset so highlighting and totals stay accurate.
    let mut best_cost_i: Option<usize> = None;
    let mut best_cached_tokens_i: Option<usize> = None;
    let mut best_input_tokens_i: Option<usize> = None;
    let mut best_output_tokens_i: Option<usize> = None;
    let mut best_reasoning_tokens_i: Option<usize> = None;
    let mut best_tool_calls_i: Option<usize> = None;

    let mut total_cost_cents: u64 = 0;
    let mut total_input_tokens: u64 = 0;
    let mut total_output_tokens: u64 = 0;
    let mut total_cached_tokens: u64 = 0;
    let mut total_reasoning_tokens: u64 = 0;
    let mut total_tool_calls: u64 = 0;
    let mut all_models = HashSet::new();

    for (idx, session) in filtered_sessions.iter().enumerate() {
        if best_cost_i
            .map(|best_idx| session.stats.cost_cents > filtered_sessions[best_idx].stats.cost_cents)
            .unwrap_or(true)
        {
            best_cost_i = Some(idx);
        }

        if best_cached_tokens_i
            .map(|best_idx| {
                session.stats.cached_tokens > filtered_sessions[best_idx].stats.cached_tokens
            })
            .unwrap_or(true)
        {
            best_cached_tokens_i = Some(idx);
        }

        if best_input_tokens_i
            .map(|best_idx| {
                session.stats.input_tokens > filtered_sessions[best_idx].stats.input_tokens
            })
            .unwrap_or(true)
        {
            best_input_tokens_i = Some(idx);
        }

        if best_output_tokens_i
            .map(|best_idx| {
                session.stats.output_tokens > filtered_sessions[best_idx].stats.output_tokens
            })
            .unwrap_or(true)
        {
            best_output_tokens_i = Some(idx);
        }

        if best_reasoning_tokens_i
            .map(|best_idx| {
                session.stats.reasoning_tokens > filtered_sessions[best_idx].stats.reasoning_tokens
            })
            .unwrap_or(true)
        {
            best_reasoning_tokens_i = Some(idx);
        }

        if best_tool_calls_i
            .map(|best_idx| session.stats.tool_calls > filtered_sessions[best_idx].stats.tool_calls)
            .unwrap_or(true)
        {
            best_tool_calls_i = Some(idx);
        }

        total_cost_cents += session.stats.cost_cents as u64;
        total_input_tokens += session.stats.input_tokens;
        total_output_tokens += session.stats.output_tokens;
        total_cached_tokens += session.stats.cached_tokens;
        total_reasoning_tokens += session.stats.reasoning_tokens;
        total_tool_calls += session.stats.tool_calls as u64;

        for &(model, _) in session.models.iter() {
            all_models.insert(model);
        }
    }

    let mut all_models_vec: Vec<&str> = all_models.into_iter().map(resolve_model).collect();
    all_models_vec.sort();
    let all_models_text = all_models_vec.join(", ");

    for (i, session) in filtered_sessions
        .iter()
        .enumerate()
        .take(window_end)
        .skip(window_start)
    {
        if i < total_session_rows {
            let session_display_name = session
                .session_name
                .clone()
                .unwrap_or_else(|| session.session_id.clone());

            // Truncate by characters, not bytes, to avoid panicking on multi-byte UTF-8
            let short_id = if session_display_name.chars().count() > 30 {
                let truncated: String = session_display_name.chars().take(30).collect();
                format!("{truncated}…")
            } else {
                session_display_name
            };

            let local_ts = session.first_timestamp.with_timezone(&Local);
            let ts_str = local_ts.format("%Y-%m-%d %H:%M").to_string();

            let session_cell = Line::from(Span::styled(
                short_id,
                Style::default().add_modifier(Modifier::DIM),
            ));

            let started_cell = Line::from(Span::raw(ts_str));

            let cost_cell = if best_cost_i == Some(i) {
                Line::from(Span::styled(
                    format!(
                        "{}{:.prec$}",
                        format_options.currency_symbol,
                        session.stats.cost(),
                        prec = format_options.cost_decimal_places
                    ),
                    Style::default().fg(Color::Red),
                ))
            } else {
                Line::from(Span::styled(
                    format!(
                        "{}{:.prec$}",
                        format_options.currency_symbol,
                        session.stats.cost(),
                        prec = format_options.cost_decimal_places
                    ),
                    Style::default().fg(Color::Yellow),
                ))
            }
            .right_aligned();

            let tw = TOKEN_COL_WIDTH as usize;

            let cached_cell = if best_cached_tokens_i == Some(i) {
                Line::from(Span::styled(
                    format_number_fit(session.stats.cached_tokens, format_options, tw),
                    Style::default().fg(Color::Red),
                ))
            } else {
                Line::from(Span::styled(
                    format_number_fit(session.stats.cached_tokens, format_options, tw),
                    Style::default().add_modifier(Modifier::DIM),
                ))
            }
            .right_aligned();

            let input_cell = if best_input_tokens_i == Some(i) {
                Line::from(Span::styled(
                    format_number_fit(session.stats.input_tokens, format_options, tw),
                    Style::default().fg(Color::Red),
                ))
            } else {
                Line::from(Span::raw(format_number_fit(
                    session.stats.input_tokens,
                    format_options,
                    tw,
                )))
            }
            .right_aligned();

            let output_cell = if best_output_tokens_i == Some(i) {
                Line::from(Span::styled(
                    format_number_fit(session.stats.output_tokens, format_options, tw),
                    Style::default().fg(Color::Red),
                ))
            } else {
                Line::from(Span::raw(format_number_fit(
                    session.stats.output_tokens,
                    format_options,
                    tw,
                )))
            }
            .right_aligned();

            let reasoning_cell = if best_reasoning_tokens_i == Some(i) {
                Line::from(Span::styled(
                    format_number_fit(session.stats.reasoning_tokens, format_options, tw),
                    Style::default().fg(Color::Red),
                ))
            } else {
                Line::from(Span::raw(format_number_fit(
                    session.stats.reasoning_tokens,
                    format_options,
                    tw,
                )))
            }
            .right_aligned();

            let tools_cell = if best_tool_calls_i == Some(i) {
                Line::from(Span::styled(
                    format_number(session.stats.tool_calls, format_options),
                    Style::default().fg(Color::Red),
                ))
            } else {
                Line::from(Span::styled(
                    format_number(session.stats.tool_calls, format_options),
                    Style::default().add_modifier(Modifier::DIM),
                ))
            }
            .right_aligned();

            // Per-session models column: sorted, deduplicated list of models used in this session
            let mut models_vec: Vec<&str> = session
                .models
                .iter()
                .map(|(s, _)| resolve_model(*s))
                .collect();
            models_vec.sort();
            models_vec.dedup();
            let models_text = models_vec.join(", ");

            let models_cell = Line::from(Span::styled(
                models_text,
                Style::default().add_modifier(Modifier::DIM),
            ));

            let row = Row::new(vec![
                Line::from(Span::raw("")),
                session_cell,
                started_cell,
                cost_cell,
                cached_cell,
                input_cell,
                output_cell,
                reasoning_cell,
                tools_cell,
                models_cell,
            ]);

            rows.push(row);
        } else if i == total_session_rows && total_session_rows > 0 {
            // Separator row
            let token_sep = "─".repeat(TOKEN_COL_WIDTH as usize);
            let separator_row = Row::new(vec![
                Line::from(Span::styled(
                    "",
                    Style::default().add_modifier(Modifier::DIM),
                )),
                Line::from(Span::styled(
                    "────────────────────────────────",
                    Style::default().add_modifier(Modifier::DIM),
                )),
                Line::from(Span::styled(
                    "─────────────────",
                    Style::default().add_modifier(Modifier::DIM),
                )),
                Line::from(Span::styled(
                    "──────────",
                    Style::default().add_modifier(Modifier::DIM),
                )),
                Line::from(Span::styled(
                    token_sep.clone(),
                    Style::default().add_modifier(Modifier::DIM),
                )),
                Line::from(Span::styled(
                    token_sep.clone(),
                    Style::default().add_modifier(Modifier::DIM),
                )),
                Line::from(Span::styled(
                    token_sep.clone(),
                    Style::default().add_modifier(Modifier::DIM),
                )),
                Line::from(Span::styled(
                    token_sep,
                    Style::default().add_modifier(Modifier::DIM),
                )),
                Line::from(Span::styled(
                    "─".repeat(COUNT_COL_WIDTH as usize),
                    Style::default().add_modifier(Modifier::DIM),
                )),
                Line::from(Span::styled(
                    "────────────",
                    Style::default().add_modifier(Modifier::DIM),
                )),
            ]);
            rows.push(separator_row);
        } else {
            // Totals row
            let total_cost = total_cost_cents as f64 / 100.0;
            let tw = TOKEN_COL_WIDTH as usize;
            let totals_row = Row::new(vec![
                Line::from(Span::raw("")),
                Line::from(Span::styled(
                    format!("Total ({} sessions)", total_session_rows),
                    Style::default().add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::raw("")),
                Line::from(Span::styled(
                    format!(
                        "{}{total_cost:.prec$}",
                        format_options.currency_symbol,
                        prec = format_options.cost_decimal_places
                    ),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ))
                .right_aligned(),
                Line::from(Span::styled(
                    format_number_fit(total_cached_tokens, format_options, tw),
                    Style::default()
                        .add_modifier(Modifier::DIM)
                        .add_modifier(Modifier::BOLD),
                ))
                .right_aligned(),
                Line::from(Span::styled(
                    format_number_fit(total_input_tokens, format_options, tw),
                    Style::default().add_modifier(Modifier::BOLD),
                ))
                .right_aligned(),
                Line::from(Span::styled(
                    format_number_fit(total_output_tokens, format_options, tw),
                    Style::default().add_modifier(Modifier::BOLD),
                ))
                .right_aligned(),
                Line::from(Span::styled(
                    format_number_fit(total_reasoning_tokens, format_options, tw),
                    Style::default().add_modifier(Modifier::BOLD),
                ))
                .right_aligned(),
                Line::from(Span::styled(
                    format_number(total_tool_calls, format_options),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ))
                .right_aligned(),
                Line::from(Span::styled(
                    all_models_text.clone(),
                    Style::default().add_modifier(Modifier::DIM),
                )),
            ]);
            rows.push(totals_row);
        }
    }

    let mut render_state = TableState::default();
    render_state.select(Some(selected_global.saturating_sub(window_start)));

    let table = Table::new(
        rows,
        [
            Constraint::Length(1),               // Arrow / highlight symbol space
            Constraint::Length(32),              // Session (increased width for name)
            Constraint::Length(17),              // Started
            Constraint::Length(10),              // Cost
            Constraint::Length(TOKEN_COL_WIDTH), // Cached Tks
            Constraint::Length(TOKEN_COL_WIDTH), // Input
            Constraint::Length(TOKEN_COL_WIDTH), // Output
            Constraint::Length(TOKEN_COL_WIDTH), // Reason Tks
            Constraint::Length(COUNT_COL_WIDTH), // Tools
            Constraint::Min(10),                 // Models
        ],
    )
    .header(header)
    .block(Block::default().title(""))
    .highlight_symbol("→")
    .row_highlight_style(Style::new().blue())
    .column_spacing(2);

    frame.render_stateful_widget(table, area, &mut render_state);
}

fn draw_summary_stats(
    frame: &mut Frame,
    area: Rect,
    filtered_stats: &[SharedAnalyzerView],
    format_options: &NumberFormatOptions,
    period_filter: Option<PeriodFilter>,
) {
    // Aggregate stats from all tools, optionally filtered to a single period
    let mut total_cost_cents: u64 = 0;
    let mut total_cached: u64 = 0;
    let mut total_input: u64 = 0;
    let mut total_output: u64 = 0;
    let mut total_reasoning: u64 = 0;
    let mut total_tool_calls: u64 = 0;
    let mut all_days = HashSet::new();

    for stats_arc in filtered_stats {
        let stats = stats_arc.read();
        let period_stats = if matches!(period_filter, Some(PeriodFilter::Hour { .. })) {
            AggregateStatsData::Owned(aggregate_session_stats_by_hour(
                &stats.session_aggregates,
                false,
            ))
        } else {
            AggregateStatsData::Borrowed(&stats.daily_stats)
        };

        for (period, day_stats) in period_stats.as_map() {
            if let Some(filter) = period_filter {
                let matches = if matches!(filter, PeriodFilter::Hour { .. }) {
                    filter.matches_hour_key(period)
                } else {
                    filter.matches_compact_date(day_stats.date)
                };
                if !matches {
                    continue;
                }
            }

            total_cost_cents += day_stats.stats.cost_cents as u64;
            total_cached += day_stats.stats.cached_tokens;
            total_input += day_stats.stats.input_tokens;
            total_output += day_stats.stats.output_tokens;
            total_reasoning += day_stats.stats.reasoning_tokens;
            total_tool_calls += day_stats.stats.tool_calls as u64;

            // Collect unique days across all tools that have actual data
            if day_stats.stats.cost_cents > 0
                || day_stats.stats.input_tokens > 0
                || day_stats.stats.output_tokens > 0
                || day_stats.stats.reasoning_tokens > 0
                || day_stats.stats.cached_tokens > 0
                || day_stats.stats.tool_calls > 0
                || day_stats.ai_messages > 0
                || day_stats.conversations > 0
            {
                all_days.insert(day_stats.date);
            }
        }
    }

    let total_tokens = total_cached + total_input + total_output;
    let total_cost = total_cost_cents as f64 / 100.0;
    let tools_count = filtered_stats.len();

    // Define summary rows with labels and values
    let summary_rows = vec![
        ("Tools:", format!("{tools_count} tracked"), Color::Cyan),
        (
            "Tokens:",
            format_number(total_tokens, format_options),
            Color::LightBlue,
        ),
        (
            "Reasoning:",
            format_number(total_reasoning, format_options),
            Color::Red,
        ),
        (
            "Tool Calls:",
            format_number(total_tool_calls, format_options),
            Color::LightGreen,
        ),
        (
            "Cost:",
            format!(
                "{}{total_cost:.prec$}",
                format_options.currency_symbol,
                prec = format_options.cost_decimal_places
            ),
            Color::LightYellow,
        ),
        ("Days tracked:", all_days.len().to_string(), Color::White),
    ];

    // Find the maximum label width for alignment
    let max_label_width = summary_rows
        .iter()
        .map(|(label, _, _)| label.len())
        .max()
        .unwrap_or(0);

    // Create lines with consistent spacing
    let mut summary_lines: Vec<Line> = summary_rows
        .into_iter()
        .map(|(label, value, color)| {
            Line::from(vec![
                Span::raw(format!("{label:<max_label_width$}")),
                Span::raw("      "), // 6 spaces between label and value
                Span::styled(value, Style::new().fg(color).bold()),
            ])
        })
        .collect();

    summary_lines.insert(
        0,
        Line::from(vec![Span::styled(
            "-----------------------------",
            Style::default().dim(),
        )]),
    );

    // Show "Totals" or "Totals for <period>" depending on filter
    let title = if let Some(filter) = period_filter {
        format!(
            "Totals for {}",
            format_aggregate_period_for_display(&filter.display_key(), filter.view_mode())
        )
    } else {
        "Totals".to_string()
    };
    summary_lines.insert(
        0,
        Line::from(vec![Span::styled(title, Style::default().bold().dim())]),
    );

    let summary_widget =
        Paragraph::new(Text::from(summary_lines)).block(Block::default().title(""));
    frame.render_widget(summary_widget, area);
}

/// Initialize or resize table states to match the number of analyzers with data.
///
/// Preserves existing table states when resizing and creates new states for
/// newly discovered analyzers. Clamps `selected_tab` to valid bounds.
fn update_table_states(
    table_states: &mut Vec<TableState>,
    current_stats: &MultiAnalyzerStatsView,
    selected_tab: &mut usize,
) {
    let filtered_count = current_stats
        .analyzer_stats
        .iter()
        .filter(|stats| has_data_shared(stats))
        .count();
    let display_count = if filtered_count > 0 {
        filtered_count + 1
    } else {
        0
    };

    // Preserve existing table states when resizing
    let old_states = table_states.clone();
    table_states.clear();

    for i in 0..display_count {
        let state = if i < old_states.len() {
            // Preserve existing state if available
            old_states[i]
        } else {
            // Create new state for new analyzers
            let mut new_state = TableState::default();
            new_state.select(Some(0));
            new_state
        };
        table_states.push(state);
    }

    // Ensure selected tab is within bounds
    if *selected_tab >= display_count && display_count > 0 {
        *selected_tab = display_count - 1;
    }
}

/// Resize the session window offsets vector to match the filtered analyzer count.
///
/// Preserves existing offset values when growing; new entries start at offset 0.
fn update_window_offsets(window_offsets: &mut Vec<usize>, filtered_count: &usize) {
    let old = window_offsets.clone();
    window_offsets.clear();

    for i in 0..*filtered_count {
        if i < old.len() {
            window_offsets.push(old[i]);
        } else {
            window_offsets.push(0);
        }
    }
}

/// Resize the period filter vector to match the filtered analyzer count.
///
/// Preserves existing filter values when growing; new entries default to `None`.
fn update_period_filters(filters: &mut Vec<Option<PeriodFilter>>, filtered_count: &usize) {
    filters.resize(*filtered_count, None);
}

/// Build a callback that prints upload progress to stdout with animated dots.
///
/// The callback takes `(current, total)` message counts and prints a status line
/// that updates in place. Dots animate every 500ms to show activity.
pub fn create_upload_progress_callback(
    format_options: &NumberFormatOptions,
) -> impl Fn(usize, usize) + '_ {
    static LAST_CURRENT: AtomicUsize = AtomicUsize::new(0);
    static DOTS: AtomicUsize = AtomicUsize::new(0);
    static LAST_DOTS_UPDATE: AtomicU64 = AtomicU64::new(0);

    move |current: usize, total: usize| {
        let last = LAST_CURRENT.load(Ordering::Relaxed);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let last_update = LAST_DOTS_UPDATE.load(Ordering::Relaxed);

        let mut should_update = false;

        if current != last {
            // Progress changed - update current but keep dots timing
            LAST_CURRENT.store(current, Ordering::Relaxed);
            should_update = true;
        }

        if now - last_update >= 500 {
            // 500ms between dot updates
            // Enough time passed - advance dots animation
            let dots = DOTS.load(Ordering::Relaxed);
            DOTS.store((dots + 1) % 4, Ordering::Relaxed);
            LAST_DOTS_UPDATE.store(now, Ordering::Relaxed);
            should_update = true;
        }

        if should_update {
            let current_dots = DOTS.load(Ordering::Relaxed);
            let dots_str = ".".repeat(current_dots);
            print!(
                "\r\x1b[KUploading {}/{} messages{}",
                format_number(current as u64, format_options),
                format_number(total as u64, format_options),
                dots_str
            );
            let _ = Write::flush(&mut stdout());
        }
    }
}

/// Print a success message after upload completes.
///
/// Displays a checkmark and the total number of messages uploaded in green.
pub fn show_upload_success(total: usize, format_options: &NumberFormatOptions) {
    let _ = execute!(
        stdout(),
        Print("\r"),
        SetForegroundColor(crossterm::style::Color::DarkGreen),
        Print(format!(
            "✓ Successfully uploaded {} messages\n",
            format_number(total as u64, format_options)
        )),
        ResetColor
    );
}

/// Print an error message when upload fails.
///
/// Displays an X mark and the error message in red.
pub fn show_upload_error(error: &str) {
    let _ = execute!(
        stdout(),
        Print("\r"),
        SetForegroundColor(crossterm::style::Color::DarkRed),
        Print(format!("✕ {error}\n")),
        ResetColor
    );
}

/// Display a dry-run summary of what would be uploaded
pub fn show_upload_dry_run(
    messages: &[crate::types::ConversationMessage],
    format_options: &NumberFormatOptions,
) {
    use std::collections::BTreeMap;

    if messages.is_empty() {
        let _ = execute!(
            stdout(),
            SetForegroundColor(crossterm::style::Color::DarkYellow),
            Print("⊘ Dry run: No messages to upload\n"),
            ResetColor
        );
        return;
    }

    // Aggregate stats
    let mut total_input_tokens: u64 = 0;
    let mut total_output_tokens: u64 = 0;
    let mut total_cost: f64 = 0.0;
    let mut models: BTreeMap<String, u64> = BTreeMap::new();
    let mut applications: BTreeMap<String, u64> = BTreeMap::new();
    let mut earliest_date: Option<chrono::DateTime<chrono::Utc>> = None;
    let mut latest_date: Option<chrono::DateTime<chrono::Utc>> = None;

    for msg in messages {
        total_input_tokens += msg.stats.input_tokens;
        total_output_tokens += msg.stats.output_tokens;
        total_cost += msg.stats.cost;

        if let Some(ref model) = msg.model {
            *models.entry(model.clone()).or_insert(0) += 1;
        }

        let app_name = format!("{:?}", msg.application);
        *applications.entry(app_name).or_insert(0) += 1;

        match earliest_date {
            Some(d) if msg.date < d => earliest_date = Some(msg.date),
            None => earliest_date = Some(msg.date),
            _ => {}
        }
        match latest_date {
            Some(d) if msg.date > d => latest_date = Some(msg.date),
            None => latest_date = Some(msg.date),
            _ => {}
        }
    }

    // Print header
    let _ = execute!(
        stdout(),
        SetForegroundColor(crossterm::style::Color::DarkYellow),
        Print("⊘ Dry run: The following would be uploaded:\n"),
        ResetColor
    );

    // Print summary
    println!();
    println!(
        "  Messages:      {}",
        format_number(messages.len() as u64, format_options)
    );
    println!(
        "  Input tokens:  {}",
        format_number(total_input_tokens, format_options)
    );
    println!(
        "  Output tokens: {}",
        format_number(total_output_tokens, format_options)
    );
    println!("  Total cost:    ${:.4}", total_cost);

    // Print date range
    if let (Some(earliest), Some(latest)) = (earliest_date, latest_date) {
        println!();
        println!(
            "  Date range:    {} to {}",
            earliest.format("%Y-%m-%d"),
            latest.format("%Y-%m-%d")
        );
    }

    // Print applications breakdown
    if !applications.is_empty() {
        println!();
        println!("  Applications:");
        for (app, count) in &applications {
            println!(
                "    {}: {} messages",
                app,
                format_number(*count, format_options)
            );
        }
    }

    // Print model breakdown
    if !models.is_empty() {
        println!();
        println!("  Models:");
        for (model, count) in &models {
            println!(
                "    {}: {} messages",
                model,
                format_number(*count, format_options)
            );
        }
    }

    println!();
    let _ = execute!(
        stdout(),
        SetForegroundColor(crossterm::style::Color::DarkGrey),
        Print("  Run without --dry-run to upload\n"),
        ResetColor
    );
}
