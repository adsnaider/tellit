//! Collapsible hierarchical changed-file sidebar with status badges, viewed checkboxes, and generated collapse.

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use std::collections::{HashMap, HashSet};

use leptos::prelude::*;
use tellit_types::{DiffFile, FileConflictState, FileStatus};
use wasm_bindgen::JsCast;
use web_sys::HtmlInputElement;

use crate::components::viewed_check::{ViewedCheckButton, ViewedCheckState};

/// Lightweight file metadata retained by the sidebar file tree without cloning diff chunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTreeEntry {
    /// Repository-relative file path.
    pub path: String,
    /// Previous path when the file was renamed.
    pub old_path: Option<String>,
    /// File change status badge.
    pub status: FileStatus,
    /// Total added lines in this file.
    pub additions: u32,
    /// Total deleted lines in this file.
    pub deletions: u32,
    /// Whether the file was classified as generated.
    pub is_generated: bool,
    /// Per-file conflict transition state when either side of the diff is conflicted.
    pub conflict_state: Option<FileConflictState>,
}

impl From<&DiffFile> for FileTreeEntry {
    fn from(file: &DiffFile) -> Self {
        Self {
            path: file.path.clone(),
            old_path: file.old_path.clone(),
            status: file.status,
            additions: file.additions,
            deletions: file.deletions,
            is_generated: file.is_generated,
            conflict_state: file.conflict_state,
        }
    }
}

/// Display label and CSS class list for a file's conflict state pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConflictStatePill {
    /// Human-readable pill label shown in card headers and change overview rows.
    pub label: &'static str,
    /// CSS classes styling the pill.
    pub class_name: &'static str,
}

/// Maps a [`FileConflictState`] to its header/overview pill label and CSS classes.
#[must_use]
pub const fn conflict_state_pill(state: FileConflictState) -> ConflictStatePill {
    match state {
        FileConflictState::Unresolved => ConflictStatePill {
            label: "Unresolved conflict",
            class_name: "conflict-pill conflict-pill--unresolved",
        },
        FileConflictState::BothConflicted => ConflictStatePill {
            label: "Partially resolved",
            class_name: "conflict-pill conflict-pill--partial",
        },
        FileConflictState::Resolved => ConflictStatePill {
            label: "Conflict resolved",
            class_name: "conflict-pill conflict-pill--merged",
        },
    }
}

/// Display glyph, tooltip, and CSS class list for a compact sidebar conflict badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileConflictBadge {
    glyph: &'static str,
    class_name: &'static str,
    label: &'static str,
}

const fn file_conflict_badge(state: FileConflictState) -> FileConflictBadge {
    match state {
        FileConflictState::Unresolved => FileConflictBadge {
            glyph: "×",
            class_name: "file-conflict-badge file-conflict-badge--unresolved",
            label: "Unresolved conflict",
        },
        FileConflictState::BothConflicted => FileConflictBadge {
            glyph: "×",
            class_name: "file-conflict-badge file-conflict-badge--unresolved",
            label: "Partially resolved conflict",
        },
        FileConflictState::Resolved => FileConflictBadge {
            glyph: "C",
            class_name: "file-conflict-badge file-conflict-badge--resolved",
            label: "Conflict resolved",
        },
    }
}

/// Returns whether conflict-only filtering should apply given the current conflicted file count.
#[must_use]
pub const fn effective_conflicts_only(conflict_count: usize, requested: bool) -> bool {
    conflict_count > 0 && requested
}

/// Node inside the collapsed hierarchical changed-file tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTreeNode {
    /// Segment or collapsed folder chain name (`"crates/tellit-ui/src"`).
    pub name: String,
    /// Full repository-relative path to this folder or file.
    pub path: String,
    /// `true` for directories, `false` for file leaves.
    pub is_directory: bool,
    /// Child nodes when `is_directory` is `true`.
    pub children: Vec<FileTreeNode>,
    /// Lightweight diff metadata when `is_directory` is `false`.
    pub file: Option<FileTreeEntry>,
}

/// Builds a hierarchical tree from `files`, collapsing single-child directory chains.
#[must_use]
pub fn build_file_tree(files: &[FileTreeEntry]) -> FileTreeNode {
    let mut root = FileTreeNode {
        name: String::new(),
        path: String::new(),
        is_directory: true,
        children: Vec::new(),
        file: None,
    };

    for file in files {
        let parts: Vec<&str> = file.path.split('/').filter(|s| !s.is_empty()).collect();
        insert_path_parts(&mut root, &parts, 0, file);
    }

    collapse_single_child_dirs(root)
}

fn insert_path_parts(node: &mut FileTreeNode, parts: &[&str], idx: usize, file: &FileTreeEntry) {
    if idx >= parts.len() {
        return;
    }
    let part = parts[idx];
    let is_last = idx + 1 == parts.len();
    let path_so_far = parts[..=idx].join("/");

    if let Some(pos) = node
        .children
        .iter()
        .position(|c| c.name == part && c.is_directory == !is_last)
    {
        if !is_last {
            insert_path_parts(&mut node.children[pos], parts, idx + 1, file);
        }
        return;
    }

    let mut child = FileTreeNode {
        name: String::from(part),
        path: path_so_far,
        is_directory: !is_last,
        children: Vec::new(),
        file: if is_last { Some(file.clone()) } else { None },
    };
    if !is_last {
        insert_path_parts(&mut child, parts, idx + 1, file);
    }
    node.children.push(child);
}

fn collapse_single_child_dirs(mut node: FileTreeNode) -> FileTreeNode {
    if !node.is_directory {
        return node;
    }
    node.children = node
        .children
        .into_iter()
        .map(collapse_single_child_dirs)
        .collect();

    if !node.name.is_empty() && node.children.len() == 1 && node.children[0].is_directory {
        let child = node.children.remove(0);
        return FileTreeNode {
            name: alloc::format!("{}/{}", node.name, child.name),
            path: child.path,
            is_directory: true,
            children: child.children,
            file: None,
        };
    }

    node
}

/// Collects every file leaf path under `node` in tree order.
#[must_use]
pub fn collect_file_paths(node: &FileTreeNode) -> Vec<String> {
    let mut paths = Vec::new();
    collect_file_paths_inner(node, &mut paths);
    paths
}

fn collect_file_paths_inner(node: &FileTreeNode, out: &mut Vec<String>) {
    if let Some(ref file) = node.file {
        out.push(file.path.clone());
        return;
    }
    for child in &node.children {
        collect_file_paths_inner(child, out);
    }
}

/// Collects every directory path in `node`.
#[must_use]
pub fn get_all_directory_paths(node: &FileTreeNode) -> Vec<String> {
    let mut paths = Vec::new();
    collect_dir_paths(node, &mut paths);
    paths
}

fn collect_dir_paths(node: &FileTreeNode, out: &mut Vec<String>) {
    if !node.is_directory {
        return;
    }
    if !node.path.is_empty() {
        out.push(node.path.clone());
    }
    for child in &node.children {
        collect_dir_paths(child, out);
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ReviewedCounts {
    viewed: usize,
    total: usize,
}

/// Computes the viewed state (`Unchecked`, `Partial`, or `Checked`) for a directory node.
#[cfg(test)]
#[must_use]
pub fn folder_viewed_state(
    node: &FileTreeNode,
    reviewed_files: &HashSet<String>,
) -> ViewedCheckState {
    let counts = count_reviewed_files(node, reviewed_files, None);
    ViewedCheckState::from_counts(counts.viewed, counts.total)
}

/// Computes the viewed state for every directory path under `node`.
#[must_use]
pub fn get_directory_viewed_states(
    node: &FileTreeNode,
    reviewed_files: &HashSet<String>,
) -> HashMap<String, ViewedCheckState> {
    let mut out = HashMap::new();
    let _ = count_reviewed_files(node, reviewed_files, Some(&mut out));
    out
}

fn count_reviewed_files(
    node: &FileTreeNode,
    reviewed_files: &HashSet<String>,
    mut out: Option<&mut HashMap<String, ViewedCheckState>>,
) -> ReviewedCounts {
    if let Some(ref file) = node.file {
        return ReviewedCounts {
            viewed: usize::from(reviewed_files.contains(&file.path)),
            total: 1,
        };
    }
    if !node.is_directory || node.children.is_empty() {
        return ReviewedCounts::default();
    }
    let mut counts = ReviewedCounts::default();
    for child in &node.children {
        // Visit every subtree so nested directories get accurate states even when a sibling differs.
        let sub = count_reviewed_files(child, reviewed_files, out.as_deref_mut());
        counts.viewed += sub.viewed;
        counts.total += sub.total;
    }
    if !node.path.is_empty()
        && let Some(map) = out
    {
        map.insert(
            node.path.clone(),
            ViewedCheckState::from_counts(counts.viewed, counts.total),
        );
    }
    counts
}

/// Filters `node` by case-insensitive substring match against `query`, optionally retaining only
/// files with a non-`None` [`FileConflictState`] and pruning empty directories.
#[must_use]
pub fn filter_file_tree(node: &FileTreeNode, query: &str, conflicts_only: bool) -> FileTreeNode {
    let normalized = query.trim().to_ascii_lowercase();
    if normalized.is_empty() && !conflicts_only {
        return node.clone();
    }
    filter_tree_inner(node, &normalized, conflicts_only).unwrap_or_else(|| FileTreeNode {
        name: node.name.clone(),
        path: node.path.clone(),
        is_directory: true,
        children: Vec::new(),
        file: None,
    })
}

fn filter_tree_inner(
    node: &FileTreeNode,
    query_lower: &str,
    conflicts_only: bool,
) -> Option<FileTreeNode> {
    if node.is_directory {
        let children: Vec<FileTreeNode> = node
            .children
            .iter()
            .filter_map(|child| filter_tree_inner(child, query_lower, conflicts_only))
            .collect();
        if children.is_empty() {
            return None;
        }
        Some(FileTreeNode {
            name: node.name.clone(),
            path: node.path.clone(),
            is_directory: true,
            children,
            file: None,
        })
    } else if let Some(ref file) = node.file {
        let matches_conflict = !conflicts_only || file.conflict_state.is_some();
        let matches_query =
            query_lower.is_empty() || file.path.to_ascii_lowercase().contains(query_lower);
        (matches_conflict && matches_query).then(|| node.clone())
    } else {
        None
    }
}

/// Returns the CSS class list for a diff file's status badge.
#[must_use]
pub fn status_badge_class(status: tellit_types::FileStatus) -> &'static str {
    match status {
        tellit_types::FileStatus::Added => "file-status file-status--added",
        tellit_types::FileStatus::Modified => "file-status file-status--modified",
        tellit_types::FileStatus::Deleted => "file-status file-status--deleted",
        tellit_types::FileStatus::Renamed => "file-status file-status--renamed",
    }
}

struct TreeRenderCtx<'a> {
    expanded_dirs: RwSignal<HashSet<String>>,
    dir_states: &'a HashMap<String, ViewedCheckState>,
    reviewed_files: &'a HashSet<String>,
    comment_counts: &'a HashMap<String, usize>,
    selected_file_path: Option<&'a str>,
    on_select_file: Callback<String>,
    on_toggle_reviewed: Callback<String>,
    on_toggle_folder_reviewed: Callback<(Vec<String>, bool)>,
}

fn render_tree_node(node: FileTreeNode, depth: usize, ctx: &TreeRenderCtx<'_>) -> AnyView {
    if node.is_directory {
        let dir_path = node.path.clone();
        let dir_path_toggle = dir_path.clone();
        let visible_file_paths = (!node.name.is_empty()).then(|| collect_file_paths(&node));
        let expanded_dirs = ctx.expanded_dirs;
        let on_toggle_folder_reviewed = ctx.on_toggle_folder_reviewed;
        let is_expanded = dir_path.is_empty() || expanded_dirs.with(|set| set.contains(&dir_path));
        let dir_state = ctx
            .dir_states
            .get(&dir_path)
            .copied()
            .unwrap_or(ViewedCheckState::Unchecked);
        let is_reviewed = dir_state == ViewedCheckState::Checked;
        let padding_px = depth * 14 + 12;

        let children_views = if is_expanded {
            let next_depth = if node.name.is_empty() {
                depth
            } else {
                depth + 1
            };
            node.children
                .into_iter()
                .map(|child| render_tree_node(child, next_depth, ctx))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };

        return view! {
            <div class="file-tree-dir-group">
                {visible_file_paths.map(|folder_files| {
                    let dir_name = node.name.clone();
                    let dir_title = dir_name.clone();
                    let label_text = if is_reviewed {
                        String::from("Mark folder files as not viewed")
                    } else {
                        String::from("Mark folder files as viewed")
                    };
                    let next_viewed = dir_state.next_mark_viewed();
                    view! {
                    <div
                        class={if is_reviewed {
                            "file-tree-dir file-tree-dir--reviewed"
                        } else {
                            "file-tree-dir"
                        }}
                        style=alloc::format!("padding-left: {padding_px}px")
                        on:click=move |_| {
                            expanded_dirs.update(|set| {
                                if !set.remove(&dir_path_toggle) {
                                    set.insert(dir_path_toggle.clone());
                                }
                            });
                        }
                    >
                        <span class="chevron">{if is_expanded { "▾" } else { "▸" }}</span>
                        <ViewedCheckButton
                            state=dir_state
                            aria_label=label_text.clone()
                            title=label_text
                            stop_propagation=true
                            on_toggle=Callback::new(move |()| {
                                on_toggle_folder_reviewed.run((folder_files.clone(), next_viewed));
                            })
                        />
                        <span class="file-tree-dir__name" title=dir_title>{dir_name}</span>
                    </div>
                }})}
                {children_views}
            </div>
        }
        .into_any();
    }

    let Some(file) = node.file else {
        return ().into_any();
    };
    let file_path = file.path.clone();
    let file_path_click = file_path.clone();
    let file_path_check = file_path.clone();
    let on_select_file = ctx.on_select_file;
    let on_toggle_reviewed = ctx.on_toggle_reviewed;
    let is_reviewed = ctx.reviewed_files.contains(&file_path);
    let file_state = ViewedCheckState::from_bool(is_reviewed);
    let file_check_label = if is_reviewed {
        String::from("Mark as not viewed")
    } else {
        String::from("Mark as viewed")
    };
    let is_selected = ctx.selected_file_path == Some(file_path.as_str());
    let comment_count = ctx.comment_counts.get(&file_path).copied().unwrap_or(0);
    let padding_px = depth * 14 + 12;

    let row_class = match (is_selected, is_reviewed) {
        (true, true) => "file-tree-row file-tree-row--selected file-tree-row--reviewed",
        (true, false) => "file-tree-row file-tree-row--selected",
        (false, true) => "file-tree-row file-tree-row--reviewed",
        (false, false) => "file-tree-row",
    };

    view! {
        <div
            class=row_class
            style=alloc::format!("padding-left: {padding_px}px")
            title=file_path.clone()
            on:click=move |_| on_select_file.run(file_path_click.clone())
        >
            <ViewedCheckButton
                state=file_state
                aria_label=file_check_label.clone()
                title=file_check_label
                stop_propagation=true
                on_toggle=Callback::new(move |()| {
                    on_toggle_reviewed.run(file_path_check.clone());
                })
            />
            <span class=status_badge_class(file.status)>{file.status.short_code()}</span>
            <span class="file-tree-row__name">{node.name}</span>
            {file.conflict_state.map(|state| {
                let badge = file_conflict_badge(state);
                view! {
                    <span
                        class=badge.class_name
                        title=badge.label
                        aria-label=badge.label
                    >
                        {badge.glyph}
                    </span>
                }
            })}
            <span class="file-tree-row__stats">
                {(file.additions > 0).then(|| view! {
                    <span class="stat-add">{alloc::format!("+{}", file.additions)}</span>
                })}
                {(file.deletions > 0).then(|| view! {
                    <span class="stat-del">{alloc::format!("-{}", file.deletions)}</span>
                })}
            </span>
            {(comment_count > 0).then(|| view! {
                <span class="file-comment-count" title="Comment threads">{comment_count}</span>
            })}
        </div>
    }
    .into_any()
}

/// Hierarchical changed-files sidebar with filter, status badges, `+N -M`, viewed state, and generated collapse.
#[component]
pub fn FileList(
    #[prop(into)] change_id: Signal<String>,
    #[prop(into)] files: Signal<Vec<FileTreeEntry>>,
    #[prop(into)] comment_counts: Signal<std::collections::HashMap<String, usize>>,
    #[prop(into)] reviewed_files: Signal<HashSet<String>>,
    #[prop(into)] selected_file_path: Signal<Option<String>>,
    on_select_file: Callback<String>,
    on_toggle_reviewed: Callback<String>,
    on_toggle_folder_reviewed: Callback<(Vec<String>, bool)>,
) -> impl IntoView {
    let filter_text = RwSignal::new(String::new());
    let conflicts_only = RwSignal::new(false);
    let show_generated = RwSignal::new(false);
    let expanded_dirs = RwSignal::new(HashSet::<String>::new());

    let conflict_count = Memo::new(move |_| {
        files.with(|list| list.iter().filter(|f| f.conflict_state.is_some()).count())
    });
    let has_conflicts = Memo::new(move |_| conflict_count.get() > 0);

    Effect::new(move |_| {
        change_id.with(|_| ());
        if conflicts_only.get_untracked() {
            conflicts_only.set(false);
        }
    });

    Effect::new(move |_| {
        if conflict_count.get() == 0 && conflicts_only.get_untracked() {
            conflicts_only.set(false);
        }
    });

    let primary_files = Memo::new(move |_| {
        files.with(|list| {
            list.iter()
                .filter(|f| !f.is_generated)
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let generated_files = Memo::new(move |_| {
        files.with(|list| {
            list.iter()
                .filter(|f| f.is_generated)
                .cloned()
                .collect::<Vec<_>>()
        })
    });

    let primary_tree = Memo::new(move |_| primary_files.with(|list| build_file_tree(list)));
    let generated_tree = Memo::new(move |_| generated_files.with(|list| build_file_tree(list)));

    Effect::new(move |_| {
        let mut all_dirs = primary_tree.with(get_all_directory_paths);
        all_dirs.extend(generated_tree.with(get_all_directory_paths));
        expanded_dirs.set(all_dirs.into_iter().collect());
    });

    let totals = Memo::new(move |_| {
        files.with(|list| {
            list.iter().fold((0u32, 0u32), |(add, del), f| {
                (add + f.additions, del + f.deletions)
            })
        })
    });

    let toggle_all_dirs = move |_| {
        let mut all_dirs = primary_tree.with_untracked(get_all_directory_paths);
        all_dirs.extend(generated_tree.with_untracked(get_all_directory_paths));
        let is_all_expanded = !all_dirs.is_empty()
            && expanded_dirs.with_untracked(|cur| all_dirs.iter().all(|d| cur.contains(d)));
        if is_all_expanded {
            expanded_dirs.set(HashSet::new());
        } else {
            expanded_dirs.set(all_dirs.into_iter().collect());
        }
    };

    view! {
        <section class="file-list-panel" aria-label="Changed files">
            <div class="file-list-header">
                <div class="file-list-header__top">
                    <h3 class="file-list-title">
                        {move || alloc::format!("Files changed ({})", files.with(Vec::len))}
                    </h3>
                    <div class="file-list-header__actions">
                        <span class="diff-totals">
                            {move || {
                                let (add, del) = totals.get();
                                view! {
                                    <span class="stat-add">{alloc::format!("+{add}")}</span>
                                    <span class="stat-del">{alloc::format!("-{del}")}</span>
                                }
                            }}
                        </span>
                        <button
                            type="button"
                            class="icon-btn"
                            title="Expand or collapse all folders"
                            on:click=toggle_all_dirs
                        >
                            "⇅"
                        </button>
                    </div>
                </div>
                <div class="file-list-filter-row">
                    <input
                        type="text"
                        class="file-filter-input"
                        placeholder="Filter files..."
                        prop:value=move || filter_text.get()
                        on:input=move |ev| {
                            if let Some(target) = ev.target()
                                && let Ok(input) = target.dyn_into::<HtmlInputElement>()
                            {
                                filter_text.set(input.value());
                            }
                        }
                    />
                    {move || has_conflicts.get().then(|| view! {
                        <button
                            type="button"
                            class=move || if conflicts_only.get() {
                                "conflict-filter-btn conflict-filter-btn--active"
                            } else {
                                "conflict-filter-btn"
                            }
                            aria-pressed=move || conflicts_only.get()
                            title="Show only files with conflicts"
                            on:click=move |_| conflicts_only.update(|v| *v = !*v)
                        >
                            {move || alloc::format!("Conflicts ({})", conflict_count.get())}
                        </button>
                    })}
                </div>
            </div>

            <div class="file-list-scroll">
                {move || {
                    let query = filter_text.get();
                    let active_conflicts_only =
                        effective_conflicts_only(conflict_count.get(), conflicts_only.get());
                    let reviewed = reviewed_files.get();
                    let counts = comment_counts.get();
                    let selected = selected_file_path.get();

                    let p_tree = primary_tree
                        .with(|tree| filter_file_tree(tree, &query, active_conflicts_only));
                    let p_dir_states = get_directory_viewed_states(&p_tree, &reviewed);
                    let p_ctx = TreeRenderCtx {
                        expanded_dirs,
                        dir_states: &p_dir_states,
                        reviewed_files: &reviewed,
                        comment_counts: &counts,
                        selected_file_path: selected.as_deref(),
                        on_select_file,
                        on_toggle_reviewed,
                        on_toggle_folder_reviewed,
                    };
                    let primary_children = p_tree
                        .children
                        .into_iter()
                        .map(|child| render_tree_node(child, 0, &p_ctx))
                        .collect::<Vec<_>>();

                    let g_count = generated_files.with(Vec::len);
                    let g_tree = generated_tree
                        .with(|tree| filter_file_tree(tree, &query, active_conflicts_only));
                    let g_dir_states = get_directory_viewed_states(&g_tree, &reviewed);
                    let g_ctx = TreeRenderCtx {
                        expanded_dirs,
                        dir_states: &g_dir_states,
                        reviewed_files: &reviewed,
                        comment_counts: &counts,
                        selected_file_path: selected.as_deref(),
                        on_select_file,
                        on_toggle_reviewed,
                        on_toggle_folder_reviewed,
                    };
                    let show_gen_group =
                        g_count > 0 && (!active_conflicts_only || !g_tree.children.is_empty());
                    let has_filter = !query.trim().is_empty() || active_conflicts_only;
                    let show_gen_children = show_generated.get() || (has_filter && !g_tree.children.is_empty());

                    let generated_section = show_gen_group.then(|| {
                        let gen_children = if show_gen_children {
                            g_tree
                                .children
                                .into_iter()
                                .map(|child| render_tree_node(child, 0, &g_ctx))
                                .collect::<Vec<_>>()
                        } else {
                            Vec::new()
                        };

                        view! {
                            <div class="generated-files-group">
                                <button
                                    type="button"
                                    class="generated-files-toggle"
                                    aria-expanded=show_gen_children
                                    on:click=move |_| show_generated.update(|v| *v = !*v)
                                >
                                    <span class="chevron">{if show_gen_children { "▾" } else { "▸" }}</span>
                                    <span>{alloc::format!("Generated files ({g_count})")}</span>
                                </button>
                                {gen_children}
                            </div>
                        }
                    });

                    view! {
                        <div>
                            {primary_children}
                            {generated_section}
                        </div>
                    }
                }}
            </div>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use tellit_types::FileStatus;

    fn sample_file(path: &str) -> FileTreeEntry {
        FileTreeEntry {
            path: String::from(path),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 0,
            is_generated: false,
            conflict_state: None,
        }
    }

    fn sample_conflicted_file(path: &str, state: FileConflictState) -> FileTreeEntry {
        FileTreeEntry {
            conflict_state: Some(state),
            ..sample_file(path)
        }
    }

    #[test]
    fn converts_diff_file_into_lightweight_tree_entry() {
        let diff_file = DiffFile {
            path: String::from("src/main.rs"),
            old_path: Some(String::from("src/old.rs")),
            status: FileStatus::Renamed,
            additions: 12,
            deletions: 4,
            is_generated: true,
            chunks: Vec::new(),
            chunks_loaded: true,
            conflict_state: Some(FileConflictState::Resolved),
        };
        let entry = FileTreeEntry::from(&diff_file);
        assert_eq!(entry.path, "src/main.rs");
        assert_eq!(entry.old_path.as_deref(), Some("src/old.rs"));
        assert_eq!(entry.status, FileStatus::Renamed);
        assert_eq!(entry.additions, 12);
        assert_eq!(entry.deletions, 4);
        assert!(entry.is_generated);
        assert_eq!(entry.conflict_state, Some(FileConflictState::Resolved));
    }

    #[test]
    fn collapses_single_child_directory_chains_and_tracks_reviewed_dirs() {
        let files = vec![
            sample_file("crates/tellit-ui/src/lib.rs"),
            sample_file("crates/tellit-ui/src/api.rs"),
        ];
        let tree = build_file_tree(&files);
        assert_eq!(tree.children.len(), 1);
        assert_eq!(tree.children[0].name, "crates/tellit-ui/src");
        assert_eq!(tree.children[0].path, "crates/tellit-ui/src");
        assert_eq!(tree.children[0].children.len(), 2);

        let mut reviewed = HashSet::new();
        assert_eq!(
            folder_viewed_state(&tree.children[0], &reviewed),
            ViewedCheckState::Unchecked
        );
        assert_eq!(
            get_directory_viewed_states(&tree, &reviewed).get("crates/tellit-ui/src"),
            Some(&ViewedCheckState::Unchecked)
        );

        reviewed.insert(String::from("crates/tellit-ui/src/lib.rs"));
        assert_eq!(
            folder_viewed_state(&tree.children[0], &reviewed),
            ViewedCheckState::Partial
        );
        assert_eq!(
            get_directory_viewed_states(&tree, &reviewed).get("crates/tellit-ui/src"),
            Some(&ViewedCheckState::Partial)
        );

        reviewed.insert(String::from("crates/tellit-ui/src/api.rs"));
        assert_eq!(
            folder_viewed_state(&tree.children[0], &reviewed),
            ViewedCheckState::Checked
        );
        assert_eq!(
            get_directory_viewed_states(&tree, &reviewed).get("crates/tellit-ui/src"),
            Some(&ViewedCheckState::Checked)
        );
    }

    /// Verifies nested directory viewed states stay accurate when sibling subtrees differ.
    #[test]
    fn nested_folder_viewed_states_distinguish_unchecked_partial_and_checked() {
        let files = vec![
            sample_file("crates/a/one.rs"),
            sample_file("crates/a/two.rs"),
            sample_file("crates/b/only.rs"),
        ];
        let tree = build_file_tree(&files);
        let mut reviewed = HashSet::new();
        reviewed.insert(String::from("crates/b/only.rs"));

        let states = get_directory_viewed_states(&tree, &reviewed);
        assert_eq!(states.get("crates"), Some(&ViewedCheckState::Partial));
        assert_eq!(states.get("crates/a"), Some(&ViewedCheckState::Unchecked));
        assert_eq!(states.get("crates/b"), Some(&ViewedCheckState::Checked));
    }

    #[test]
    fn filter_file_tree_retains_matching_paths_only() {
        let files = vec![
            sample_file("src/server/watch.rs"),
            sample_file("crates/tellit-ui/src/lib.rs"),
        ];
        let tree = build_file_tree(&files);
        let filtered = filter_file_tree(&tree, "watch", false);
        assert_eq!(filtered.children.len(), 1);
        assert_eq!(filtered.children[0].path, "src/server");
    }

    /// Verifies conflict-only filtering prunes clean folders, preserves conflicted files across
    /// all conflict states, restricts `collect_file_paths` to visible filtered files, and stays
    /// disabled when `conflict_count == 0`.
    #[test]
    fn filter_file_tree_prunes_clean_dirs_for_conflicts_only_and_ignores_when_zero_conflicts() {
        let mut generated_in_same_dir = sample_file("src/mixed/generated.lock");
        generated_in_same_dir.is_generated = true;

        let primary_files = vec![
            sample_file("src/clean/a.rs"),
            sample_file("src/mixed/clean.rs"),
            sample_conflicted_file("src/mixed/resolved.rs", FileConflictState::Resolved),
            sample_conflicted_file("src/mixed/partial.rs", FileConflictState::BothConflicted),
            sample_conflicted_file("crates/ui/unresolved.rs", FileConflictState::Unresolved),
        ];
        let tree = build_file_tree(&primary_files);

        let conflicts_only = filter_file_tree(&tree, "", true);
        assert_eq!(conflicts_only.children.len(), 2);
        let src_dir = conflicts_only
            .children
            .iter()
            .find(|c| c.path == "src")
            .expect("src dir must remain because src/mixed has conflicted files");
        assert_eq!(src_dir.children.len(), 1);
        assert_eq!(src_dir.children[0].path, "src/mixed");
        assert_eq!(
            collect_file_paths(src_dir),
            vec![
                String::from("src/mixed/resolved.rs"),
                String::from("src/mixed/partial.rs"),
            ],
            "folder toggle paths must exclude hidden clean and generated files"
        );
        assert!(!collect_file_paths(src_dir).contains(&generated_in_same_dir.path));
        assert!(
            get_all_directory_paths(&conflicts_only)
                .iter()
                .all(|p| p != "src/clean"),
            "clean directory with no conflicted descendants must be pruned"
        );

        // Combining text query and conflict filter intersects both predicates.
        let combined = filter_file_tree(&tree, "unresolved", true);
        assert_eq!(combined.children.len(), 1);
        assert_eq!(combined.children[0].path, "crates/ui");

        // When a change has zero conflicted files, `effective_conflicts_only` disables the filter
        // so the tree never gets stuck empty.
        let clean_files = vec![sample_file("src/a.rs"), sample_file("src/b.rs")];
        let clean_tree = build_file_tree(&clean_files);
        let clean_conflict_count = clean_files
            .iter()
            .filter(|f| f.conflict_state.is_some())
            .count();
        assert!(!effective_conflicts_only(clean_conflict_count, true));
        let unfiltered = filter_file_tree(
            &clean_tree,
            "",
            effective_conflicts_only(clean_conflict_count, true),
        );
        assert_eq!(unfiltered, clean_tree);
    }

    /// Verifies `conflict_state_pill` maps each `FileConflictState` to its expected label and CSS class.
    #[test]
    fn conflict_state_pill_maps_all_variants() {
        assert_eq!(
            conflict_state_pill(FileConflictState::Unresolved),
            ConflictStatePill {
                label: "Unresolved conflict",
                class_name: "conflict-pill conflict-pill--unresolved",
            }
        );
        assert_eq!(
            conflict_state_pill(FileConflictState::BothConflicted),
            ConflictStatePill {
                label: "Partially resolved",
                class_name: "conflict-pill conflict-pill--partial",
            }
        );
        assert_eq!(
            conflict_state_pill(FileConflictState::Resolved),
            ConflictStatePill {
                label: "Conflict resolved",
                class_name: "conflict-pill conflict-pill--merged",
            }
        );
    }
}
