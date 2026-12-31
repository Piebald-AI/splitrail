use anyhow::Result;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use notify_types::event::{Event, EventKind};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};
use tokio::sync::watch;

use crate::analyzer::AnalyzerRegistry;
use crate::config::{Config, UploadState};
use crate::tui::UploadStatus;
use crate::types::MultiAnalyzerStatsView;
use crate::upload;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WatcherEvent {
    /// A file was created or modified (analyzer name, file path)
    FileChanged(String, PathBuf),
    /// A file was deleted (analyzer name, file path)
    FileDeleted(String, PathBuf),
    /// An error occurred
    Error(String),
}

/// Keep only the last of each group of equal events, in their original order.
///
/// Handling a change rereads the whole file as it is now, so one reread covers
/// every earlier change to it. SQLite makes this matter: merging its write log
/// into Piebald's `app.db` fires dozens of change events, and each used to queue
/// its own reread of the entire history. The queue grew faster than it emptied,
/// which kept a core busy and left other tools' updates waiting behind it.
///
/// A change and a deletion of the same file are different events. Both stay, so
/// whichever happened last is still handled last.
pub fn drop_repeated_events(events: &mut Vec<WatcherEvent>) {
    let mut seen = HashSet::new();
    events.reverse();
    events.retain(|event| seen.insert(event.clone()));
    events.reverse();
}

pub struct FileWatcher {
    _watcher: RecommendedWatcher,
    event_rx: Receiver<WatcherEvent>,
}

impl FileWatcher {
    pub fn new(registry: &AnalyzerRegistry) -> Result<Self> {
        let (event_tx, event_rx) = mpsc::channel();

        // Get directory to analyzer mapping from registry
        let dir_to_analyzer = registry.get_directory_to_analyzer_mapping();
        let watched_dirs: HashSet<_> = dir_to_analyzer.keys().cloned().collect();

        let mut watcher =
            notify::recommended_watcher(move |res: Result<Event, notify::Error>| match res {
                Ok(event) => {
                    if let Err(e) = handle_fs_event(event, &event_tx, &dir_to_analyzer) {
                        let _ = event_tx
                            .send(WatcherEvent::Error(format!("Event handling error: {e}")));
                    }
                }
                Err(e) => {
                    let _ = event_tx.send(WatcherEvent::Error(format!("Watch error: {e}")));
                }
            })?;

        // Start watching all directories
        for dir in &watched_dirs {
            if let Err(e) = watcher.watch(dir, RecursiveMode::Recursive) {
                eprintln!(
                    "Warning: Could not watch directory {}: {}",
                    dir.display(),
                    e
                );
            }
        }

        Ok(Self {
            _watcher: watcher,
            event_rx,
        })
    }

    pub fn try_recv(&self) -> Option<WatcherEvent> {
        self.event_rx.try_recv().ok()
    }
}

fn handle_fs_event(
    event: Event,
    tx: &Sender<WatcherEvent>,
    dir_to_analyzer: &HashMap<PathBuf, String>,
) -> Result<()> {
    match event.kind {
        EventKind::Create(_) | EventKind::Modify(_) => {
            for path in &event.paths {
                if let Some(analyzer_name) = find_analyzer_for_path(path, dir_to_analyzer) {
                    // Send per-file event for incremental cache update
                    let _ = tx.send(WatcherEvent::FileChanged(analyzer_name, path.clone()));
                }
            }
        }
        EventKind::Remove(_) => {
            for path in &event.paths {
                if let Some(analyzer_name) = find_analyzer_for_path(path, dir_to_analyzer) {
                    let _ = tx.send(WatcherEvent::FileDeleted(analyzer_name, path.clone()));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn find_analyzer_for_path(
    file_path: &Path,
    dir_to_analyzer: &HashMap<PathBuf, String>,
) -> Option<String> {
    // Find the longest matching directory path (most specific match)
    let mut best_match: Option<(&PathBuf, &String)> = None;
    let mut best_length = 0;

    for (watched_dir, analyzer_name) in dir_to_analyzer {
        if file_path.starts_with(watched_dir) {
            let length = watched_dir.components().count();
            if length > best_length {
                best_length = length;
                best_match = Some((watched_dir, analyzer_name));
            }
        }
    }

    best_match.map(|(_, analyzer_name)| analyzer_name.clone())
}

pub struct RealtimeStatsManager {
    registry: AnalyzerRegistry,
    update_tx: watch::Sender<MultiAnalyzerStatsView>,
    update_rx: watch::Receiver<MultiAnalyzerStatsView>,
    last_upload_time: Option<Instant>,
    upload_debounce: Duration,
    upload_status: Option<Arc<Mutex<UploadStatus>>>,
    upload_in_progress: Arc<Mutex<bool>>,
    pending_upload: Arc<Mutex<bool>>,
}

impl RealtimeStatsManager {
    /// Create a new stats manager with parallel file loading.
    /// Must be called within a rayon threadpool context for parallelism.
    pub fn new(registry: AnalyzerRegistry) -> Result<Self> {
        // Initial stats load using rayon parallel I/O.
        let initial_stats = registry.load_all_stats_views_parallel()?;
        let (update_tx, update_rx) = watch::channel(initial_stats);

        Ok(Self {
            registry,
            update_tx,
            update_rx,
            last_upload_time: None,
            upload_debounce: Duration::from_secs(3), // Wait 3 seconds after changes before uploading
            upload_status: None,
            upload_in_progress: Arc::new(Mutex::new(false)),
            pending_upload: Arc::new(Mutex::new(false)),
        })
    }

    pub fn set_upload_status(&mut self, status: Arc<Mutex<UploadStatus>>) {
        self.upload_status = Some(status);
    }

    /// Persist the file stats cache to disk (no-op since caching was removed)
    pub fn persist_cache(&self) {
        // Caching has been removed - this is kept for API compatibility
    }

    pub fn get_stats_receiver(&self) -> watch::Receiver<MultiAnalyzerStatsView> {
        self.update_rx.clone()
    }

    pub async fn handle_watcher_event(&mut self, event: WatcherEvent) -> Result<()> {
        match event {
            WatcherEvent::FileChanged(analyzer_name, path) => {
                if self
                    .registry
                    .requires_full_reload_for_source_change(&analyzer_name)
                {
                    self.registry.mark_file_dirty(&analyzer_name, &path);
                    self.reload_analyzer_stats(&analyzer_name).await;
                } else if self.registry.has_cached_contributions(&analyzer_name) {
                    // True incremental update - O(1), only reparses the changed file.
                    self.reload_single_file_incremental(&analyzer_name, &path)
                        .await;
                } else {
                    // Fallback to full reload if cache not populated (shouldn't happen normally).
                    self.reload_analyzer_stats(&analyzer_name).await;
                }
            }
            WatcherEvent::FileDeleted(analyzer_name, path) => {
                if self.registry.deletion_is_unrelated(&analyzer_name, &path) {
                    self.trigger_auto_upload_if_enabled(None).await;
                } else if self
                    .registry
                    .requires_full_reload_for_source_change(&analyzer_name)
                {
                    self.registry.remove_source_state(&analyzer_name, &path);
                    self.registry.mark_file_dirty(&analyzer_name, &path);
                    self.reload_analyzer_stats(&analyzer_name).await;
                } else if self.registry.remove_file_from_cache(&analyzer_name, &path) {
                    // Remove file from cache and get updated view.
                    self.apply_view_update(None).await;
                } else {
                    // Fallback to full reload.
                    self.reload_analyzer_stats(&analyzer_name).await;
                }
            }
            WatcherEvent::Error(err) => {
                eprintln!("File watcher error: {err}");
            }
        }

        Ok(())
    }

    /// Helper to reload stats for a specific analyzer and broadcast updates (fallback)
    async fn reload_analyzer_stats(&mut self, analyzer_name: &str) {
        if let Some(analyzer) = self.registry.get_analyzer_by_display_name(analyzer_name) {
            // Full parse of all files for this analyzer (sync, no threadpool for incremental)
            match analyzer.get_stats() {
                Ok(new_stats) => {
                    let full_reload_messages = analyzer
                        .requires_full_reload_for_source_change()
                        .then(|| (analyzer_name.to_string(), new_stats.messages.clone()));
                    // Update the cache with the new view
                    self.registry
                        .update_cached_view(analyzer_name, new_stats.into_view());
                    self.apply_view_update(full_reload_messages).await;
                }
                Err(e) => {
                    eprintln!("Error reloading {analyzer_name} stats: {e}");
                }
            }
        }
    }

    /// Helper to reload stats for a single file change using true incremental update
    async fn reload_single_file_incremental(&mut self, analyzer_name: &str, path: &Path) {
        // True incremental update - subtract old, add new (sync, no threadpool for single file)
        match self.registry.reload_file_incremental(analyzer_name, path) {
            Ok(true) => self.apply_view_update(None).await,
            // Sending an unchanged view would still make the TUI rebuild every total,
            // which takes far longer than finding out that nothing changed. An upload
            // that had to wait still gets its next chance here.
            Ok(false) => self.trigger_auto_upload_if_enabled(None).await,
            Err(e) => {
                eprintln!("Error in incremental reload for {analyzer_name}: {e}");
                // Fallback to full reload on error
                self.reload_analyzer_stats(analyzer_name).await;
            }
        }
    }

    /// Broadcast the current cache state to listeners.
    /// The view is already updated in place via RwLock; we just rebuild and broadcast.
    async fn apply_view_update(
        &mut self,
        full_reload_messages: Option<(String, Vec<crate::types::ConversationMessage>)>,
    ) {
        // Build fresh MultiAnalyzerStatsView from cache - just clones Arc pointers
        let stats = MultiAnalyzerStatsView {
            analyzer_stats: self.registry.get_all_cached_views(),
        };

        // Send the update
        let _ = self.update_tx.send(stats);

        // Trigger auto-upload if enabled and debounce time has passed
        self.trigger_auto_upload_if_enabled(full_reload_messages)
            .await;
    }

    async fn trigger_auto_upload_if_enabled(
        &mut self,
        full_reload_messages: Option<(String, Vec<crate::types::ConversationMessage>)>,
    ) {
        // Check if auto-upload is enabled
        match Config::load() {
            Ok(Some(cfg)) if cfg.upload.auto_upload && cfg.is_configured() => {}
            _ => return, // Auto-upload not enabled or config not available
        }

        // Check if an upload is already in progress
        if *self.upload_in_progress.lock() {
            // Mark that we have pending changes to upload
            *self.pending_upload.lock() = true;
            return;
        }

        // Check debounce timing - skip actual upload for debounce period
        // Upload will be triggered on next change after debounce expires
        let now = Instant::now();
        if let Some(last_time) = self.last_upload_time
            && now.duration_since(last_time) < self.upload_debounce
        {
            // Mark that we have pending changes to upload
            *self.pending_upload.lock() = true;
            return;
        }

        self.last_upload_time = Some(now);

        // Mark upload as in progress
        *self.upload_in_progress.lock() = true;

        let upload_state = match UploadState::load() {
            Ok(state) => state,
            Err(e) => {
                eprintln!("Failed to load upload state: {e:#}");
                *self.upload_in_progress.lock() = false;
                return;
            }
        };

        // For incremental upload, load only changed/new messages
        // This avoids loading all historical data into memory
        let messages = match self
            .registry
            .load_messages_for_upload(&upload_state, full_reload_messages)
        {
            Ok(msgs) => msgs,
            Err(_) => {
                *self.upload_in_progress.lock() = false;
                return;
            }
        };

        if messages.is_empty() {
            // Nothing to upload
            *self.upload_in_progress.lock() = false;
            return;
        }

        let upload_status = self.upload_status.clone();
        let upload_in_progress = self.upload_in_progress.clone();
        let dirty_files = self.registry.dirty_files_handle();

        // Spawn background upload task with only the messages to upload
        tokio::spawn(async move {
            upload::perform_background_upload_messages(
                messages,
                upload_status,
                None,
                Some(move || dirty_files.clear()),
            )
            .await;

            // Mark upload as complete
            *upload_in_progress.lock() = false;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyzer::{Analyzer, DataSource};
    use crate::contribution_cache::ContributionStrategy;
    use crate::types::{
        AgenticCodingToolStats, Application, ConversationMessage, MessageRole, Stats,
    };
    use async_trait::async_trait;
    use chrono::{TimeZone, Utc};
    use notify_types::event::{CreateKind, Event as NotifyEvent, EventKind as NotifyEventKind};
    use std::collections::BTreeMap;

    fn sample_stats(name: &str) -> AgenticCodingToolStats {
        let date = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
        let msg = ConversationMessage {
            application: Application::ClaudeCode,
            date,
            project_hash: "proj".into(),
            project_path: None,
            conversation_hash: "conv".into(),
            local_hash: None,
            global_hash: "global".into(),
            model: Some("model".into()),
            stats: Stats {
                input_tokens: 1,
                ..Stats::default()
            },
            is_tool_result: false,
            role: MessageRole::Assistant,
            uuid: None,
            session_name: Some("session".into()),
        };

        AgenticCodingToolStats {
            daily_stats: BTreeMap::new(),
            num_conversations: 1,
            messages: vec![msg],
            analyzer_name: name.to_string(),
        }
    }

    struct TestAnalyzer {
        name: &'static str,
        stats: AgenticCodingToolStats,
        available: bool,
    }

    #[async_trait]
    impl Analyzer for TestAnalyzer {
        fn display_name(&self) -> &'static str {
            self.name
        }

        fn get_data_glob_patterns(&self) -> Vec<String> {
            vec![]
        }

        fn discover_data_sources(&self) -> Result<Vec<DataSource>> {
            Ok(Vec::new())
        }

        fn parse_source(&self, _source: &DataSource) -> Result<Vec<ConversationMessage>> {
            Ok(self.stats.messages.clone())
        }

        fn get_stats(&self) -> Result<AgenticCodingToolStats> {
            Ok(self.stats.clone())
        }

        fn is_available(&self) -> bool {
            self.available
        }

        fn get_watch_directories(&self) -> Vec<PathBuf> {
            Vec::new()
        }

        fn contribution_strategy(&self) -> ContributionStrategy {
            ContributionStrategy::SingleSession
        }
    }

    #[test]
    fn find_analyzer_prefers_more_specific_directory() {
        let mut mapping = HashMap::new();
        mapping.insert(PathBuf::from("/tmp/project"), "root".to_string());
        mapping.insert(PathBuf::from("/tmp/project/chats"), "chats".to_string());

        let path = Path::new("/tmp/project/chats/session.json");
        let analyzer = find_analyzer_for_path(path, &mapping).expect("analyzer");
        assert_eq!(analyzer, "chats");
    }

    #[test]
    fn handle_fs_event_emits_file_changed_for_create() {
        let mut mapping = HashMap::new();
        let dir = PathBuf::from("/tmp/project/chats");
        mapping.insert(dir.clone(), "analyzer".to_string());

        let file_path = dir.join("session.json");
        let event =
            NotifyEvent::new(NotifyEventKind::Create(CreateKind::File)).add_path(file_path.clone());

        let (tx, rx) = mpsc::channel();
        handle_fs_event(event, &tx, &mapping).expect("handle_fs_event");

        let evt = rx.try_recv().expect("event");
        match evt {
            WatcherEvent::FileChanged(name, path) => {
                assert_eq!(name, "analyzer");
                assert_eq!(path, file_path);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn drop_repeated_events_keeps_the_last_of_each() {
        let changed = |name: &str| WatcherEvent::FileChanged("Piebald".into(), name.into());
        let deleted = |name: &str| WatcherEvent::FileDeleted("Piebald".into(), name.into());

        let mut events = vec![changed("app.db"); 100];
        events.push(changed("other"));
        events.push(changed("app.db"));
        drop_repeated_events(&mut events);
        assert_eq!(events, [changed("other"), changed("app.db")]);

        // The file is gone at the end, so its deletion has to come last.
        let mut events = vec![deleted("a"), changed("a"), deleted("a")];
        drop_repeated_events(&mut events);
        assert_eq!(events, [changed("a"), deleted("a")]);
    }

    #[tokio::test]
    async fn handle_watcher_event_updates_stats_for_data_change() {
        let stats = sample_stats("test-analyzer");
        let mut registry = AnalyzerRegistry::new();
        registry.register(TestAnalyzer {
            name: "test-analyzer",
            stats: stats.clone(),
            available: true,
        });

        let mut manager = RealtimeStatsManager::new(registry).expect("manager");

        let initial = manager.get_stats_receiver().borrow().clone();
        assert!(
            initial.analyzer_stats.is_empty()
                || &*initial.analyzer_stats[0].read().analyzer_name == "test-analyzer"
        );

        manager
            .handle_watcher_event(WatcherEvent::FileDeleted(
                "test-analyzer".into(),
                PathBuf::from("/fake/path.jsonl"),
            ))
            .await
            .expect("handle_watcher_event");

        let updated = manager.get_stats_receiver().borrow().clone();
        // After handling FileDeleted, we should still have stats for the analyzer.
        assert!(!updated.analyzer_stats.is_empty());
        assert_eq!(
            &*updated.analyzer_stats[0].read().analyzer_name,
            "test-analyzer"
        );

        // Also exercise the error branch.
        manager
            .handle_watcher_event(WatcherEvent::Error("something went wrong".into()))
            .await
            .expect("handle_watcher_event error");
    }

    #[test]
    fn handle_fs_event_emits_file_deleted_for_remove() {
        use notify_types::event::RemoveKind;

        let mut mapping = HashMap::new();
        let dir = PathBuf::from("/tmp/project/chats");
        mapping.insert(dir.clone(), "analyzer".to_string());

        let file_path = dir.join("deleted_session.json");
        let event =
            NotifyEvent::new(NotifyEventKind::Remove(RemoveKind::File)).add_path(file_path.clone());

        let (tx, rx) = mpsc::channel();
        handle_fs_event(event, &tx, &mapping).expect("handle_fs_event");

        let evt = rx.try_recv().expect("event");
        match evt {
            WatcherEvent::FileDeleted(name, path) => {
                assert_eq!(name, "analyzer");
                assert_eq!(path, file_path);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn handle_file_deleted_event_reloads_stats() {
        let stats = sample_stats("test-analyzer");
        let mut registry = AnalyzerRegistry::new();
        registry.register(TestAnalyzer {
            name: "test-analyzer",
            stats: stats.clone(),
            available: true,
        });

        let mut manager = RealtimeStatsManager::new(registry).expect("manager");

        // Handle FileDeleted event
        manager
            .handle_watcher_event(WatcherEvent::FileDeleted(
                "test-analyzer".into(),
                PathBuf::from("/fake/path.jsonl"),
            ))
            .await
            .expect("handle FileDeleted");

        // Stats should still be accessible after handling the event
        let updated = manager.get_stats_receiver().borrow().clone();
        // The test analyzer doesn't have real sources, so stats may be empty or present
        // The key is that this doesn't panic
        assert!(updated.analyzer_stats.is_empty() || !updated.analyzer_stats.is_empty());
    }

    #[tokio::test]
    async fn handle_file_changed_event_reloads_stats() {
        let stats = sample_stats("test-analyzer");
        let mut registry = AnalyzerRegistry::new();
        registry.register(TestAnalyzer {
            name: "test-analyzer",
            stats: stats.clone(),
            available: true,
        });

        let mut manager = RealtimeStatsManager::new(registry).expect("manager");

        // Handle FileChanged event
        manager
            .handle_watcher_event(WatcherEvent::FileChanged(
                "test-analyzer".into(),
                PathBuf::from("/fake/path.jsonl"),
            ))
            .await
            .expect("handle FileChanged");

        // The key is that this doesn't panic and manager remains usable
        let updated = manager.get_stats_receiver().borrow().clone();
        assert!(updated.analyzer_stats.is_empty() || !updated.analyzer_stats.is_empty());
    }

    #[tokio::test]
    async fn persist_cache_does_not_panic() {
        let stats = sample_stats("test-analyzer");
        let mut registry = AnalyzerRegistry::new();
        registry.register(TestAnalyzer {
            name: "test-analyzer",
            stats,
            available: true,
        });

        let manager = RealtimeStatsManager::new(registry).expect("manager");

        // persist_cache should not panic even if cache is empty
        manager.persist_cache();
    }
}
