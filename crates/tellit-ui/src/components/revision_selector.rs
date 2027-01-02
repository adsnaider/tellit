//! Top-bar Jujutsu change picker, evolog From/To comparison dropdowns, rebase toggle, and approval control.

extern crate alloc;

use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use std::collections::HashSet;

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use tellit_types::{JjChange, JjCommit, JjGraphRow};
use wasm_bindgen::JsCast;
use web_sys::{HtmlInputElement, Node, SubmitEvent};

use super::review_dot::ReviewDot;
use super::revision_tree::JjRevisionTree;

/// Returns `true` when two Jujutsu commit or change IDs match exactly or one is a prefix of the
/// other of at least 6 characters (ASCII case-insensitive, ignoring surrounding whitespace).
#[must_use]
pub fn commit_ids_match(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    let (shorter, longer) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    shorter.chars().count() >= 6
        && longer
            .get(..shorter.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(shorter))
}

/// Returns `true` when `change` is empty, has no description, and has zero comments.
#[must_use]
pub const fn is_empty_undescribed_change(change: &JjChange) -> bool {
    change.is_empty && !change.has_description && change.comment_count == 0
}

fn walk_to_non_empty_ancestor<'a>(
    changes: &'a [JjChange],
    start: &'a JjChange,
) -> Option<&'a JjChange> {
    let mut visited: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<&'a JjChange> = VecDeque::new();
    queue.push_back(start);

    while let Some(current) = queue.pop_front() {
        if !visited.insert(current.commit_id.as_str()) {
            continue;
        }
        if !is_empty_undescribed_change(current) {
            return Some(current);
        }
        for parent_id in &current.parent_commit_ids {
            if let Some(parent) = changes
                .iter()
                .find(|c| commit_ids_match(&c.commit_id, parent_id))
                && !visited.contains(parent.commit_id.as_str())
            {
                queue.push_back(parent);
            }
        }
    }
    None
}

/// Selects the initial change to display, skipping empty undescribed working-copy commits.
#[must_use]
pub fn pick_initial_change<'a>(
    changes: &'a [JjChange],
    current_commit_id: Option<&str>,
) -> Option<&'a JjChange> {
    if changes.is_empty() {
        return None;
    }

    if let Some(cid) = current_commit_id
        && !cid.is_empty()
        && let Some(commit_match) = changes.iter().find(|c| commit_ids_match(&c.commit_id, cid))
    {
        if !is_empty_undescribed_change(commit_match) {
            return Some(commit_match);
        }
        return walk_to_non_empty_ancestor(changes, commit_match)
            .or_else(|| changes.iter().find(|c| !is_empty_undescribed_change(c)))
            .or(Some(commit_match));
    }

    if let Some(working_copy) = changes.iter().find(|c| c.is_working_copy) {
        return walk_to_non_empty_ancestor(changes, working_copy)
            .or_else(|| changes.iter().find(|c| !is_empty_undescribed_change(c)))
            .or(Some(working_copy));
    }

    changes
        .iter()
        .find(|c| !is_empty_undescribed_change(c))
        .or_else(|| changes.first())
}

/// Evolog commit paired with its 1-based causal revision number (`#1`, `#2`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedJjCommit {
    /// Underlying Jujutsu evolog commit entry.
    pub commit: JjCommit,
    /// 1-based index in causal evolution order.
    pub commit_number: usize,
}

fn is_interesting_commit(
    commit: &JjCommit,
    is_latest: bool,
    target_commit_id: Option<&str>,
    base_commit_id: Option<&str>,
) -> bool {
    if is_latest || commit.approved || commit.comment_count > 0 || commit.is_conflict {
        return true;
    }
    if target_commit_id.is_some_and(|tid| commit_ids_match(&commit.commit_id, tid)) {
        return true;
    }
    base_commit_id
        .filter(|&b| !b.is_empty() && b != "parent")
        .is_some_and(|bid| commit_ids_match(&commit.commit_id, bid))
}

/// Filters evolog commits to reviewed, approved, conflicted, selected, or latest revisions in
/// reverse order.
#[must_use]
pub fn filter_interesting_commits(
    commits: &[JjCommit],
    target_commit_id: Option<&str>,
    base_commit_id: Option<&str>,
) -> Vec<IndexedJjCommit> {
    let len = commits.len();
    commits
        .iter()
        .enumerate()
        .filter(|(idx, commit)| {
            is_interesting_commit(commit, *idx + 1 == len, target_commit_id, base_commit_id)
        })
        .map(|(idx, commit)| IndexedJjCommit {
            commit: commit.clone(),
            commit_number: idx + 1,
        })
        .rev()
        .collect()
}

/// Earliest conflicted ancestor and resolved target revision pair on the same parent set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictResolutionPair {
    /// Full commit hash of the earliest conflicted revision in the most recent conflicted run.
    pub conflicted_commit_id: String,
    /// 1-based causal evolog revision number of the conflicted revision.
    pub conflicted_commit_number: usize,
    /// Full commit hash of the resolved target revision.
    pub resolved_commit_id: String,
    /// 1-based causal evolog revision number of the resolved target revision.
    pub resolved_commit_number: usize,
}

/// Finds the earliest conflicted revision in the most recent contiguous conflicted run on the
/// same parent set preceding `target_commit_id`.
///
/// Returns `None` when `target_commit_id` is absent, still conflicted, has no recorded parents, or
/// has no conflicted predecessor sharing its `parent_commit_ids`.
#[must_use]
pub fn find_conflict_resolution_pair(
    commits: &[JjCommit],
    target_commit_id: &str,
) -> Option<ConflictResolutionPair> {
    let target_idx = commits
        .iter()
        .position(|c| commit_ids_match(&c.commit_id, target_commit_id))?;
    let target = &commits[target_idx];
    if target.is_conflict || target.parent_commit_ids.is_empty() {
        return None;
    }

    let mut earliest_conflicted_idx: Option<usize> = None;
    for idx in (0..target_idx).rev() {
        let commit = &commits[idx];
        if commit.parent_commit_ids != target.parent_commit_ids {
            break;
        }
        if commit.is_conflict {
            earliest_conflicted_idx = Some(idx);
        } else if earliest_conflicted_idx.is_some() {
            break;
        }
    }

    let conflicted_idx = earliest_conflicted_idx?;
    let conflicted = &commits[conflicted_idx];
    Some(ConflictResolutionPair {
        conflicted_commit_id: conflicted.commit_id.clone(),
        conflicted_commit_number: conflicted_idx + 1,
        resolved_commit_id: target.commit_id.clone(),
        resolved_commit_number: target_idx + 1,
    })
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

fn format_short_timestamp(ts: &str) -> &str {
    if ts.len() >= 16 { &ts[5..16] } else { ts }
}

fn setup_click_outside(
    container: NodeRef<html::Div>,
    is_open: RwSignal<bool>,
    on_close: Callback<()>,
) {
    let handle = window_event_listener(ev::mousedown, move |ev| {
        if !is_open.get_untracked() {
            return;
        }
        let Some(el) = container.get_untracked() else {
            return;
        };
        let node: &Node = el.as_ref();
        let clicked_inside = ev
            .target()
            .and_then(|t| t.dyn_into::<Node>().ok())
            .is_some_and(|target| node.contains(Some(&target)));
        if !clicked_inside {
            on_close.run(());
        }
    });
    on_cleanup(move || handle.remove());
}

/// Top-bar Jujutsu change dropdown with embedded revision graph and revset search input.
#[component]
pub fn JjChangeSelector(
    #[prop(into)] changes: Signal<Vec<JjChange>>,
    #[prop(into)] graph_rows: Signal<Vec<JjGraphRow>>,
    #[prop(into)] selected_change_id: Signal<String>,
    on_select_change: Callback<String>,
    on_lookup_query: Callback<String>,
    #[prop(into)] lookup_error: Signal<Option<String>>,
    #[prop(into)] loading: Signal<bool>,
) -> impl IntoView {
    let is_open = RwSignal::new(false);
    let is_custom_input = RwSignal::new(false);
    let custom_input = RwSignal::new(String::new());
    let dropdown_ref = NodeRef::<html::Div>::new();

    setup_click_outside(
        dropdown_ref,
        is_open,
        Callback::new(move |()| is_open.set(false)),
    );

    let selected_change = Signal::derive(move || {
        let sel = selected_change_id.get();
        changes.get().into_iter().find(|c| c.change_id == sel)
    });

    let on_submit = move |ev: SubmitEvent| {
        ev.prevent_default();
        let query = custom_input.get_untracked().trim().to_string();
        if !query.is_empty() {
            on_lookup_query.run(query);
            is_custom_input.set(false);
            custom_input.set(String::new());
        }
    };

    view! {
        <div class="dropdown-anchor" node_ref=dropdown_ref>
            <div class="selector-pill">
                <span class="selector-pill__label">"Change:"</span>
                {move || if is_custom_input.get() {
                    view! {
                        <form class="rev-lookup-form" on:submit=on_submit>
                            <input
                                type="text"
                                class="rev-lookup-input rev-lookup-input--inline"
                                placeholder="e.g. kkmpptxz or @-"
                                prop:value=move || custom_input.get()
                                on:input=move |ev| {
                                    if let Some(target) = ev.target()
                                        && let Ok(input) = target.dyn_into::<HtmlInputElement>()
                                    {
                                        custom_input.set(input.value());
                                    }
                                }
                            />
                            <button type="submit" class="btn btn--accent-sm">"Go"</button>
                            <button
                                type="button"
                                class="icon-btn"
                                title="Cancel"
                                on:click=move |_| is_custom_input.set(false)
                            >
                                "×"
                            </button>
                        </form>
                    }.into_any()
                } else {
                    view! {
                        <div class="selector-pill__controls">
                            <button
                                type="button"
                                class="selector-pill__button"
                                title="Select Jujutsu Change"
                                on:click=move |_| is_open.update(|v| *v = !*v)
                            >
                                <span class="selector-pill__value">
                                    {move || match selected_change.get() {
                                        Some(c) => {
                                            let prefix = if c.is_working_copy { "@ " } else { "" };
                                            let desc = truncate_chars(&c.description, 22);
                                            alloc::format!("{prefix}{} {desc}", c.short_change_id)
                                        }
                                        None if loading.get() => String::from("Loading..."),
                                        None => String::from("Select change..."),
                                    }}
                                </span>
                                {move || selected_change.get().map(|c| {
                                    let review = c.review_status();
                                    let status = Signal::derive(move || review);
                                    view! {
                                        <ReviewDot
                                            status=status
                                            comment_count=c.comment_count
                                            unresolved_count=c.unresolved_comment_count
                                        />
                                    }
                                })}
                                <span class="chevron">"▾"</span>
                            </button>
                            <button
                                type="button"
                                class="icon-btn"
                                title="Enter Change ID or revset"
                                aria-label="Search change or revset"
                                on:click=move |_| {
                                    is_open.set(false);
                                    is_custom_input.set(true);
                                }
                            >
                                "⌕"
                            </button>
                        </div>
                    }.into_any()
                }}
                {move || lookup_error.get().map(|err| view! {
                    <span class="inline-error">{err}</span>
                })}
            </div>

            {move || is_open.get().then(|| view! {
                <div class="dropdown-popover dropdown-popover--wide">
                    <div class="dropdown-popover__header">"Changes"</div>
                    <JjRevisionTree
                        graph_rows=graph_rows
                        selected_change_id=selected_change_id
                        on_select_change=Callback::new(move |cid| {
                            on_select_change.run(cid);
                            is_open.set(false);
                        })
                        loading=loading
                        list_class="jj-tree-list jj-tree-list--dropdown"
                    />
                    <div class="dropdown-popover__footer">
                        <button
                            type="button"
                            class="dropdown-footer-btn"
                            on:click=move |_| {
                                is_open.set(false);
                                is_custom_input.set(true);
                            }
                        >
                            "⌕ Enter Change ID / Rev..."
                        </button>
                    </div>
                </div>
            })}
        </div>
    }
}

#[component]
fn CommitOptionRow(
    commit: JjCommit,
    commit_number: usize,
    is_selected: bool,
    #[prop(optional)] is_target: bool,
    on_select: Callback<String>,
) -> impl IntoView {
    let cid = commit.commit_id.clone();
    let short_id = commit.short_commit_id.clone();
    let ts = format_short_timestamp(&commit.timestamp).to_string();
    let desc = commit.description.clone();
    let review = commit.review_status();
    let status = Signal::derive(move || review);
    let comment_count = commit.comment_count;
    let unresolved_count = commit.unresolved_comment_count;
    let clean_source = commit.clean_rebase_source_commit_number;
    let is_conflict = commit.is_conflict;

    view! {
        <button
            type="button"
            class={if is_selected {
                "commit-option commit-option--selected"
            } else {
                "commit-option"
            }}
            on:click=move |_| on_select.run(cid.clone())
        >
            <div class="commit-option__left">
                <span class="commit-option__num">{alloc::format!("#{commit_number}")}</span>
                <span class="commit-option__id">{short_id}</span>
                {(!ts.is_empty()).then(|| view! {
                    <span class="commit-option__ts">{alloc::format!("[{ts}]")}</span>
                })}
                <span class="commit-option__desc">{desc}</span>
                {is_target.then(|| view! {
                    <span class="commit-option__head">"(head)"</span>
                })}
            </div>
            <div class="commit-option__right">
                {is_conflict.then(|| view! {
                    <span
                        class="commit-option__conflict"
                        title="Commit has unresolved conflicts"
                    >
                        "× conflict"
                    </span>
                })}
                <ReviewDot
                    status=status
                    comment_count=comment_count
                    unresolved_count=unresolved_count
                    clean_rebase_source_number=clean_source
                />
            </div>
        </button>
    }
}

fn latest_target_if_behind(
    commits: &[JjCommit],
    target_commit_id: &str,
    loading: bool,
) -> Option<String> {
    if loading || target_commit_id.trim().is_empty() {
        return None;
    }
    let latest = commits.last()?;
    if commit_ids_match(&latest.commit_id, target_commit_id) {
        None
    } else {
        Some(latest.commit_id.clone())
    }
}

fn resolve_latest_base(current_base: &str, latest_commit_id: &str) -> String {
    let trimmed = current_base.trim();
    if trimmed.is_empty() || trimmed == "parent" || commit_ids_match(trimmed, latest_commit_id) {
        String::from("parent")
    } else {
        String::from(trimmed)
    }
}

/// Top-bar `From -> To` evolog comparison selector, rebase-isolation toggle, and approval button.
#[component]
pub fn JjCommitComparisonSelector(
    #[prop(into)] commits: Signal<Vec<JjCommit>>,
    #[prop(into)] target_commit_id: Signal<String>,
    #[prop(into)] base_commit_id: Signal<String>,
    on_select_target: Callback<String>,
    on_select_base: Callback<String>,
    on_go_to_latest: Callback<(String, String)>,
    on_toggle_approve: Callback<(String, bool)>,
    #[prop(into)] is_rebase_diff: Signal<bool>,
    #[prop(into)] rebase_ignored: Signal<bool>,
    #[prop(into)] rebase_conflict: Signal<bool>,
    on_toggle_ignore_rebase: Callback<()>,
    #[prop(into)] loading: Signal<bool>,
) -> impl IntoView {
    let is_from_open = RwSignal::new(false);
    let is_to_open = RwSignal::new(false);
    let show_all_from = RwSignal::new(false);
    let show_all_to = RwSignal::new(false);
    let from_ref = NodeRef::<html::Div>::new();
    let to_ref = NodeRef::<html::Div>::new();

    setup_click_outside(
        from_ref,
        is_from_open,
        Callback::new(move |()| {
            is_from_open.set(false);
            show_all_from.set(false);
        }),
    );
    setup_click_outside(
        to_ref,
        is_to_open,
        Callback::new(move |()| {
            is_to_open.set(false);
            show_all_to.set(false);
        }),
    );

    let all_reversed = Memo::new(move |_| {
        commits
            .get()
            .into_iter()
            .enumerate()
            .map(|(idx, commit)| IndexedJjCommit {
                commit,
                commit_number: idx + 1,
            })
            .rev()
            .collect::<Vec<_>>()
    });

    let interesting_reversed = Memo::new(move |_| {
        let list = commits.get();
        let target = target_commit_id.get();
        let base = base_commit_id.get();
        filter_interesting_commits(&list, Some(&target), Some(&base))
    });

    let active_target = Signal::derive(move || {
        let target = target_commit_id.get();
        commits
            .get()
            .into_iter()
            .enumerate()
            .find(|(_, c)| commit_ids_match(&c.commit_id, &target))
    });

    let active_base = Signal::derive(move || {
        let base = base_commit_id.get();
        if base == "parent" || base.is_empty() {
            return None;
        }
        commits
            .get()
            .into_iter()
            .enumerate()
            .find(|(_, c)| commit_ids_match(&c.commit_id, &base))
    });

    let resolution_pair = Memo::new(move |_| {
        let target = target_commit_id.get();
        commits.with(|list| find_conflict_resolution_pair(list, &target))
    });

    view! {
        {move || {
            let list = commits.get();
            if loading.get() && list.is_empty() {
                return view! {
                    <span class="muted-label">"Loading commits..."</span>
                }.into_any();
            }
            if list.is_empty() {
                return ().into_any();
            }

            let is_base_parent = base_commit_id.get() == "parent" || base_commit_id.get().is_empty();
            let total_count = list.len();
            let interesting_count = interesting_reversed.get().len();
            let hidden_count = total_count.saturating_sub(interesting_count);

            view! {
                <div class="comparison-controls">
                    <div class="dropdown-anchor" node_ref=from_ref>
                        <button
                            type="button"
                            class="selector-btn"
                            title="Select diff base revision (From)"
                            on:click=move |_| {
                                if is_from_open.get_untracked() {
                                    is_from_open.set(false);
                                    show_all_from.set(false);
                                } else {
                                    is_to_open.set(false);
                                    is_from_open.set(true);
                                }
                            }
                        >
                            <span class="selector-btn__text">
                                {move || match active_base.get() {
                                    Some((idx, c)) => alloc::format!("#{}: {}", idx + 1, c.short_commit_id),
                                    None => String::from("Parent"),
                                }}
                            </span>
                            {move || active_base.get().map(|(_, c)| {
                                let review = c.review_status();
                                let status = Signal::derive(move || review);
                                let is_conflict = c.is_conflict;
                                view! {
                                    <>
                                        {is_conflict.then(|| view! {
                                            <span
                                                class="selector-btn__conflict"
                                                title="Selected base revision has unresolved conflicts"
                                                aria-label="Conflicted base revision"
                                            >
                                                "×"
                                            </span>
                                        })}
                                        <ReviewDot
                                            status=status
                                            comment_count=c.comment_count
                                            unresolved_count=c.unresolved_comment_count
                                            clean_rebase_source_number=c.clean_rebase_source_commit_number
                                        />
                                    </>
                                }
                            })}
                            <span class="chevron">"▾"</span>
                        </button>

                        {move || is_from_open.get().then(|| {
                            let visible = if show_all_from.get() || hidden_count == 0 {
                                all_reversed.get()
                            } else {
                                interesting_reversed.get()
                            };
                            let cur_base = base_commit_id.get();
                            let cur_target = target_commit_id.get();
                            let base_is_parent = cur_base == "parent" || cur_base.is_empty();
                            let pair_opt = resolution_pair.get();

                            view! {
                                <div class="dropdown-popover dropdown-popover--wide">
                                    <div class="dropdown-popover__header">"Diff Base (From)"</div>
                                    <div class="dropdown-popover__list">
                                        <button
                                            type="button"
                                            class={if base_is_parent {
                                                "commit-option commit-option--selected"
                                            } else {
                                                "commit-option"
                                            }}
                                            on:click=move |_| {
                                                on_select_base.run(String::from("parent"));
                                                is_from_open.set(false);
                                                show_all_from.set(false);
                                            }
                                        >
                                            <div class="commit-option__left">
                                                <span class="commit-option__id">"Parent"</span>
                                                <span class="commit-option__desc">"(Entire Change)"</span>
                                            </div>
                                        </button>

                                        {pair_opt.map(|pair| {
                                            let is_pair_selected = !base_is_parent
                                                && commit_ids_match(&pair.conflicted_commit_id, &cur_base);
                                            let pair_base_id = pair.conflicted_commit_id.clone();
                                            let label = alloc::format!(
                                                "Conflict resolution (#{} → #{})",
                                                pair.conflicted_commit_number,
                                                pair.resolved_commit_number
                                            );
                                            view! {
                                                <button
                                                    type="button"
                                                    class={if is_pair_selected {
                                                        "commit-option commit-option--shortcut commit-option--selected"
                                                    } else {
                                                        "commit-option commit-option--shortcut"
                                                    }}
                                                    on:click=move |_| {
                                                        on_select_base.run(pair_base_id.clone());
                                                        is_from_open.set(false);
                                                        show_all_from.set(false);
                                                    }
                                                >
                                                    <div class="commit-option__left">
                                                        <span class="commit-option__id">{label}</span>
                                                    </div>
                                                </button>
                                            }
                                        })}

                                        {visible.into_iter().map(|entry| {
                                            let selected = !base_is_parent
                                                && commit_ids_match(&entry.commit.commit_id, &cur_base);
                                            let is_target = commit_ids_match(&entry.commit.commit_id, &cur_target);
                                            view! {
                                                <CommitOptionRow
                                                    commit=entry.commit
                                                    commit_number=entry.commit_number
                                                    is_selected=selected
                                                    is_target=is_target
                                                    on_select=Callback::new(move |cid| {
                                                        on_select_base.run(cid);
                                                        is_from_open.set(false);
                                                        show_all_from.set(false);
                                                    })
                                                />
                                            }
                                        }).collect_view()}
                                    </div>
                                    {(hidden_count > 0).then(|| view! {
                                        <div class="dropdown-popover__footer">
                                            <button
                                                type="button"
                                                class="dropdown-footer-btn"
                                                on:click=move |_| show_all_from.update(|v| *v = !*v)
                                            >
                                                {move || if show_all_from.get() {
                                                    alloc::format!("Hide {hidden_count} unreviewed revisions")
                                                } else {
                                                    alloc::format!("Show all {total_count} revisions ({hidden_count} hidden)")
                                                }}
                                            </button>
                                        </div>
                                    })}
                                </div>
                            }
                        })}
                    </div>

                    <span class="comparison-arrow" aria-hidden="true">"→"</span>

                    <div class="dropdown-anchor" node_ref=to_ref>
                        <button
                            type="button"
                            class="selector-btn"
                            title="Select diff head revision (To)"
                            on:click=move |_| {
                                if is_to_open.get_untracked() {
                                    is_to_open.set(false);
                                    show_all_to.set(false);
                                } else {
                                    is_from_open.set(false);
                                    is_to_open.set(true);
                                }
                            }
                        >
                            <span class="selector-btn__text">
                                {move || match active_target.get() {
                                    Some((idx, c)) => {
                                        let short_desc = truncate_chars(&c.description, 18);
                                        alloc::format!("#{}: {} - {short_desc}", idx + 1, c.short_commit_id)
                                    }
                                    None => String::from("Select commit..."),
                                }}
                            </span>
                            {move || active_target.get().map(|(_, c)| {
                                let review = c.review_status();
                                let status = Signal::derive(move || review);
                                let is_conflict = c.is_conflict;
                                view! {
                                    <>
                                        {is_conflict.then(|| view! {
                                            <span
                                                class="selector-btn__conflict"
                                                title="Selected target revision has unresolved conflicts"
                                                aria-label="Conflicted target revision"
                                            >
                                                "×"
                                            </span>
                                        })}
                                        <ReviewDot
                                            status=status
                                            comment_count=c.comment_count
                                            unresolved_count=c.unresolved_comment_count
                                            clean_rebase_source_number=c.clean_rebase_source_commit_number
                                        />
                                    </>
                                }
                            })}
                            <span class="chevron">"▾"</span>
                        </button>

                        {move || is_to_open.get().then(|| {
                            let visible = if show_all_to.get() || hidden_count == 0 {
                                all_reversed.get()
                            } else {
                                interesting_reversed.get()
                            };
                            let cur_target = target_commit_id.get();
                            let header_label = if show_all_to.get() || hidden_count == 0 {
                                alloc::format!("Diff Head / Commits ({total_count})")
                            } else {
                                alloc::format!("Diff Head / Commits ({interesting_count} of {total_count})")
                            };

                            view! {
                                <div class="dropdown-popover dropdown-popover--wide dropdown-popover--right">
                                    <div class="dropdown-popover__header">{header_label}</div>
                                    <div class="dropdown-popover__list">
                                        {visible.into_iter().map(|entry| {
                                            let selected = commit_ids_match(&entry.commit.commit_id, &cur_target);
                                            view! {
                                                <CommitOptionRow
                                                    commit=entry.commit
                                                    commit_number=entry.commit_number
                                                    is_selected=selected
                                                    on_select=Callback::new(move |cid| {
                                                        on_select_target.run(cid);
                                                        is_to_open.set(false);
                                                        show_all_to.set(false);
                                                    })
                                                />
                                            }
                                        }).collect_view()}
                                    </div>
                                    {(hidden_count > 0).then(|| view! {
                                        <div class="dropdown-popover__footer">
                                            <button
                                                type="button"
                                                class="dropdown-footer-btn"
                                                on:click=move |_| show_all_to.update(|v| *v = !*v)
                                            >
                                                {move || if show_all_to.get() {
                                                    alloc::format!("Hide {hidden_count} unreviewed revisions")
                                                } else {
                                                    alloc::format!("Show all {total_count} revisions ({hidden_count} hidden)")
                                                }}
                                            </button>
                                        </div>
                                    })}
                                </div>
                            }
                        })}
                    </div>

                    {move || {
                        let list = commits.get();
                        let cur_target = target_commit_id.get();
                        let is_loading = loading.get();
                        let latest_id = latest_target_if_behind(&list, &cur_target, is_loading)?;
                        let next_base = resolve_latest_base(&base_commit_id.get(), &latest_id);
                        Some(view! {
                            <button
                                type="button"
                                class="btn btn--latest"
                                title="Jump to the latest revision of this change"
                                on:click=move |_| {
                                    is_from_open.set(false);
                                    is_to_open.set(false);
                                    on_go_to_latest.run((latest_id.clone(), next_base.clone()));
                                }
                            >
                                "Go to latest"
                            </button>
                        })
                    }}

                    {if is_base_parent {
                        view! {
                            <span
                                class="pill-disabled"
                                title="Upstream rebase filtering is available when comparing two revisions"
                            >
                                "Rebase filter (interdiff only)"
                            </span>
                        }.into_any()
                    } else if is_rebase_diff.get() {
                        let (btn_class, label, title_text) =
                            match (rebase_ignored.get(), rebase_conflict.get()) {
                                (true, true) => (
                                    "btn btn--rebase-conflict",
                                    "Rebase conflicts",
                                    "Upstream rebase changes are hidden via jj interdiff; showing conflicted changes and resolutions. Click to show full diff.",
                                ),
                                (false, true) => (
                                    "btn btn--rebase-conflict",
                                    "Rebase fallback",
                                    "Rebase isolation failed: showing full diff including upstream changes.",
                                ),
                                (true, false) => (
                                    "btn btn--rebase-hidden",
                                    "Rebase hidden",
                                    "Upstream rebase changes are hidden. Click to show full diff.",
                                ),
                                (false, false) => (
                                    "btn btn--rebase-shown",
                                    "Show rebase",
                                    "Showing full diff including upstream changes. Click to hide rebase changes.",
                                ),
                            };
                        view! {
                            <button
                                type="button"
                                class=btn_class
                                title=title_text
                                on:click=move |_| on_toggle_ignore_rebase.run(())
                            >
                                {label}
                            </button>
                        }.into_any()
                    } else {
                        view! {
                            <span
                                class="pill-disabled"
                                title="Compared revisions share the same parent commit"
                            >
                                "No rebase (same base)"
                            </span>
                        }.into_any()
                    }}

                    {move || active_target.get().map(|(_, c)| {
                        let cid = c.commit_id.clone();
                        let approved = c.approved;
                        let clean_rebase = c.clean_rebase_approved;
                        let (btn_class, label, title_text) = if approved {
                            (
                                "btn btn--approved",
                                String::from("Approved"),
                                String::from("Approved: click to revoke approval"),
                            )
                        } else if clean_rebase {
                            (
                                "btn btn--clean-rebase",
                                String::from("Approved (Clean Rebase)"),
                                match c.clean_rebase_source_commit_number {
                                    Some(n) => alloc::format!(
                                        "Approved (Clean Rebase from #{n}): click to upgrade to direct approval"
                                    ),
                                    None => String::from(
                                        "Approved (Clean Rebase): click to upgrade to direct approval"
                                    ),
                                },
                            )
                        } else {
                            (
                                "btn btn--approve",
                                String::from("Approve"),
                                String::from("Approve this revision"),
                            )
                        };

                        let disapprove = approved;
                        view! {
                            <button
                                type="button"
                                class=btn_class
                                title=title_text
                                on:click=move |_| on_toggle_approve.run((cid.clone(), disapprove))
                            >
                                {label}
                            </button>
                        }
                    })}
                </div>
            }.into_any()
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn make_change(id: &str, commit: &str, wc: bool, empty: bool, desc: &str) -> JjChange {
        JjChange {
            change_id: String::from(id),
            short_change_id: id.chars().take(8).collect(),
            shortest_change_id: id.chars().take(1).collect(),
            commit_id: String::from(commit),
            short_commit_id: commit.chars().take(8).collect(),
            is_working_copy: wc,
            is_empty: empty,
            has_description: !desc.is_empty(),
            is_immutable: false,
            is_conflict: false,
            bookmarks: Vec::new(),
            parent_commit_ids: Vec::new(),
            author: String::from("dev"),
            timestamp: String::from("2026-11-17 10:00:00"),
            description: if desc.is_empty() {
                String::from("(no description set)")
            } else {
                String::from(desc)
            },
            comment_count: 0,
            unresolved_comment_count: 0,
            approved: false,
            clean_rebase_approved: false,
        }
    }

    #[test]
    fn pick_initial_change_skips_empty_undescribed_working_copy() {
        let mut wc = make_change("wc111111", "commit_wc_11", true, true, "");
        wc.parent_commit_ids = vec![String::from("commit_par_22")];
        let parent = make_change("par22222", "commit_par_22", false, false, "feat: real work");

        let changes = vec![wc, parent];
        let picked = pick_initial_change(&changes, Some("commit_wc_11")).unwrap();
        assert_eq!(picked.change_id, "par22222");
    }

    fn make_commit_with(
        id: &str,
        parents: &[&str],
        is_conflict: bool,
        approved: bool,
        comments: usize,
    ) -> JjCommit {
        JjCommit {
            commit_id: String::from(id),
            short_commit_id: id.chars().take(8).collect(),
            parent_commit_ids: parents.iter().map(|p| String::from(*p)).collect(),
            timestamp: String::from("2026-11-17 10:00:00"),
            description: String::from("msg"),
            is_working_copy: false,
            is_conflict,
            comment_count: comments,
            unresolved_comment_count: 0,
            approved,
            clean_rebase_approved: false,
            clean_rebase_source_commit_id: None,
            clean_rebase_source_commit_number: None,
        }
    }

    /// Verifies `filter_interesting_commits` retains latest, approved, commented, conflicted, and
    /// selected revisions while hiding plain unreviewed ones.
    #[test]
    fn filter_interesting_commits_keeps_latest_approved_commented_conflicted_and_selected() {
        let commits = vec![
            make_commit_with("111111aa", &["p0"], false, false, 0),
            make_commit_with("222222bb", &["p0"], false, true, 0),
            make_commit_with("333333cc", &["p1"], true, false, 0),
            make_commit_with("444444dd", &["p1"], false, false, 0),
            make_commit_with("555555ee", &["p1"], false, false, 2),
            make_commit_with("666666ff", &["p1"], false, false, 0),
        ];

        let filtered = filter_interesting_commits(&commits, Some("666666ff"), Some("111111aa"));
        let numbers: Vec<usize> = filtered.iter().map(|c| c.commit_number).collect();
        assert_eq!(numbers, vec![6, 5, 3, 2, 1]);
    }

    /// Verifies `find_conflict_resolution_pair` selects the earliest commit in the most recent
    /// same-parent conflicted run and stops at parent or prior-resolution boundaries.
    #[test]
    fn find_conflict_resolution_pair_covers_linear_multi_step_runs_and_boundaries() {
        // 1. Linear rebase: #1(p0) -> #2(p1, conf) -> #3(p1, res) => #2 -> #3.
        let linear = vec![
            make_commit_with("11111111aaaa", &["p0"], false, false, 0),
            make_commit_with("22222222bbbb", &["p1"], true, false, 0),
            make_commit_with("33333333cccc", &["p1"], false, false, 0),
        ];
        assert_eq!(
            find_conflict_resolution_pair(&linear, "33333333cccc"),
            Some(ConflictResolutionPair {
                conflicted_commit_id: String::from("22222222bbbb"),
                conflicted_commit_number: 2,
                resolved_commit_id: String::from("33333333cccc"),
                resolved_commit_number: 3,
            })
        );
        // Short-prefix target matches the same pair with full commit IDs.
        assert_eq!(
            find_conflict_resolution_pair(&linear, "33333333"),
            Some(ConflictResolutionPair {
                conflicted_commit_id: String::from("22222222bbbb"),
                conflicted_commit_number: 2,
                resolved_commit_id: String::from("33333333cccc"),
                resolved_commit_number: 3,
            })
        );
        // Unresolved or empty target returns None.
        assert_eq!(find_conflict_resolution_pair(&linear, "22222222bbbb"), None);
        assert_eq!(find_conflict_resolution_pair(&linear, ""), None);

        // 2. Multi-step partial resolution: #1(p0) -> #2(p1, conf) -> #3(p1, conf) -> #4(p1, res)
        //    returns earliest conflicted commit #2 -> #4.
        let multi_step = vec![
            make_commit_with("11111111aaaa", &["p0"], false, false, 0),
            make_commit_with("22222222bbbb", &["p1"], true, false, 0),
            make_commit_with("33333333cccc", &["p1"], true, false, 0),
            make_commit_with("44444444dddd", &["p1"], false, false, 0),
        ];
        assert_eq!(
            find_conflict_resolution_pair(&multi_step, "44444444dddd"),
            Some(ConflictResolutionPair {
                conflicted_commit_id: String::from("22222222bbbb"),
                conflicted_commit_number: 2,
                resolved_commit_id: String::from("44444444dddd"),
                resolved_commit_number: 4,
            })
        );

        // 3. Two separate conflicted runs on the same parent:
        //    #1(p1, conf) -> #2(p1, res) -> #3(p1, conf) -> #4(p1, res) => #3 -> #4 (not #1 -> #4).
        let two_runs = vec![
            make_commit_with("11111111aaaa", &["p1"], true, false, 0),
            make_commit_with("22222222bbbb", &["p1"], false, false, 0),
            make_commit_with("33333333cccc", &["p1"], true, false, 0),
            make_commit_with("44444444dddd", &["p1"], false, false, 0),
        ];
        assert_eq!(
            find_conflict_resolution_pair(&two_runs, "44444444dddd"),
            Some(ConflictResolutionPair {
                conflicted_commit_id: String::from("33333333cccc"),
                conflicted_commit_number: 3,
                resolved_commit_id: String::from("44444444dddd"),
                resolved_commit_number: 4,
            })
        );

        // 4. Post-resolution follow-up edit on the same parent:
        //    #1(p0) -> #2(p1, conf) -> #3(p1, res) -> #4(p1, res) => #2 -> #4.
        let follow_up = vec![
            make_commit_with("11111111aaaa", &["p0"], false, false, 0),
            make_commit_with("22222222bbbb", &["p1"], true, false, 0),
            make_commit_with("33333333cccc", &["p1"], false, false, 0),
            make_commit_with("44444444dddd", &["p1"], false, false, 0),
        ];
        assert_eq!(
            find_conflict_resolution_pair(&follow_up, "44444444dddd"),
            Some(ConflictResolutionPair {
                conflicted_commit_id: String::from("22222222bbbb"),
                conflicted_commit_number: 2,
                resolved_commit_id: String::from("44444444dddd"),
                resolved_commit_number: 4,
            })
        );

        // 5. Older conflict on a different parent returns None.
        let different_parent = vec![
            make_commit_with("11111111aaaa", &["p0"], true, false, 0),
            make_commit_with("22222222bbbb", &["p1"], false, false, 0),
        ];
        assert_eq!(
            find_conflict_resolution_pair(&different_parent, "22222222bbbb"),
            None
        );

        // 6. Synthetic historical commit with empty parents never matches.
        let synthetic_empty_parents = vec![
            make_commit_with("11111111aaaa", &[], true, false, 0),
            make_commit_with("22222222bbbb", &[], false, false, 0),
        ];
        assert_eq!(
            find_conflict_resolution_pair(&synthetic_empty_parents, "22222222bbbb"),
            None
        );
    }

    /// Verifies `commit_ids_match` trims whitespace, matches case-insensitively, and requires at
    /// least 6 characters for prefix matches.
    #[test]
    fn commit_ids_match_handles_case_whitespace_and_prefixes() {
        assert!(commit_ids_match("klyvutpsqrvz", "KLYVUTPSQRVZ"));
        assert!(commit_ids_match("  klyvutpsqrvz ", "klyvutps"));
        assert!(commit_ids_match("KLYVUTPS", "klyvutpsqrvz"));
        assert!(commit_ids_match("abc", "ABC"));
        assert!(!commit_ids_match("klyvu", "klyvutpsqrvz"));
        assert!(!commit_ids_match("abcdef111", "abcdef222"));
        assert!(!commit_ids_match("", "klyvutpsqrvz"));
        assert!(!commit_ids_match("   ", "klyvutpsqrvz"));
        assert!(!commit_ids_match("   ", "   "));
    }

    /// Shows `Go to latest` only when loaded and behind the newest revision, avoiding self-diffs.
    #[test]
    fn latest_target_and_base_resolution_cover_all_states() {
        let commits = vec![
            make_commit_with("11111111aaaa", &[], false, false, 0),
            make_commit_with("22222222bbbb", &[], false, false, 0),
        ];

        assert_eq!(latest_target_if_behind(&[], "11111111aaaa", false), None);
        assert_eq!(latest_target_if_behind(&commits, "", false), None);
        assert_eq!(latest_target_if_behind(&commits, "   ", false), None);
        assert_eq!(
            latest_target_if_behind(&commits, "11111111aaaa", true),
            None
        );
        assert_eq!(
            latest_target_if_behind(&commits, "22222222bbbb", false),
            None
        );
        assert_eq!(
            latest_target_if_behind(&commits, "11111111aaaa", false),
            Some(String::from("22222222bbbb"))
        );

        assert_eq!(resolve_latest_base("parent", "22222222bbbb"), "parent");
        assert_eq!(resolve_latest_base("   ", "22222222bbbb"), "parent");
        assert_eq!(
            resolve_latest_base("11111111aaaa", "22222222bbbb"),
            "11111111aaaa"
        );
        assert_eq!(
            resolve_latest_base("22222222bbbb", "22222222bbbb"),
            "parent"
        );
    }
}
