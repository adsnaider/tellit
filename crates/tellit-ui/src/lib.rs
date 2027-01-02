//! Leptos client-side WebAssembly frontend for `tellit`.
//!
//! Renders the Jujutsu DAG revision sidebar, top-bar change and evolog comparison pickers,
//! rebase-isolation toggle, approval button, changed-files tree, and live `/api/watch` updates.
//!
//! # Examples
//!
//! ```
//! use tellit_types::{HeartbeatEvent, JjStatusResponse};
//! use tellit_ui::{ConnectionState, RepoStatusState};
//!
//! let conn = ConnectionState::Connecting.on_heartbeat(HeartbeatEvent::Connected);
//! assert_eq!(conn, ConnectionState::Live);
//! assert_eq!(conn.label(), "Live");
//!
//! let repo = RepoStatusState::Loaded(JjStatusResponse::jj("/workspace/tellit"));
//! assert_eq!(repo.badge_label(), "jj workspace");
//! ```

extern crate alloc;

mod api;
mod components;
mod route;
mod state;

use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use std::collections::{HashMap, HashSet};

use leptos::ev;
use leptos::prelude::*;
use leptos::task::spawn_local;
use tellit_types::{
    AppearanceSettings, CommentSide, CreateCommentRequest, DiffFile, FileStatus, JjChange,
    JjCommentThread, JjCommit, JjDiffResponse, JjGraphRow, LineRangeSpec, ThemePreference,
    WatchEvent,
};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{KeyboardEvent, MouseEvent, ScrollLogicalPosition};

use components::change_overview::{
    ChangeOverview, compute_element_align_scroll_top, compute_overview_row_collapse_offset,
};
use components::comments::{CommentReplyEvent, CommentsDrawer, UnresolvedJumpMenu};
use components::file_list::{FileList, FileTreeEntry};
use components::help_modal::HelpModal;
use components::keyboard::{
    self, CursorPosition, FullLineCursor, NavigationDirection, NavigationTarget,
};
use components::markdown_diff::MarkdownRenderMode;
use components::markdown_diff::comments::{
    is_thread_line_in_chunks, preferred_markdown_view_for_thread,
};
use components::markdown_diff::scroll_anchor::{
    ScrollSurface, ViewScrollAnchor, ViewScrollTarget, capture_view_scroll_anchor,
    required_window_limit_for_full_line, switch_markdown_mode_for_line,
};
use components::review_dot::ReviewDot;
use components::revision_selector::{
    ConflictResolutionPair, JjChangeSelector, JjCommitComparisonSelector, commit_ids_match,
    find_conflict_resolution_pair, pick_initial_change,
};
use components::revision_tree::JjRevisionTreePanel;
pub use components::revision_tree::{
    GraphCellLayout, GraphNodeKind, GraphRowLayout, compute_graph_layout,
};
use components::settings_modal::SettingsModal;
use components::single_file_view::{SingleFileNavTarget, SingleFileView, resolve_single_file_step};
use components::text_diff::expanded::{
    ExpandedLinesMap, collapse_manual_expansions, merge_chunks_for_file,
    record_auto_expand_attempts, record_auto_slices, record_expand_entire_file,
    record_manual_slice,
};
use components::text_diff::full_view::{
    FullLinesLoadedEvent, build_commit_message_lines, extract_highlighted_slice_snippet,
    find_cached_full_conflict_ranges, should_parse_full_view_conflicts,
};
use components::text_diff::word_highlight;
use components::text_diff::{
    ActiveComposer, CHUNK_WINDOW_STEP_LINES, CreateThreadEvent, ExpandAction, ExpandLinesEvent,
    LineSelectionDrag, align_window_limit_to_step, commit_oid_matches, extract_snippet_for_file,
    is_thread_visible_inline, parse_comment_side, thread_matches_file,
};
use route::{AppRoute, RouteQuery};
pub use state::{ConnectionState, ContentViewMode, DiffViewMode, RepoStatusState, ResolvedTheme};

const MAX_CONCURRENT_FILE_FETCHES: usize = 4;
const VIEWPORT_OBSERVER_ROOT_MARGIN: &str = "1500px 0px";
/// Files up to this line count fetch all highlighted lines in one request on first expand so
/// subsequent gap clicks and "Expand file" toggles complete without extra round-trips.
const FULL_FILE_HIGHLIGHT_PREFETCH_LIMIT: u32 = 1_500;

#[derive(Debug, Clone, PartialEq, Eq)]
struct LoadedDiff {
    commit: String,
    base_commit: String,
    commit_description: Option<String>,
    is_empty: bool,
    is_rebase_diff: bool,
    rebase_ignored: bool,
    rebase_conflict: bool,
    files: Vec<Arc<DiffFile>>,
}

impl From<JjDiffResponse> for LoadedDiff {
    fn from(diff: JjDiffResponse) -> Self {
        Self {
            commit: diff.commit,
            base_commit: diff.base_commit,
            commit_description: diff.commit_description,
            is_empty: diff.is_empty,
            is_rebase_diff: diff.is_rebase_diff,
            rebase_ignored: diff.rebase_ignored,
            rebase_conflict: diff.rebase_conflict,
            files: diff.files.into_iter().map(Arc::new).collect(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct FileCardSlot {
    pub(crate) path: String,
    pub(crate) file: RwSignal<Arc<DiffFile>>,
    pub(crate) file_index: RwSignal<usize>,
    pub(crate) commits: RwSignal<(String, String)>,
    pub(crate) drag_state: RwSignal<Option<LineSelectionDrag>>,
    pub(crate) active_composer: RwSignal<Option<ActiveComposer>>,
    pub(crate) md_mode: RwSignal<MarkdownRenderMode>,
    pub(crate) md_full_ready: RwSignal<bool>,
    pub(crate) pending_view_scroll: RwSignal<Option<ViewScrollAnchor>>,
    pub(crate) is_near_viewport: RwSignal<bool>,
    pub(crate) loading_chunks: RwSignal<bool>,
    pub(crate) load_error: RwSignal<Option<String>>,
    pub(crate) visible_line_limit: RwSignal<usize>,
}

/// Shared callback bundle passed from `App` down to inline and single-file `TextDiffCard` mounts.
#[derive(Clone, Copy)]
pub(crate) struct DiffCardCallbacks {
    pub(crate) on_register_card: Callback<(String, web_sys::Element)>,
    pub(crate) on_unregister_card: Callback<web_sys::Element>,
    pub(crate) on_request_file_diff: Callback<String>,
    pub(crate) on_store_full_lines: Callback<FullLinesLoadedEvent>,
    pub(crate) on_window_expanded: Callback<()>,
    pub(crate) on_toggle_viewed: Callback<String>,
    pub(crate) on_open_in_editor: Callback<(String, usize)>,
    pub(crate) on_prefetch_line_count: Callback<Arc<DiffFile>>,
    pub(crate) on_expand_lines: Callback<ExpandLinesEvent>,
    pub(crate) on_create_thread: Callback<CreateThreadEvent>,
    pub(crate) on_reply: Callback<CommentReplyEvent>,
    pub(crate) on_toggle_resolve: Callback<(String, bool)>,
}

impl FileCardSlot {
    fn dispose(&self) {
        self.file.dispose();
        self.file_index.dispose();
        self.commits.dispose();
        self.drag_state.dispose();
        self.active_composer.dispose();
        self.md_mode.dispose();
        self.md_full_ready.dispose();
        self.pending_view_scroll.dispose();
        self.is_near_viewport.dispose();
        self.loading_chunks.dispose();
        self.load_error.dispose();
        self.visible_line_limit.dispose();
    }
}

#[derive(Default)]
struct FileFetchQueue {
    active_generation: u64,
    in_flight: HashSet<String>,
    pending: VecDeque<String>,
    pending_set: HashSet<String>,
}

impl FileFetchQueue {
    fn reset(&mut self, generation: u64) {
        self.active_generation = generation;
        self.in_flight.clear();
        self.pending.clear();
        self.pending_set.clear();
    }
}

struct ViewportObserverHandle {
    observer: web_sys::IntersectionObserver,
    _callback: Closure<dyn FnMut(js_sys::Array)>,
}

impl Drop for ViewportObserverHandle {
    fn drop(&mut self) {
        self.observer.disconnect();
    }
}

fn create_viewport_observer(ctx: AppCtx) -> Option<ViewportObserverHandle> {
    let cb = Closure::<dyn FnMut(js_sys::Array)>::new(move |entries: js_sys::Array| {
        for entry_val in entries.iter() {
            let Ok(entry) = entry_val.dyn_into::<web_sys::IntersectionObserverEntry>() else {
                continue;
            };
            if !entry.is_intersecting() {
                continue;
            }
            if let Some(path) = entry.target().get_attribute("data-file") {
                mark_file_near_viewport(ctx, &path);
            }
        }
    });
    let init = web_sys::IntersectionObserverInit::new();
    init.set_root_margin(VIEWPORT_OBSERVER_ROOT_MARGIN);
    let observer =
        web_sys::IntersectionObserver::new_with_options(cb.as_ref().unchecked_ref(), &init).ok()?;
    Some(ViewportObserverHandle {
        observer,
        _callback: cb,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DiffPaneState {
    Loading,
    Idle,
    Ready,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConflictBannerTone {
    Warning,
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConflictBannerAction {
    label: String,
    target_base: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConflictBanner {
    tone: ConflictBannerTone,
    message: String,
    action: Option<ConflictBannerAction>,
}

struct ConflictBannerInput<'a> {
    is_rebase_diff: bool,
    rebase_ignored: bool,
    rebase_conflict: bool,
    is_empty_diff: bool,
    has_conflicted_files: bool,
    base_commit_id: &'a str,
    active_commit_number: Option<usize>,
    active_commit_is_conflict: Option<bool>,
    resolution_pair: Option<&'a ConflictResolutionPair>,
}

fn compute_conflict_banner(input: &ConflictBannerInput<'_>) -> Option<ConflictBanner> {
    let trimmed_base = input.base_commit_id.trim();
    let base_is_parent = trimmed_base.is_empty() || trimmed_base == "parent";
    let pending_resolution = input.resolution_pair.filter(|pair| {
        base_is_parent || !commit_ids_match(trimmed_base, &pair.conflicted_commit_id)
    });
    let resolution_action = |pair: &ConflictResolutionPair| ConflictBannerAction {
        label: alloc::format!(
            "Review conflict resolution (#{} → #{})",
            pair.conflicted_commit_number,
            pair.resolved_commit_number
        ),
        target_base: pair.conflicted_commit_id.clone(),
    };
    let parent_conflicts_action = || {
        let label = match input.active_commit_number {
            Some(n) => alloc::format!("View unresolved conflicts (Parent → #{n})"),
            None => String::from("View unresolved conflicts (Parent)"),
        };
        ConflictBannerAction {
            label,
            target_base: String::from("parent"),
        }
    };

    if input.rebase_conflict {
        if !input.rebase_ignored {
            return Some(ConflictBanner {
                tone: ConflictBannerTone::Warning,
                message: String::from(
                    "Rebase isolation failed: displaying full diff including upstream changes.",
                ),
                action: pending_resolution.map(resolution_action),
            });
        }
        if input.has_conflicted_files {
            if input.is_rebase_diff
                && !base_is_parent
                && input.active_commit_is_conflict == Some(true)
            {
                return Some(ConflictBanner {
                    tone: ConflictBannerTone::Warning,
                    message: String::from(
                        "Rebase conflicts isolated: upstream-only changes are hidden, but this revision still has unresolved conflicts.",
                    ),
                    action: Some(parent_conflicts_action()),
                });
            }
            return Some(ConflictBanner {
                tone: ConflictBannerTone::Warning,
                message: String::from(
                    "Rebase conflicts isolated: upstream-only changes are hidden; conflicted hunks show the conflict sides and any resolution.",
                ),
                action: pending_resolution.map(resolution_action),
            });
        }
        if input.is_rebase_diff && input.active_commit_is_conflict.unwrap_or(true) {
            let message = if input.is_empty_diff {
                String::from("This revision is a conflicted rebase with no manual edits yet.")
            } else {
                String::from(
                    "This revision still has unresolved rebase conflicts untouched in this diff.",
                )
            };
            return Some(ConflictBanner {
                tone: ConflictBannerTone::Warning,
                message,
                action: (!base_is_parent).then(parent_conflicts_action),
            });
        }
        if let Some(pair) = pending_resolution {
            return Some(ConflictBanner {
                tone: ConflictBannerTone::Warning,
                message: alloc::format!(
                    "Conflicts from #{} were resolved by #{}.",
                    pair.conflicted_commit_number,
                    pair.resolved_commit_number
                ),
                action: Some(resolution_action(pair)),
            });
        }
        return Some(ConflictBanner {
            tone: ConflictBannerTone::Warning,
            message: String::from("Rebase conflicts isolated: upstream-only changes are hidden."),
            action: None,
        });
    }

    pending_resolution.map(|pair| ConflictBanner {
        tone: ConflictBannerTone::Info,
        message: alloc::format!(
            "Conflicts from #{} were resolved by #{}.",
            pair.conflicted_commit_number,
            pair.resolved_commit_number
        ),
        action: Some(resolution_action(pair)),
    })
}

/// Duration (ms) after a self-initiated reload or comment mutation finishes during which matching
/// debounced watcher events (`src/server/watch.rs` uses 250ms debounce) are suppressed.
const WATCH_SELF_ACTION_SUPPRESS_MS: f64 = 1200.0;

/// Pending background updates observed over `/api/watch` while keeping the UI completely static.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct PendingWatchUpdate {
    repo_changed: bool,
    comments_changed: bool,
}

impl PendingWatchUpdate {
    const fn has_updates(self) -> bool {
        self.repo_changed || self.comments_changed
    }

    fn record(&mut self, event: WatchEvent) {
        match event {
            WatchEvent::Reload { .. } => self.repo_changed = true,
            WatchEvent::CommentsChanged => self.comments_changed = true,
            WatchEvent::Connected => {}
        }
    }
}

/// Tracks in-flight self-initiated reloads/comment writes and post-completion cooldown windows so
/// our own UI actions do not falsely light up the Refresh button.
#[derive(Debug, Clone, Copy, Default)]
struct WatchSuppressionState {
    in_flight_repo_reloads: usize,
    suppress_repo_until_ms: f64,
    in_flight_comment_mutations: usize,
    suppress_comments_until_ms: f64,
}

impl WatchSuppressionState {
    fn begin_repo_reload(&mut self) {
        self.in_flight_repo_reloads = self.in_flight_repo_reloads.saturating_add(1);
    }

    fn end_repo_reload(&mut self, now_ms: f64) {
        self.in_flight_repo_reloads = self.in_flight_repo_reloads.saturating_sub(1);
        let until = now_ms + WATCH_SELF_ACTION_SUPPRESS_MS;
        self.suppress_repo_until_ms = self.suppress_repo_until_ms.max(until);
        self.suppress_comments_until_ms = self.suppress_comments_until_ms.max(until);
    }

    fn begin_comment_mutation(&mut self) {
        self.in_flight_comment_mutations = self.in_flight_comment_mutations.saturating_add(1);
    }

    fn end_comment_mutation(&mut self, now_ms: f64) {
        self.in_flight_comment_mutations = self.in_flight_comment_mutations.saturating_sub(1);
        let until = now_ms + WATCH_SELF_ACTION_SUPPRESS_MS;
        self.suppress_comments_until_ms = self.suppress_comments_until_ms.max(until);
    }

    fn should_suppress(&self, event: WatchEvent, now_ms: f64) -> bool {
        match event {
            WatchEvent::Connected => true,
            WatchEvent::Reload { .. } => {
                self.in_flight_repo_reloads > 0 || now_ms < self.suppress_repo_until_ms
            }
            WatchEvent::CommentsChanged => {
                self.in_flight_comment_mutations > 0
                    || self.in_flight_repo_reloads > 0
                    || now_ms < self.suppress_comments_until_ms
            }
        }
    }
}

/// Visibility and presentation state of the topbar Refresh button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshButtonState {
    /// Watcher is connected and no background updates are pending.
    Hidden,
    /// Background updates are waiting for the user to click Refresh.
    Pending,
    /// Explicit manual refresh is in flight.
    Refreshing,
    /// Live watcher SSE stream is disconnected; keep a subtle manual fallback button visible.
    DisconnectedFallback,
}

const fn compute_refresh_button_state(
    watch_connected: bool,
    pending: PendingWatchUpdate,
    reloading: bool,
) -> RefreshButtonState {
    if reloading {
        RefreshButtonState::Refreshing
    } else if pending.has_updates() {
        RefreshButtonState::Pending
    } else if !watch_connected {
        RefreshButtonState::DisconnectedFallback
    } else {
        RefreshButtonState::Hidden
    }
}

const fn refresh_button_title(pending: PendingWatchUpdate, watch_connected: bool) -> &'static str {
    if pending.repo_changed && pending.comments_changed {
        "New repository and comment changes available (Shift+R to refresh)"
    } else if pending.repo_changed {
        "New repository changes available (Shift+R to refresh)"
    } else if pending.comments_changed {
        "New comments available (Shift+R to refresh)"
    } else if !watch_connected {
        "Live watch disconnected: click to refresh revisions and diff (Shift+R)"
    } else {
        "Refresh revisions and diff (Shift+R)"
    }
}

const fn should_refresh_local_metadata(pending: PendingWatchUpdate, reloading: bool) -> bool {
    !pending.repo_changed && !reloading
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReloadTrigger {
    ManualFull,
    LocalMetadata,
}

fn current_time_ms() -> f64 {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::now()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        0.0
    }
}

struct ManualReloadGuard {
    ctx: AppCtx,
}

impl ManualReloadGuard {
    fn enter(ctx: AppCtx) -> Self {
        let mut active = 0usize;
        let _ = ctx.manual_reloads_in_flight.try_update_value(|count| {
            *count = count.saturating_add(1);
            active = *count;
        });
        if active > 0 {
            let _ = ctx.reloading.try_set(true);
        }
        Self { ctx }
    }
}

impl Drop for ManualReloadGuard {
    fn drop(&mut self) {
        let mut remaining = 0usize;
        let _ = self.ctx.manual_reloads_in_flight.try_update_value(|count| {
            *count = count.saturating_sub(1);
            remaining = *count;
        });
        if remaining == 0 {
            let _ = self.ctx.reloading.try_set(false);
        }
    }
}

struct RepoReloadSuppressionGuard {
    ctx: AppCtx,
}

impl RepoReloadSuppressionGuard {
    fn enter(ctx: AppCtx) -> Self {
        let _ = ctx
            .watch_suppression
            .try_update_value(WatchSuppressionState::begin_repo_reload);
        Self { ctx }
    }
}

impl Drop for RepoReloadSuppressionGuard {
    fn drop(&mut self) {
        let now_ms = current_time_ms();
        let _ = self
            .ctx
            .watch_suppression
            .try_update_value(|s| s.end_repo_reload(now_ms));
    }
}

struct CommentMutationSuppressionGuard {
    ctx: AppCtx,
}

impl CommentMutationSuppressionGuard {
    fn enter(ctx: AppCtx) -> Self {
        let _ = ctx
            .watch_suppression
            .try_update_value(WatchSuppressionState::begin_comment_mutation);
        Self { ctx }
    }
}

impl Drop for CommentMutationSuppressionGuard {
    fn drop(&mut self) {
        let now_ms = current_time_ms();
        let _ = self
            .ctx
            .watch_suppression
            .try_update_value(|s| s.end_comment_mutation(now_ms));
    }
}

#[derive(Default)]
struct OverviewScrollRestoreState {
    raf_id: Option<i32>,
    raf_cb: Option<Closure<dyn FnMut()>>,
}

/// Target element to keep pinned in `.diff-main` across an overview expand/collapse mutation.
#[derive(Clone)]
enum OverviewScrollAnchor {
    /// Keep `.overview-toolbar` at its pre-toggle offset from `.diff-main`'s top edge.
    Toolbar { target_offset: f64 },
    /// Keep `.overview-file-row[data-file-idx]` at `target_offset`.
    FileRow {
        file_index: usize,
        target_offset: f64,
    },
    /// Keep a surviving diff row inside an expanded file card pinned, falling back to its
    /// `.overview-file-row` if the element is disconnected.
    SurvivingElement {
        element: web_sys::Element,
        target_offset: f64,
        fallback_file_index: usize,
        fallback_offset: f64,
    },
}

struct PendingThreadScroll {
    generation: u64,
    card_file_path: String,
    thread: JjCommentThread,
}

struct PendingFullHunkStep {
    generation: u64,
    card_file_path: String,
    file_index: usize,
    dir: NavigationDirection,
}

#[derive(Clone, Copy)]
struct AppCtx {
    repo_status: RwSignal<RepoStatusState>,
    connection: RwSignal<ConnectionState>,
    watch_connected: RwSignal<bool>,
    pending_watch_update: RwSignal<PendingWatchUpdate>,
    watch_suppression: StoredValue<WatchSuppressionState, LocalStorage>,
    manual_reloads_in_flight: StoredValue<usize, LocalStorage>,
    reloading: RwSignal<bool>,
    route: RwSignal<AppRoute>,
    changes: RwSignal<Vec<JjChange>>,
    graph_rows: RwSignal<Vec<JjGraphRow>>,
    loading_changes: RwSignal<bool>,
    selected_change_id: RwSignal<String>,
    commits: RwSignal<Vec<JjCommit>>,
    loading_commits: RwSignal<bool>,
    target_commit_id: RwSignal<String>,
    base_commit_id: RwSignal<String>,
    ignore_rebase: RwSignal<bool>,
    diff_data: RwSignal<Option<Arc<LoadedDiff>>>,
    ordered_file_slots: RwSignal<Vec<FileCardSlot>>,
    hydrated_files_rev: RwSignal<u64>,
    file_slot_map: StoredValue<HashMap<String, FileCardSlot>, LocalStorage>,
    loading_diff: RwSignal<bool>,
    comments: RwSignal<Vec<JjCommentThread>>,
    error_banner: RwSignal<Option<String>>,
    lookup_error: RwSignal<Option<String>>,
    reviewed_files: RwSignal<HashSet<String>>,
    overview_expanded_files: RwSignal<HashSet<String>>,
    selected_file_path: RwSignal<Option<String>>,
    content_mode: RwSignal<ContentViewMode>,
    diff_mode: RwSignal<DiffViewMode>,
    diff_width_chars: RwSignal<Option<u16>>,
    show_resolved_inline: RwSignal<bool>,
    drawer_open: RwSignal<bool>,
    highlighted_word: RwSignal<Option<String>>,
    expanded_lines: RwSignal<ExpandedLinesMap>,
    expand_loading: RwSignal<bool>,
    appearance: RwSignal<AppearanceSettings>,
    resolved_theme: RwSignal<ResolvedTheme>,
    settings_open: RwSignal<bool>,
    help_open: RwSignal<bool>,
    active_cursor: RwSignal<Option<CursorPosition>>,
    full_cursor: RwSignal<Option<FullLineCursor>>,
    hovered_file_index: RwSignal<Option<usize>>,
    active_drag_file: StoredValue<Option<String>, LocalStorage>,
    selection_anchor: StoredValue<Option<(String, CommentSide, u32)>, LocalStorage>,
    unresolved_jump_cursor: StoredValue<usize, LocalStorage>,
    changes_req_id: StoredValue<u64, LocalStorage>,
    commits_req_id: StoredValue<u64, LocalStorage>,
    diff_req_id: StoredValue<u64, LocalStorage>,
    comments_req_id: StoredValue<u64, LocalStorage>,
    diff_generation: StoredValue<u64, LocalStorage>,
    file_fetch_queue: StoredValue<FileFetchQueue, LocalStorage>,
    pending_thread_scroll: StoredValue<Option<PendingThreadScroll>, LocalStorage>,
    pending_full_hunk_step: StoredValue<Option<PendingFullHunkStep>, LocalStorage>,
    thread_jump_seq: StoredValue<u64, LocalStorage>,
    pending_cursor_scroll_block: StoredValue<Option<ScrollLogicalPosition>, LocalStorage>,
    overview_scroll_restore: StoredValue<OverviewScrollRestoreState, LocalStorage>,
    prefetched_line_counts: StoredValue<HashSet<String>, LocalStorage>,
    expand_in_flight: StoredValue<usize, LocalStorage>,
    pending_initial_target: StoredValue<Option<String>, LocalStorage>,
    pending_initial_base: StoredValue<Option<String>, LocalStorage>,
}

impl AppCtx {
    fn new() -> Self {
        let appearance_init = state::load_appearance_settings();
        let resolved_init = state::apply_appearance_to_document(&appearance_init);
        let initial_route = route::current_browser_route();
        let initial_ignore_rebase = initial_route
            .query()
            .and_then(|q| q.ignore_rebase)
            .unwrap_or(true);
        let initial_selected_file = initial_route.file_path().map(String::from);
        Self {
            repo_status: RwSignal::new(RepoStatusState::Loading),
            connection: RwSignal::new(ConnectionState::Connecting),
            watch_connected: RwSignal::new(false),
            pending_watch_update: RwSignal::new(PendingWatchUpdate::default()),
            watch_suppression: StoredValue::new_local(WatchSuppressionState::default()),
            manual_reloads_in_flight: StoredValue::new_local(0),
            reloading: RwSignal::new(false),
            route: RwSignal::new(initial_route),
            changes: RwSignal::new(Vec::new()),
            graph_rows: RwSignal::new(Vec::new()),
            loading_changes: RwSignal::new(true),
            selected_change_id: RwSignal::new(String::new()),
            commits: RwSignal::new(Vec::new()),
            loading_commits: RwSignal::new(false),
            target_commit_id: RwSignal::new(String::new()),
            base_commit_id: RwSignal::new(String::from("parent")),
            ignore_rebase: RwSignal::new(initial_ignore_rebase),
            diff_data: RwSignal::new(None),
            ordered_file_slots: RwSignal::new(Vec::new()),
            hydrated_files_rev: RwSignal::new(0),
            file_slot_map: StoredValue::new_local(HashMap::new()),
            loading_diff: RwSignal::new(false),
            comments: RwSignal::new(Vec::new()),
            error_banner: RwSignal::new(None),
            lookup_error: RwSignal::new(None),
            reviewed_files: RwSignal::new(HashSet::new()),
            overview_expanded_files: RwSignal::new(HashSet::new()),
            selected_file_path: RwSignal::new(initial_selected_file),
            content_mode: RwSignal::new(state::load_content_view_mode()),
            diff_mode: RwSignal::new(state::load_diff_view_mode()),
            diff_width_chars: RwSignal::new(state::load_diff_width_chars()),
            show_resolved_inline: RwSignal::new(state::load_storage_bool(
                state::SHOW_RESOLVED_INLINE_STORAGE_KEY,
                true,
            )),
            drawer_open: RwSignal::new(false),
            highlighted_word: RwSignal::new(None),
            expanded_lines: RwSignal::new(HashMap::new()),
            expand_loading: RwSignal::new(false),
            appearance: RwSignal::new(appearance_init),
            resolved_theme: RwSignal::new(resolved_init),
            settings_open: RwSignal::new(false),
            help_open: RwSignal::new(false),
            active_cursor: RwSignal::new(None),
            full_cursor: RwSignal::new(None),
            hovered_file_index: RwSignal::new(None),
            active_drag_file: StoredValue::new_local(None),
            selection_anchor: StoredValue::new_local(None),
            unresolved_jump_cursor: StoredValue::new_local(0),
            changes_req_id: StoredValue::new_local(0),
            commits_req_id: StoredValue::new_local(0),
            diff_req_id: StoredValue::new_local(0),
            comments_req_id: StoredValue::new_local(0),
            diff_generation: StoredValue::new_local(0),
            file_fetch_queue: StoredValue::new_local(FileFetchQueue::default()),
            pending_thread_scroll: StoredValue::new_local(None),
            pending_full_hunk_step: StoredValue::new_local(None),
            thread_jump_seq: StoredValue::new_local(0),
            pending_cursor_scroll_block: StoredValue::new_local(None),
            overview_scroll_restore: StoredValue::new_local(OverviewScrollRestoreState::default()),
            prefetched_line_counts: StoredValue::new_local(HashSet::new()),
            expand_in_flight: StoredValue::new_local(0),
            pending_initial_target: StoredValue::new_local(None),
            pending_initial_base: StoredValue::new_local(None),
        }
    }

    fn repo_root_string(&self) -> String {
        self.repo_status.with_untracked(|s| match s {
            RepoStatusState::Loaded(status) => status.repo_root.clone().unwrap_or_default(),
            _ => String::new(),
        })
    }

    fn current_diff(&self) -> Option<Arc<LoadedDiff>> {
        self.diff_data
            .with_untracked(|d| d.as_ref().map(Arc::clone))
    }
}

/// Unmounts cards for files absent from `loaded` before `collapsed_files` updates so an outgoing
/// collapsed file never flashes open prior to unmount.
fn prune_removed_file_slots(ctx: AppCtx, loaded: &LoadedDiff) {
    let keep_paths: HashSet<&str> = loaded.files.iter().map(|f| f.path.as_str()).collect();
    let has_removed = ctx
        .ordered_file_slots
        .with_untracked(|cur| cur.iter().any(|s| !keep_paths.contains(s.path.as_str())));
    if has_removed {
        ctx.ordered_file_slots.update(|cur| {
            cur.retain(|s| keep_paths.contains(s.path.as_str()));
        });
    }
}

fn mark_file_near_viewport(ctx: AppCtx, path: &str) {
    let slot = ctx
        .file_slot_map
        .try_with_value(|map| map.get(path).cloned())
        .flatten();
    if let Some(slot) = slot
        && !slot.is_near_viewport.try_get_untracked().unwrap_or(true)
    {
        let _ = slot.is_near_viewport.try_set(true);
    }
}

fn is_strict_40_hex_oid(raw: &str) -> bool {
    raw.len() == 40 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

fn enqueue_file_diff_fetch(ctx: AppCtx, path: String) {
    enqueue_file_diff_fetch_with_priority(ctx, path, false);
}

fn enqueue_file_diff_fetch_priority(ctx: AppCtx, path: String) {
    enqueue_file_diff_fetch_with_priority(ctx, path, true);
}

fn enqueue_file_diff_fetch_with_priority(ctx: AppCtx, path: String, prioritize: bool) {
    let slot = ctx
        .file_slot_map
        .try_with_value(|map| map.get(&path).cloned())
        .flatten();
    let Some(slot) = slot else {
        return;
    };
    if slot
        .file
        .try_with_untracked(|f| f.chunks_loaded)
        .unwrap_or(true)
    {
        return;
    }

    let mut queued = false;
    let _ = ctx.file_fetch_queue.try_update_value(|q| {
        if q.in_flight.contains(&path) {
            return;
        }
        if q.pending_set.contains(&path) {
            if prioritize && let Some(pos) = q.pending.iter().position(|p| p == &path) {
                q.pending.remove(pos);
                q.pending.push_front(path.clone());
            }
            return;
        }
        q.pending_set.insert(path.clone());
        if prioritize {
            q.pending.push_front(path.clone());
        } else {
            q.pending.push_back(path.clone());
        }
        queued = true;
    });
    if !queued {
        return;
    }

    let _ = slot.load_error.try_set(None);
    let _ = slot.loading_chunks.try_set(true);
    pump_file_fetch_queue(ctx);
}

fn pump_file_fetch_queue(ctx: AppCtx) {
    let Some(diff) = ctx.current_diff() else {
        return;
    };
    let generation = ctx.diff_generation.get_value();
    let target = diff.commit.clone();
    let base_raw = ctx.base_commit_id.get_untracked();
    let base_opt = (base_raw != "parent" && !base_raw.is_empty()).then_some(base_raw);
    let ignore_rebase = ctx.ignore_rebase.get_untracked();

    let mut batch = Vec::new();
    let _ = ctx.file_fetch_queue.try_update_value(|q| {
        if q.active_generation != generation {
            return;
        }
        while q.in_flight.len() < MAX_CONCURRENT_FILE_FETCHES {
            let Some(next_path) = q.pending.pop_front() else {
                break;
            };
            q.pending_set.remove(&next_path);
            q.in_flight.insert(next_path.clone());
            batch.push(next_path);
        }
    });

    for path in batch {
        let target_c = target.clone();
        let base_c = base_opt.clone();
        spawn_local(async move {
            let res =
                api::fetch_jj_diff_file(&target_c, base_c.as_deref(), ignore_rebase, &path).await;
            let mut is_current = false;
            let _ = ctx.file_fetch_queue.try_update_value(|q| {
                if q.active_generation == generation {
                    q.in_flight.remove(&path);
                    is_current = true;
                }
            });
            if is_current && ctx.diff_generation.try_get_value() == Some(generation) {
                let slot = ctx
                    .file_slot_map
                    .try_with_value(|map| map.get(&path).cloned())
                    .flatten();
                if let Some(slot) = slot {
                    match res {
                        Ok(loaded_file) => {
                            let _ = slot.file.try_set(Arc::new(loaded_file));
                            let _ = slot.loading_chunks.try_set(false);
                            let _ = slot.load_error.try_set(None);

                            // Re-normalize cursor side and scroll to the row if the keyboard
                            // cursor landed on this file while it was still summary-only.
                            let hydrated_idx = slot.file_index.try_get_untracked();
                            if let Some(cur) = ctx.active_cursor.try_get_untracked().flatten()
                                && hydrated_idx == Some(cur.file_index)
                            {
                                let files_now: Vec<Arc<DiffFile>> = ctx
                                    .ordered_file_slots
                                    .try_with_untracked(|slots| {
                                        slots
                                            .iter()
                                            .filter_map(|s| s.file.try_get_untracked())
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let normalized = keyboard::normalize_cursor_side(cur, &files_now);
                                if normalized != cur {
                                    let _ = ctx.active_cursor.try_set(Some(normalized));
                                }
                                let mode = ctx
                                    .diff_mode
                                    .try_get_untracked()
                                    .unwrap_or(DiffViewMode::Unified);
                                let pending_block = ctx
                                    .pending_cursor_scroll_block
                                    .try_update_value(Option::take)
                                    .flatten();
                                if let Some(block) = pending_block
                                    && let Some(row_id) =
                                        keyboard::cursor_scroll_id(normalized, &files_now, mode)
                                {
                                    spawn_local(async move {
                                        let _ = JsFuture::from(js_sys::Promise::resolve(
                                            &JsValue::UNDEFINED,
                                        ))
                                        .await;
                                        if ctx.diff_generation.try_get_value() == Some(generation)
                                            && ctx.active_cursor.try_get_untracked().flatten()
                                                == Some(normalized)
                                        {
                                            let _ = keyboard::scroll_to_element_id(&row_id, block);
                                        }
                                    });
                                }
                            }

                            // Complete any pending `jump_to_thread` scroll targeting this file.
                            let pending_thread = ctx
                                .pending_thread_scroll
                                .try_update_value(|pending| {
                                    if let Some(ref item) = *pending
                                        && item.generation == generation
                                        && item.card_file_path == path
                                    {
                                        pending.take().map(|item| item.thread)
                                    } else {
                                        None
                                    }
                                })
                                .flatten();
                            if let Some(thread) = pending_thread {
                                let resolved = apply_view_mode_for_thread(ctx, &slot, &thread);
                                ensure_slot_window_for_thread_jump(
                                    ctx,
                                    &slot,
                                    &thread,
                                    resolved.content_mode,
                                );
                                let thread_dom = state::thread_element_id(&thread.id);
                                let file_dom = state::file_element_id(&path);
                                let jump_seq = next_req_id(ctx.thread_jump_seq);
                                schedule_scroll_to_thread(
                                    ctx,
                                    ThreadScrollRequest {
                                        generation,
                                        jump_seq,
                                        slot: Some(slot.clone()),
                                        target_content_mode: resolved.content_mode,
                                        target_md_mode: resolved.md_mode,
                                        thread_dom,
                                        file_dom,
                                        will_render_inline: true,
                                    },
                                );
                            }

                            // Complete any pending `n`/`p` hunk jump in `Full` mode targeting this file.
                            let pending_full_step = ctx
                                .pending_full_hunk_step
                                .try_update_value(|pending| {
                                    if let Some(ref item) = *pending
                                        && item.generation == generation
                                        && item.card_file_path == path
                                    {
                                        pending.take()
                                    } else {
                                        None
                                    }
                                })
                                .flatten();
                            if let Some(step) = pending_full_step
                                && ctx.content_mode.try_get_untracked()
                                    == Some(ContentViewMode::Full)
                            {
                                let files_now: Vec<Arc<DiffFile>> = ctx
                                    .ordered_file_slots
                                    .try_with_untracked(|slots| {
                                        slots
                                            .iter()
                                            .filter_map(|s| s.file.try_get_untracked())
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                apply_full_mode_cursor_step(
                                    ctx,
                                    step.file_index,
                                    step.dir,
                                    NavigationTarget::Chunk,
                                    &files_now,
                                );
                            }

                            let _ = ctx.hydrated_files_rev.try_update(|rev| *rev += 1);
                        }
                        Err(err) => {
                            let _ = slot.loading_chunks.try_set(false);
                            let _ = slot.load_error.try_set(Some(err.to_string()));
                            let _ = ctx.pending_thread_scroll.try_update_value(|pending| {
                                if let Some(ref item) = *pending
                                    && item.generation == generation
                                    && item.card_file_path == path
                                {
                                    *pending = None;
                                }
                            });
                            let _ = ctx.pending_full_hunk_step.try_update_value(|pending| {
                                if let Some(ref item) = *pending
                                    && item.generation == generation
                                    && item.card_file_path == path
                                {
                                    *pending = None;
                                }
                            });
                        }
                    }
                }
                pump_file_fetch_queue(ctx);
            }
        });
    }
}

fn sync_file_slots(
    ctx: AppCtx,
    loaded: &LoadedDiff,
    prev_rebase_ignored: Option<bool>,
) -> Vec<FileCardSlot> {
    let mut ordered = Vec::with_capacity(loaded.files.len());
    let mut keep_paths: HashSet<&str> = HashSet::with_capacity(loaded.files.len());
    let mut changed_paths: HashSet<&str> = HashSet::new();
    let mut evicted = Vec::new();
    let commits_are_immutable_oids =
        is_strict_40_hex_oid(&loaded.commit) && is_strict_40_hex_oid(&loaded.base_commit);
    let same_rebase_mode = prev_rebase_ignored == Some(loaded.rebase_ignored);

    ctx.file_slot_map.update_value(|map| {
        for (idx, file_arc) in loaded.files.iter().enumerate() {
            keep_paths.insert(file_arc.path.as_str());
            if let Some(slot) = map.get(&file_arc.path).cloned() {
                let same_commits = slot
                    .commits
                    .with_untracked(|c| c.0 == loaded.base_commit && c.1 == loaded.commit);
                let keep_existing_hydrated = commits_are_immutable_oids
                    && same_rebase_mode
                    && same_commits
                    && slot.file.with_untracked(|old| {
                        old.chunks_loaded
                            && !file_arc.chunks_loaded
                            && old.path == file_arc.path
                            && old.old_path == file_arc.old_path
                            && old.status == file_arc.status
                            && old.additions == file_arc.additions
                            && old.deletions == file_arc.deletions
                            && old.is_generated == file_arc.is_generated
                            && old.conflict_state == file_arc.conflict_state
                    });
                let file_changed = !keep_existing_hydrated
                    && slot
                        .file
                        .with_untracked(|old| old.as_ref() != file_arc.as_ref());
                if file_changed {
                    changed_paths.insert(file_arc.path.as_str());
                    slot.file.set(Arc::clone(file_arc));
                    slot.drag_state.set(None);
                    slot.active_composer.set(None);
                    slot.loading_chunks.set(false);
                    slot.load_error.set(None);
                    slot.visible_line_limit.set(CHUNK_WINDOW_STEP_LINES);
                }
                if slot.file_index.get_untracked() != idx {
                    slot.file_index.set(idx);
                }
                if !same_commits {
                    slot.md_full_ready.set(false);
                    slot.pending_view_scroll.set(None);
                    slot.commits
                        .set((loaded.base_commit.clone(), loaded.commit.clone()));
                }
                ordered.push(slot);
            } else {
                let slot = FileCardSlot {
                    path: file_arc.path.clone(),
                    file: RwSignal::new(Arc::clone(file_arc)),
                    file_index: RwSignal::new(idx),
                    commits: RwSignal::new((loaded.base_commit.clone(), loaded.commit.clone())),
                    drag_state: RwSignal::new(None),
                    active_composer: RwSignal::new(None),
                    md_mode: RwSignal::new(MarkdownRenderMode::Preview),
                    md_full_ready: RwSignal::new(false),
                    pending_view_scroll: RwSignal::new(None),
                    is_near_viewport: RwSignal::new(false),
                    loading_chunks: RwSignal::new(false),
                    load_error: RwSignal::new(None),
                    visible_line_limit: RwSignal::new(CHUNK_WINDOW_STEP_LINES),
                };
                map.insert(file_arc.path.clone(), slot.clone());
                ordered.push(slot);
            }
        }
        let stale_keys: Vec<String> = map
            .keys()
            .filter(|path| !keep_paths.contains(path.as_str()))
            .cloned()
            .collect();
        for key in stale_keys {
            if let Some(slot) = map.remove(&key) {
                evicted.push(slot);
            }
        }
    });

    ctx.active_drag_file.update_value(|active| {
        if let Some(ref p) = *active
            && (!keep_paths.contains(p.as_str()) || changed_paths.contains(p.as_str()))
        {
            *active = None;
        }
    });

    let order_unchanged = ctx.ordered_file_slots.with_untracked(|cur| {
        cur.len() == ordered.len()
            && cur
                .iter()
                .zip(ordered.iter())
                .all(|(a, b)| a.path == b.path)
    });
    if !order_unchanged {
        ctx.ordered_file_slots.set(ordered);
    }

    evicted
}

fn clear_all_slot_interactions(ctx: AppCtx) {
    ctx.active_drag_file.set_value(None);
    ctx.selection_anchor.set_value(None);
    ctx.file_slot_map.with_value(|map| {
        for slot in map.values() {
            if slot.drag_state.with_untracked(Option::is_some) {
                slot.drag_state.set(None);
            }
            if slot.active_composer.with_untracked(Option::is_some) {
                slot.active_composer.set(None);
            }
        }
    });
}

fn next_req_id(slot: StoredValue<u64, LocalStorage>) -> u64 {
    let mut next = 0u64;
    slot.update_value(|id| {
        *id += 1;
        next = *id;
    });
    next
}

fn pin_query_target(mut query: RouteQuery, resolved_target: Option<&str>) -> RouteQuery {
    if query.target.is_none()
        && let Some(target) = resolved_target.map(str::trim).filter(|t| !t.is_empty())
    {
        query.target = Some(String::from(target));
    }
    query
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SummaryDisplay {
    short_change_id: String,
    short_commit_id: String,
    description: String,
    author: String,
    timestamp: String,
    review_status: tellit_types::ReviewStatus,
    comment_count: usize,
    unresolved_comment_count: usize,
    clean_rebase_source_number: Option<usize>,
}

fn resolve_summary_display(
    active_change: Option<&JjChange>,
    active_commit: Option<&JjCommit>,
) -> Option<SummaryDisplay> {
    let change = active_change?;
    let (
        short_commit_id,
        description,
        timestamp,
        review_status,
        comment_count,
        unresolved,
        clean_rebase_source_number,
    ) = if let Some(commit) = active_commit {
        (
            commit.short_commit_id.clone(),
            commit.description.clone(),
            commit.timestamp.clone(),
            commit.review_status(),
            commit.comment_count,
            commit.unresolved_comment_count,
            commit.clean_rebase_source_commit_number,
        )
    } else {
        (
            change.short_commit_id.clone(),
            change.description.clone(),
            change.timestamp.clone(),
            change.review_status(),
            change.comment_count,
            change.unresolved_comment_count,
            None,
        )
    };
    Some(SummaryDisplay {
        short_change_id: change.short_change_id.clone(),
        short_commit_id,
        description,
        author: change.author.clone(),
        timestamp,
        review_status,
        comment_count,
        unresolved_comment_count: unresolved,
        clean_rebase_source_number,
    })
}

fn current_route_query(ctx: AppCtx) -> RouteQuery {
    let target = ctx.target_commit_id.get_untracked();
    let base = ctx.base_commit_id.get_untracked();
    let ignore_rebase = ctx.ignore_rebase.get_untracked();
    RouteQuery::from_ui_state(
        (!target.is_empty()).then_some(target.as_str()),
        &base,
        ignore_rebase,
    )
}

fn query_diff_main() -> Option<web_sys::Element> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|doc| doc.query_selector(".diff-main").ok().flatten())
}

fn scroll_diff_main_to_top() {
    if let Some(el) = query_diff_main() {
        el.set_scroll_top(0);
    }
}

fn cancel_overview_scroll_restore(ctx: AppCtx) {
    let mut prev_id = None;
    let _ = ctx.overview_scroll_restore.try_update_value(|state| {
        prev_id = state.raf_id.take();
        state.raf_cb = None;
    });
    if let Some(id) = prev_id
        && let Some(window) = web_sys::window()
    {
        let _ = window.cancel_animation_frame(id);
    }
}

fn query_overview_file_row(
    main_el: &web_sys::Element,
    file_index: usize,
) -> Option<web_sys::Element> {
    let selector = alloc::format!(".overview-file-row[data-file-idx=\"{file_index}\"]");
    main_el.query_selector(&selector).ok().flatten()
}

fn find_visible_surviving_diff_row(
    group_el: &web_sys::Element,
    visible_top: f64,
    main_bottom: f64,
) -> Option<(web_sys::Element, f64)> {
    let inline_el = group_el
        .query_selector(".overview-inline-diff")
        .ok()
        .flatten()?;
    if let Ok(wrappers) = inline_el.query_selector_all(".diff-chunk-wrapper")
        && wrappers.length() > 0
    {
        for i in 0..wrappers.length() {
            let Some(node) = wrappers.item(i) else {
                continue;
            };
            let Ok(wrapper_el) = node.dyn_into::<web_sys::Element>() else {
                continue;
            };
            let w_rect = wrapper_el.get_bounding_client_rect();
            if w_rect.bottom() <= visible_top || w_rect.top() >= main_bottom {
                continue;
            }
            let Ok(rows) = wrapper_el.query_selector_all("tr[data-new-line], tr[data-old-line]")
            else {
                continue;
            };
            for j in 0..rows.length() {
                let Some(row_node) = rows.item(j) else {
                    continue;
                };
                let Ok(row_el) = row_node.dyn_into::<web_sys::Element>() else {
                    continue;
                };
                let r = row_el.get_bounding_client_rect();
                if r.height() > 0.0
                    && r.bottom() > visible_top
                    && r.top() < main_bottom
                    && r.top() >= w_rect.top() - 1.0
                    && r.bottom() <= w_rect.bottom() + 1.0
                {
                    return Some((row_el, r.top()));
                }
            }
        }
        return None;
    }

    let Ok(blocks) = inline_el.query_selector_all("[data-md-line]") else {
        return None;
    };
    for i in 0..blocks.length() {
        let Some(node) = blocks.item(i) else {
            continue;
        };
        let Ok(el) = node.dyn_into::<web_sys::Element>() else {
            continue;
        };
        let r = el.get_bounding_client_rect();
        if r.height() > 0.0 && r.bottom() > visible_top && r.top() < main_bottom {
            return Some((el, r.top()));
        }
    }
    None
}

fn capture_overview_viewport_anchor(
    ctx: AppCtx,
    collapsing_paths: Option<&HashSet<String>>,
    collapse_all: bool,
) -> Option<OverviewScrollAnchor> {
    if !matches!(ctx.route.get_untracked(), AppRoute::ChangeOverview { .. }) {
        return None;
    }
    let main_el = query_diff_main()?;
    let main_rect = main_el.get_bounding_client_rect();
    let main_top = main_rect.top();
    let main_bottom = main_rect.bottom();
    if main_bottom <= main_top {
        return None;
    }

    if let Ok(Some(toolbar_el)) = main_el.query_selector(".overview-toolbar") {
        let tb_rect = toolbar_el.get_bounding_client_rect();
        if tb_rect.height() > 0.0 && tb_rect.bottom() > main_top && tb_rect.top() < main_bottom {
            return Some(OverviewScrollAnchor::Toolbar {
                target_offset: tb_rect.top() - main_top,
            });
        }
    }

    let Ok(groups) = main_el.query_selector_all(".overview-file-group") else {
        return None;
    };
    let mut top_group: Option<web_sys::Element> = None;
    let mut first_visible_group: Option<web_sys::Element> = None;
    for i in 0..groups.length() {
        let Some(node) = groups.item(i) else {
            continue;
        };
        let Ok(group_el) = node.dyn_into::<web_sys::Element>() else {
            continue;
        };
        let rect = group_el.get_bounding_client_rect();
        if rect.height() <= 0.0 || rect.bottom() <= main_top {
            continue;
        }
        if rect.top() <= main_top && rect.bottom() > main_top {
            top_group = Some(group_el);
            break;
        }
        if rect.top() < main_bottom && first_visible_group.is_none() {
            first_visible_group = Some(group_el);
            break;
        }
    }
    let group_el = top_group.or(first_visible_group)?;
    let row_el = group_el
        .query_selector(".overview-file-row[data-file-idx]")
        .ok()
        .flatten()?;
    let file_index = row_el
        .get_attribute("data-file-idx")?
        .parse::<usize>()
        .ok()?;
    let row_top = row_el.get_bounding_client_rect().top();

    let file_path = ctx.ordered_file_slots.with_untracked(|slots| {
        slots
            .iter()
            .find(|s| s.file_index.try_get_untracked() == Some(file_index))
            .map(|s| s.path.clone())
    });
    let was_expanded = file_path.as_deref().is_some_and(|p| {
        ctx.overview_expanded_files
            .with_untracked(|set| set.contains(p))
    });
    let is_collapsing = was_expanded
        && (collapse_all
            || collapsing_paths
                .is_some_and(|set| file_path.as_deref().is_some_and(|p| set.contains(p))));
    let stays_expanded = was_expanded && !is_collapsing;

    if stays_expanded {
        let header_bottom = group_el
            .query_selector(".diff-card__header")
            .ok()
            .flatten()
            .map_or(main_top, |h| h.get_bounding_client_rect().bottom());
        let visible_top = main_top.max(header_bottom);
        if let Some((element, el_top)) =
            find_visible_surviving_diff_row(&group_el, visible_top, main_bottom)
        {
            return Some(OverviewScrollAnchor::SurvivingElement {
                element,
                target_offset: el_top - main_top,
                fallback_file_index: file_index,
                fallback_offset: row_top - main_top,
            });
        }
        return Some(OverviewScrollAnchor::FileRow {
            file_index,
            target_offset: row_top - main_top,
        });
    }

    if is_collapsing {
        let target_offset = compute_overview_row_collapse_offset(row_top, main_top, main_bottom)?;
        return Some(OverviewScrollAnchor::FileRow {
            file_index,
            target_offset,
        });
    }

    Some(OverviewScrollAnchor::FileRow {
        file_index,
        target_offset: row_top - main_top,
    })
}

fn capture_single_file_collapse_anchor(ctx: AppCtx, path: &str) -> Option<OverviewScrollAnchor> {
    if !matches!(ctx.route.get_untracked(), AppRoute::ChangeOverview { .. }) {
        return None;
    }
    if !ctx
        .overview_expanded_files
        .with_untracked(|set| set.contains(path))
    {
        return None;
    }
    let file_index = ctx
        .file_slot_map
        .try_with_value(|map| {
            map.get(path)
                .and_then(|slot| slot.file_index.try_get_untracked())
        })
        .flatten()?;
    let main_el = query_diff_main()?;
    let main_rect = main_el.get_bounding_client_rect();
    let main_top = main_rect.top();
    let main_bottom = main_rect.bottom();
    if main_bottom <= main_top {
        return None;
    }
    let row_el = query_overview_file_row(&main_el, file_index)?;
    let row_rect = row_el.get_bounding_client_rect();
    let group_bottom = row_el
        .closest(".overview-file-group")
        .ok()
        .flatten()
        .map_or(row_rect.bottom(), |g| g.get_bounding_client_rect().bottom());

    // If the collapsing file card lies completely above the viewport (e.g., marked Viewed from
    // the left sidebar while reading a lower file), pin whatever the user is viewing instead.
    if group_bottom <= main_top {
        let mut single = HashSet::with_capacity(1);
        single.insert(String::from(path));
        return capture_overview_viewport_anchor(ctx, Some(&single), false);
    }

    let target_offset =
        compute_overview_row_collapse_offset(row_rect.top(), main_top, main_bottom)?;
    Some(OverviewScrollAnchor::FileRow {
        file_index,
        target_offset,
    })
}

fn align_overview_scroll_anchor(anchor: &OverviewScrollAnchor) -> bool {
    let Some(main_el) = query_diff_main() else {
        return false;
    };
    let (el, target_offset) = match anchor {
        OverviewScrollAnchor::Toolbar { target_offset } => {
            let Ok(Some(el)) = main_el.query_selector(".overview-toolbar") else {
                return false;
            };
            (el, *target_offset)
        }
        OverviewScrollAnchor::FileRow {
            file_index,
            target_offset,
        } => {
            let Some(el) = query_overview_file_row(&main_el, *file_index) else {
                return false;
            };
            (el, *target_offset)
        }
        OverviewScrollAnchor::SurvivingElement {
            element,
            target_offset,
            fallback_file_index,
            fallback_offset,
        } => {
            if element.is_connected() && element.get_bounding_client_rect().height() > 0.0 {
                (element.clone(), *target_offset)
            } else {
                let Some(el) = query_overview_file_row(&main_el, *fallback_file_index) else {
                    return false;
                };
                (el, *fallback_offset)
            }
        }
    };

    if !el.is_connected() {
        return false;
    }
    let el_rect = el.get_bounding_client_rect();
    if el_rect.height() <= 0.0 {
        return false;
    }
    let main_top = main_el.get_bounding_client_rect().top();
    let Some(next_scroll_top) = compute_element_align_scroll_top(
        f64::from(main_el.scroll_top()),
        el_rect.top(),
        main_top,
        target_offset,
        0.5,
    ) else {
        return false;
    };
    main_el.set_scroll_top(next_scroll_top.round() as i32);
    true
}

fn schedule_overview_scroll_restore(ctx: AppCtx, anchor: OverviewScrollAnchor) {
    cancel_overview_scroll_restore(ctx);
    let Some(window) = web_sys::window() else {
        return;
    };
    let anchor_frame1 = anchor;
    let cb1 = Closure::<dyn FnMut()>::new(move || {
        let Some(_current_cb) = ctx
            .overview_scroll_restore
            .try_update_value(|state| {
                state.raf_id = None;
                state.raf_cb.take()
            })
            .flatten()
        else {
            return;
        };
        if align_overview_scroll_anchor(&anchor_frame1) {
            let _ = align_overview_scroll_anchor(&anchor_frame1);
        }
        let Some(window2) = web_sys::window() else {
            return;
        };
        let anchor_frame2 = anchor_frame1.clone();
        let cb2 = Closure::<dyn FnMut()>::new(move || {
            let Some(_current_cb2) = ctx
                .overview_scroll_restore
                .try_update_value(|state| {
                    state.raf_id = None;
                    state.raf_cb.take()
                })
                .flatten()
            else {
                return;
            };
            let _ = align_overview_scroll_anchor(&anchor_frame2);
        });
        if let Ok(id2) = window2.request_animation_frame(cb2.as_ref().unchecked_ref())
            && ctx
                .overview_scroll_restore
                .try_update_value(|state| {
                    state.raf_id = Some(id2);
                    state.raf_cb = Some(cb2);
                })
                .is_none()
        {
            let _ = window2.cancel_animation_frame(id2);
        }
    });
    if let Ok(id1) = window.request_animation_frame(cb1.as_ref().unchecked_ref())
        && ctx
            .overview_scroll_restore
            .try_update_value(|state| {
                state.raf_id = Some(id1);
                state.raf_cb = Some(cb1);
            })
            .is_none()
    {
        let _ = window.cancel_animation_frame(id1);
    }
}

fn navigate_to_route(ctx: AppCtx, next: AppRoute, replace: bool, scroll_top: bool) {
    cancel_overview_scroll_restore(ctx);
    let next_file = next.file_path().map(String::from);
    ctx.route.set(next.clone());
    if let Some(ref path) = next_file {
        ctx.selected_file_path.set(Some(path.clone()));
    }
    ctx.active_cursor.set(None);
    ctx.full_cursor.set(None);
    ctx.pending_full_hunk_step.set_value(None);
    if replace {
        route::replace_browser_route(&next);
    } else {
        route::push_browser_route(&next);
    }
    if let Some(ref path) = next_file {
        mark_file_near_viewport(ctx, path);
        enqueue_file_diff_fetch_priority(ctx, path.clone());
    }
    if scroll_top {
        scroll_diff_main_to_top();
    }
}

fn navigate_to_file(ctx: AppCtx, path: String, scroll_top: bool) {
    let cid = ctx.selected_change_id.get_untracked();
    if cid.is_empty() {
        return;
    }
    let next = AppRoute::FileDiff {
        change_id: cid,
        file_path: path,
        query: current_route_query(ctx),
    };
    navigate_to_route(ctx, next, false, scroll_top);
}

fn navigate_to_overview(ctx: AppCtx) {
    let cid = ctx.selected_change_id.get_untracked();
    if cid.is_empty() {
        return;
    }
    let next = AppRoute::ChangeOverview {
        change_id: cid,
        query: current_route_query(ctx),
    };
    navigate_to_route(ctx, next, false, true);
}

fn sync_browser_query(ctx: AppCtx) {
    let cid = ctx.selected_change_id.get_untracked();
    if cid.is_empty() {
        return;
    }
    let query = current_route_query(ctx);
    let next = match ctx.route.get_untracked() {
        AppRoute::FileDiff { file_path, .. } => AppRoute::FileDiff {
            change_id: cid,
            file_path,
            query,
        },
        AppRoute::ChangeOverview { .. } | AppRoute::Root => AppRoute::ChangeOverview {
            change_id: cid,
            query,
        },
    };
    ctx.route.set(next.clone());
    route::replace_browser_route(&next);
}

fn find_matching_change_id(changes: &[JjChange], requested: &str) -> Option<String> {
    changes
        .iter()
        .find(|c| c.change_id == requested || c.short_change_id == requested)
        .or_else(|| {
            changes
                .iter()
                .find(|c| c.change_id.starts_with(requested) || requested.starts_with(&c.change_id))
        })
        .map(|c| c.change_id.clone())
}

fn handle_popstate(ctx: AppCtx) {
    cancel_overview_scroll_restore(ctx);
    let prev_route = ctx.route.get_untracked();
    let next = route::current_browser_route();
    ctx.active_cursor.set(None);
    ctx.full_cursor.set(None);
    ctx.pending_full_hunk_step.set_value(None);

    match next.clone() {
        AppRoute::Root => {
            let current_cid = ctx.selected_change_id.get_untracked();
            if !current_cid.is_empty() {
                let fallback = AppRoute::ChangeOverview {
                    change_id: current_cid,
                    query: current_route_query(ctx),
                };
                ctx.route.set(fallback.clone());
                route::replace_browser_route(&fallback);
            } else {
                ctx.route.set(AppRoute::Root);
            }
        }
        AppRoute::ChangeOverview { change_id, query }
        | AppRoute::FileDiff {
            change_id, query, ..
        } => {
            let resolved_cid = ctx
                .changes
                .with_untracked(|list| find_matching_change_id(list, &change_id));
            let current_cid = ctx.selected_change_id.get_untracked();
            let desired_ignore_rebase = query.ignore_rebase.unwrap_or(true);
            let desired_base = query.base.clone().unwrap_or_else(|| String::from("parent"));

            if resolved_cid.as_deref() == Some(current_cid.as_str()) || change_id == current_cid {
                ctx.route.set(next.clone());
                if let Some(path) = next.file_path() {
                    ctx.selected_file_path.set(Some(String::from(path)));
                }
                let head_commit = ctx.changes.with_untracked(|list| {
                    list.iter()
                        .find(|c| c.change_id == current_cid)
                        .map(|c| c.commit_id.clone())
                });
                let desired_target = query
                    .target
                    .as_deref()
                    .and_then(|req| {
                        ctx.commits.with_untracked(|list| {
                            list.iter()
                                .find(|c| commit_ids_match(&c.commit_id, req))
                                .map(|c| c.commit_id.clone())
                        })
                    })
                    .or_else(|| query.target.clone())
                    .or(head_commit);
                let cur_target = ctx.target_commit_id.get_untracked();
                let cur_base = ctx.base_commit_id.get_untracked();
                let cur_ignore = ctx.ignore_rebase.get_untracked();

                let target_changed = desired_target
                    .as_deref()
                    .is_some_and(|t| !commit_ids_match(t, &cur_target));
                if target_changed || desired_base != cur_base || desired_ignore_rebase != cur_ignore
                {
                    ctx.ignore_rebase.set(desired_ignore_rebase);
                    ctx.base_commit_id.set(desired_base.clone());
                    if let Some(t) = desired_target.clone() {
                        ctx.target_commit_id.set(t.clone());
                        let base_opt = (desired_base != "parent" && !desired_base.is_empty())
                            .then_some(desired_base);
                        load_diff_and_comments(ctx, t, base_opt, desired_ignore_rebase);
                    }
                } else if let Some(t) = desired_target.as_deref()
                    && cur_target != t
                {
                    // Upgrade a short prefix in state before syncing the canonical URL.
                    ctx.target_commit_id.set(String::from(t));
                }
                if let Some(t) = desired_target.as_deref()
                    && query.target.as_deref() != Some(t)
                {
                    sync_browser_query(ctx);
                }
            } else if let Some(found_cid) = resolved_cid {
                let found_head = ctx.changes.with_untracked(|list| {
                    list.iter()
                        .find(|c| c.change_id == found_cid)
                        .map(|c| c.commit_id.clone())
                });
                let pinned_query = pin_query_target(query.clone(), found_head.as_deref());
                let canonical = match next.file_path() {
                    Some(file_path) => AppRoute::FileDiff {
                        change_id: found_cid.clone(),
                        file_path: String::from(file_path),
                        query: pinned_query.clone(),
                    },
                    None => AppRoute::ChangeOverview {
                        change_id: found_cid.clone(),
                        query: pinned_query.clone(),
                    },
                };
                ctx.route.set(canonical.clone());
                ctx.selected_file_path
                    .set(canonical.file_path().map(String::from));
                if pinned_query != query || canonical != next {
                    route::replace_browser_route(&canonical);
                }
                ctx.ignore_rebase.set(desired_ignore_rebase);
                ctx.pending_initial_target.set_value(pinned_query.target);
                ctx.pending_initial_base.set_value(pinned_query.base);
                select_change_inner(ctx, found_cid, false);
            } else {
                let next_file = next.file_path().map(String::from);
                spawn_local(async move {
                    if let Ok(resp) = api::fetch_jj_changes(Some(&change_id)).await
                        && let Some(found) = resp.changes.into_iter().next()
                    {
                        let cid = found.change_id.clone();
                        ctx.changes.update(|list| {
                            if !list.iter().any(|c| c.change_id == cid) {
                                list.insert(0, found.clone());
                            }
                        });
                        ctx.graph_rows.update(|rows| {
                            let exists = rows.iter().any(|r| {
                                matches!(r, JjGraphRow::Commit { change, .. } if change.change_id == cid)
                            });
                            if !exists {
                                rows.insert(0, JjGraphRow::standalone(&found));
                            }
                        });
                        let pinned_query = pin_query_target(query, Some(&found.commit_id));
                        let canonical = match next_file {
                            Some(file_path) => AppRoute::FileDiff {
                                change_id: cid.clone(),
                                file_path,
                                query: pinned_query.clone(),
                            },
                            None => AppRoute::ChangeOverview {
                                change_id: cid.clone(),
                                query: pinned_query.clone(),
                            },
                        };
                        ctx.route.set(canonical.clone());
                        ctx.selected_file_path
                            .set(canonical.file_path().map(String::from));
                        route::replace_browser_route(&canonical);
                        ctx.ignore_rebase.set(desired_ignore_rebase);
                        ctx.pending_initial_target.set_value(pinned_query.target);
                        ctx.pending_initial_base.set_value(pinned_query.base);
                        ctx.error_banner.set(None);
                        select_change_inner(ctx, cid, false);
                    } else {
                        ctx.error_banner
                            .set(Some(alloc::format!("Change '{change_id}' was not found.")));
                        ctx.route.set(prev_route.clone());
                        route::replace_browser_route(&prev_route);
                    }
                });
            }
        }
    }
}

fn load_diff_and_comments(ctx: AppCtx, target: String, base: Option<String>, ignore_rebase: bool) {
    cancel_overview_scroll_restore(ctx);
    let diff_id = next_req_id(ctx.diff_req_id);
    let comments_id = next_req_id(ctx.comments_req_id);
    ctx.loading_diff.set(true);

    let target_for_diff = target.clone();
    let base_for_diff = base.clone();
    spawn_local(async move {
        let _watch_guard = RepoReloadSuppressionGuard::enter(ctx);
        match api::fetch_jj_diff(&target_for_diff, base_for_diff.as_deref(), ignore_rebase).await {
            Ok(diff) => {
                if ctx.diff_req_id.get_value() != diff_id {
                    return;
                }
                let loaded = Arc::new(LoadedDiff::from(diff));
                let generation = next_req_id(ctx.diff_generation);
                ctx.file_fetch_queue.update_value(|q| q.reset(generation));
                cancel_overview_scroll_restore(ctx);
                ctx.pending_thread_scroll.set_value(None);
                ctx.pending_full_hunk_step.set_value(None);
                ctx.pending_cursor_scroll_block.set_value(None);
                ctx.expanded_lines.set(HashMap::new());
                ctx.prefetched_line_counts.update_value(HashSet::clear);
                ctx.highlighted_word.set(None);
                ctx.expand_in_flight.set_value(0);
                ctx.expand_loading.set(false);
                ctx.active_cursor.set(None);
                ctx.full_cursor.set(None);

                let repo_root = ctx.repo_root_string();
                let mut viewed = state::load_viewed_files(&repo_root, &loaded.commit);
                let auto_patterns = ctx
                    .appearance
                    .with_untracked(|a| a.auto_viewed_patterns.clone());
                if !auto_patterns.is_empty() {
                    for file in &loaded.files {
                        if file.path != "Commit Message"
                            && state::matches_auto_viewed_patterns(&file.path, &auto_patterns)
                        {
                            viewed.insert(file.path.clone());
                        }
                    }
                }
                let prev_meta = ctx.diff_data.with_untracked(|d| {
                    d.as_ref().map(|prev| {
                        (
                            prev.base_commit.clone(),
                            prev.commit.clone(),
                            prev.rebase_ignored,
                        )
                    })
                });
                let prev_rebase_ignored = prev_meta.as_ref().map(|(_, _, r)| *r);
                let same_immutable_diff = prev_meta.as_ref().is_some_and(|(pb, pc, pr)| {
                    *pb == loaded.base_commit
                        && *pc == loaded.commit
                        && *pr == loaded.rebase_ignored
                        && is_strict_40_hex_oid(&loaded.commit)
                        && is_strict_40_hex_oid(&loaded.base_commit)
                });

                prune_removed_file_slots(ctx, &loaded);
                ctx.reviewed_files.set(viewed);
                if same_immutable_diff {
                    let keep_paths: HashSet<&str> =
                        loaded.files.iter().map(|f| f.path.as_str()).collect();
                    ctx.overview_expanded_files.update(|set| {
                        set.retain(|p| keep_paths.contains(p.as_str()));
                    });
                } else {
                    ctx.overview_expanded_files.set(HashSet::new());
                }
                let evicted_slots = sync_file_slots(ctx, &loaded, prev_rebase_ignored);
                ctx.diff_data.set(Some(loaded));
                for slot in evicted_slots {
                    slot.dispose();
                }
                ctx.loading_diff.set(false);
                ctx.error_banner.set(None);
            }
            Err(err) => {
                if ctx.diff_req_id.get_value() != diff_id {
                    return;
                }
                ctx.loading_diff.set(false);
                ctx.error_banner.set(Some(err.to_string()));
            }
        }
    });

    spawn_local(async move {
        if let Ok(resp) = api::fetch_jj_comments(&target, base.as_deref()).await
            && ctx.comments_req_id.get_value() == comments_id
        {
            ctx.comments.set(resp.threads);
        }
    });
}

fn refresh_comments_only(ctx: AppCtx) {
    let target = ctx.target_commit_id.get_untracked();
    if target.is_empty() {
        return;
    }
    let base = ctx.base_commit_id.get_untracked();
    let base_opt = (base != "parent" && !base.is_empty()).then_some(base);
    let comments_id = next_req_id(ctx.comments_req_id);
    spawn_local(async move {
        if let Ok(resp) = api::fetch_jj_comments(&target, base_opt.as_deref()).await
            && ctx.comments_req_id.get_value() == comments_id
        {
            ctx.comments.set(resp.threads);
        }
    });
}

fn select_change(ctx: AppCtx, change_id: String) {
    select_change_inner(ctx, change_id, true);
}

fn select_change_inner(ctx: AppCtx, change_id: String, push_overview_route: bool) {
    if change_id.is_empty() {
        return;
    }
    clear_all_slot_interactions(ctx);
    cancel_overview_scroll_restore(ctx);
    ctx.selected_change_id.set(change_id.clone());
    ctx.lookup_error.set(None);
    ctx.overview_expanded_files.set(HashSet::new());

    let immediate_target = ctx
        .changes
        .get_untracked()
        .into_iter()
        .find(|c| c.change_id == change_id)
        .map(|c| c.commit_id);

    if push_overview_route {
        ctx.ignore_rebase.set(true);
        ctx.selected_file_path.set(None);
        let next = AppRoute::ChangeOverview {
            change_id: change_id.clone(),
            query: RouteQuery::from_ui_state(immediate_target.as_deref(), "parent", true),
        };
        navigate_to_route(ctx, next, false, true);
    }

    let initial_base = ctx.pending_initial_base.get_value();
    let initial_target = ctx.pending_initial_target.get_value();
    ctx.pending_initial_base.set_value(None);
    ctx.pending_initial_target.set_value(None);

    let base_for_fetch = initial_base.clone();
    ctx.base_commit_id.set(
        base_for_fetch
            .clone()
            .unwrap_or_else(|| String::from("parent")),
    );

    if let Some(ref tid) = immediate_target {
        let initial_pick = initial_target.clone().unwrap_or_else(|| tid.clone());
        ctx.target_commit_id.set(initial_pick.clone());
        load_diff_and_comments(
            ctx,
            initial_pick,
            base_for_fetch.clone(),
            ctx.ignore_rebase.get_untracked(),
        );
    }

    let req_id = next_req_id(ctx.commits_req_id);
    ctx.loading_commits.set(true);
    spawn_local(async move {
        match api::fetch_jj_commits(&change_id).await {
            Ok(resp) => {
                if ctx.commits_req_id.get_value() != req_id
                    || ctx.selected_change_id.get_untracked() != change_id
                {
                    return;
                }
                let fetched = resp.commits;
                ctx.loading_commits.set(false);

                let desired_target = initial_target
                    .as_deref()
                    .and_then(|init| {
                        fetched
                            .iter()
                            .find(|c| commit_ids_match(&c.commit_id, init))
                            .map(|c| c.commit_id.clone())
                    })
                    .or_else(|| {
                        immediate_target.as_deref().and_then(|head| {
                            fetched
                                .iter()
                                .find(|c| commit_ids_match(&c.commit_id, head))
                                .map(|c| c.commit_id.clone())
                        })
                    })
                    .or_else(|| fetched.last().map(|c| c.commit_id.clone()));

                ctx.commits.set(fetched);

                if let Some(selected_target) = desired_target {
                    let current = ctx.target_commit_id.get_untracked();
                    if current.is_empty() || !commit_ids_match(&current, &selected_target) {
                        ctx.target_commit_id.set(selected_target.clone());
                        load_diff_and_comments(
                            ctx,
                            selected_target.clone(),
                            base_for_fetch,
                            ctx.ignore_rebase.get_untracked(),
                        );
                    } else if current != selected_target {
                        // Upgrade a short prefix to the full OID without refetching the diff.
                        ctx.target_commit_id.set(selected_target.clone());
                    }
                    let route_matches = ctx.route.with_untracked(|r| {
                        r.query().and_then(|q| q.target.as_deref())
                            == Some(selected_target.as_str())
                    });
                    if !route_matches {
                        sync_browser_query(ctx);
                    }
                }
            }
            Err(err) => {
                if ctx.commits_req_id.get_value() == req_id {
                    ctx.loading_commits.set(false);
                    ctx.error_banner.set(Some(err.to_string()));
                }
            }
        }
    });
}

struct InitialChangePick {
    change_id: String,
    url_change_matched: bool,
}

async fn resolve_initial_change_into_response(
    resp: &mut tellit_types::JjChangesResponse,
    url_change_id: Option<&str>,
    initial_target: Option<&str>,
) -> Option<InitialChangePick> {
    if let Some(req_cid) = url_change_id {
        if let Some(found_cid) = find_matching_change_id(&resp.changes, req_cid) {
            return Some(InitialChangePick {
                change_id: found_cid,
                url_change_matched: true,
            });
        }
        if let Ok(extra) = api::fetch_jj_changes(Some(req_cid)).await
            && let Some(found) = extra.changes.into_iter().next()
        {
            let cid = found.change_id.clone();
            if !resp.changes.iter().any(|c| c.change_id == cid) {
                resp.graph_rows.insert(0, JjGraphRow::standalone(&found));
                resp.changes.insert(0, found);
            }
            return Some(InitialChangePick {
                change_id: cid,
                url_change_matched: true,
            });
        }
    }

    let mut picked_id =
        pick_initial_change(&resp.changes, initial_target).map(|c| c.change_id.clone());

    // If `tellit launch <rev>` pointed at a revision outside the default `jj log` graph,
    // look it up explicitly so it appears in the tree and becomes active.
    if let Some(init_tid) = initial_target
        && !resp
            .changes
            .iter()
            .any(|c| commit_ids_match(&c.commit_id, init_tid))
        && let Ok(extra) = api::fetch_jj_changes(Some(init_tid)).await
        && let Some(found) = extra.changes.into_iter().next()
    {
        let cid = found.change_id.clone();
        if !resp.changes.iter().any(|c| c.change_id == cid) {
            resp.graph_rows.insert(0, JjGraphRow::standalone(&found));
            resp.changes.insert(0, found);
        }
        picked_id = Some(cid);
    }

    picked_id.map(|change_id| InitialChangePick {
        change_id,
        url_change_matched: url_change_id.is_none(),
    })
}

fn finalize_initial_change_selection(ctx: AppCtx, pick: InitialChangePick) {
    let cid = pick.change_id;
    let cur_route = ctx.route.get_untracked();
    let head_commit = ctx.changes.with_untracked(|list| {
        list.iter()
            .find(|c| c.change_id == cid)
            .map(|c| c.commit_id.clone())
    });
    let canonical_route = if !pick.url_change_matched {
        let missing = cur_route.change_id().unwrap_or_default();
        ctx.error_banner.set(Some(alloc::format!(
            "Change '{missing}' was not found; showing active revision instead."
        )));
        ctx.pending_initial_target.set_value(None);
        ctx.pending_initial_base.set_value(None);
        ctx.ignore_rebase.set(true);
        AppRoute::ChangeOverview {
            change_id: cid.clone(),
            query: RouteQuery::from_ui_state(head_commit.as_deref(), "parent", true),
        }
    } else {
        match cur_route {
            AppRoute::FileDiff {
                file_path, query, ..
            } => AppRoute::FileDiff {
                change_id: cid.clone(),
                file_path,
                query: pin_query_target(query, head_commit.as_deref()),
            },
            AppRoute::ChangeOverview { query, .. } => AppRoute::ChangeOverview {
                change_id: cid.clone(),
                query: pin_query_target(query, head_commit.as_deref()),
            },
            AppRoute::Root => {
                let init_target = ctx.pending_initial_target.get_value();
                let init_base = ctx
                    .pending_initial_base
                    .get_value()
                    .unwrap_or_else(|| String::from("parent"));
                let query = RouteQuery::from_ui_state(
                    init_target.as_deref().or(head_commit.as_deref()),
                    &init_base,
                    ctx.ignore_rebase.get_untracked(),
                );
                AppRoute::ChangeOverview {
                    change_id: cid.clone(),
                    query,
                }
            }
        }
    };
    ctx.route.set(canonical_route.clone());
    ctx.selected_file_path
        .set(canonical_route.file_path().map(String::from));
    route::replace_browser_route(&canonical_route);
    select_change_inner(ctx, cid, false);
}

fn load_initial_jj_data(ctx: AppCtx) {
    let changes_id = next_req_id(ctx.changes_req_id);
    ctx.loading_changes.set(true);
    spawn_local(async move {
        let _watch_guard = RepoReloadSuppressionGuard::enter(ctx);
        let url_change_id = ctx
            .route
            .with_untracked(|r| r.change_id().map(String::from));
        let initial_target = ctx.pending_initial_target.get_value();
        match api::fetch_jj_changes(None).await {
            Ok(mut resp) => {
                if ctx.changes_req_id.get_value() != changes_id {
                    return;
                }
                let picked = resolve_initial_change_into_response(
                    &mut resp,
                    url_change_id.as_deref(),
                    initial_target.as_deref(),
                )
                .await;
                if ctx.changes_req_id.get_value() != changes_id {
                    return;
                }

                ctx.changes.set(resp.changes);
                ctx.graph_rows.set(resp.graph_rows);
                ctx.loading_changes.set(false);

                if let Some(pick) = picked
                    && ctx.selected_change_id.get_untracked().is_empty()
                {
                    finalize_initial_change_selection(ctx, pick);
                }
            }
            Err(err) => {
                if ctx.changes_req_id.get_value() != changes_id {
                    return;
                }
                ctx.loading_changes.set(false);
                ctx.error_banner.set(Some(err.to_string()));
            }
        }
    });
}

fn trigger_manual_refresh(ctx: AppCtx) {
    ctx.pending_watch_update.set(PendingWatchUpdate::default());
    reload_changes_and_commits(ctx, ReloadTrigger::ManualFull);
}

fn refresh_local_metadata_if_safe(ctx: AppCtx) {
    if should_refresh_local_metadata(
        ctx.pending_watch_update.get_untracked(),
        ctx.reloading.get_untracked(),
    ) {
        reload_changes_and_commits(ctx, ReloadTrigger::LocalMetadata);
    }
}

fn apply_local_approval_update(ctx: AppCtx, commit_id: &str, approved: bool) {
    ctx.commits.update(|commits| {
        for commit in commits.iter_mut() {
            if commit_ids_match(&commit.commit_id, commit_id) {
                commit.approved = approved;
                if approved {
                    commit.clean_rebase_approved = false;
                    commit.clean_rebase_source_commit_id = None;
                    commit.clean_rebase_source_commit_number = None;
                }
            }
        }
    });
    ctx.changes.update(|changes| {
        for change in changes.iter_mut() {
            if commit_ids_match(&change.commit_id, commit_id) {
                change.approved = approved;
                if approved {
                    change.clean_rebase_approved = false;
                }
            }
        }
    });
    ctx.graph_rows.update(|rows| {
        for row in rows.iter_mut() {
            if let JjGraphRow::Commit { change, .. } = row
                && commit_ids_match(&change.commit_id, commit_id)
            {
                change.approved = approved;
                if approved {
                    change.clean_rebase_approved = false;
                }
            }
        }
    });
}

fn reload_changes_and_commits(ctx: AppCtx, trigger: ReloadTrigger) {
    let reload_diff = trigger == ReloadTrigger::ManualFull;
    if !reload_diff
        && !should_refresh_local_metadata(
            ctx.pending_watch_update.get_untracked(),
            ctx.reloading.get_untracked(),
        )
    {
        return;
    }

    let changes_id = next_req_id(ctx.changes_req_id);
    let initial_selected = ctx.selected_change_id.get_untracked();
    let old_head_commit = ctx
        .changes
        .get_untracked()
        .into_iter()
        .find(|c| c.change_id == initial_selected)
        .map(|c| c.commit_id);

    let manual_guard = reload_diff.then(|| ManualReloadGuard::enter(ctx));
    spawn_local(async move {
        let _manual_guard = manual_guard;
        let _watch_guard = reload_diff.then(|| RepoReloadSuppressionGuard::enter(ctx));
        let Ok(mut resp) = api::fetch_jj_changes(None).await else {
            if ctx.changes_req_id.get_value() == changes_id && ctx.loading_changes.get_untracked() {
                ctx.loading_changes.set(false);
            }
            return;
        };

        if ctx.changes_req_id.get_value() != changes_id {
            return;
        }
        if !reload_diff
            && !should_refresh_local_metadata(
                ctx.pending_watch_update.get_untracked(),
                ctx.reloading.get_untracked(),
            )
        {
            return;
        }

        // If a refresh preempted `load_initial_jj_data` before any change was selected,
        // finish initial selection here so the UI never stalls on "Loading Jujutsu revisions...".
        let current_selected = ctx.selected_change_id.get_untracked();
        if current_selected.is_empty() {
            let url_change_id = ctx
                .route
                .with_untracked(|r| r.change_id().map(String::from));
            let initial_target = ctx.pending_initial_target.get_value();
            let picked = resolve_initial_change_into_response(
                &mut resp,
                url_change_id.as_deref(),
                initial_target.as_deref(),
            )
            .await;
            if ctx.changes_req_id.get_value() != changes_id {
                return;
            }
            if !reload_diff
                && !should_refresh_local_metadata(
                    ctx.pending_watch_update.get_untracked(),
                    ctx.reloading.get_untracked(),
                )
            {
                return;
            }
            ctx.changes.set(resp.changes);
            ctx.graph_rows.set(resp.graph_rows);
            ctx.loading_changes.set(false);
            if let Some(pick) = picked
                && ctx.selected_change_id.get_untracked().is_empty()
            {
                finalize_initial_change_selection(ctx, pick);
            }
            return;
        }

        // Preserve an explicitly inspected change outside the default `jj log` graph so
        // comment refreshes and manual reloads do not drop the revision summary banner.
        if !initial_selected.is_empty()
            && !resp.changes.iter().any(|c| c.change_id == initial_selected)
            && let Ok(extra) = api::fetch_jj_changes(Some(&initial_selected)).await
        {
            if ctx.changes_req_id.get_value() != changes_id {
                return;
            }
            if !reload_diff
                && !should_refresh_local_metadata(
                    ctx.pending_watch_update.get_untracked(),
                    ctx.reloading.get_untracked(),
                )
            {
                return;
            }
            if let Some(found) = extra.changes.into_iter().next() {
                resp.graph_rows.insert(0, JjGraphRow::standalone(&found));
                resp.changes.insert(0, found);
            }
        }

        let new_head_commit = resp
            .changes
            .iter()
            .find(|c| c.change_id == initial_selected)
            .map(|c| c.commit_id.clone());

        ctx.changes.set(resp.changes);
        ctx.graph_rows.set(resp.graph_rows);
        if ctx.loading_changes.get_untracked() {
            ctx.loading_changes.set(false);
        }

        // If the user switched to a different change while `fetch_jj_changes` was in flight,
        // `select_change` already kicked off the newer commit and diff fetches.
        if current_selected != initial_selected {
            return;
        }

        if !current_selected.is_empty() {
            let req_id = next_req_id(ctx.commits_req_id);
            if let Ok(commits_resp) = api::fetch_jj_commits(&current_selected).await
                && ctx.commits_req_id.get_value() == req_id
                && ctx.selected_change_id.get_untracked() == current_selected
                && (reload_diff
                    || should_refresh_local_metadata(
                        ctx.pending_watch_update.get_untracked(),
                        ctx.reloading.get_untracked(),
                    ))
            {
                ctx.commits.set(commits_resp.commits);
            }
        }

        if ctx.changes_req_id.get_value() != changes_id
            || ctx.selected_change_id.get_untracked() != initial_selected
        {
            return;
        }

        if reload_diff {
            let mut target = ctx.target_commit_id.get_untracked();
            let base = ctx.base_commit_id.get_untracked();
            // If the user was inspecting the active head of this change and a jj op rewrote it,
            // follow the new head commit automatically.
            if let (Some(old_head), Some(new_head)) =
                (old_head_commit.as_deref(), new_head_commit.as_deref())
                && commit_ids_match(&target, old_head)
                && !commit_ids_match(old_head, new_head)
            {
                target = String::from(new_head);
                ctx.target_commit_id.set(target.clone());
                sync_browser_query(ctx);
            }
            if !target.is_empty() {
                let base_opt = (base != "parent" && !base.is_empty()).then_some(base);
                load_diff_and_comments(ctx, target, base_opt, ctx.ignore_rebase.get_untracked());
            }
        } else {
            refresh_comments_only(ctx);
        }
    });
}

fn lookup_and_select_query(ctx: AppCtx, query: String) {
    ctx.lookup_error.set(None);
    spawn_local(async move {
        match api::fetch_jj_changes(Some(&query)).await {
            Ok(resp) => {
                let Some(found) = resp.changes.into_iter().next() else {
                    ctx.lookup_error.set(Some(String::from("Not found")));
                    return;
                };
                let cid = found.change_id.clone();
                ctx.changes.update(|list| {
                    if !list.iter().any(|c| c.change_id == cid) {
                        list.insert(0, found.clone());
                    }
                });
                ctx.graph_rows.update(|rows| {
                    let exists = rows.iter().any(|r| {
                        matches!(r, JjGraphRow::Commit { change, .. } if change.change_id == cid)
                    });
                    if !exists {
                        rows.insert(0, JjGraphRow::standalone(&found));
                    }
                });
                select_change(ctx, cid);
            }
            Err(_) => ctx.lookup_error.set(Some(String::from("Query failed"))),
        }
    });
}

fn load_jj_status(ctx: AppCtx) {
    ctx.repo_status.set(RepoStatusState::Loading);
    spawn_local(async move {
        let _watch_guard = RepoReloadSuppressionGuard::enter(ctx);
        match api::fetch_jj_status().await {
            Ok(status) => {
                let is_jj = status.is_jj;
                let cur_route = ctx.route.get_untracked();
                match cur_route.query() {
                    Some(q) => {
                        ctx.pending_initial_target.set_value(q.target.clone());
                        ctx.pending_initial_base.set_value(q.base.clone());
                    }
                    None => {
                        ctx.pending_initial_target
                            .set_value(status.initial_target.clone());
                        ctx.pending_initial_base
                            .set_value(status.initial_base.clone());
                    }
                }
                ctx.repo_status.set(RepoStatusState::Loaded(status));
                if is_jj {
                    load_initial_jj_data(ctx);
                } else {
                    ctx.loading_changes.set(false);
                }
            }
            Err(err) => {
                ctx.loading_changes.set(false);
                ctx.repo_status.set(RepoStatusState::Error(err.to_string()));
            }
        }
    });
}

fn connect_heartbeat(
    connection: RwSignal<ConnectionState>,
    heartbeat_handle: StoredValue<Option<api::SseSubscription>, LocalStorage>,
) {
    heartbeat_handle.set_value(None);
    connection.set(ConnectionState::Connecting);
    match api::subscribe_heartbeat(
        move |event| connection.update(|state| *state = state.on_heartbeat(event)),
        move || connection.set(ConnectionState::Offline),
    ) {
        Ok(sub) => heartbeat_handle.set_value(Some(sub)),
        Err(_) => connection.set(ConnectionState::Offline),
    }
}

fn connect_watch(
    ctx: AppCtx,
    watch_handle: StoredValue<Option<api::SseSubscription>, LocalStorage>,
) {
    watch_handle.set_value(None);
    match api::subscribe_watch(
        move |event| match event {
            WatchEvent::Connected => ctx.watch_connected.set(true),
            WatchEvent::Reload { .. } | WatchEvent::CommentsChanged => {
                let now_ms = current_time_ms();
                let suppressed = ctx
                    .watch_suppression
                    .try_with_value(|state| state.should_suppress(event, now_ms))
                    .unwrap_or(false);
                if !suppressed {
                    ctx.pending_watch_update.update(|p| p.record(event));
                }
            }
        },
        move || ctx.watch_connected.set(false),
    ) {
        Ok(sub) => watch_handle.set_value(Some(sub)),
        Err(_) => ctx.watch_connected.set(false),
    }
}

/// Originating commit and optional base-commit anchor submitted when creating a comment thread.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CommentCommitTarget {
    commit_id: String,
    anchor_commit_id: Option<String>,
}

fn build_comment_commit_target(
    side: CommentSide,
    base_commit: &str,
    target_commit: &str,
) -> CommentCommitTarget {
    let anchor_commit_id = (side == CommentSide::Old
        && !base_commit.is_empty()
        && !commit_ids_match(base_commit, target_commit))
    .then(|| String::from(base_commit));
    CommentCommitTarget {
        commit_id: String::from(target_commit),
        anchor_commit_id,
    }
}

fn scope_threads_for_diff(
    threads: &[JjCommentThread],
    selected_change_id: &str,
) -> Vec<JjCommentThread> {
    let selected_change_id = selected_change_id.trim();
    if selected_change_id.is_empty() {
        return threads.to_vec();
    }
    threads
        .iter()
        .filter(|t| commit_ids_match(&t.change_id, selected_change_id))
        .cloned()
        .collect()
}

fn resolve_thread_card_path<'a>(
    thread: &'a JjCommentThread,
    files: &'a [Arc<DiffFile>],
) -> &'a str {
    files
        .iter()
        .find(|f| thread_matches_file(thread, f))
        .map_or(thread.file_path.as_str(), |f| f.path.as_str())
}

fn scoped_comments_untracked(ctx: AppCtx) -> Vec<JjCommentThread> {
    let selected_cid = ctx.selected_change_id.get_untracked();
    ctx.comments
        .with_untracked(|threads| scope_threads_for_diff(threads, &selected_cid))
}

struct ThreadScrollRequest {
    generation: u64,
    jump_seq: u64,
    slot: Option<FileCardSlot>,
    target_content_mode: ContentViewMode,
    target_md_mode: Option<MarkdownRenderMode>,
    thread_dom: String,
    file_dom: String,
    will_render_inline: bool,
}

/// Destination content scope and optional Markdown render mode resolved for a thread jump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct JumpViewMode {
    content_mode: ContentViewMode,
    md_mode: Option<MarkdownRenderMode>,
}

/// Resolves the destination `(content_mode, md_mode)` needed so `thread` renders visibly inline.
///
/// - For Markdown files (`current_md_mode: Some(md)`), delegates to
///   [`preferred_markdown_view_for_thread`].
/// - For non-Markdown files (`current_md_mode: None`), keeps `ContentViewMode::Diff` when already
///   in `Diff`; when in `Full`, keeps `Full` for threads eligible on the active revision side
///   (`target_commit` `New` or whole-file on non-deleted files; `base_commit` `Old` or
///   `base`/`target` whole-file on deleted files) and switches to `Diff` for `Old`-side threads on
///   non-deleted files or older evolog threads.
#[must_use]
fn resolve_jump_view_mode(
    thread: &JjCommentThread,
    current_content_mode: ContentViewMode,
    current_md_mode: Option<MarkdownRenderMode>,
    file_status: FileStatus,
    base_commit: &str,
    target_commit: &str,
    in_preview_hunk: bool,
) -> JumpViewMode {
    if let Some(md_mode) = current_md_mode {
        let target = preferred_markdown_view_for_thread(
            thread,
            current_content_mode,
            md_mode,
            file_status,
            base_commit,
            target_commit,
            in_preview_hunk,
        );
        return JumpViewMode {
            content_mode: target.content_mode.unwrap_or(current_content_mode),
            md_mode: Some(target.render_mode),
        };
    }

    if current_content_mode == ContentViewMode::Diff {
        return JumpViewMode {
            content_mode: ContentViewMode::Diff,
            md_mode: None,
        };
    }

    let is_deleted = file_status == FileStatus::Deleted;
    let is_base = commit_oid_matches(&thread.commit_id, base_commit);
    let is_target = commit_oid_matches(&thread.commit_id, target_commit);
    let visible_in_full = if thread.line_range.is_none() {
        if is_deleted {
            is_target || is_base
        } else {
            is_target
        }
    } else if is_deleted {
        is_base && thread.side == CommentSide::Old
    } else {
        is_target && thread.side == CommentSide::New
    };

    JumpViewMode {
        content_mode: if visible_in_full {
            ContentViewMode::Full
        } else {
            ContentViewMode::Diff
        },
        md_mode: None,
    }
}

fn is_thread_jump_current(ctx: AppCtx, generation: u64, jump_seq: u64) -> bool {
    ctx.diff_generation.try_get_value() == Some(generation)
        && ctx.thread_jump_seq.try_get_value() == Some(jump_seq)
}

async fn sleep_ms(window: &web_sys::Window, ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
    });
    let _ = JsFuture::from(promise).await;
}

fn repo_name_from_root(repo_root: Option<&str>) -> Option<&str> {
    let trimmed = repo_root?.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() == 2
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
    {
        return None;
    }
    let name = trimmed.rsplit(['/', '\\']).next().unwrap_or("");
    (!name.is_empty()).then_some(name)
}

fn brand_label_from_repo_status(status: &RepoStatusState) -> String {
    match status {
        RepoStatusState::Loaded(resp) => repo_name_from_root(resp.repo_root.as_deref())
            .unwrap_or("tellit")
            .to_owned(),
        RepoStatusState::Loading | RepoStatusState::Error(_) => String::from("tellit"),
    }
}

fn brand_title_from_repo_status(status: &RepoStatusState) -> Option<String> {
    match status {
        RepoStatusState::Loaded(resp) => resp
            .repo_root
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from),
        RepoStatusState::Loading | RepoStatusState::Error(_) => None,
    }
}

fn capture_visible_card_scroll_anchor(ctx: AppCtx, next_content_mode: ContentViewMode) {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let active_single = ctx
        .route
        .with_untracked(|r| r.file_path().map(String::from));
    let slots = ctx.ordered_file_slots.get_untracked();
    for slot in slots {
        if let Some(ref single_path) = active_single
            && slot.path != *single_path
        {
            continue;
        }
        if slot.path != route::COMMIT_MESSAGE_PATH && state::is_image_file(&slot.path) {
            continue;
        }
        let Some(card_el) = doc.get_element_by_id(&state::file_element_id(&slot.path)) else {
            continue;
        };
        let is_md = slot.path != route::COMMIT_MESSAGE_PATH && state::is_markdown_file(&slot.path);
        let card_md_mode = if is_md {
            slot.md_mode
                .try_get_untracked()
                .unwrap_or(MarkdownRenderMode::Preview)
        } else {
            MarkdownRenderMode::Code
        };
        let current_surface = ScrollSurface::for_card(is_md, card_md_mode);
        let target = ViewScrollTarget::new(is_md, next_content_mode, card_md_mode);
        if let Some(anchor) = capture_view_scroll_anchor(&card_el, current_surface, target) {
            let _ = slot.pending_view_scroll.try_set(Some(anchor));
            break;
        }
    }
}

fn set_content_mode(ctx: AppCtx, mode: ContentViewMode) {
    if ctx.content_mode.get_untracked() == mode {
        return;
    }
    cancel_overview_scroll_restore(ctx);
    ctx.pending_full_hunk_step.set_value(None);
    capture_visible_card_scroll_anchor(ctx, mode);
    match mode {
        ContentViewMode::Full => ctx.active_cursor.set(None),
        ContentViewMode::Diff => ctx.full_cursor.set(None),
    }
    ctx.content_mode.set(mode);
    state::save_content_view_mode(mode);
}

fn set_diff_mode(ctx: AppCtx, mode: DiffViewMode) {
    let cur_content = ctx.content_mode.get_untracked();
    let cur_diff = ctx.diff_mode.get_untracked();
    if cur_content == ContentViewMode::Diff && cur_diff == mode {
        return;
    }
    cancel_overview_scroll_restore(ctx);
    ctx.pending_full_hunk_step.set_value(None);
    capture_visible_card_scroll_anchor(ctx, ContentViewMode::Diff);
    if cur_content != ContentViewMode::Diff {
        ctx.full_cursor.set(None);
        ctx.content_mode.set(ContentViewMode::Diff);
        state::save_content_view_mode(ContentViewMode::Diff);
    }
    if cur_diff != mode {
        ctx.diff_mode.set(mode);
        state::save_diff_view_mode(mode);
    }
}

fn compute_jump_view_mode_for_slot(
    ctx: AppCtx,
    slot: &FileCardSlot,
    thread: &JjCommentThread,
) -> JumpViewMode {
    let current_content_mode = ctx.content_mode.get_untracked();
    let is_md = slot.path != route::COMMIT_MESSAGE_PATH && state::is_markdown_file(&slot.path);
    let current_md_mode = is_md.then(|| {
        slot.md_mode
            .try_get_untracked()
            .unwrap_or(MarkdownRenderMode::Preview)
    });
    let Some(diff) = ctx.current_diff() else {
        return JumpViewMode {
            content_mode: current_content_mode,
            md_mode: current_md_mode,
        };
    };
    let Some(file) = slot.file.try_get_untracked() else {
        return JumpViewMode {
            content_mode: current_content_mode,
            md_mode: current_md_mode,
        };
    };
    let in_preview_hunk = is_md
        && thread.line_range.is_some_and(|lr| {
            let exp = ctx
                .expanded_lines
                .with_untracked(|map| map.get(&slot.path).cloned());
            let merged = merge_chunks_for_file(&file, exp.as_ref());
            is_thread_line_in_chunks(&merged, thread.side, lr.end)
        });
    resolve_jump_view_mode(
        thread,
        current_content_mode,
        current_md_mode,
        file.status,
        &diff.base_commit,
        &diff.commit,
        in_preview_hunk,
    )
}

fn apply_view_mode_for_thread(
    ctx: AppCtx,
    slot: &FileCardSlot,
    thread: &JjCommentThread,
) -> JumpViewMode {
    let resolved = compute_jump_view_mode_for_slot(ctx, slot, thread);
    let _ = slot.pending_view_scroll.try_set(None);
    if ctx.content_mode.get_untracked() != resolved.content_mode {
        match resolved.content_mode {
            ContentViewMode::Full => ctx.active_cursor.set(None),
            ContentViewMode::Diff => ctx.full_cursor.set(None),
        }
        ctx.content_mode.set(resolved.content_mode);
        state::save_content_view_mode(resolved.content_mode);
    }
    if let Some(next_md) = resolved.md_mode
        && slot.md_mode.try_get_untracked() != Some(next_md)
    {
        let _ = slot.md_mode.try_set(next_md);
    }
    resolved
}

fn full_view_lines_ready_for_slot(ctx: AppCtx, slot: &FileCardSlot) -> bool {
    if slot.path == route::COMMIT_MESSAGE_PATH || state::is_image_file(&slot.path) {
        return true;
    }
    let is_deleted = slot
        .file
        .try_with_untracked(|f| f.status == FileStatus::Deleted)
        .unwrap_or(false);
    ctx.expanded_lines.with_untracked(|map| {
        map.get(&slot.path).is_some_and(|exp| {
            if is_deleted {
                exp.old_lines.is_complete()
            } else {
                exp.new_lines.is_complete()
            }
        })
    })
}

fn widen_slot_window_for_full_line(ctx: AppCtx, slot: &FileCardSlot, target_line: u32) -> bool {
    let current_limit = slot
        .visible_line_limit
        .try_get_untracked()
        .unwrap_or(usize::MAX);
    let is_deleted = slot
        .file
        .try_with_untracked(|f| f.status == FileStatus::Deleted)
        .unwrap_or(false);
    let known_total = if slot.path == route::COMMIT_MESSAGE_PATH {
        slot.file.try_with_untracked(|f| {
            let desc = active_commit_description_untracked(ctx);
            u32::try_from(build_commit_message_lines(f, desc.as_deref()).len()).unwrap_or(u32::MAX)
        })
    } else {
        ctx.expanded_lines.with_untracked(|map| {
            map.get(&slot.path).and_then(|exp| {
                if is_deleted {
                    exp.old_total_lines.or_else(|| {
                        exp.old_lines
                            .is_complete()
                            .then(|| exp.old_lines.cached_line_count())
                    })
                } else {
                    exp.new_total_lines.or_else(|| {
                        exp.new_lines
                            .is_complete()
                            .then(|| exp.new_lines.cached_line_count())
                    })
                }
            })
        })
    };
    let next_limit = match known_total {
        Some(total) => required_window_limit_for_full_line(total, current_limit, target_line),
        None => {
            let lookahead = CHUNK_WINDOW_STEP_LINES / 3;
            let needed = align_window_limit_to_step(
                usize::try_from(target_line)
                    .unwrap_or(usize::MAX)
                    .saturating_add(lookahead),
            );
            (needed > current_limit).then_some(needed)
        }
    };
    if let Some(limit) = next_limit {
        let _ = slot.visible_line_limit.try_set(limit);
        let _ = ctx.hydrated_files_rev.try_update(|rev| *rev += 1);
        return true;
    }
    false
}

fn ensure_slot_window_for_thread_jump(
    ctx: AppCtx,
    slot: &FileCardSlot,
    thread: &JjCommentThread,
    target_content_mode: ContentViewMode,
) {
    if target_content_mode == ContentViewMode::Full {
        if let Some(lr) = thread.line_range {
            widen_slot_window_for_full_line(ctx, slot, lr.end);
        }
    } else if slot
        .visible_line_limit
        .try_get_untracked()
        .unwrap_or(usize::MAX)
        < usize::MAX
    {
        let _ = slot.visible_line_limit.try_set(usize::MAX);
        let _ = ctx.hydrated_files_rev.try_update(|rev| *rev += 1);
    }
}

fn active_commit_description_untracked(ctx: AppCtx) -> Option<String> {
    ctx.diff_data
        .with_untracked(|opt| opt.as_ref().and_then(|d| d.commit_description.clone()))
}

fn schedule_scroll_to_thread(ctx: AppCtx, req: ThreadScrollRequest) {
    let Some(window) = web_sys::window() else {
        if !req.will_render_inline
            || !keyboard::scroll_to_element_id(&req.thread_dom, ScrollLogicalPosition::Center)
        {
            let _ = keyboard::scroll_to_element_id(&req.file_dom, ScrollLogicalPosition::Start);
        }
        return;
    };

    spawn_local(async move {
        sleep_ms(&window, 0).await;
        if !is_thread_jump_current(ctx, req.generation, req.jump_seq) {
            return;
        }
        if !req.will_render_inline {
            let _ = keyboard::scroll_to_element_id(&req.file_dom, ScrollLogicalPosition::Start);
            return;
        }

        if keyboard::scroll_to_element_id(&req.thread_dom, ScrollLogicalPosition::Center) {
            return;
        }

        // Wait briefly for `MarkdownPreviewBody` to finish fetching base/target blobs when jumping
        // to a rendered Markdown thread.
        if req.target_md_mode == Some(MarkdownRenderMode::Preview)
            && let Some(ref slot) = req.slot
        {
            for _ in 0..60 {
                if slot.md_full_ready.try_get_untracked() == Some(true) {
                    break;
                }
                sleep_ms(&window, 50).await;
                if !is_thread_jump_current(ctx, req.generation, req.jump_seq) {
                    return;
                }
            }
            sleep_ms(&window, 0).await;
            if !is_thread_jump_current(ctx, req.generation, req.jump_seq) {
                return;
            }
            if keyboard::scroll_to_element_id(&req.thread_dom, ScrollLogicalPosition::Center) {
                return;
            }
        }

        // Wait briefly for `FullCodeView` to finish fetching `/api/lines` when staying in Full code mode.
        if req.target_content_mode == ContentViewMode::Full
            && req.target_md_mode != Some(MarkdownRenderMode::Preview)
            && let Some(ref slot) = req.slot
        {
            for _ in 0..60 {
                if full_view_lines_ready_for_slot(ctx, slot) {
                    break;
                }
                sleep_ms(&window, 50).await;
                if !is_thread_jump_current(ctx, req.generation, req.jump_seq) {
                    return;
                }
            }
            sleep_ms(&window, 16).await;
            if !is_thread_jump_current(ctx, req.generation, req.jump_seq) {
                return;
            }
            if keyboard::scroll_to_element_id(&req.thread_dom, ScrollLogicalPosition::Center) {
                return;
            }
        }

        // Retry after one animation frame in case leaf-registration memos flushed asynchronously.
        sleep_ms(&window, 16).await;
        if !is_thread_jump_current(ctx, req.generation, req.jump_seq) {
            return;
        }
        if keyboard::scroll_to_element_id(&req.thread_dom, ScrollLogicalPosition::Center) {
            return;
        }

        // If a Markdown thread anchored on a non-leaf line (such as a blank line or fence delimiter)
        // did not mount on `Preview`, switch to `Code` so the jump still lands on its card.
        if req.target_md_mode == Some(MarkdownRenderMode::Preview)
            && let Some(ref slot) = req.slot
        {
            let _ = slot.pending_view_scroll.try_set(None);
            let _ = slot.md_mode.try_set(MarkdownRenderMode::Code);
            if req.target_content_mode == ContentViewMode::Full {
                for _ in 0..60 {
                    if full_view_lines_ready_for_slot(ctx, slot) {
                        break;
                    }
                    sleep_ms(&window, 50).await;
                    if !is_thread_jump_current(ctx, req.generation, req.jump_seq) {
                        return;
                    }
                }
            }
            sleep_ms(&window, 16).await;
            if !is_thread_jump_current(ctx, req.generation, req.jump_seq) {
                return;
            }
            if keyboard::scroll_to_element_id(&req.thread_dom, ScrollLogicalPosition::Center) {
                return;
            }
        }

        let _ = keyboard::scroll_to_element_id(&req.file_dom, ScrollLogicalPosition::Start);
    });
}

fn jump_to_thread(ctx: AppCtx, thread: JjCommentThread) {
    cancel_overview_scroll_restore(ctx);
    let diff = ctx.current_diff();
    let will_render_inline = diff.as_ref().is_some_and(|d| {
        is_thread_visible_inline(
            &thread,
            ctx.show_resolved_inline.get_untracked(),
            &d.base_commit,
            &d.commit,
        )
    });
    let card_file_path = diff.as_ref().map_or_else(
        || thread.file_path.clone(),
        |d| String::from(resolve_thread_card_path(&thread, &d.files)),
    );

    let in_overview_expanded = matches!(ctx.route.get_untracked(), AppRoute::ChangeOverview { .. })
        && ctx
            .overview_expanded_files
            .with_untracked(|set| set.contains(&card_file_path));

    if in_overview_expanded {
        ctx.selected_file_path.set(Some(card_file_path.clone()));
    } else {
        let already_on_file = ctx
            .route
            .with_untracked(|r| r.file_path() == Some(card_file_path.as_str()));
        if !already_on_file {
            navigate_to_file(ctx, card_file_path.clone(), !will_render_inline);
        }
    }

    mark_file_near_viewport(ctx, &card_file_path);
    let mut needs_hydration = false;
    let slot = ctx
        .file_slot_map
        .try_with_value(|map| map.get(&card_file_path).cloned())
        .flatten();
    let planned_view = if will_render_inline {
        slot.as_ref()
            .map(|s| compute_jump_view_mode_for_slot(ctx, s, &thread))
    } else {
        None
    };

    if let Some(ref s) = slot {
        needs_hydration = s
            .file
            .try_with_untracked(|f| !f.chunks_loaded)
            .unwrap_or(false);
    }

    let generation = ctx.diff_generation.get_value();
    let jump_seq = next_req_id(ctx.thread_jump_seq);
    let thread_dom = state::thread_element_id(&thread.id);
    let file_dom = state::file_element_id(&card_file_path);

    let current_cm = ctx.content_mode.get_untracked();
    let wait_for_diff_chunks = will_render_inline
        && needs_hydration
        && (current_cm == ContentViewMode::Diff
            || planned_view.is_none_or(|v| v.content_mode == ContentViewMode::Diff));

    if wait_for_diff_chunks {
        if current_cm != ContentViewMode::Diff {
            ctx.full_cursor.set(None);
            ctx.content_mode.set(ContentViewMode::Diff);
            state::save_content_view_mode(ContentViewMode::Diff);
        }
        ctx.pending_thread_scroll
            .set_value(Some(PendingThreadScroll {
                generation,
                card_file_path: card_file_path.clone(),
                thread,
            }));
        enqueue_file_diff_fetch_priority(ctx, card_file_path);
        if in_overview_expanded {
            let _ = keyboard::scroll_to_element_id(&file_dom, ScrollLogicalPosition::Start);
        }
        return;
    }

    if needs_hydration && planned_view.is_none_or(|v| v.content_mode == ContentViewMode::Diff) {
        enqueue_file_diff_fetch_priority(ctx, card_file_path);
    }
    ctx.pending_thread_scroll.set_value(None);
    let resolved = if will_render_inline {
        slot.as_ref().map(|s| {
            let res = apply_view_mode_for_thread(ctx, s, &thread);
            ensure_slot_window_for_thread_jump(ctx, s, &thread, res.content_mode);
            res
        })
    } else {
        None
    };
    let target_content_mode = resolved
        .map(|r| r.content_mode)
        .unwrap_or_else(|| ctx.content_mode.get_untracked());
    let target_md_mode = resolved.and_then(|r| r.md_mode);
    schedule_scroll_to_thread(
        ctx,
        ThreadScrollRequest {
            generation,
            jump_seq,
            slot,
            target_content_mode,
            target_md_mode,
            thread_dom,
            file_dom,
            will_render_inline,
        },
    );
}

fn prefetch_line_count_for_file(ctx: AppCtx, file: Arc<DiffFile>) {
    if ctx
        .prefetched_line_counts
        .with_value(|s| s.contains(&file.path))
    {
        return;
    }
    let Some(diff) = ctx.current_diff() else {
        return;
    };
    let generation = ctx.diff_generation.get_value();
    let path = file.path.clone();
    ctx.prefetched_line_counts.update_value(|s| {
        s.insert(path.clone());
    });

    let old_ref = (file.status != FileStatus::Added).then(|| diff.base_commit.clone());
    let new_ref = (file.status != FileStatus::Deleted).then(|| diff.commit.clone());
    let old_path = file.old_path.clone();

    spawn_local(async move {
        let Ok(counts) = api::fetch_line_count(
            &path,
            old_ref.as_deref(),
            new_ref.as_deref(),
            old_path.as_deref(),
        )
        .await
        else {
            return;
        };
        if ctx.diff_generation.get_value() != generation {
            return;
        }
        ctx.expanded_lines.update(|map| {
            let entry = map.entry(path).or_default();
            if entry.old_total_lines.is_none() {
                entry.old_total_lines = counts.old_line_count.and_then(|n| u32::try_from(n).ok());
            }
            if entry.new_total_lines.is_none() {
                entry.new_total_lines = counts.new_line_count.and_then(|n| u32::try_from(n).ok());
            }
        });
    });
}

fn apply_expand_action(map: &mut ExpandedLinesMap, path: &str, action: &ExpandAction) {
    match action {
        ExpandAction::RevealGapSlice { slice, .. } => record_manual_slice(map, path, *slice),
        ExpandAction::AutoCommentContext { slices, .. } => record_auto_slices(map, path, slices),
        ExpandAction::ExpandEntireFile => record_expand_entire_file(map, path),
        ExpandAction::CollapseManualContext => collapse_manual_expansions(map, path),
    }
}

fn expand_lines_for_file(ctx: AppCtx, req: ExpandLinesEvent) {
    let path = req.file.path.clone();
    if matches!(req.action, ExpandAction::CollapseManualContext) {
        ctx.expanded_lines.update(|map| {
            collapse_manual_expansions(map, &path);
        });
        return;
    }

    let Some(diff) = ctx.current_diff() else {
        return;
    };

    let (already_cached, fetch_full_file, new_range, old_range) =
        ctx.expanded_lines.with_untracked(|map| {
            let existing = map.get(&path);
            let known_total = existing.and_then(|e| e.new_total_lines.or(e.old_total_lines));
            match &req.action {
                ExpandAction::ExpandEntireFile => (
                    existing.is_some_and(|e| e.has_complete_lines(req.file.status)),
                    true,
                    None,
                    None,
                ),
                ExpandAction::RevealGapSlice {
                    new_line_range,
                    old_line_range,
                    ..
                }
                | ExpandAction::AutoCommentContext {
                    new_line_range,
                    old_line_range,
                    ..
                } => {
                    let cached = existing.is_some_and(|e| {
                        e.has_line_range(req.file.status, *new_line_range, *old_line_range)
                    });
                    let full = known_total
                        .is_some_and(|total| total <= FULL_FILE_HIGHLIGHT_PREFETCH_LIMIT);
                    (
                        cached,
                        full,
                        (!full).then_some(*new_line_range),
                        (!full).then_some(*old_line_range),
                    )
                }
                ExpandAction::CollapseManualContext => (true, false, None, None),
            }
        });

    if already_cached {
        ctx.expanded_lines.update(|map| {
            if let ExpandAction::AutoCommentContext { attempt_keys, .. } = &req.action {
                record_auto_expand_attempts(map, &path, attempt_keys);
            }
            apply_expand_action(map, &path, &req.action);
        });
        return;
    }

    if let ExpandAction::AutoCommentContext { attempt_keys, .. } = &req.action {
        ctx.expanded_lines.update(|map| {
            record_auto_expand_attempts(map, &path, attempt_keys);
        });
    }

    let generation = ctx.diff_generation.get_value();
    ctx.expand_in_flight.update_value(|n| *n += 1);
    ctx.expand_loading.set(true);

    spawn_local(async move {
        let old_path = req.file.old_path.as_deref().unwrap_or(&path).to_owned();
        let (new_start, new_end) = match new_range {
            Some((s, e)) => (Some(s), Some(e)),
            None => (None, None),
        };
        let (old_start, old_end) = match old_range {
            Some((s, e)) => (Some(s), Some(e)),
            None => (None, None),
        };

        let mut fetched_new = None;
        let mut fetched_old = None;

        if req.file.status != FileStatus::Deleted {
            if let Ok(resp) =
                api::fetch_highlighted_lines(&path, &diff.commit, new_start, new_end).await
            {
                fetched_new = Some(resp);
            } else if req.file.status != FileStatus::Added
                && let Ok(resp) =
                    api::fetch_highlighted_lines(&old_path, &diff.base_commit, old_start, old_end)
                        .await
            {
                fetched_old = Some(resp);
            }
        } else if let Ok(resp) =
            api::fetch_highlighted_lines(&old_path, &diff.base_commit, old_start, old_end).await
        {
            fetched_old = Some(resp);
        }

        let mut remaining = 0usize;
        ctx.expand_in_flight.update_value(|n| {
            *n = n.saturating_sub(1);
            remaining = *n;
        });

        if ctx.diff_generation.get_value() != generation {
            ctx.expand_loading.set(remaining > 0);
            return;
        }

        ctx.expanded_lines.update(|map| {
            let entry = map.entry(path.clone()).or_default();
            let got_any = fetched_new.is_some() || fetched_old.is_some();
            if let Some(resp) = fetched_new {
                entry.new_total_lines = Some(resp.total_lines);
                entry.new_lines.insert_response(resp, fetch_full_file);
            }
            if let Some(resp) = fetched_old {
                entry.old_total_lines = Some(resp.total_lines);
                entry.old_lines.insert_response(resp, fetch_full_file);
            }
            if got_any {
                apply_expand_action(map, &path, &req.action);
            }
        });
        ctx.expand_loading.set(remaining > 0);
    });
}

/// Root Leptos component for the `tellit` Jujutsu review application.
#[component]
pub fn App() -> impl IntoView {
    let ctx = AppCtx::new();
    provide_context::<Signal<ResolvedTheme>>(ctx.resolved_theme.into());
    let heartbeat_handle = StoredValue::new_local(None::<api::SseSubscription>);
    let watch_handle = StoredValue::new_local(None::<api::SseSubscription>);
    let viewport_observer = StoredValue::new_local(create_viewport_observer(ctx));

    let sidebar_open = RwSignal::new(state::load_storage_bool(
        state::SIDEBAR_OPEN_STORAGE_KEY,
        true,
    ));
    let sidebar_width = RwSignal::new(state::clamp_sidebar_width(state::load_storage_u32(
        state::SIDEBAR_WIDTH_STORAGE_KEY,
        state::SIDEBAR_DEFAULT_WIDTH,
    )));
    let is_resizing = RwSignal::new(false);
    let drag_origin = RwSignal::new((0i32, 300u32));
    let pending_sidebar_width = StoredValue::new_local(Option::<u32>::None);
    let resize_raf_id = StoredValue::new_local(Option::<i32>::None);
    let resize_raf_cb = StoredValue::new_local(Option::<Closure<dyn FnMut()>>::None);
    let highlight_sync_pending = StoredValue::new_local(false);
    let marked_kbd_els = StoredValue::new_local(Vec::<web_sys::Element>::new());
    let kbd_sync_pending = StoredValue::new_local(false);

    Effect::new(move |_| {
        load_jj_status(ctx);
        connect_heartbeat(ctx.connection, heartbeat_handle);
        connect_watch(ctx, watch_handle);
        spawn_local(async move {
            if let Ok(Some(remote)) = api::fetch_user_settings().await {
                let normalized = remote.normalized();
                ctx.appearance.set(normalized.clone());
                ctx.resolved_theme
                    .set(state::apply_appearance_to_document(&normalized));
                state::save_appearance_settings(&normalized);
            }
        });
    });

    // Apply CSS Custom Highlight API matches on a microtask after Leptos flushes DOM updates,
    // avoiding per-token DOM spans and ensuring mode/route/expansion renders are already mounted.
    Effect::new(move |_| {
        if ctx.highlighted_word.with(Option::is_none) {
            word_highlight::clear_css_word_highlight();
            return;
        }
        // Track layout/content mutations only while an active highlight exists.
        ctx.route.track();
        ctx.diff_data.track();
        ctx.ordered_file_slots.track();
        ctx.hydrated_files_rev.track();
        ctx.content_mode.track();
        ctx.diff_mode.track();
        ctx.overview_expanded_files.track();
        ctx.expanded_lines.track();

        if highlight_sync_pending.get_value() {
            return;
        }
        highlight_sync_pending.set_value(true);
        spawn_local(async move {
            let _ = JsFuture::from(js_sys::Promise::resolve(&JsValue::UNDEFINED)).await;
            let _ = highlight_sync_pending.try_set_value(false);
            match ctx.highlighted_word.try_get_untracked().flatten() {
                Some(word) => word_highlight::apply_css_word_highlight(&word),
                None => word_highlight::clear_css_word_highlight(),
            }
        });
    });

    // Toggle `diff-row--kbd-active` on the single focused row (or split gutter + code pair)
    // without creating per-row reactive effects across tens of thousands of diff lines.
    Effect::new(move |_| {
        let has_diff_cursor = ctx.active_cursor.with(Option::is_some);
        let has_full_cursor = ctx.full_cursor.with(Option::is_some);
        if !has_diff_cursor && !has_full_cursor {
            marked_kbd_els.update_value(|els| {
                for el in els.drain(..) {
                    let _ = el.class_list().remove_1("diff-row--kbd-active");
                }
            });
            return;
        }
        ctx.route.track();
        ctx.content_mode.track();
        ctx.diff_mode.track();
        ctx.diff_data.track();
        ctx.ordered_file_slots.track();
        ctx.hydrated_files_rev.track();
        ctx.overview_expanded_files.track();
        ctx.expanded_lines.track();

        if kbd_sync_pending.get_value() {
            return;
        }
        kbd_sync_pending.set_value(true);
        spawn_local(async move {
            let _ = JsFuture::from(js_sys::Promise::resolve(&JsValue::UNDEFINED)).await;
            let _ = kbd_sync_pending.try_set_value(false);

            let _ = marked_kbd_els.try_update_value(|els| {
                for el in els.drain(..) {
                    let _ = el.class_list().remove_1("diff-row--kbd-active");
                }
            });

            let Some(cm) = ctx.content_mode.try_get_untracked() else {
                return;
            };
            let Some(files) = ctx.ordered_file_slots.try_with_untracked(|slots| {
                slots
                    .iter()
                    .filter_map(|s| s.file.try_get_untracked())
                    .collect::<Vec<_>>()
            }) else {
                return;
            };
            let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
                return;
            };

            if cm == ContentViewMode::Full {
                let Some(fc) = ctx.full_cursor.try_get_untracked().flatten() else {
                    return;
                };
                let Some(file) = files.get(fc.file_index) else {
                    return;
                };
                let element_id = state::full_line_element_id(&file.path, fc.line_number);
                let Some(el) = doc.get_element_by_id(&element_id) else {
                    return;
                };
                let _ = el.class_list().add_1("diff-row--kbd-active");
                let _ = marked_kbd_els.try_set_value(alloc::vec![el]);
                return;
            }

            let Some(cur) = ctx.active_cursor.try_get_untracked().flatten() else {
                return;
            };
            let Some(mode) = ctx.diff_mode.try_get_untracked() else {
                return;
            };
            let Some(element_id) = keyboard::cursor_scroll_id(cur, &files, mode) else {
                return;
            };
            let Some(el) = doc.get_element_by_id(&element_id) else {
                return;
            };

            let mut newly_marked = Vec::with_capacity(2);
            let _ = el.class_list().add_1("diff-row--kbd-active");
            if mode == DiffViewMode::Split
                && let Some(code_cell) = el.next_element_sibling()
            {
                let _ = code_cell.class_list().add_1("diff-row--kbd-active");
                newly_marked.push(code_cell);
            }
            newly_marked.push(el);
            let _ = marked_kbd_els.try_set_value(newly_marked);
        });
    });

    // In Single-File View, prioritize hydrating the active file and proactively prefetch its
    // immediate neighbors (i + 1, then i - 1) at normal priority so `[` / `]` stepping is instant.
    Effect::new(move |_| {
        let active_path = ctx.route.with(|r| r.file_path().map(String::from));
        let Some(active_path) = active_path else {
            return;
        };
        let slots = ctx.ordered_file_slots.get();
        let Some(idx) = slots.iter().position(|s| s.path == active_path) else {
            return;
        };
        let active_slot = &slots[idx];
        if !active_slot.is_near_viewport.get_untracked() {
            active_slot.is_near_viewport.set(true);
        }
        if active_slot.file.with_untracked(|f| !f.chunks_loaded) {
            enqueue_file_diff_fetch_priority(ctx, active_path);
        }
        if let Some(next_slot) = slots.get(idx + 1)
            && next_slot.file.with_untracked(|f| !f.chunks_loaded)
        {
            enqueue_file_diff_fetch(ctx, next_slot.path.clone());
        }
        if let Some(prev_idx) = idx.checked_sub(1)
            && let Some(prev_slot) = slots.get(prev_idx)
            && prev_slot.file.with_untracked(|f| !f.chunks_loaded)
        {
            enqueue_file_diff_fetch(ctx, prev_slot.path.clone());
        }
    });

    let apply_settings_update = Callback::new(move |next: AppearanceSettings| {
        let normalized = next.normalized();
        ctx.appearance.set(normalized.clone());
        ctx.resolved_theme
            .set(state::apply_appearance_to_document(&normalized));
        state::save_appearance_settings(&normalized);
        spawn_local(async move {
            let _ = api::save_user_settings(&normalized).await;
        });
    });

    let apply_diff_width_update = Callback::new(move |next: Option<u16>| {
        let clamped = next.map(state::clamp_diff_width_chars);
        ctx.diff_width_chars.set(clamped);
        state::save_diff_width_chars(clamped);
    });

    let mousemove_handle = window_event_listener(ev::mousemove, move |ev: MouseEvent| {
        if !is_resizing.get_untracked() {
            return;
        }
        let (start_x, start_w) = drag_origin.get_untracked();
        let delta = ev.client_x() - start_x;
        let next_w = i64::from(start_w).saturating_add(i64::from(delta)).max(0);
        let clamped = state::clamp_sidebar_width(u32::try_from(next_w).unwrap_or(u32::MAX));
        pending_sidebar_width.set_value(Some(clamped));

        if resize_raf_id.get_value().is_none() {
            if let Some(window) = web_sys::window() {
                let cb = Closure::<dyn FnMut()>::new(move || {
                    resize_raf_id.set_value(None);
                    let mut next = None;
                    pending_sidebar_width.update_value(|slot| {
                        next = slot.take();
                    });
                    if let Some(w) = next {
                        sidebar_width.set(w);
                    }
                });
                if let Ok(id) = window.request_animation_frame(cb.as_ref().unchecked_ref()) {
                    resize_raf_id.set_value(Some(id));
                    resize_raf_cb.set_value(Some(cb));
                } else {
                    sidebar_width.set(clamped);
                }
            } else {
                sidebar_width.set(clamped);
            }
        }
    });

    let mouseup_handle = window_event_listener(ev::mouseup, move |_ev: MouseEvent| {
        if is_resizing.get_untracked() {
            if let Some(id) = resize_raf_id.get_value() {
                resize_raf_id.set_value(None);
                if let Some(window) = web_sys::window() {
                    let _ = window.cancel_animation_frame(id);
                }
            }
            let mut final_w = None;
            pending_sidebar_width.update_value(|slot| {
                final_w = slot.take();
            });
            if let Some(w) = final_w {
                sidebar_width.set(w);
            }
            is_resizing.set(false);
            state::save_storage_u32(
                state::SIDEBAR_WIDTH_STORAGE_KEY,
                sidebar_width.get_untracked(),
            );
        }
        finish_active_line_drag(ctx);
    });

    let keydown_handle = window_event_listener(ev::keydown, move |ev: KeyboardEvent| {
        handle_global_keydown(ctx, &ev);
    });

    let popstate_handle = window_event_listener(ev::popstate, move |_| {
        handle_popstate(ctx);
    });

    on_cleanup(move || {
        cancel_overview_scroll_restore(ctx);
        if let Some(id) = resize_raf_id.get_value() {
            resize_raf_id.set_value(None);
            if let Some(window) = web_sys::window() {
                let _ = window.cancel_animation_frame(id);
            }
        }
        resize_raf_cb.set_value(None);
        marked_kbd_els.update_value(|els| {
            for el in els.drain(..) {
                let _ = el.class_list().remove_1("diff-row--kbd-active");
            }
        });
        ctx.file_slot_map.update_value(|map| {
            for (_, slot) in map.drain() {
                slot.dispose();
            }
        });
        word_highlight::clear_css_word_highlight();
        viewport_observer.set_value(None);
        heartbeat_handle.set_value(None);
        watch_handle.set_value(None);
        mousemove_handle.remove();
        mouseup_handle.remove();
        keydown_handle.remove();
        popstate_handle.remove();
    });

    let on_toggle_sidebar = move |_| {
        let next = !sidebar_open.get_untracked();
        sidebar_open.set(next);
        state::save_storage_bool(state::SIDEBAR_OPEN_STORAGE_KEY, next);
    };

    let on_select_change = Callback::new(move |cid: String| select_change(ctx, cid));
    let on_lookup_query = Callback::new(move |query: String| lookup_and_select_query(ctx, query));

    let on_select_target = Callback::new(move |new_target: String| {
        ctx.target_commit_id.set(new_target.clone());
        sync_browser_query(ctx);
        let base = ctx.base_commit_id.get_untracked();
        let base_opt = (base != "parent" && !base.is_empty()).then_some(base);
        load_diff_and_comments(ctx, new_target, base_opt, ctx.ignore_rebase.get_untracked());
    });

    let on_select_base = Callback::new(move |new_base: String| {
        ctx.base_commit_id.set(new_base.clone());
        sync_browser_query(ctx);
        let target = ctx.target_commit_id.get_untracked();
        if !target.is_empty() {
            let base_opt = (new_base != "parent" && !new_base.is_empty()).then_some(new_base);
            load_diff_and_comments(ctx, target, base_opt, ctx.ignore_rebase.get_untracked());
        }
    });

    let on_toggle_ignore_rebase = Callback::new(move |()| {
        let next = !ctx.ignore_rebase.get_untracked();
        ctx.ignore_rebase.set(next);
        sync_browser_query(ctx);
        let target = ctx.target_commit_id.get_untracked();
        if !target.is_empty() {
            let base = ctx.base_commit_id.get_untracked();
            let base_opt = (base != "parent" && !base.is_empty()).then_some(base);
            load_diff_and_comments(ctx, target, base_opt, next);
        }
    });

    let on_toggle_approve = Callback::new(move |(commit_id, disapprove): (String, bool)| {
        spawn_local(async move {
            let _comment_guard = CommentMutationSuppressionGuard::enter(ctx);
            match api::post_jj_approve(&commit_id, disapprove).await {
                Ok(resp) => {
                    apply_local_approval_update(ctx, &commit_id, resp.approved);
                    refresh_local_metadata_if_safe(ctx);
                }
                Err(err) => ctx.error_banner.set(Some(err.to_string())),
            }
        });
    });

    let on_toggle_reviewed = Callback::new(move |path: String| {
        let Some(diff) = ctx.current_diff() else {
            return;
        };
        let in_single_file = ctx
            .route
            .with_untracked(|r| matches!(r, AppRoute::FileDiff { .. }));
        toggle_file_viewed(ctx, &diff.commit, &path, !in_single_file);
    });

    let on_toggle_folder_reviewed =
        Callback::new(move |(affected, mark_reviewed): (Vec<String>, bool)| {
            let Some(diff) = ctx.current_diff() else {
                return;
            };
            if affected.is_empty() {
                return;
            }
            ctx.reviewed_files.update(|set| {
                for p in &affected {
                    if mark_reviewed {
                        set.insert(p.clone());
                    } else {
                        set.remove(p);
                    }
                }
                state::save_viewed_files(&ctx.repo_root_string(), &diff.commit, set);
            });
            if mark_reviewed {
                let collapsing_paths: HashSet<String> =
                    ctx.overview_expanded_files.with_untracked(|expanded| {
                        affected
                            .iter()
                            .filter(|p| expanded.contains(*p))
                            .cloned()
                            .collect()
                    });
                let anchor = (!collapsing_paths.is_empty())
                    .then(|| capture_overview_viewport_anchor(ctx, Some(&collapsing_paths), false))
                    .flatten();
                cancel_overview_scroll_restore(ctx);
                ctx.overview_expanded_files.update(|set| {
                    for p in &affected {
                        set.remove(p);
                    }
                });
                if let Some(anchor) = anchor {
                    schedule_overview_scroll_restore(ctx, anchor);
                }
            }
        });

    let on_toggle_inline_expand = Callback::new(move |path: String| {
        let was_expanded = ctx
            .overview_expanded_files
            .with_untracked(|set| set.contains(&path));
        let collapse_anchor = was_expanded
            .then(|| capture_single_file_collapse_anchor(ctx, &path))
            .flatten();
        cancel_overview_scroll_restore(ctx);
        let mut now_expanded = false;
        ctx.overview_expanded_files.update(|set| {
            if !set.remove(&path) {
                set.insert(path.clone());
                now_expanded = true;
            }
        });
        if now_expanded {
            mark_file_near_viewport(ctx, &path);
        } else if let Some(anchor) = collapse_anchor {
            schedule_overview_scroll_restore(ctx, anchor);
        }
    });

    let on_expand_all_inline = Callback::new(move |paths: Vec<String>| {
        let will_change = ctx
            .overview_expanded_files
            .with_untracked(|set| paths.iter().any(|p| !set.contains(p)));
        let anchor = will_change
            .then(|| capture_overview_viewport_anchor(ctx, None, false))
            .flatten();
        cancel_overview_scroll_restore(ctx);
        ctx.overview_expanded_files.update(|set| {
            for path in paths {
                set.insert(path);
            }
        });
        if let Some(anchor) = anchor {
            schedule_overview_scroll_restore(ctx, anchor);
        }
    });

    let on_collapse_all_inline = Callback::new(move |()| {
        let has_expanded = ctx
            .overview_expanded_files
            .with_untracked(|set| !set.is_empty());
        let anchor = has_expanded
            .then(|| capture_overview_viewport_anchor(ctx, None, true))
            .flatten();
        cancel_overview_scroll_restore(ctx);
        ctx.overview_expanded_files.set(HashSet::new());
        if let Some(anchor) = anchor {
            schedule_overview_scroll_restore(ctx, anchor);
        }
    });

    let on_select_file = Callback::new(move |path: String| {
        navigate_to_file(ctx, path, true);
    });

    let on_back_to_overview = Callback::new(move |()| {
        navigate_to_overview(ctx);
    });

    let on_viewed_and_next = Callback::new(move |path: String| {
        let Some(diff) = ctx.current_diff() else {
            return;
        };
        let live_files: Vec<Arc<DiffFile>> = ctx
            .ordered_file_slots
            .with_untracked(|slots| slots.iter().map(|s| s.file.get_untracked()).collect());
        let files: &[Arc<DiffFile>] = if live_files.is_empty() {
            &diff.files
        } else {
            &live_files
        };
        mark_viewed_and_advance_single_file(ctx, &diff.commit, &path, files);
    });

    let on_register_card = Callback::new(move |(path, el): (String, web_sys::Element)| {
        let observed = viewport_observer.with_value(|opt| {
            if let Some(handle) = opt {
                handle.observer.observe(&el);
                true
            } else {
                false
            }
        });
        if !observed {
            mark_file_near_viewport(ctx, &path);
        }
    });

    let on_unregister_card = Callback::new(move |el: web_sys::Element| {
        let _ = viewport_observer.try_with_value(|opt| {
            if let Some(handle) = opt {
                handle.observer.unobserve(&el);
            }
        });
    });

    let on_request_file_diff = Callback::new(move |path: String| {
        enqueue_file_diff_fetch(ctx, path);
    });

    let on_window_expanded = Callback::new(move |()| {
        let _ = ctx.hydrated_files_rev.try_update(|rev| *rev += 1);
    });

    let on_toggle_word = Callback::new(move |word: String| {
        ctx.highlighted_word.update(|cur| {
            if cur.as_deref() == Some(word.as_str()) {
                *cur = None;
            } else {
                *cur = Some(word);
            }
        });
    });

    let on_open_in_editor = Callback::new(move |(file_path, line): (String, usize)| {
        let editor = ctx.appearance.get_untracked().editor;
        spawn_local(async move {
            if let Err(err) = api::post_open_in_editor(&file_path, Some(line), Some(editor)).await {
                ctx.error_banner.set(Some(err.to_string()));
            }
        });
    });

    let on_prefetch_line_count = Callback::new(move |file: Arc<DiffFile>| {
        prefetch_line_count_for_file(ctx, file);
    });

    let on_expand_lines = Callback::new(move |req: ExpandLinesEvent| {
        expand_lines_for_file(ctx, req);
    });

    let on_create_thread = Callback::new(move |evt: CreateThreadEvent| {
        let Some(diff) = ctx.current_diff() else {
            evt.on_done.run(Err(String::from("No active diff loaded")));
            return;
        };
        let target = build_comment_commit_target(evt.side, &diff.base_commit, &diff.commit);

        spawn_local(async move {
            let _comment_guard = CommentMutationSuppressionGuard::enter(ctx);
            let req = CreateCommentRequest {
                commit_id: target.commit_id,
                anchor_commit_id: target.anchor_commit_id,
                file_path: evt.file_path,
                line_range: evt.line_range,
                content: evt.body,
            };
            match api::post_jj_comment(&req).await {
                Ok(_) => {
                    evt.on_done.run(Ok(()));
                    refresh_comments_only(ctx);
                    refresh_local_metadata_if_safe(ctx);
                }
                Err(err) => evt.on_done.run(Err(err.to_string())),
            }
        });
    });

    let on_reply = Callback::new(move |evt: CommentReplyEvent| {
        spawn_local(async move {
            let _comment_guard = CommentMutationSuppressionGuard::enter(ctx);
            match api::post_jj_comment_reply(&evt.thread_id, &evt.body).await {
                Ok(_) => {
                    evt.on_done.run(Ok(()));
                    refresh_comments_only(ctx);
                    refresh_local_metadata_if_safe(ctx);
                }
                Err(err) => evt.on_done.run(Err(err.to_string())),
            }
        });
    });

    let on_toggle_resolve = Callback::new(move |(thread_id, current_resolved): (String, bool)| {
        spawn_local(async move {
            let _comment_guard = CommentMutationSuppressionGuard::enter(ctx);
            match api::post_jj_comment_resolve(&thread_id, current_resolved).await {
                Ok(_) => {
                    refresh_comments_only(ctx);
                    refresh_local_metadata_if_safe(ctx);
                }
                Err(err) => ctx.error_banner.set(Some(err.to_string())),
            }
        });
    });

    let on_jump_to_thread = Callback::new(move |thread: JjCommentThread| {
        jump_to_thread(ctx, thread);
    });

    let on_toggle_show_resolved_inline = Callback::new(move |show: bool| {
        ctx.show_resolved_inline.set(show);
        state::save_storage_bool(state::SHOW_RESOLVED_INLINE_STORAGE_KEY, show);
    });

    let on_store_full_lines = Callback::new(move |evt: FullLinesLoadedEvent| {
        let Some(diff) = ctx.current_diff() else {
            return;
        };
        if diff.base_commit != evt.base_commit || diff.commit != evt.target_commit {
            return;
        }
        ctx.expanded_lines.update(|map| {
            let entry = map.entry(evt.file_path).or_default();
            if evt.is_old_side {
                entry.old_total_lines = Some(evt.response.total_lines);
                entry.old_lines.insert_response(evt.response, true);
            } else {
                entry.new_total_lines = Some(evt.response.total_lines);
                entry.new_lines.insert_response(evt.response, true);
            }
        });
    });

    let diff_card_callbacks = DiffCardCallbacks {
        on_register_card,
        on_unregister_card,
        on_request_file_diff,
        on_store_full_lines,
        on_window_expanded,
        on_toggle_viewed: on_toggle_reviewed,
        on_open_in_editor,
        on_prefetch_line_count,
        on_expand_lines,
        on_create_thread,
        on_reply,
        on_toggle_resolve,
    };

    let is_single_file_view =
        Memo::new(move |_| ctx.route.with(|r| matches!(r, AppRoute::FileDiff { .. })));
    let active_route_file_path = Memo::new(move |_| {
        ctx.route
            .with(|r| r.file_path().map_or_else(String::new, String::from))
    });
    let active_route_query =
        Memo::new(move |_| ctx.route.with(|r| r.query().cloned().unwrap_or_default()));

    let scoped_comments = Memo::new(move |_| {
        let selected_cid = ctx.selected_change_id.get();
        ctx.comments
            .with(|threads| scope_threads_for_diff(threads, &selected_cid))
    });

    let comment_counts_by_file = Memo::new(move |_| {
        scoped_comments.with(|list| {
            ctx.diff_data.with(|diff| {
                let files: &[Arc<DiffFile>] = diff.as_ref().map_or(&[], |d| d.files.as_slice());
                let mut counts: HashMap<String, usize> = HashMap::new();
                for thread in list {
                    let key = resolve_thread_card_path(thread, files);
                    *counts.entry(String::from(key)).or_insert(0) += 1;
                }
                counts
            })
        })
    });

    let diff_files = Memo::new(move |_| {
        ctx.diff_data.with(|d| {
            d.as_ref()
                .map(|d| {
                    d.files
                        .iter()
                        .map(|f| FileTreeEntry::from(f.as_ref()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
    });

    let is_rebase_diff = Memo::new(move |_| {
        ctx.diff_data
            .with(|d| d.as_ref().is_some_and(|d| d.is_rebase_diff))
    });
    let rebase_ignored = Memo::new(move |_| {
        ctx.diff_data
            .with(|d| d.as_ref().is_some_and(|d| d.rebase_ignored))
    });
    let rebase_conflict = Memo::new(move |_| {
        ctx.diff_data
            .with(|d| d.as_ref().is_some_and(|d| d.rebase_conflict))
    });
    let has_conflicted_files = Memo::new(move |_| {
        ctx.diff_data.with(|d| {
            d.as_ref()
                .is_some_and(|d| d.files.iter().any(|f| f.conflict_state.is_some()))
        })
    });

    let active_change = Memo::new(move |_| {
        let sel = ctx.selected_change_id.get();
        ctx.changes
            .with(|list| list.iter().find(|c| c.change_id == sel).cloned())
    });

    let active_commit = Memo::new(move |_| {
        let target = ctx.target_commit_id.get();
        ctx.commits.with(|list| {
            list.iter()
                .enumerate()
                .find(|(_, c)| commit_ids_match(&c.commit_id, &target))
                .map(|(i, c)| (i, c.clone()))
        })
    });

    let conflict_resolution_pair = Memo::new(move |_| {
        let target = ctx.target_commit_id.get();
        ctx.commits
            .with(|list| find_conflict_resolution_pair(list, &target))
    });

    let active_commit_description = Memo::new(move |_| {
        ctx.diff_data
            .with(|opt| opt.as_ref().and_then(|d| d.commit_description.clone()))
    });

    let is_empty_diff = Memo::new(move |_| {
        ctx.diff_data
            .with(|opt| opt.as_ref().is_some_and(|d| d.is_empty))
    });

    let is_jj_workspace = Memo::new(move |_| {
        ctx.repo_status
            .with(|s| matches!(s, RepoStatusState::Loaded(status) if status.is_jj))
    });

    let diff_pane_state = Memo::new(move |_| {
        ctx.diff_data.with(|opt| match opt.as_ref() {
            None if ctx.loading_diff.get() => DiffPaneState::Loading,
            None => DiffPaneState::Idle,
            Some(_) => DiffPaneState::Ready,
        })
    });

    let has_active_change = Memo::new(move |_| active_change.with(Option::is_some));
    let summary_display = Memo::new(move |_| {
        active_change.with(|chg| {
            active_commit
                .with(|cmt| resolve_summary_display(chg.as_ref(), cmt.as_ref().map(|(_, c)| c)))
        })
    });
    let active_summary_review_status = Memo::new(move |_| {
        summary_display.with(|opt| {
            opt.as_ref()
                .map_or(tellit_types::ReviewStatus::None, |s| s.review_status)
        })
    });
    let show_initial_changes_loading =
        Memo::new(move |_| ctx.loading_changes.get() && ctx.diff_data.with(Option::is_none));

    view! {
        <tellit_md_render::MarkdownStyles />
        <div class="app-shell">
            <header class="topbar">
                <div class="topbar-left">
                    <button
                        type="button"
                        class="icon-btn icon-btn--lg"
                        title=move || if sidebar_open.get() { "Collapse sidebar" } else { "Expand sidebar" }
                        aria-expanded=move || sidebar_open.get()
                        aria-label="Toggle navigation sidebar"
                        on:click=on_toggle_sidebar
                    >
                        "☰"
                    </button>
                    <div class="brand">
                        <svg
                            class="brand-mark"
                            viewBox="0 0 219 190"
                            fill="none"
                            xmlns="http://www.w3.org/2000/svg"
                            aria-hidden="true"
                        >
                            <path
                                fill-rule="evenodd"
                                clip-rule="evenodd"
                                d="M9.42299 0.744751C4.61699 2.15275 2.03999 5.66375 0.956994 12.2768C-0.369006 20.3728 -0.294006 170.791 1.03899 176.572C2.29699 182.031 4.81699 185.308 9.65399 187.774C13.265 189.615 16.865 189.684 108.63 189.684C163.129 189.684 204.095 189.304 204.41 188.795C206 188.5 206 188.795 207.5 188C211.167 187.079 216.779 180.138 218.005 175.584C218.682 173.068 218.939 143.952 218.756 90.4718C218.487 11.7478 218.417 9.10275 216.535 6.62675C215.466 5.22075 213.441 3.19575 212.035 2.12675C209.546 0.23575 206.839 0.17975 110.978 0.0167504C55.373 -0.0782496 11.148 0.239751 9.42299 0.744751ZM203.778 14.8838C205.558 16.6638 205.509 172.577 203.728 175.005C202.577 176.574 198.865 176.688 156.978 176.446L111.478 176.184L111.226 138.684L110.974 101.184H84.059C69.255 101.184 56.808 101.52 56.397 101.931C55.986 102.343 60.674 107.82 66.814 114.104C72.954 120.388 77.978 126.202 77.978 127.026C77.978 129.577 74.769 134.267 71.896 135.916C69.609 137.229 68.75 137.278 66.704 136.217C63.533 134.572 28.705 99.1448 27.757 96.5998C27.36 95.5348 27.491 93.4308 28.049 91.9238C28.955 89.4768 68.498 49.6838 70.024 49.6838C70.366 49.6838 72.356 51.1627 74.447 52.9697C77.589 55.6867 78.118 56.6658 77.498 58.6198C77.086 59.9198 72.075 65.8308 66.363 71.7568C60.651 77.6818 55.978 83.0148 55.978 83.6068C55.978 84.3488 64.068 84.6838 81.952 84.6838H107.927H110.666C111.144 82.5 110.978 73.4537 110.978 46.2337V13.6838H156.778C191.067 13.6838 202.88 13.9858 203.778 14.8838ZM148.803 52.7217C146.51 54.0597 144.845 59.5997 145.74 62.9107C146.146 64.4107 150.657 69.9308 155.764 75.1788C161.411 80.9788 164.547 84.8988 163.764 85.1788C163.057 85.4318 151.549 85.7608 138.19 85.9108C117.896 86.1388 113.747 86.4308 112.956 87.6838C112.435 88.5088 112.002 91.7228 111.993 94.8268C111.982 99.0598 112.373 100.622 113.56 101.077C114.43 101.411 126.13 101.684 139.56 101.684C156.121 101.684 163.978 102.026 163.978 102.746C163.978 103.33 160.187 107.607 155.554 112.251C146.244 121.582 144.276 125.371 146.069 130.514C147.321 134.107 149.576 135.684 153.463 135.684C155.522 135.684 159.843 131.902 173.778 117.904C191.699 99.9008 194.978 96.0678 194.978 93.1208C194.978 91.1338 157.422 53.8238 154.163 52.5728C151.322 51.4818 150.908 51.4937 148.803 52.7217Z"
                                fill="currentColor"
                            />
                        </svg>
                        <span
                            class="brand-name"
                            title=move || ctx.repo_status.with(brand_title_from_repo_status)
                        >
                            {move || ctx.repo_status.with(brand_label_from_repo_status)}
                        </span>
                    </div>
                </div>

                {move || is_jj_workspace.get().then(|| view! {
                    <div class="topbar-center">
                        <JjChangeSelector
                            changes=ctx.changes
                            graph_rows=ctx.graph_rows
                            selected_change_id=ctx.selected_change_id
                            on_select_change=on_select_change
                            on_lookup_query=on_lookup_query
                            lookup_error=ctx.lookup_error
                            loading=ctx.loading_changes
                        />
                        <JjCommitComparisonSelector
                            commits=ctx.commits
                            target_commit_id=ctx.target_commit_id
                            base_commit_id=ctx.base_commit_id
                            on_select_target=on_select_target
                            on_select_base=on_select_base
                            on_toggle_approve=on_toggle_approve
                            is_rebase_diff=is_rebase_diff
                            rebase_ignored=rebase_ignored
                            rebase_conflict=rebase_conflict
                            on_toggle_ignore_rebase=on_toggle_ignore_rebase
                            loading=ctx.loading_commits
                        />
                    </div>
                })}

                <div class="topbar-meta">
                    {move || is_jj_workspace.get().then(|| view! {
                        <>
                            <div class="segmented" role="group" aria-label="View mode">
                                <button
                                    type="button"
                                    title="Unified diff (Shift+U)"
                                    class=move || if ctx.content_mode.get() == ContentViewMode::Diff
                                        && ctx.diff_mode.get() == DiffViewMode::Unified
                                    {
                                        "segmented__btn segmented__btn--active"
                                    } else {
                                        "segmented__btn"
                                    }
                                    on:click=move |_| {
                                        set_diff_mode(ctx, DiffViewMode::Unified);
                                    }
                                >
                                    "Unified"
                                </button>
                                <button
                                    type="button"
                                    title="Split diff (s)"
                                    class=move || if ctx.content_mode.get() == ContentViewMode::Diff
                                        && ctx.diff_mode.get() == DiffViewMode::Split
                                    {
                                        "segmented__btn segmented__btn--active"
                                    } else {
                                        "segmented__btn"
                                    }
                                    on:click=move |_| {
                                        set_diff_mode(ctx, DiffViewMode::Split);
                                    }
                                >
                                    "Split"
                                </button>
                                <span class="segmented__divider" aria-hidden="true"></span>
                                <button
                                    type="button"
                                    title="Full file view (f)"
                                    class=move || if ctx.content_mode.get() == ContentViewMode::Full {
                                        "segmented__btn segmented__btn--active"
                                    } else {
                                        "segmented__btn"
                                    }
                                    on:click=move |_| {
                                        set_content_mode(ctx, ContentViewMode::Full);
                                    }
                                >
                                    "Full"
                                </button>
                            </div>
                            <UnresolvedJumpMenu
                                threads=scoped_comments
                                on_jump_to_thread=on_jump_to_thread
                                on_open_drawer=Callback::new(move |()| ctx.drawer_open.set(true))
                            />
                            <button
                                type="button"
                                class=move || if ctx.drawer_open.get() {
                                    "btn btn--active"
                                } else {
                                    "btn btn--ghost"
                                }
                                title="Toggle comments panel (Shift+L)"
                                aria-label="Toggle comments panel"
                                aria-pressed=move || ctx.drawer_open.get()
                                on:click=move |_| ctx.drawer_open.update(|v| *v = !*v)
                            >
                                "Comments"
                            </button>
                        </>
                    })}
                    {move || {
                        let (total, viewed) = ctx.diff_data.with(|d| {
                            ctx.reviewed_files.with(|rev| {
                                d.as_ref().map_or((0, 0), |d| {
                                    let done =
                                        d.files.iter().filter(|f| rev.contains(&f.path)).count();
                                    (d.files.len(), done)
                                })
                            })
                        });
                        (total > 0).then(|| {
                            let pct = (viewed * 100) / total;
                            view! {
                                <div class="viewed-progress" title="Files marked viewed">
                                    <span class="viewed-progress__label">
                                        {alloc::format!("{viewed} / {total} viewed")}
                                    </span>
                                    <div class="viewed-progress__bar">
                                        <div
                                            class="viewed-progress__fill"
                                            style=alloc::format!("width: {pct}%")
                                        ></div>
                                    </div>
                                </div>
                            }
                        })
                    }}
                    {move || {
                        if !is_jj_workspace.get() {
                            return None;
                        }
                        let connected = ctx.watch_connected.get();
                        let pending = ctx.pending_watch_update.get();
                        let reloading = ctx.reloading.get();
                        let btn_state = compute_refresh_button_state(connected, pending, reloading);
                        if btn_state == RefreshButtonState::Hidden {
                            return None;
                        }
                        let cls = match btn_state {
                            RefreshButtonState::Pending => "btn btn--refresh-pending",
                            RefreshButtonState::Refreshing
                            | RefreshButtonState::DisconnectedFallback
                            | RefreshButtonState::Hidden => "btn btn--ghost",
                        };
                        let label = match btn_state {
                            RefreshButtonState::Refreshing => "Refreshing...",
                            RefreshButtonState::Pending
                            | RefreshButtonState::DisconnectedFallback
                            | RefreshButtonState::Hidden => "↻ Refresh",
                        };
                        let title = refresh_button_title(pending, connected);
                        Some(view! {
                            <button
                                type="button"
                                class=cls
                                title=title
                                disabled=reloading
                                on:click=move |_| trigger_manual_refresh(ctx)
                            >
                                {label}
                            </button>
                        })
                    }}
                    <button
                        type="button"
                        class="icon-btn icon-btn--lg"
                        title=move || match ctx.resolved_theme.get() {
                            ResolvedTheme::Dark => "Switch to light theme",
                            ResolvedTheme::Light => "Switch to dark theme",
                        }
                        aria-label="Toggle dark or light theme"
                        on:click=move |_| {
                            let mut next = ctx.appearance.get_untracked();
                            next.theme = match ctx.resolved_theme.get_untracked() {
                                ResolvedTheme::Dark => ThemePreference::Light,
                                ResolvedTheme::Light => ThemePreference::Dark,
                            };
                            apply_settings_update.run(next);
                        }
                    >
                        {move || match ctx.resolved_theme.get() {
                            ResolvedTheme::Dark => "☀",
                            ResolvedTheme::Light => "🌙",
                        }}
                    </button>
                    <button
                        type="button"
                        class="icon-btn icon-btn--lg"
                        title="Settings"
                        aria-label="Open settings modal"
                        on:click=move |_| ctx.settings_open.set(true)
                    >
                        "⚙"
                    </button>
                    <button
                        type="button"
                        class="icon-btn icon-btn--lg"
                        title="Keyboard shortcuts (?)"
                        aria-label="Open keyboard shortcuts help"
                        on:click=move |_| ctx.help_open.update(|v| *v = !*v)
                    >
                        "?"
                    </button>
                    <span class="badge">
                        {move || ctx.repo_status.get().badge_label()}
                    </span>
                    <span class=move || ctx.connection.get().badge_class()>
                        <span class="badge-dot" aria-hidden="true"></span>
                        <span>{move || ctx.connection.get().label()}</span>
                    </span>
                </div>
            </header>

            {move || ctx.error_banner.get().map(|msg| view! {
                <div class="banner banner--error" role="alert">
                    <span>{msg}</span>
                    <button
                        type="button"
                        class="icon-btn"
                        aria-label="Dismiss error"
                        on:click=move |_| ctx.error_banner.set(None)
                    >
                        "×"
                    </button>
                </div>
            })}

            {move || {
                let base_id = ctx.base_commit_id.get();
                let active = active_commit.get();
                let pair = conflict_resolution_pair.get();
                let banner = compute_conflict_banner(&ConflictBannerInput {
                    is_rebase_diff: is_rebase_diff.get(),
                    rebase_ignored: rebase_ignored.get(),
                    rebase_conflict: rebase_conflict.get(),
                    is_empty_diff: is_empty_diff.get(),
                    has_conflicted_files: has_conflicted_files.get(),
                    base_commit_id: &base_id,
                    active_commit_number: active.as_ref().map(|(idx, _)| idx + 1),
                    active_commit_is_conflict: active.as_ref().map(|(_, c)| c.is_conflict),
                    resolution_pair: pair.as_ref(),
                });
                banner.map(|b| {
                    let cls = match b.tone {
                        ConflictBannerTone::Warning => "banner banner--warning",
                        ConflictBannerTone::Info => "banner banner--info",
                    };
                    view! {
                        <div class=cls>
                            <span class="banner__text">{b.message}</span>
                            {b.action.map(|act| {
                                let target_base = act.target_base;
                                view! {
                                    <button
                                        type="button"
                                        class="btn btn--xs btn--banner banner__action"
                                        on:click=move |_| on_select_base.run(target_base.clone())
                                    >
                                        {act.label}
                                    </button>
                                }
                            })}
                        </div>
                    }
                })
            }}

            {move || active_commit.get().and_then(|(idx, c)| {
                (c.clean_rebase_approved && !c.approved).then(|| {
                    let src_label = c
                        .clean_rebase_source_commit_number
                        .map_or_else(|| String::from("earlier"), |n| alloc::format!("#{n}"));
                    view! {
                        <div class="banner banner--emerald">
                            {alloc::format!(
                                "Revision #{} matches approved revision {src_label} (clean rebase onto upstream).",
                                idx + 1
                            )}
                        </div>
                    }
                })
            })}

            <div class="workspace-body">
                {move || is_jj_workspace.get().then(|| view! {
                    <>
                        <aside
                            class="sidebar"
                            style=move || if sidebar_open.get() {
                                alloc::format!("width: {}px", sidebar_width.get())
                            } else {
                                String::from("width: 0px; border-right: none;")
                            }
                        >
                            {move || sidebar_open.get().then(|| view! {
                                <div class="sidebar-inner">
                                    <JjRevisionTreePanel
                                        changes=ctx.changes
                                        graph_rows=ctx.graph_rows
                                        selected_change_id=ctx.selected_change_id
                                        on_select_change=on_select_change
                                        on_lookup_query=on_lookup_query
                                        lookup_error=ctx.lookup_error
                                        loading=ctx.loading_changes
                                    />
                                    <FileList
                                        change_id=ctx.selected_change_id
                                        files=diff_files
                                        comment_counts=comment_counts_by_file
                                        reviewed_files=ctx.reviewed_files
                                        selected_file_path=ctx.selected_file_path
                                        on_select_file=on_select_file
                                        on_toggle_reviewed=on_toggle_reviewed
                                        on_toggle_folder_reviewed=on_toggle_folder_reviewed
                                    />
                                </div>
                            })}
                        </aside>
                        {move || sidebar_open.get().then(|| view! {
                            <div
                                class="sidebar-resizer"
                                title="Drag to resize sidebar"
                                on:mousedown=move |ev: MouseEvent| {
                                    ev.prevent_default();
                                    drag_origin.set((ev.client_x(), sidebar_width.get_untracked()));
                                    is_resizing.set(true);
                                }
                            ></div>
                        })}
                    </>
                })}

                <main
                    class="diff-main"
                    data-content-mode=move || ctx.content_mode.get().as_str()
                    data-diff-mode=move || ctx.diff_mode.get().as_str()
                    data-diff-width=move || if ctx.diff_width_chars.get().is_some() {
                        "fixed"
                    } else {
                        "full"
                    }
                    style=move || state::format_diff_width_css_var(ctx.diff_width_chars.get())
                    on:mousedown=move |ev: MouseEvent| handle_diff_main_mousedown(ctx, &ev)
                    on:mouseover=move |ev: MouseEvent| handle_diff_main_mouseover(ctx, &ev)
                    on:mouseleave=move |_| {
                        if ctx.hovered_file_index.get_untracked().is_some() {
                            ctx.hovered_file_index.set(None);
                        }
                    }
                    on:click=move |ev: MouseEvent| {
                        handle_diff_main_click(&ev, on_open_in_editor, on_toggle_word);
                    }
                >
                    {move || match ctx.repo_status.get() {
                        RepoStatusState::Loading => view! {
                            <section class="status-card" aria-busy="true">
                                <h1 class="status-card__title">"Connecting to workspace"</h1>
                                <p class="status-card__body">"Checking Jujutsu repository status..."</p>
                            </section>
                        }.into_any(),
                        RepoStatusState::Loaded(status) if !status.is_jj => view! {
                            <section class="status-card">
                                <h1 class="status-card__title">"No Jujutsu workspace detected"</h1>
                                <p class="status-card__body">
                                    "Run tellit launch inside a Jujutsu (jj) workspace to review changes."
                                </p>
                            </section>
                        }.into_any(),
                        RepoStatusState::Error(message) => view! {
                            <section class="status-card status-card--error" role="alert">
                                <h1 class="status-card__title">"Failed to query repository status"</h1>
                                <p class="status-card__body">{message}</p>
                                <button
                                    type="button"
                                    class="retry-button"
                                    on:click=move |_| {
                                        load_jj_status(ctx);
                                        if ctx.connection.get_untracked() == ConnectionState::Offline {
                                            connect_heartbeat(ctx.connection, heartbeat_handle);
                                        }
                                    }
                                >
                                    "Retry"
                                </button>
                            </section>
                        }.into_any(),
                        RepoStatusState::Loaded(_) => {
                            if show_initial_changes_loading.get() {
                                return view! {
                                    <div class="center-message">"Loading Jujutsu revisions..."</div>
                                }.into_any();
                            }

                            view! {
                                <div class="diff-workspace">
                                    {move || has_active_change.get().then(|| view! {
                                        <section class="revision-summary">
                                            <div class="revision-summary__title-row">
                                                <span class="jj-change-id jj-change-id--lg">
                                                    {move || summary_display.with(|opt| {
                                                        opt.as_ref().map_or_else(String::new, |s| s.short_change_id.clone())
                                                    })}
                                                </span>
                                                <span class="muted-mono">
                                                    {move || summary_display.with(|opt| {
                                                        opt.as_ref().map_or_else(String::new, |s| s.short_commit_id.clone())
                                                    })}
                                                </span>
                                                {move || summary_display.with(|opt| {
                                                    opt.as_ref().map(|s| (
                                                        s.comment_count,
                                                        s.unresolved_comment_count,
                                                        s.clean_rebase_source_number,
                                                    ))
                                                }).map(|(comment_count, unresolved_count, source_number)| view! {
                                                    <ReviewDot
                                                        status=active_summary_review_status
                                                        comment_count=comment_count
                                                        unresolved_count=unresolved_count
                                                        clean_rebase_source_number=source_number
                                                    />
                                                })}
                                                <h1 class="revision-summary__desc">
                                                    {move || summary_display.with(|opt| {
                                                        opt.as_ref().map_or_else(String::new, |s| s.description.clone())
                                                    })}
                                                </h1>
                                            </div>
                                            <div class="revision-summary__meta">
                                                <span>
                                                    {move || summary_display.with(|opt| {
                                                        opt.as_ref().map_or_else(String::new, |s| s.author.clone())
                                                    })}
                                                </span>
                                                <span>
                                                    {move || summary_display.with(|opt| {
                                                        opt.as_ref().map_or_else(String::new, |s| s.timestamp.clone())
                                                    })}
                                                </span>
                                                {move || {
                                                    let total_threads = scoped_comments.with(Vec::len);
                                                    let unresolved_threads = scoped_comments
                                                        .with(|list| list.iter().filter(|t| !t.resolved).count());
                                                    (total_threads > 0).then(|| view! {
                                                        <span class={if unresolved_threads > 0 {
                                                            "pill-tag pill-tag--warn"
                                                        } else {
                                                            "pill-tag pill-tag--ok"
                                                        }}>
                                                            {if unresolved_threads > 0 {
                                                                alloc::format!("{unresolved_threads} unresolved / {total_threads} threads")
                                                            } else {
                                                                alloc::format!("{total_threads} resolved")
                                                            }}
                                                        </span>
                                                    })
                                                }}
                                                {move || ctx.highlighted_word.get().map(|w| view! {
                                                    <button
                                                        type="button"
                                                        class="pill-tag pill-tag--info"
                                                        title="Click to clear highlighted identifier"
                                                        on:click=move |_| ctx.highlighted_word.set(None)
                                                    >
                                                        {alloc::format!("token: {w} ×")}
                                                    </button>
                                                })}
                                            </div>
                                        </section>
                                    })}

                                    {move || match diff_pane_state.get() {
                                        DiffPaneState::Loading => view! {
                                            <div class="center-message">"Loading diff..."</div>
                                        }.into_any(),
                                        DiffPaneState::Idle => view! {
                                            <div class="center-message">"Select a revision to inspect its diff."</div>
                                        }.into_any(),
                                        DiffPaneState::Ready => view! {
                                            {move || if is_single_file_view.get() {
                                                view! {
                                                    <SingleFileView
                                                        change_id=ctx.selected_change_id
                                                        route_query=active_route_query
                                                        file_path=active_route_file_path
                                                        ordered_file_slots=ctx.ordered_file_slots
                                                        reviewed_files=ctx.reviewed_files
                                                        all_threads=scoped_comments
                                                        commit_description=active_commit_description
                                                        content_mode=ctx.content_mode
                                                        diff_mode=ctx.diff_mode
                                                        rebase_ignored=rebase_ignored
                                                        show_resolved_inline=ctx.show_resolved_inline
                                                        expanded_lines=ctx.expanded_lines
                                                        expand_loading=ctx.expand_loading
                                                        callbacks=diff_card_callbacks
                                                        on_back_to_overview=on_back_to_overview
                                                        on_open_file=on_select_file
                                                        on_viewed_and_next=on_viewed_and_next
                                                    />
                                                }.into_any()
                                            } else {
                                                view! {
                                                    <ChangeOverview
                                                        change_id=ctx.selected_change_id
                                                        route_query=active_route_query
                                                        active_change=active_change
                                                        active_commit_description=active_commit_description
                                                        selected_file_path=ctx.selected_file_path
                                                        is_empty_diff=is_empty_diff
                                                        ordered_file_slots=ctx.ordered_file_slots
                                                        overview_expanded_files=ctx.overview_expanded_files
                                                        reviewed_files=ctx.reviewed_files
                                                        all_threads=scoped_comments
                                                        content_mode=ctx.content_mode
                                                        diff_mode=ctx.diff_mode
                                                        rebase_ignored=rebase_ignored
                                                        show_resolved_inline=ctx.show_resolved_inline
                                                        expanded_lines=ctx.expanded_lines
                                                        expand_loading=ctx.expand_loading
                                                        callbacks=diff_card_callbacks
                                                        on_open_file=on_select_file
                                                        on_toggle_inline_expand=on_toggle_inline_expand
                                                        on_expand_all_inline=on_expand_all_inline
                                                        on_collapse_all_inline=on_collapse_all_inline
                                                    />
                                                }.into_any()
                                            }}
                                        }.into_any(),
                                    }}
                                </div>
                            }.into_any()
                        }
                    }}
                </main>

                {move || is_jj_workspace.get().then(|| view! {
                    <CommentsDrawer
                        is_open=ctx.drawer_open
                        threads=scoped_comments
                        show_resolved_inline=ctx.show_resolved_inline
                        target_commit_id=ctx.target_commit_id
                        base_commit_id=ctx.base_commit_id
                        on_close=Callback::new(move |()| ctx.drawer_open.set(false))
                        on_toggle_show_resolved_inline=on_toggle_show_resolved_inline
                        on_jump_to_thread=on_jump_to_thread
                        on_reply=on_reply
                        on_toggle_resolve=on_toggle_resolve
                    />
                })}
            </div>

            <SettingsModal
                is_open=ctx.settings_open
                settings=ctx.appearance
                diff_width_chars=ctx.diff_width_chars
                on_change=apply_settings_update
                on_change_diff_width=apply_diff_width_update
                on_close=Callback::new(move |()| ctx.settings_open.set(false))
            />
            <HelpModal
                is_open=ctx.help_open
                on_close=Callback::new(move |()| ctx.help_open.set(false))
            />
        </div>
    }
}

fn event_target_element(ev: &MouseEvent) -> Option<web_sys::Element> {
    let target = ev.target()?;
    if let Ok(el) = target.clone().dyn_into::<web_sys::Element>() {
        return Some(el);
    }
    target
        .dyn_into::<web_sys::Node>()
        .ok()
        .and_then(|n| n.parent_element())
}

fn handle_diff_main_mousedown(ctx: AppCtx, ev: &MouseEvent) {
    if ev.button() != 0 {
        return;
    }
    let Some(target) = event_target_element(ev) else {
        return;
    };
    // Do not start a gutter selection drag when clicking the open-in-editor action button.
    if target
        .closest("[data-line-action='open-editor']")
        .ok()
        .flatten()
        .is_some()
    {
        return;
    }
    let Some(gutter_el) = target
        .closest("[data-gutter-side][data-gutter-line]")
        .ok()
        .flatten()
    else {
        return;
    };
    let Some(card_el) = gutter_el.closest("[data-file]").ok().flatten() else {
        return;
    };
    let Some(file_path) = card_el.get_attribute("data-file") else {
        return;
    };
    let Some(side) = gutter_el
        .get_attribute("data-gutter-side")
        .as_deref()
        .and_then(parse_comment_side)
    else {
        return;
    };
    let Some(line_num) = gutter_el
        .get_attribute("data-gutter-line")
        .and_then(|s| s.parse::<u32>().ok())
    else {
        return;
    };

    let Some(slot) = ctx
        .file_slot_map
        .with_value(|map| map.get(&file_path).cloned())
    else {
        return;
    };

    ev.prevent_default();

    if ev.shift_key() {
        let (start, end) = ctx.selection_anchor.with_value(|anchor| match anchor {
            Some((prev_file, prev_side, prev_line))
                if *prev_file == file_path && *prev_side == side =>
            {
                ((*prev_line).min(line_num), (*prev_line).max(line_num))
            }
            _ => (line_num, line_num),
        });
        ctx.selection_anchor
            .set_value(Some((file_path.clone(), side, line_num)));
        let range = LineRangeSpec { start, end };
        let file_arc = slot.file.get_untracked();
        let snippet = extract_snippet_for_selection(ctx, &file_arc, side, range);
        slot.active_composer.set(Some(ActiveComposer {
            side,
            range,
            code_snippet: snippet,
        }));
        return;
    }

    ctx.selection_anchor
        .set_value(Some((file_path.clone(), side, line_num)));
    ctx.active_drag_file.set_value(Some(file_path));
    slot.drag_state.set(Some(LineSelectionDrag {
        side,
        anchor_line: line_num,
        current_line: line_num,
    }));
}

fn handle_diff_main_mouseover(ctx: AppCtx, ev: &MouseEvent) {
    let Some(target) = event_target_element(ev) else {
        return;
    };

    let hovered_idx = target
        .closest("[data-file-idx]")
        .ok()
        .flatten()
        .and_then(|el| el.get_attribute("data-file-idx"))
        .and_then(|s| s.parse::<usize>().ok());
    if ctx.hovered_file_index.get_untracked() != hovered_idx {
        ctx.hovered_file_index.set(hovered_idx);
    }

    let Some(drag_file) = ctx.active_drag_file.with_value(Clone::clone) else {
        return;
    };
    let Some(row_el) = target
        .closest("tr[data-old-line], tr[data-new-line]")
        .ok()
        .flatten()
    else {
        return;
    };
    let Some(card_el) = row_el.closest("[data-file]").ok().flatten() else {
        return;
    };
    if card_el.get_attribute("data-file").as_deref() != Some(drag_file.as_str()) {
        return;
    }
    let Some(slot) = ctx
        .file_slot_map
        .with_value(|map| map.get(&drag_file).cloned())
    else {
        return;
    };
    let Some(drag) = slot.drag_state.get_untracked() else {
        return;
    };
    let attr = match drag.side {
        CommentSide::Old => "data-old-line",
        CommentSide::New => "data-new-line",
    };
    if let Some(ln) = row_el
        .get_attribute(attr)
        .and_then(|s| s.parse::<u32>().ok())
        && ln != drag.current_line
    {
        slot.drag_state.set(Some(LineSelectionDrag {
            current_line: ln,
            ..drag
        }));
    }
}

fn finish_active_line_drag(ctx: AppCtx) {
    let mut drag_file = None;
    ctx.active_drag_file.update_value(|slot| {
        drag_file = slot.take();
    });
    let Some(file_path) = drag_file else {
        return;
    };
    let Some(slot) = ctx
        .file_slot_map
        .with_value(|map| map.get(&file_path).cloned())
    else {
        return;
    };
    let Some(drag) = slot.drag_state.get_untracked() else {
        return;
    };
    slot.drag_state.set(None);

    let range = LineRangeSpec {
        start: drag.anchor_line.min(drag.current_line),
        end: drag.anchor_line.max(drag.current_line),
    };
    let file_arc = slot.file.get_untracked();
    let snippet = extract_snippet_for_selection(ctx, &file_arc, drag.side, range);
    slot.active_composer.set(Some(ActiveComposer {
        side: drag.side,
        range,
        code_snippet: snippet,
    }));
}

fn extract_snippet_for_selection(
    ctx: AppCtx,
    file: &Arc<DiffFile>,
    side: CommentSide,
    range: LineRangeSpec,
) -> String {
    if file.path == route::COMMIT_MESSAGE_PATH
        && side == CommentSide::New
        && let Some(desc) = active_commit_description_untracked(ctx)
    {
        let lines = build_commit_message_lines(file, Some(&desc));
        if !lines.is_empty() {
            return extract_highlighted_slice_snippet(&lines, range);
        }
    }
    ctx.expanded_lines
        .with_untracked(|map| extract_snippet_for_file(file, map.get(&file.path), side, range))
}

fn handle_diff_main_click(
    ev: &MouseEvent,
    on_open_in_editor: Callback<(String, usize)>,
    on_toggle_word: Callback<String>,
) {
    let Some(target) = event_target_element(ev) else {
        return;
    };
    if let Some(btn_el) = target
        .closest("[data-line-action='open-editor']")
        .ok()
        .flatten()
    {
        if let Some(card_el) = btn_el.closest("[data-file]").ok().flatten()
            && let Some(file_path) = card_el.get_attribute("data-file")
            && let Some(line_n) = btn_el
                .get_attribute("data-action-line")
                .and_then(|s| s.parse::<usize>().ok())
        {
            ev.stop_propagation();
            on_open_in_editor.run((file_path, line_n));
        }
        return;
    }

    if let Some(code_el) = target.closest(".diff-code-text").ok().flatten()
        && let Some(word) =
            word_highlight::extract_word_at_click_point(&code_el, ev.client_x(), ev.client_y())
    {
        on_toggle_word.run(word);
    }
}

fn handle_global_keydown(ctx: AppCtx, ev: &KeyboardEvent) {
    let key = ev.key();
    if key == "Escape" {
        if ctx.help_open.get_untracked() {
            ev.prevent_default();
            ctx.help_open.set(false);
            return;
        }
        if ctx.settings_open.get_untracked() {
            ev.prevent_default();
            ctx.settings_open.set(false);
            return;
        }
        if ctx.drawer_open.get_untracked() {
            ev.prevent_default();
            ctx.drawer_open.set(false);
            return;
        }
        if ctx.active_cursor.get_untracked().is_some() {
            ctx.active_cursor.set(None);
        }
        if ctx.full_cursor.get_untracked().is_some() {
            ctx.full_cursor.set(None);
        }
        ctx.pending_full_hunk_step.set_value(None);
        return;
    }

    if keyboard::should_ignore_shortcut(ev) {
        return;
    }

    if key == "?" {
        ev.prevent_default();
        ctx.settings_open.set(false);
        ctx.help_open.update(|v| *v = !*v);
        return;
    }

    if ctx.help_open.get_untracked() || ctx.settings_open.get_untracked() {
        return;
    }

    let Some(diff) = ctx.current_diff() else {
        return;
    };
    let live_files: Vec<Arc<DiffFile>> = ctx
        .ordered_file_slots
        .with_untracked(|slots| slots.iter().map(|s| s.file.get_untracked()).collect());
    let files: &[Arc<DiffFile>] = if live_files.is_empty() {
        &diff.files
    } else {
        &live_files
    };
    let content_mode = ctx.content_mode.get_untracked();
    let mode = ctx.diff_mode.get_untracked();

    match key.as_str() {
        "j" | "ArrowDown" => {
            ev.prevent_default();
            if content_mode == ContentViewMode::Full {
                step_full_mode_cursor(
                    ctx,
                    NavigationDirection::Next,
                    NavigationTarget::Line,
                    files,
                );
            } else {
                step_keyboard_cursor(
                    ctx,
                    NavigationDirection::Next,
                    NavigationTarget::Line,
                    files,
                    mode,
                );
            }
        }
        "k" | "ArrowUp" => {
            ev.prevent_default();
            if content_mode == ContentViewMode::Full {
                step_full_mode_cursor(
                    ctx,
                    NavigationDirection::Prev,
                    NavigationTarget::Line,
                    files,
                );
            } else {
                step_keyboard_cursor(
                    ctx,
                    NavigationDirection::Prev,
                    NavigationTarget::Line,
                    files,
                    mode,
                );
            }
        }
        "n" => {
            ev.prevent_default();
            if content_mode == ContentViewMode::Full {
                step_full_mode_cursor(
                    ctx,
                    NavigationDirection::Next,
                    NavigationTarget::Chunk,
                    files,
                );
            } else {
                step_keyboard_cursor(
                    ctx,
                    NavigationDirection::Next,
                    NavigationTarget::Chunk,
                    files,
                    mode,
                );
            }
        }
        "p" => {
            ev.prevent_default();
            if content_mode == ContentViewMode::Full {
                step_full_mode_cursor(
                    ctx,
                    NavigationDirection::Prev,
                    NavigationTarget::Chunk,
                    files,
                );
            } else {
                step_keyboard_cursor(
                    ctx,
                    NavigationDirection::Prev,
                    NavigationTarget::Chunk,
                    files,
                    mode,
                );
            }
        }
        "f" => {
            ev.prevent_default();
            let next = match content_mode {
                ContentViewMode::Diff => ContentViewMode::Full,
                ContentViewMode::Full => ContentViewMode::Diff,
            };
            set_content_mode(ctx, next);
        }
        "]" | "[" if !files.is_empty() => {
            ev.prevent_default();
            let dir = if key == "]" {
                NavigationDirection::Next
            } else {
                NavigationDirection::Prev
            };
            let active_path = ctx
                .route
                .with_untracked(|r| r.file_path().map(String::from));
            let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
            match resolve_single_file_step(&paths, active_path.as_deref(), dir) {
                SingleFileNavTarget::File(path) => navigate_to_file(ctx, path, true),
                SingleFileNavTarget::Overview => navigate_to_overview(ctx),
            }
        }
        "{" if !files.is_empty() => {
            ev.prevent_default();
            navigate_to_file(ctx, files[0].path.clone(), true);
        }
        "}" if !files.is_empty() => {
            ev.prevent_default();
            navigate_to_file(ctx, files[files.len() - 1].path.clone(), true);
        }
        "h" | "ArrowLeft"
            if content_mode == ContentViewMode::Diff && mode == DiffViewMode::Split =>
        {
            if let Some(cur) = ctx.active_cursor.get_untracked() {
                ev.prevent_default();
                let next = keyboard::switch_split_side(cur, CommentSide::Old, files);
                ctx.active_cursor.set(Some(next));
                scroll_cursor(ctx, next, files, ScrollLogicalPosition::Center);
            }
        }
        "l" | "ArrowRight"
            if content_mode == ContentViewMode::Diff && mode == DiffViewMode::Split =>
        {
            if let Some(cur) = ctx.active_cursor.get_untracked() {
                ev.prevent_default();
                let next = keyboard::switch_split_side(cur, CommentSide::New, files);
                ctx.active_cursor.set(Some(next));
                scroll_cursor(ctx, next, files, ScrollLogicalPosition::Center);
            }
        }
        "N" | "P" => {
            ev.prevent_default();
            let unresolved: Vec<JjCommentThread> = scoped_comments_untracked(ctx)
                .into_iter()
                .filter(|t| !t.resolved)
                .collect();
            if unresolved.is_empty() {
                return;
            }
            let len = unresolved.len();
            let mut target_idx = 0usize;
            ctx.unresolved_jump_cursor.update_value(|idx| {
                if key == "N" {
                    *idx %= len;
                    target_idx = *idx;
                    *idx = (*idx + 1) % len;
                } else {
                    *idx = (*idx + len - 1) % len;
                    target_idx = *idx;
                }
            });
            jump_to_thread(ctx, unresolved[target_idx].clone());
        }
        "u" => {
            if ctx
                .route
                .with_untracked(|r| matches!(r, AppRoute::FileDiff { .. }))
            {
                ev.prevent_default();
                navigate_to_overview(ctx);
            }
        }
        "U" => {
            ev.prevent_default();
            set_diff_mode(ctx, DiffViewMode::Unified);
        }
        "s" => {
            ev.prevent_default();
            set_diff_mode(ctx, DiffViewMode::Split);
        }
        "v" => {
            if let Some(active_path) = ctx
                .route
                .with_untracked(|r| r.file_path().map(String::from))
            {
                ev.prevent_default();
                toggle_file_viewed(ctx, &diff.commit, &active_path, false);
            } else {
                let file_idx = ctx
                    .active_cursor
                    .get_untracked()
                    .map(|c| c.file_index)
                    .or_else(|| ctx.full_cursor.get_untracked().map(|c| c.file_index))
                    .or_else(|| ctx.hovered_file_index.get_untracked());
                if let Some(idx) = file_idx
                    && let Some(file) = files.get(idx)
                {
                    ev.prevent_default();
                    toggle_file_viewed(ctx, &diff.commit, &file.path, true);
                }
            }
        }
        "V" => {
            if let Some(active_path) = ctx
                .route
                .with_untracked(|r| r.file_path().map(String::from))
            {
                ev.prevent_default();
                mark_viewed_and_advance_single_file(ctx, &diff.commit, &active_path, files);
            } else {
                let file_idx = ctx
                    .active_cursor
                    .get_untracked()
                    .map(|c| c.file_index)
                    .or_else(|| ctx.full_cursor.get_untracked().map(|c| c.file_index))
                    .or_else(|| ctx.hovered_file_index.get_untracked());
                if let Some(idx) = file_idx
                    && let Some(file) = files.get(idx)
                {
                    ev.prevent_default();
                    let already_reviewed = ctx
                        .reviewed_files
                        .with_untracked(|set| set.contains(&file.path));
                    if !already_reviewed {
                        toggle_file_viewed(ctx, &diff.commit, &file.path, true);
                    }
                    let next_idx = ctx.reviewed_files.with_untracked(|updated_reviewed| {
                        keyboard::next_unviewed_file_index(idx, files, updated_reviewed)
                    });
                    if let Some(next_idx) = next_idx {
                        navigate_to_file(ctx, files[next_idx].path.clone(), true);
                    }
                }
            }
        }
        "c" => {
            if content_mode == ContentViewMode::Full {
                if let Some(fc) = ctx.full_cursor.get_untracked()
                    && let Some(file) = files.get(fc.file_index)
                    && !keyboard::is_full_line_in_conflict(
                        fc.line_number,
                        &full_file_conflict_ranges(ctx, file),
                    )
                    && let Some(slot) = ctx
                        .file_slot_map
                        .with_value(|map| map.get(&file.path).cloned())
                {
                    ev.prevent_default();
                    if matches!(ctx.route.get_untracked(), AppRoute::ChangeOverview { .. }) {
                        ctx.overview_expanded_files.update(|set| {
                            set.insert(file.path.clone());
                        });
                    }
                    if file.path != route::COMMIT_MESSAGE_PATH
                        && state::is_markdown_file(&file.path)
                    {
                        let card_el = web_sys::window()
                            .and_then(|w| w.document())
                            .and_then(|d| d.get_element_by_id(&state::file_element_id(&file.path)));
                        switch_markdown_mode_for_line(
                            card_el.as_ref(),
                            ContentViewMode::Full,
                            slot.md_mode,
                            slot.pending_view_scroll,
                            MarkdownRenderMode::Code,
                            fc.line_number,
                        );
                    }
                    widen_slot_window_for_full_line(ctx, &slot, fc.line_number);
                    let side = if file.status == FileStatus::Deleted {
                        CommentSide::Old
                    } else {
                        CommentSide::New
                    };
                    let range = LineRangeSpec {
                        start: fc.line_number,
                        end: fc.line_number,
                    };
                    let snippet = extract_snippet_for_selection(ctx, file, side, range);
                    slot.active_composer.set(Some(ActiveComposer {
                        side,
                        range,
                        code_snippet: snippet,
                    }));
                }
            } else if let Some(cur) = ctx.active_cursor.get_untracked()
                && keyboard::is_cursor_commentable(cur, files)
                && let Some(file) = files.get(cur.file_index)
                && let Some(line) = file
                    .chunks
                    .get(cur.chunk_index)
                    .and_then(|c| c.lines.get(cur.line_index))
            {
                let line_num = match cur.side {
                    CommentSide::Old => line.old_line_number.or(line.new_line_number),
                    CommentSide::New => line.new_line_number.or(line.old_line_number),
                };
                if let Some(ln) = line_num
                    && let Some(slot) = ctx
                        .file_slot_map
                        .with_value(|map| map.get(&file.path).cloned())
                {
                    ev.prevent_default();
                    if matches!(ctx.route.get_untracked(), AppRoute::ChangeOverview { .. }) {
                        ctx.overview_expanded_files.update(|set| {
                            set.insert(file.path.clone());
                        });
                    }
                    if file.path != route::COMMIT_MESSAGE_PATH
                        && state::is_markdown_file(&file.path)
                    {
                        let card_el = web_sys::window()
                            .and_then(|w| w.document())
                            .and_then(|d| d.get_element_by_id(&state::file_element_id(&file.path)));
                        switch_markdown_mode_for_line(
                            card_el.as_ref(),
                            ContentViewMode::Diff,
                            slot.md_mode,
                            slot.pending_view_scroll,
                            MarkdownRenderMode::Code,
                            ln,
                        );
                    }
                    let range = LineRangeSpec { start: ln, end: ln };
                    let snippet = extract_snippet_for_selection(ctx, file, cur.side, range);
                    slot.active_composer.set(Some(ActiveComposer {
                        side: cur.side,
                        range,
                        code_snippet: snippet,
                    }));
                }
            }
        }
        "L" => {
            ev.prevent_default();
            ctx.drawer_open.update(|v| *v = !*v);
        }
        "C" => {
            ev.prevent_default();
            let comments = scoped_comments_untracked(ctx);
            let prompt = state::format_all_comments_prompt(
                &comments,
                &ctx.target_commit_id.get_untracked(),
                &ctx.base_commit_id.get_untracked(),
            );
            if !prompt.is_empty() {
                spawn_local(async move {
                    let _ = api::copy_to_clipboard(&prompt).await;
                });
            }
        }
        "R" => {
            ev.prevent_default();
            trigger_manual_refresh(ctx);
        }
        _ => {}
    }
}

fn active_full_code_file_index(ctx: AppCtx, files: &[Arc<DiffFile>]) -> Option<usize> {
    let is_code_slot = |idx: usize| -> bool {
        let Some(file) = files.get(idx) else {
            return false;
        };
        if file.path != route::COMMIT_MESSAGE_PATH && state::is_image_file(&file.path) {
            return false;
        }
        if file.path != route::COMMIT_MESSAGE_PATH && state::is_markdown_file(&file.path) {
            return ctx
                .file_slot_map
                .try_with_value(|map| {
                    map.get(&file.path)
                        .and_then(|s| s.md_mode.try_get_untracked())
                        == Some(MarkdownRenderMode::Code)
                })
                .unwrap_or(false);
        }
        true
    };

    if let Some(active_path) = ctx
        .route
        .with_untracked(|r| r.file_path().map(String::from))
    {
        return files
            .iter()
            .position(|f| f.path == active_path)
            .filter(|&idx| is_code_slot(idx));
    }

    ctx.overview_expanded_files.with_untracked(|expanded| {
        if let Some(cur) = ctx.full_cursor.get_untracked()
            && files
                .get(cur.file_index)
                .is_some_and(|f| expanded.contains(&f.path))
            && is_code_slot(cur.file_index)
        {
            return Some(cur.file_index);
        }
        if let Some(hov) = ctx.hovered_file_index.get_untracked()
            && files.get(hov).is_some_and(|f| expanded.contains(&f.path))
            && is_code_slot(hov)
        {
            return Some(hov);
        }
        files
            .iter()
            .enumerate()
            .find(|(idx, f)| expanded.contains(&f.path) && is_code_slot(*idx))
            .map(|(idx, _)| idx)
    })
}

fn full_file_total_lines(ctx: AppCtx, file: &DiffFile) -> Option<u32> {
    if file.path == route::COMMIT_MESSAGE_PATH {
        let desc = active_commit_description_untracked(ctx);
        return Some(
            u32::try_from(build_commit_message_lines(file, desc.as_deref()).len())
                .unwrap_or(u32::MAX),
        );
    }
    let is_deleted = file.status == FileStatus::Deleted;
    ctx.expanded_lines.with_untracked(|map| {
        let exp = map.get(&file.path)?;
        if is_deleted {
            exp.old_lines.is_complete().then(|| {
                exp.old_total_lines
                    .unwrap_or_else(|| exp.old_lines.cached_line_count())
            })
        } else {
            exp.new_lines.is_complete().then(|| {
                exp.new_total_lines
                    .unwrap_or_else(|| exp.new_lines.cached_line_count())
            })
        }
    })
}

fn full_file_conflict_ranges(ctx: AppCtx, file: &DiffFile) -> Vec<(u32, u32)> {
    if file.path == route::COMMIT_MESSAGE_PATH {
        return Vec::new();
    }
    let rebase_ignored = ctx
        .diff_data
        .with_untracked(|d| d.as_ref().is_some_and(|d| d.rebase_ignored));
    if !should_parse_full_view_conflicts(file.status, file.conflict_state, rebase_ignored) {
        return Vec::new();
    }
    let is_deleted = file.status == FileStatus::Deleted;
    ctx.expanded_lines.with_untracked(|map| {
        let Some(exp) = map.get(&file.path) else {
            return Vec::new();
        };
        let (cached, total) = if is_deleted {
            (
                &exp.old_lines,
                exp.old_total_lines
                    .unwrap_or_else(|| exp.old_lines.cached_line_count()),
            )
        } else {
            (
                &exp.new_lines,
                exp.new_total_lines
                    .unwrap_or_else(|| exp.new_lines.cached_line_count()),
            )
        };
        find_cached_full_conflict_ranges(cached, total)
    })
}

fn apply_full_mode_cursor_step(
    ctx: AppCtx,
    file_index: usize,
    dir: NavigationDirection,
    target: NavigationTarget,
    files: &[Arc<DiffFile>],
) {
    let Some(file) = files.get(file_index) else {
        return;
    };
    let Some(slot) = ctx
        .file_slot_map
        .try_with_value(|map| map.get(&file.path).cloned())
        .flatten()
    else {
        return;
    };
    let Some(total_lines) = full_file_total_lines(ctx, file).filter(|&n| n > 0) else {
        return;
    };
    let current_line = ctx
        .full_cursor
        .get_untracked()
        .filter(|fc| fc.file_index == file_index)
        .map(|fc| fc.line_number);
    let conflict_ranges = full_file_conflict_ranges(ctx, file);

    let next_line = match target {
        NavigationTarget::Chunk => {
            if !file.chunks_loaded {
                ctx.pending_full_hunk_step
                    .set_value(Some(PendingFullHunkStep {
                        generation: ctx.diff_generation.get_value(),
                        card_file_path: file.path.clone(),
                        file_index,
                        dir,
                    }));
                enqueue_file_diff_fetch_priority(ctx, file.path.clone());
                return;
            }
            keyboard::step_full_mode_hunk_line(file, current_line, dir, &conflict_ranges)
                .map(|ln| ln.min(total_lines))
        }
        NavigationTarget::Line => {
            keyboard::step_full_mode_line(total_lines, current_line, dir, &conflict_ranges)
        }
        NavigationTarget::File => Some(1),
    };
    let Some(line_number) = next_line else {
        return;
    };

    cancel_overview_scroll_restore(ctx);
    ctx.full_cursor.set(Some(FullLineCursor {
        file_index,
        line_number,
    }));

    let widened = widen_slot_window_for_full_line(ctx, &slot, line_number);
    let row_id = state::full_line_element_id(&file.path, line_number);
    if widened || !keyboard::scroll_to_element_id(&row_id, ScrollLogicalPosition::Center) {
        let generation = ctx.diff_generation.get_value();
        let expected = FullLineCursor {
            file_index,
            line_number,
        };
        spawn_local(async move {
            let _ = JsFuture::from(js_sys::Promise::resolve(&JsValue::UNDEFINED)).await;
            if ctx.diff_generation.try_get_value() == Some(generation)
                && ctx.full_cursor.try_get_untracked().flatten() == Some(expected)
            {
                let _ = keyboard::scroll_to_element_id(&row_id, ScrollLogicalPosition::Center);
            }
        });
    }
}

fn step_full_mode_cursor(
    ctx: AppCtx,
    dir: NavigationDirection,
    target: NavigationTarget,
    files: &[Arc<DiffFile>],
) {
    ctx.pending_full_hunk_step.set_value(None);
    let Some(file_index) = active_full_code_file_index(ctx, files) else {
        return;
    };
    apply_full_mode_cursor_step(ctx, file_index, dir, target, files);
}

fn step_keyboard_cursor(
    ctx: AppCtx,
    dir: NavigationDirection,
    target: NavigationTarget,
    files: &[Arc<DiffFile>],
    mode: DiffViewMode,
) {
    let active_single_file = ctx
        .route
        .with_untracked(|r| r.file_path().map(String::from));
    let next = if let Some(ref active_path) = active_single_file {
        let collapsed: HashSet<String> = files
            .iter()
            .filter(|f| f.path != *active_path)
            .map(|f| f.path.clone())
            .collect();
        let empty_reviewed = HashSet::new();
        keyboard::find_next_position(
            ctx.active_cursor.get_untracked(),
            dir,
            target,
            files,
            mode,
            &empty_reviewed,
            &collapsed,
        )
    } else {
        let collapsed: HashSet<String> = ctx.overview_expanded_files.with_untracked(|expanded| {
            files
                .iter()
                .filter(|f| !expanded.contains(&f.path))
                .map(|f| f.path.clone())
                .collect()
        });
        // Any file explicitly expanded inline in Overview should remain keyboard-navigable
        // even if it is already marked Viewed.
        let empty_reviewed = HashSet::new();
        keyboard::find_next_position(
            ctx.active_cursor.get_untracked(),
            dir,
            target,
            files,
            mode,
            &empty_reviewed,
            &collapsed,
        )
    };
    if let Some(next) = next {
        ctx.active_cursor.set(Some(next));
        let block = if target == NavigationTarget::File {
            ScrollLogicalPosition::Start
        } else {
            ScrollLogicalPosition::Center
        };
        scroll_cursor(ctx, next, files, block);
    }
}

fn scroll_cursor(
    ctx: AppCtx,
    pos: CursorPosition,
    files: &[Arc<DiffFile>],
    block: ScrollLogicalPosition,
) {
    cancel_overview_scroll_restore(ctx);
    if let Some(file) = files.get(pos.file_index) {
        mark_file_near_viewport(ctx, &file.path);
        if !file.chunks_loaded {
            ctx.pending_cursor_scroll_block.set_value(Some(block));
            enqueue_file_diff_fetch_priority(ctx, file.path.clone());
            let _ = keyboard::scroll_to_element_id(&state::file_element_id(&file.path), block);
            return;
        }
    }
    ctx.pending_cursor_scroll_block.set_value(None);
    let mode = ctx.diff_mode.get_untracked();
    if let Some(id) = keyboard::cursor_scroll_id(pos, files, mode) {
        if keyboard::scroll_to_element_id(&id, block) {
            return;
        }
        // If the target row lies past a large file's progressive render window, expand the window.
        if let Some(file) = files.get(pos.file_index)
            && file.chunks_loaded
            && let Some(slot) = ctx
                .file_slot_map
                .try_with_value(|map| map.get(&file.path).cloned())
                .flatten()
            && slot
                .visible_line_limit
                .try_get_untracked()
                .unwrap_or(usize::MAX)
                < usize::MAX
        {
            let _ = slot.visible_line_limit.try_set(usize::MAX);
            let _ = ctx.hydrated_files_rev.try_update(|rev| *rev += 1);
            spawn_local(async move {
                let _ = JsFuture::from(js_sys::Promise::resolve(&JsValue::UNDEFINED)).await;
                let _ = keyboard::scroll_to_element_id(&id, block);
            });
            return;
        }
    }
    if let Some(file) = files.get(pos.file_index) {
        let _ = keyboard::scroll_to_element_id(&state::file_element_id(&file.path), block);
    }
}

fn toggle_file_viewed(ctx: AppCtx, commit: &str, path: &str, collapse_in_overview: bool) {
    let will_become_viewed = !ctx.reviewed_files.with_untracked(|set| set.contains(path));
    let collapse_anchor = (collapse_in_overview && will_become_viewed)
        .then(|| capture_single_file_collapse_anchor(ctx, path))
        .flatten();
    let mut now_viewed = false;
    ctx.reviewed_files.update(|set| {
        if !set.remove(path) {
            set.insert(String::from(path));
            now_viewed = true;
        }
        state::save_viewed_files(&ctx.repo_root_string(), commit, set);
    });
    if collapse_in_overview && now_viewed {
        cancel_overview_scroll_restore(ctx);
        ctx.overview_expanded_files.update(|set| {
            set.remove(path);
        });
        if let Some(anchor) = collapse_anchor {
            schedule_overview_scroll_restore(ctx, anchor);
        }
    }
}

fn mark_viewed_and_advance_single_file(
    ctx: AppCtx,
    commit: &str,
    path: &str,
    files: &[Arc<DiffFile>],
) {
    let already_reviewed = ctx.reviewed_files.with_untracked(|set| set.contains(path));
    if !already_reviewed {
        toggle_file_viewed(ctx, commit, path, false);
    }
    let cur_idx = files.iter().position(|f| f.path == path).unwrap_or(0);
    let next_idx = ctx
        .reviewed_files
        .with_untracked(|updated| keyboard::next_unviewed_file_index(cur_idx, files, updated));
    if let Some(next_idx) = next_idx {
        navigate_to_file(ctx, files[next_idx].path.clone(), true);
    } else {
        navigate_to_overview(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tellit_types::{HeartbeatEvent, JjStatusResponse};

    #[test]
    fn connection_state_transitions_and_labels() {
        let initial = ConnectionState::Connecting;
        assert_eq!(initial.label(), "Connecting");
        assert_eq!(initial.badge_class(), "badge badge--connecting");

        let live = initial.on_heartbeat(HeartbeatEvent::Connected);
        assert_eq!(live, ConnectionState::Live);
        assert_eq!(live.label(), "Live");
        assert_eq!(live.badge_class(), "badge badge--live");

        let still_live = live.on_heartbeat(HeartbeatEvent::Ping);
        assert_eq!(still_live, ConnectionState::Live);

        assert_eq!(ConnectionState::Offline.label(), "Offline");
        assert_eq!(
            ConnectionState::Offline.badge_class(),
            "badge badge--offline"
        );
    }

    #[test]
    fn repo_status_badge_labels_cover_all_states() {
        assert_eq!(
            RepoStatusState::Loading.badge_label(),
            "Checking workspace..."
        );
        assert_eq!(
            RepoStatusState::Loaded(JjStatusResponse::jj("/tmp/ws")).badge_label(),
            "jj workspace"
        );
        assert_eq!(
            RepoStatusState::Loaded(JjStatusResponse::not_jj()).badge_label(),
            "non-jj directory"
        );
        assert_eq!(
            RepoStatusState::Error(String::from("network timeout")).badge_label(),
            "Status unavailable"
        );
    }

    /// Verifies new comments always originate on the target commit and attach `anchor_commit_id`
    /// only for left-side comments against a distinct non-empty base commit.
    #[test]
    fn build_comment_commit_target_stores_on_target_and_anchors_old_side_to_base() {
        let base = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let target = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        assert_eq!(
            build_comment_commit_target(CommentSide::Old, base, target),
            CommentCommitTarget {
                commit_id: String::from(target),
                anchor_commit_id: Some(String::from(base)),
            }
        );
        assert_eq!(
            build_comment_commit_target(CommentSide::New, base, target),
            CommentCommitTarget {
                commit_id: String::from(target),
                anchor_commit_id: None,
            }
        );
        // Empty base or self-diff omits `anchor_commit_id`.
        assert_eq!(
            build_comment_commit_target(CommentSide::Old, "", target),
            CommentCommitTarget {
                commit_id: String::from(target),
                anchor_commit_id: None,
            }
        );
        assert_eq!(
            build_comment_commit_target(CommentSide::Old, target, target),
            CommentCommitTarget {
                commit_id: String::from(target),
                anchor_commit_id: None,
            }
        );
    }

    /// Verifies strict per-change scoping retains only the selected change's threads (including
    /// anchored Old-side threads on renamed files) and excludes parent-change threads.
    #[test]
    fn scope_threads_for_diff_enforces_strict_per_change_isolation() {
        let base = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let target = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        let mk_file = |path: &str, old_path: Option<&str>, status: tellit_types::FileStatus| {
            Arc::new(DiffFile {
                path: String::from(path),
                old_path: old_path.map(String::from),
                status,
                additions: 1,
                deletions: 1,
                is_generated: false,
                chunks: Vec::new(),
                chunks_loaded: true,
                conflict_state: None,
            })
        };
        let files = alloc::vec![
            mk_file("docs/guide.md", None, tellit_types::FileStatus::Modified),
            mk_file(
                "docs/new_name.md",
                Some("docs/old_name.md"),
                tellit_types::FileStatus::Renamed,
            ),
        ];

        let mk_thread = |id: &str,
                         change_id: &str,
                         commit_id: &str,
                         originated_commit_id: Option<&str>,
                         file_path: &str,
                         side: CommentSide| {
            JjCommentThread {
                id: String::from(id),
                change_id: String::from(change_id),
                commit_id: String::from(commit_id),
                originated_commit_id: originated_commit_id.map(String::from),
                file_path: String::from(file_path),
                side,
                line_range: Some(LineRangeSpec { start: 3, end: 3 }),
                resolved: false,
                comments: alloc::vec![String::from("note")],
            }
        };

        let threads = alloc::vec![
            // Selected change thread on a modified file -> kept.
            mk_thread(
                "t-head-doc",
                "chg-head",
                target,
                None,
                "docs/guide.md",
                CommentSide::New
            ),
            // Selected change thread on a file later reverted out of diff.files -> still kept.
            mk_thread(
                "t-head-reverted",
                "chg-head",
                target,
                None,
                "src/reverted.rs",
                CommentSide::New
            ),
            // Selected change left-side deletion thread on renamed file's old_path -> kept.
            mk_thread(
                "t-head-renamed-old",
                "chg-head",
                base,
                Some(target),
                "docs/old_name.md",
                CommentSide::Old
            ),
            // Parent-change thread on the same file -> strictly excluded.
            mk_thread(
                "t-parent-doc",
                "chg-parent",
                base,
                None,
                "docs/guide.md",
                CommentSide::Old
            ),
        ];

        let scoped = scope_threads_for_diff(&threads, "chg-head");
        let ids: Vec<&str> = scoped.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            alloc::vec!["t-head-doc", "t-head-reverted", "t-head-renamed-old"]
        );

        // Renamed file Old-side thread maps onto the file's new card path.
        assert_eq!(
            resolve_thread_card_path(&scoped[2], &files),
            "docs/new_name.md"
        );
    }

    /// Verifies `scope_threads_for_diff` trims whitespace, treats whitespace-only selection as
    /// unscoped, matches change IDs case-insensitively, and supports legacy short prefixes.
    #[test]
    fn scope_threads_for_diff_normalizes_whitespace_case_and_legacy_prefixes() {
        let mk_thread = |id: &str, change_id: &str| JjCommentThread {
            id: String::from(id),
            change_id: String::from(change_id),
            commit_id: String::from("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            originated_commit_id: None,
            file_path: String::from("src/lib.rs"),
            side: CommentSide::New,
            line_range: Some(LineRangeSpec { start: 1, end: 1 }),
            resolved: false,
            comments: alloc::vec![String::from("note")],
        };

        let threads = alloc::vec![
            mk_thread("t-full", "klyvutpsqrvz"),
            mk_thread("t-short", "klyvutps"),
            mk_thread("t-other", "mmmmmmmmmmmm"),
        ];

        // Blank or whitespace-only selection returns all threads unfiltered.
        assert_eq!(scope_threads_for_diff(&threads, "   ").len(), 3);

        // Trimmed, uppercase, and short-prefix queries all match both full and legacy-short IDs.
        for query in ["  klyvutpsqrvz  ", "KLYVUTPSQRVZ", "  KLYVUTPS "] {
            let scoped = scope_threads_for_diff(&threads, query);
            let ids: Vec<&str> = scoped.iter().map(|t| t.id.as_str()).collect();
            assert_eq!(ids, alloc::vec!["t-full", "t-short"], "query={query:?}");
        }
    }

    /// Verifies repo-name extraction handles POSIX/Windows paths, trailing separators, root-only
    /// paths, and fallback to `"tellit"` while loading or when no repo root is available.
    #[test]
    fn extracts_repo_name_and_brand_label_from_repo_root() {
        assert_eq!(
            repo_name_from_root(Some("/home/adam/repos/tellit")),
            Some("tellit")
        );
        assert_eq!(
            repo_name_from_root(Some("/home/adam/repos/my-project///")),
            Some("my-project")
        );
        assert_eq!(
            repo_name_from_root(Some(r"C:\Users\adam\repos\tellit\")),
            Some("tellit")
        );
        assert_eq!(
            repo_name_from_root(Some("C:/Users/adam/cool_repo/")),
            Some("cool_repo")
        );
        assert_eq!(repo_name_from_root(Some("standalone")), Some("standalone"));
        assert_eq!(repo_name_from_root(Some("/")), None);
        assert_eq!(repo_name_from_root(Some("///")), None);
        assert_eq!(repo_name_from_root(Some(r"\")), None);
        assert_eq!(repo_name_from_root(Some(r"C:\")), None);
        assert_eq!(repo_name_from_root(Some("")), None);
        assert_eq!(repo_name_from_root(Some("   ")), None);
        assert_eq!(repo_name_from_root(None), None);

        assert_eq!(
            brand_label_from_repo_status(&RepoStatusState::Loading),
            "tellit"
        );
        assert_eq!(
            brand_label_from_repo_status(&RepoStatusState::Error(String::from("offline"))),
            "tellit"
        );
        let loaded_repo =
            RepoStatusState::Loaded(JjStatusResponse::jj("/home/adam/repos/acme-service/"));
        assert_eq!(brand_label_from_repo_status(&loaded_repo), "acme-service");
        assert_eq!(
            brand_title_from_repo_status(&loaded_repo).as_deref(),
            Some("/home/adam/repos/acme-service/")
        );

        let not_jj = RepoStatusState::Loaded(JjStatusResponse::not_jj());
        assert_eq!(brand_label_from_repo_status(&not_jj), "tellit");
        assert_eq!(brand_title_from_repo_status(&not_jj), None);
    }

    /// Verifies pending watch updates accumulate repo/comment changes, suppress self-triggered
    /// events during in-flight actions and cooldown windows, and drive Refresh button visibility.
    #[test]
    fn watch_pending_state_and_self_action_suppression_work() {
        use tellit_types::WatchSource;

        let reload_evt = WatchEvent::Reload {
            source: WatchSource::JjOp,
        };
        let tree_evt = WatchEvent::Reload {
            source: WatchSource::WorkingTree,
        };

        // Connected with no pending changes -> Refresh button stays hidden.
        let mut pending = PendingWatchUpdate::default();
        assert_eq!(
            compute_refresh_button_state(true, pending, false),
            RefreshButtonState::Hidden
        );
        // Disconnected with no pending changes -> subtle fallback Refresh button stays visible.
        assert_eq!(
            compute_refresh_button_state(false, pending, false),
            RefreshButtonState::DisconnectedFallback
        );
        // Actively refreshing -> Refreshing state takes precedence.
        assert_eq!(
            compute_refresh_button_state(true, pending, true),
            RefreshButtonState::Refreshing
        );

        // Recording Reload and CommentsChanged marks pending updates and updates tooltips.
        pending.record(WatchEvent::Connected);
        assert!(!pending.has_updates());
        pending.record(reload_evt);
        assert!(pending.repo_changed && !pending.comments_changed);
        assert_eq!(
            compute_refresh_button_state(true, pending, false),
            RefreshButtonState::Pending
        );
        assert!(refresh_button_title(pending, true).contains("repository changes"));

        pending.record(WatchEvent::CommentsChanged);
        assert!(pending.repo_changed && pending.comments_changed);
        assert!(refresh_button_title(pending, true).contains("repository and comment"));

        let comments_only = PendingWatchUpdate {
            repo_changed: false,
            comments_changed: true,
        };
        assert!(refresh_button_title(comments_only, true).contains("New comments"));

        // Self-action suppression: local comment mutation suppresses CommentsChanged (both in-flight
        // and during cooldown) without suppressing real repo changes.
        let mut sup = WatchSuppressionState::default();
        assert!(!sup.should_suppress(reload_evt, 1_000.0));
        assert!(!sup.should_suppress(WatchEvent::CommentsChanged, 1_000.0));

        sup.begin_comment_mutation();
        assert!(sup.should_suppress(WatchEvent::CommentsChanged, 1_000.0));
        assert!(!sup.should_suppress(reload_evt, 1_000.0));
        sup.end_comment_mutation(1_100.0);
        assert!(sup.should_suppress(WatchEvent::CommentsChanged, 1_350.0));
        assert!(!sup.should_suppress(tree_evt, 1_350.0));
        assert!(!sup.should_suppress(
            WatchEvent::CommentsChanged,
            1_100.0 + WATCH_SELF_ACTION_SUPPRESS_MS
        ));

        // Manual repo reload suppresses both Reload and CommentsChanged while in flight and during
        // the post-completion cooldown, then allows subsequent external changes through.
        sup.begin_repo_reload();
        assert!(sup.should_suppress(reload_evt, 5_000.0));
        assert!(sup.should_suppress(WatchEvent::CommentsChanged, 5_000.0));
        sup.end_repo_reload(5_200.0);
        assert!(sup.should_suppress(reload_evt, 5_500.0));
        assert!(sup.should_suppress(WatchEvent::CommentsChanged, 5_500.0));
        assert!(!sup.should_suppress(reload_evt, 5_200.0 + WATCH_SELF_ACTION_SUPPRESS_MS));
        assert!(!sup.should_suppress(
            WatchEvent::CommentsChanged,
            5_200.0 + WATCH_SELF_ACTION_SUPPRESS_MS
        ));

        // Local metadata refresh runs only when neither a background repo update is pending
        // nor an explicit manual full reload is already in flight.
        assert!(should_refresh_local_metadata(
            PendingWatchUpdate::default(),
            false
        ));
        assert!(should_refresh_local_metadata(comments_only, false));
        assert!(!should_refresh_local_metadata(
            PendingWatchUpdate::default(),
            true
        ));
        assert!(!should_refresh_local_metadata(comments_only, true));
        assert!(!should_refresh_local_metadata(
            PendingWatchUpdate {
                repo_changed: true,
                comments_changed: false,
            },
            false
        ));
        assert!(!should_refresh_local_metadata(pending, false));
        assert!(!should_refresh_local_metadata(pending, true));

        // Clearing pending state on manual refresh hides the button again once reloading finishes.
        pending = PendingWatchUpdate::default();
        assert_eq!(
            compute_refresh_button_state(true, pending, false),
            RefreshButtonState::Hidden
        );
    }

    /// Verifies `resolve_jump_view_mode` switches `Full -> Diff` for non-deleted `Old` and evolog
    /// threads while keeping `Full` for `New` (and deleted-file `Old`) threads across code and Markdown.
    #[test]
    fn resolve_jump_view_mode_routes_full_and_diff_threads_cleanly() {
        const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const TARGET: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        const OLDER: &str = "cccccccccccccccccccccccccccccccccccccccc";

        let mk = |id: &str, commit: &str, side: CommentSide, lr: Option<LineRangeSpec>| {
            JjCommentThread {
                id: String::from(id),
                change_id: String::from("chg-1"),
                commit_id: String::from(commit),
                originated_commit_id: None,
                file_path: String::from("src/lib.rs"),
                side,
                line_range: lr,
                resolved: false,
                comments: alloc::vec![String::from("note")],
            }
        };

        let new_line = mk(
            "t-new",
            TARGET,
            CommentSide::New,
            Some(LineRangeSpec { start: 40, end: 42 }),
        );
        let old_line = mk(
            "t-old",
            BASE,
            CommentSide::Old,
            Some(LineRangeSpec { start: 10, end: 12 }),
        );
        let evolog_line = mk(
            "t-evo",
            OLDER,
            CommentSide::New,
            Some(LineRangeSpec { start: 40, end: 40 }),
        );
        let head_whole = mk("t-head-file", TARGET, CommentSide::New, None);
        let base_whole = mk("t-base-file", BASE, CommentSide::Old, None);

        // Non-Markdown code file in Full: New line and target whole-file stay in Full.
        assert_eq!(
            resolve_jump_view_mode(
                &new_line,
                ContentViewMode::Full,
                None,
                FileStatus::Modified,
                BASE,
                TARGET,
                false,
            ),
            JumpViewMode {
                content_mode: ContentViewMode::Full,
                md_mode: None,
            }
        );
        assert_eq!(
            resolve_jump_view_mode(
                &head_whole,
                ContentViewMode::Full,
                None,
                FileStatus::Modified,
                BASE,
                TARGET,
                false,
            ),
            JumpViewMode {
                content_mode: ContentViewMode::Full,
                md_mode: None,
            }
        );

        // Non-Markdown code file in Full: Old-side (non-deleted) and evolog switch to Diff.
        assert_eq!(
            resolve_jump_view_mode(
                &old_line,
                ContentViewMode::Full,
                None,
                FileStatus::Modified,
                BASE,
                TARGET,
                false,
            ),
            JumpViewMode {
                content_mode: ContentViewMode::Diff,
                md_mode: None,
            }
        );
        assert_eq!(
            resolve_jump_view_mode(
                &evolog_line,
                ContentViewMode::Full,
                None,
                FileStatus::Modified,
                BASE,
                TARGET,
                false,
            ),
            JumpViewMode {
                content_mode: ContentViewMode::Diff,
                md_mode: None,
            }
        );

        // Deleted non-Markdown file in Full: base Old line and base/target whole-file stay in Full.
        assert_eq!(
            resolve_jump_view_mode(
                &old_line,
                ContentViewMode::Full,
                None,
                FileStatus::Deleted,
                BASE,
                TARGET,
                false,
            ),
            JumpViewMode {
                content_mode: ContentViewMode::Full,
                md_mode: None,
            }
        );
        assert_eq!(
            resolve_jump_view_mode(
                &base_whole,
                ContentViewMode::Full,
                None,
                FileStatus::Deleted,
                BASE,
                TARGET,
                false,
            ),
            JumpViewMode {
                content_mode: ContentViewMode::Full,
                md_mode: None,
            }
        );

        // Markdown file in Full+Preview: Old-side in-hunk switches to Diff+Preview; out-of-hunk
        // switches to Diff+Code; New-side stays in Full+Preview.
        assert_eq!(
            resolve_jump_view_mode(
                &old_line,
                ContentViewMode::Full,
                Some(MarkdownRenderMode::Preview),
                FileStatus::Modified,
                BASE,
                TARGET,
                true,
            ),
            JumpViewMode {
                content_mode: ContentViewMode::Diff,
                md_mode: Some(MarkdownRenderMode::Preview),
            }
        );
        assert_eq!(
            resolve_jump_view_mode(
                &old_line,
                ContentViewMode::Full,
                Some(MarkdownRenderMode::Preview),
                FileStatus::Modified,
                BASE,
                TARGET,
                false,
            ),
            JumpViewMode {
                content_mode: ContentViewMode::Diff,
                md_mode: Some(MarkdownRenderMode::Code),
            }
        );
        assert_eq!(
            resolve_jump_view_mode(
                &new_line,
                ContentViewMode::Full,
                Some(MarkdownRenderMode::Preview),
                FileStatus::Modified,
                BASE,
                TARGET,
                false,
            ),
            JumpViewMode {
                content_mode: ContentViewMode::Full,
                md_mode: Some(MarkdownRenderMode::Preview),
            }
        );
    }

    /// Verifies `compute_conflict_banner` distinguishes untouched conflicted rebases (empty vs
    /// clean-only edits), isolated conflicted hunks, fallback diffs, and resolution shortcuts
    /// without duplicating banners.
    #[test]
    fn compute_conflict_banner_handles_rebase_conflict_and_resolution_shortcuts() {
        let pair = ConflictResolutionPair {
            conflicted_commit_id: String::from("22222222bbbb"),
            conflicted_commit_number: 2,
            resolved_commit_id: String::from("33333333cccc"),
            resolved_commit_number: 3,
        };

        // 1. Parent -> resolved commit offers conflict resolution shortcut.
        let parent_resolved = compute_conflict_banner(&ConflictBannerInput {
            is_rebase_diff: false,
            rebase_ignored: false,
            rebase_conflict: false,
            is_empty_diff: false,
            has_conflicted_files: false,
            base_commit_id: "parent",
            active_commit_number: Some(3),
            active_commit_is_conflict: Some(false),
            resolution_pair: Some(&pair),
        })
        .unwrap();
        assert_eq!(parent_resolved.tone, ConflictBannerTone::Info);
        assert_eq!(
            parent_resolved.message,
            "Conflicts from #2 were resolved by #3."
        );
        assert_eq!(
            parent_resolved.action,
            Some(ConflictBannerAction {
                label: String::from("Review conflict resolution (#2 → #3)"),
                target_base: String::from("22222222bbbb"),
            })
        );

        // 2. Already comparing `#2 -> #3` hides the shortcut banner.
        assert_eq!(
            compute_conflict_banner(&ConflictBannerInput {
                is_rebase_diff: false,
                rebase_ignored: false,
                rebase_conflict: false,
                is_empty_diff: false,
                has_conflicted_files: true,
                base_commit_id: "22222222",
                active_commit_number: Some(3),
                active_commit_is_conflict: Some(false),
                resolution_pair: Some(&pair),
            }),
            None
        );

        // 3. Rebase interdiff `V1 -> V3` with conflicted files renders one warning banner with
        //    the inline `#2 -> #3` shortcut.
        let isolated = compute_conflict_banner(&ConflictBannerInput {
            is_rebase_diff: true,
            rebase_ignored: true,
            rebase_conflict: true,
            is_empty_diff: false,
            has_conflicted_files: true,
            base_commit_id: "11111111aaaa",
            active_commit_number: Some(3),
            active_commit_is_conflict: Some(false),
            resolution_pair: Some(&pair),
        })
        .unwrap();
        assert_eq!(isolated.tone, ConflictBannerTone::Warning);
        assert!(isolated.message.contains("Rebase conflicts isolated"));
        assert_eq!(
            isolated.action.as_ref().map(|a| a.target_base.as_str()),
            Some("22222222bbbb")
        );

        // 4. Untouched conflicted rebase with empty diff offers `Parent -> #2` shortcut.
        let untouched_empty = compute_conflict_banner(&ConflictBannerInput {
            is_rebase_diff: true,
            rebase_ignored: true,
            rebase_conflict: true,
            is_empty_diff: true,
            has_conflicted_files: false,
            base_commit_id: "11111111aaaa",
            active_commit_number: Some(2),
            active_commit_is_conflict: Some(true),
            resolution_pair: None,
        })
        .unwrap();
        assert_eq!(
            untouched_empty.message,
            "This revision is a conflicted rebase with no manual edits yet."
        );
        assert_eq!(
            untouched_empty.action,
            Some(ConflictBannerAction {
                label: String::from("View unresolved conflicts (Parent → #2)"),
                target_base: String::from("parent"),
            })
        );

        // 5. Conflicted rebase that edited only commit message or a clean file (`!is_empty_diff`
        //    but `!has_conflicted_files`) does not falsely claim conflicted hunks are shown.
        let untouched_clean_edit = compute_conflict_banner(&ConflictBannerInput {
            is_rebase_diff: true,
            rebase_ignored: true,
            rebase_conflict: true,
            is_empty_diff: false,
            has_conflicted_files: false,
            base_commit_id: "11111111aaaa",
            active_commit_number: None,
            active_commit_is_conflict: None,
            resolution_pair: None,
        })
        .unwrap();
        assert_eq!(
            untouched_clean_edit.message,
            "This revision still has unresolved rebase conflicts untouched in this diff."
        );
        assert_eq!(
            untouched_clean_edit.action,
            Some(ConflictBannerAction {
                label: String::from("View unresolved conflicts (Parent)"),
                target_base: String::from("parent"),
            })
        );

        // 6. Multi-file partial resolution (`has_conflicted_files` while target still has
        //    unresolved conflicts) offers the `Parent -> #N` action to view untouched conflicts.
        let partial_resolution = compute_conflict_banner(&ConflictBannerInput {
            is_rebase_diff: true,
            rebase_ignored: true,
            rebase_conflict: true,
            is_empty_diff: false,
            has_conflicted_files: true,
            base_commit_id: "11111111aaaa",
            active_commit_number: Some(2),
            active_commit_is_conflict: Some(true),
            resolution_pair: None,
        })
        .unwrap();
        assert_eq!(partial_resolution.tone, ConflictBannerTone::Warning);
        assert!(
            partial_resolution
                .message
                .contains("still has unresolved conflicts")
        );
        assert_eq!(
            partial_resolution.action,
            Some(ConflictBannerAction {
                label: String::from("View unresolved conflicts (Parent → #2)"),
                target_base: String::from("parent"),
            })
        );

        // 7. When `base_commit_id` is already parent (even with whitespace), never emit a
        //    redundant `target_base: "parent"` button.
        let already_parent_untouched = compute_conflict_banner(&ConflictBannerInput {
            is_rebase_diff: true,
            rebase_ignored: true,
            rebase_conflict: true,
            is_empty_diff: true,
            has_conflicted_files: false,
            base_commit_id: "  parent  ",
            active_commit_number: Some(2),
            active_commit_is_conflict: Some(true),
            resolution_pair: None,
        })
        .unwrap();
        assert_eq!(already_parent_untouched.action, None);

        let already_parent_partial = compute_conflict_banner(&ConflictBannerInput {
            is_rebase_diff: true,
            rebase_ignored: true,
            rebase_conflict: true,
            is_empty_diff: false,
            has_conflicted_files: true,
            base_commit_id: "  parent  ",
            active_commit_number: Some(2),
            active_commit_is_conflict: Some(true),
            resolution_pair: None,
        })
        .unwrap();
        assert_eq!(already_parent_partial.action, None);

        // 8. Fallback when rebase isolation failed.
        let fallback = compute_conflict_banner(&ConflictBannerInput {
            is_rebase_diff: true,
            rebase_ignored: false,
            rebase_conflict: true,
            is_empty_diff: false,
            has_conflicted_files: false,
            base_commit_id: "11111111aaaa",
            active_commit_number: Some(2),
            active_commit_is_conflict: Some(true),
            resolution_pair: None,
        })
        .unwrap();
        assert_eq!(
            fallback.message,
            "Rebase isolation failed: displaying full diff including upstream changes."
        );
        assert_eq!(fallback.action, None);
    }

    /// Pins missing targets without overwriting an explicit URL target.
    #[test]
    fn pin_query_target_fills_only_absent_target() {
        let bare = RouteQuery {
            target: None,
            base: Some(String::from("1111aaaa")),
            ignore_rebase: Some(false),
        };
        assert_eq!(
            pin_query_target(bare.clone(), Some("2222bbbb")),
            RouteQuery {
                target: Some(String::from("2222bbbb")),
                base: Some(String::from("1111aaaa")),
                ignore_rebase: Some(false),
            }
        );
        assert_eq!(pin_query_target(bare.clone(), Some("   ")), bare);
        assert_eq!(
            pin_query_target(bare, None),
            RouteQuery {
                target: None,
                base: Some(String::from("1111aaaa")),
                ignore_rebase: Some(false),
            }
        );

        let explicit = RouteQuery {
            target: Some(String::from("3333cccc")),
            base: None,
            ignore_rebase: None,
        };
        assert_eq!(
            pin_query_target(explicit.clone(), Some("2222bbbb")),
            explicit
        );
    }

    /// Binds summary header fields to the pinned commit and falls back to the change head.
    #[test]
    fn resolve_summary_display_prefers_pinned_commit_over_change_head() {
        let change = JjChange {
            change_id: String::from("chg_full"),
            short_change_id: String::from("chgshort"),
            shortest_change_id: String::from("ch"),
            commit_id: String::from("head_commit_full"),
            short_commit_id: String::from("head1111"),
            is_working_copy: true,
            is_empty: false,
            has_description: true,
            is_immutable: false,
            is_conflict: false,
            bookmarks: Vec::new(),
            parent_commit_ids: Vec::new(),
            author: String::from("Adam"),
            timestamp: String::from("2027-01-02 01:00:00"),
            description: String::from("newer head description"),
            comment_count: 5,
            unresolved_comment_count: 2,
            approved: false,
            clean_rebase_approved: false,
        };
        let pinned = JjCommit {
            commit_id: String::from("pinned_commit_full"),
            short_commit_id: String::from("pin00000"),
            parent_commit_ids: Vec::new(),
            timestamp: String::from("2027-01-01 12:00:00"),
            description: String::from("pinned description"),
            is_working_copy: false,
            is_conflict: false,
            comment_count: 1,
            unresolved_comment_count: 0,
            approved: false,
            clean_rebase_approved: true,
            clean_rebase_source_commit_id: Some(String::from("src_commit_full")),
            clean_rebase_source_commit_number: Some(3),
        };

        assert_eq!(resolve_summary_display(None, Some(&pinned)), None);

        let from_commit = resolve_summary_display(Some(&change), Some(&pinned)).unwrap();
        assert_eq!(from_commit.short_change_id, "chgshort");
        assert_eq!(from_commit.author, "Adam");
        assert_eq!(from_commit.short_commit_id, "pin00000");
        assert_eq!(from_commit.description, "pinned description");
        assert_eq!(from_commit.timestamp, "2027-01-01 12:00:00");
        assert_eq!(
            from_commit.review_status,
            tellit_types::ReviewStatus::CleanRebaseApproved
        );
        assert_eq!(from_commit.comment_count, 1);
        assert_eq!(from_commit.unresolved_comment_count, 0);
        assert_eq!(from_commit.clean_rebase_source_number, Some(3));

        let fallback = resolve_summary_display(Some(&change), None).unwrap();
        assert_eq!(fallback.short_commit_id, "head1111");
        assert_eq!(fallback.description, "newer head description");
        assert_eq!(fallback.timestamp, "2027-01-02 01:00:00");
        assert_eq!(fallback.comment_count, 5);
        assert_eq!(fallback.unresolved_comment_count, 2);
        assert_eq!(fallback.clean_rebase_source_number, None);
    }
}
