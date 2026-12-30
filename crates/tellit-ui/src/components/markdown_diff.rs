//! Diff-annotated GFM Markdown viewer delegating parsing, frontmatter, syntax, and Mermaid to `tellit-md-render`.

pub mod comments;
pub mod scroll_anchor;
mod split;
mod structure;

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use std::collections::HashMap;

use leptos::prelude::*;
use leptos::task::spawn_local;
use tellit_md_render::{
    AnnotatedTableRender, AnnotationSide, BelowRenderer, CodeHighlighter, DiffCodeHighlighter,
    FrontmatterDiffStatus, FrontmatterDiffTable, FrontmatterSnapshotTable, LeafDecoration,
    LeafDecorator, LeafTarget, MarkdownDocument, MarkdownLeafKind, MermaidDiagramBlock,
    MermaidDiffBlock, MermaidDiffLine, MermaidDiffLineKind, MermaidDiffStatus, RenderOptions,
    SourceLineAttrs, SourceLineRange, TableDiffBlock, TableSplitLayout, compute_frontmatter_diff,
    extract_frontmatter, is_mermaid_lang, range_from_line_numbers,
    reconstruct_mermaid_diff_sources, render_markdown_annotated,
    render_markdown_with_table_annotated, render_tokens_view,
};
use tellit_types::{CommentSide, DiffFile, FileStatus, JjCommentThread, LineRangeSpec};
use web_sys::MouseEvent;

use crate::api;
use crate::components::comments::{
    CommentComposer, CommentReplyEvent, CommentSubmitEvent, CommentThreadCard,
};
use crate::components::markdown_diff::comments::{
    ComposerTarget, FilteredMarkdownThreads, MarkdownLeafSlot, annotation_side_to_comment_side,
    assign_threads_to_leaves, composer_host_leaf_id, extend_composer_range_on_shift_click,
    extract_markdown_source_snippet, filter_markdown_threads, format_leaf_action_label,
    is_leaf_selected_by_composer,
};
use crate::components::markdown_diff::split::{
    SplitMarkdownPane, SplitPreviewRow, SplitTablePlacement, pair_preview_blocks_for_split,
};
use crate::components::markdown_diff::structure::{
    DocStructure, FrontmatterStripInput, PreviewBlockKind, PreviewCodeLine, PreviewRenderBlock,
    TableDiffPreference, build_preview_blocks, build_render_items_with_context,
    extract_doc_structure, strip_frontmatter_blocks_with_counts,
};
use crate::components::text_diff::expanded::MergedChunk;
use crate::components::text_diff::{
    ActiveComposer, CreateThreadEvent, comment_submit_path, format_composer_title,
};
use crate::state::{ContentViewMode, DiffViewMode};

/// Active presentation mode on a Markdown file card, orthogonal to global `Diff | Full`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MarkdownRenderMode {
    /// Rendered GFM Markdown (diff-annotated in `Diff` scope, complete document in `Full` scope).
    #[default]
    Preview,
    /// Raw Markdown source (unified/split diff in `Diff` scope, full syntax-highlighted file in `Full` scope).
    Code,
}

fn is_non_renderable_md_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.starts_with("<!--") && trimmed.ends_with("-->") {
        return true;
    }
    if trimmed.starts_with('[') && trimmed.contains("]: ") {
        return true;
    }
    false
}

fn diff_block_border_class(kind: PreviewBlockKind) -> &'static str {
    match kind {
        PreviewBlockKind::Add | PreviewBlockKind::Change => "md-diff-block md-diff-block--add",
        PreviewBlockKind::Delete => "md-diff-block md-diff-block--del",
        PreviewBlockKind::Context => "md-diff-block md-diff-block--ctx",
    }
}

fn code_diff_line_class(kind: PreviewBlockKind) -> &'static str {
    match kind {
        PreviewBlockKind::Add | PreviewBlockKind::Change => {
            "md-diff-code-line md-diff-code-line--add"
        }
        PreviewBlockKind::Delete => "md-diff-code-line md-diff-code-line--del",
        PreviewBlockKind::Context => "md-diff-code-line",
    }
}

struct FrontmatterDiffRender {
    table: Option<AnyView>,
    strip_base: Vec<String>,
    strip_target: Vec<String>,
}

#[derive(Clone)]
struct MarkdownDecoratorContext {
    submit_old_path: String,
    submit_new_path: String,
    base_content: RwSignal<Option<String>>,
    target_content: RwSignal<Option<String>>,
    merged_chunks: Signal<Arc<Vec<MergedChunk>>>,
    filtered_threads: Memo<FilteredMarkdownThreads>,
    active_composer: RwSignal<Option<ActiveComposer>>,
    on_create_thread: Callback<CreateThreadEvent>,
    on_reply: Callback<CommentReplyEvent>,
    on_toggle_resolve: Callback<(String, bool)>,
}

struct DecoratorSession {
    decorator: LeafDecorator,
    context_old_decorator: LeafDecorator,
    batch_open: StoredValue<bool>,
    pending_leaves: StoredValue<Vec<MarkdownLeafSlot>>,
    leaves_sig: RwSignal<Vec<MarkdownLeafSlot>>,
}

impl DecoratorSession {
    fn finish_batch(&self) {
        self.batch_open.set_value(false);
        let mut collected = Vec::new();
        self.pending_leaves
            .update_value(|v| collected = core::mem::take(v));
        self.leaves_sig.set(collected);
    }
}

struct SharedDecoratorState {
    next_leaf_id: StoredValue<usize>,
    batch_open: StoredValue<bool>,
    pending_leaves: StoredValue<Vec<MarkdownLeafSlot>>,
    leaves_sig: RwSignal<Vec<MarkdownLeafSlot>>,
    leaf_threads_map: Memo<Arc<HashMap<usize, Vec<JjCommentThread>>>>,
    composer_leaf_id: Memo<Option<usize>>,
}

fn build_session_decorator(
    ctx: MarkdownDecoratorContext,
    shared: &SharedDecoratorState,
    include_action: bool,
) -> LeafDecorator {
    let next_leaf_id = shared.next_leaf_id;
    let batch_open = shared.batch_open;
    let pending_leaves = shared.pending_leaves;
    let leaves_sig = shared.leaves_sig;
    let leaf_threads_map = shared.leaf_threads_map;
    let composer_leaf_id = shared.composer_leaf_id;

    Arc::new(move |target: LeafTarget| {
        if target.range.is_none() && target.old_range.is_none() {
            return None;
        }
        let mut leaf_id = 0usize;
        next_leaf_id.update_value(|id| {
            leaf_id = *id;
            *id = id.saturating_add(1);
        });
        let slot = MarkdownLeafSlot { leaf_id, target };
        if batch_open.get_value() {
            pending_leaves.update_value(|list| list.push(slot));
        } else {
            let _ = leaves_sig.try_update(|list| list.push(slot));
            on_cleanup(move || {
                let _ = leaves_sig.try_update(|list| list.retain(|s| s.leaf_id != leaf_id));
            });
        }

        let action = include_action
            .then_some(target.range)
            .flatten()
            .map(|span| {
                let label = format_leaf_action_label(span);
                let title = alloc::format!("Comment on {label} (Shift+click to extend range)");
                let aria_label = alloc::format!("Comment on {label}");
                let click_side = annotation_side_to_comment_side(target.side);
                let click_range = LineRangeSpec {
                    start: span.start,
                    end: span.end,
                };
                let base_sig = ctx.base_content;
                let target_sig = ctx.target_content;
                let chunks_sig = ctx.merged_chunks;
                let composer_sig = ctx.active_composer;
                view! {
                    <button
                        type="button"
                        class="md-leaf-action-btn"
                        title=title
                        aria-label=aria_label
                        on:click=move |ev: MouseEvent| {
                            ev.stop_propagation();
                            let existing = composer_sig.with_untracked(|c| {
                                c.as_ref().map(|a| ComposerTarget {
                                    side: a.side,
                                    range: a.range,
                                })
                            });
                            let next = extend_composer_range_on_shift_click(
                                existing,
                                ComposerTarget {
                                    side: click_side,
                                    range: click_range,
                                },
                                ev.shift_key(),
                            );
                            let snippet = base_sig.with_untracked(|b| {
                                target_sig.with_untracked(|t| {
                                    chunks_sig.with_untracked(|chunks| {
                                        extract_markdown_source_snippet(
                                            b.as_deref(),
                                            t.as_deref(),
                                            chunks,
                                            next.side,
                                            next.range,
                                        )
                                    })
                                })
                            });
                            composer_sig.set(Some(ActiveComposer {
                                side: next.side,
                                range: next.range,
                                code_snippet: snippet,
                            }));
                        }
                    >
                        "+"
                    </button>
                }
                .into_any()
            });

        let composer_for_cls = ctx.active_composer;
        let selected_cls = Memo::new(move |_| {
            composer_for_cls.with(|comp| {
                if is_leaf_selected_by_composer(target, comp.as_ref()) {
                    String::from("md-leaf--comment-selected")
                } else {
                    String::new()
                }
            })
        });

        let my_threads = Memo::new(move |_| {
            leaf_threads_map.with(|map| map.get(&leaf_id).cloned().unwrap_or_default())
        });
        let my_has_composer = Memo::new(move |_| composer_leaf_id.get() == Some(leaf_id));
        let my_has_below =
            Memo::new(move |_| !my_threads.with(Vec::is_empty) || my_has_composer.get());
        let submit_old_path = ctx.submit_old_path.clone();
        let submit_new_path = ctx.submit_new_path.clone();
        let base_sig = ctx.base_content;
        let target_sig = ctx.target_content;
        let chunks_sig = ctx.merged_chunks;
        let composer_sig = ctx.active_composer;
        let on_create = ctx.on_create_thread;
        let on_reply = ctx.on_reply;
        let on_toggle_resolve = ctx.on_toggle_resolve;

        let below: BelowRenderer = Arc::new(move || {
            if !my_has_below.get() {
                return None;
            }
            let submit_old = submit_old_path.clone();
            let submit_new = submit_new_path.clone();
            Some(
                view! {
                    <>
                        {move || {
                            let threads = my_threads.get();
                            (!threads.is_empty()).then(|| {
                                view! {
                                    <div class="md-inline-threads">
                                        {threads.into_iter().map(|thread| {
                                            let snippet = thread.line_range.map(|lr| {
                                                base_sig.with_untracked(|b| {
                                                    target_sig.with_untracked(|t| {
                                                        chunks_sig.with_untracked(|chunks| {
                                                            extract_markdown_source_snippet(
                                                                b.as_deref(),
                                                                t.as_deref(),
                                                                chunks,
                                                                thread.side,
                                                                lr,
                                                            )
                                                        })
                                                    })
                                                })
                                            });
                                            view! {
                                                <CommentThreadCard
                                                    thread=thread
                                                    code_snippet=snippet
                                                    on_reply=on_reply
                                                    on_toggle_resolve=on_toggle_resolve
                                                />
                                            }
                                        }).collect_view()}
                                    </div>
                                }
                            })
                        }}
                        {move || {
                            if !my_has_composer.get() {
                                return None;
                            }
                            let submit_old_inner = submit_old.clone();
                            let submit_new_inner = submit_new.clone();
                            composer_sig.get().map(|comp| {
                                let submit_path = match comp.side {
                                    CommentSide::Old => submit_old_inner,
                                    CommentSide::New => submit_new_inner,
                                };
                                let title = format_composer_title(comp.range, comp.side);
                                view! {
                                    <div class="md-inline-composer">
                                        <CommentComposer
                                            title=title
                                            selected_code=Some(comp.code_snippet)
                                            on_submit=Callback::new(move |evt: CommentSubmitEvent| {
                                                let on_done = evt.on_done;
                                                let wrapped = Callback::new(move |res: Result<(), String>| {
                                                    if res.is_ok() {
                                                        let _ = composer_sig.try_set(None);
                                                    }
                                                    on_done.run(res);
                                                });
                                                on_create.run(CreateThreadEvent {
                                                    file_path: submit_path.clone(),
                                                    side: comp.side,
                                                    line_range: Some(comp.range),
                                                    body: evt.body,
                                                    on_done: wrapped,
                                                });
                                            })
                                            on_cancel=Callback::new(move |()| composer_sig.set(None))
                                        />
                                    </div>
                                }
                            })
                        }}
                    </>
                }
                .into_any(),
            )
        });

        Some(LeafDecoration {
            action,
            below: Some(below),
            extra_class: Some(selected_cls.into()),
        })
    })
}

fn create_decorator_session(ctx: MarkdownDecoratorContext) -> DecoratorSession {
    let next_leaf_id = StoredValue::new(0usize);
    let batch_open = StoredValue::new(true);
    let pending_leaves = StoredValue::new(Vec::<MarkdownLeafSlot>::new());
    let leaves_sig = RwSignal::new(Vec::<MarkdownLeafSlot>::new());

    let filtered_threads = ctx.filtered_threads;
    let leaf_threads_map: Memo<Arc<HashMap<usize, Vec<JjCommentThread>>>> = Memo::new(move |_| {
        leaves_sig.with(|leaves| {
            if leaves.is_empty() {
                return Arc::new(HashMap::new());
            }
            filtered_threads
                .with(|filtered| Arc::new(assign_threads_to_leaves(&filtered.inline, leaves)))
        })
    });

    let active_composer = ctx.active_composer;
    let composer_leaf_id: Memo<Option<usize>> = Memo::new(move |_| {
        leaves_sig.with(|leaves| {
            if leaves.is_empty() {
                return None;
            }
            active_composer.with(|comp| composer_host_leaf_id(comp.as_ref(), leaves))
        })
    });

    let shared = SharedDecoratorState {
        next_leaf_id,
        batch_open,
        pending_leaves,
        leaves_sig,
        leaf_threads_map,
        composer_leaf_id,
    };
    let decorator = build_session_decorator(ctx.clone(), &shared, true);
    let context_old_decorator = build_session_decorator(ctx, &shared, false);

    DecoratorSession {
        decorator,
        context_old_decorator,
        batch_open,
        pending_leaves,
        leaves_sig,
    }
}

fn code_diff_line_class_with_wrap(kind: PreviewBlockKind) -> &'static str {
    match kind {
        PreviewBlockKind::Add | PreviewBlockKind::Change => {
            "md-diff-code-line md-diff-code-line--add md-leaf-wrap"
        }
        PreviewBlockKind::Delete => "md-diff-code-line md-diff-code-line--del md-leaf-wrap",
        PreviewBlockKind::Context => "md-diff-code-line md-leaf-wrap",
    }
}

fn merge_leaf_class(
    base_class: &'static str,
    extra_class: Option<Signal<String>>,
) -> impl Fn() -> String + Send + Sync + 'static {
    move || match extra_class {
        Some(sig) => {
            let extra = sig.get();
            if extra.is_empty() {
                String::from(base_class)
            } else {
                alloc::format!("{base_class} {extra}")
            }
        }
        None => String::from(base_class),
    }
}

fn render_frontmatter_for_diff(
    base_content: Option<&str>,
    target_content: Option<&str>,
    file_status: FileStatus,
    decorator: Option<LeafDecorator>,
) -> FrontmatterDiffRender {
    let base_ext = base_content.map(extract_frontmatter);
    let target_ext = target_content.map(extract_frontmatter);

    let can_diff = match file_status {
        FileStatus::Added => target_content.is_some(),
        FileStatus::Deleted => base_content.is_some(),
        FileStatus::Modified | FileStatus::Renamed => {
            base_content.is_some() && target_content.is_some()
        }
    };

    if can_diff {
        let strip_base = if file_status == FileStatus::Added {
            Vec::new()
        } else {
            base_ext
                .as_ref()
                .map(|e| e.raw_lines.clone())
                .unwrap_or_default()
        };
        let strip_target = if file_status == FileStatus::Deleted {
            Vec::new()
        } else {
            target_ext
                .as_ref()
                .map(|e| e.raw_lines.clone())
                .unwrap_or_default()
        };

        let old_ext_for_diff = if file_status == FileStatus::Added {
            None
        } else {
            base_ext.as_ref()
        };
        let new_ext_for_diff = if file_status == FileStatus::Deleted {
            None
        } else {
            target_ext.as_ref()
        };

        let entries = compute_frontmatter_diff(old_ext_for_diff, new_ext_for_diff);
        let has_changes = entries
            .iter()
            .any(|e| e.status != FrontmatterDiffStatus::Unchanged);
        let fm_line_end = u32::try_from(strip_target.len().max(strip_base.len()))
            .ok()
            .filter(|&n| n > 0);
        let table = has_changes.then(|| {
            view! {
                <FrontmatterDiffTable
                    entries=entries
                    label=String::from("Frontmatter")
                    line_end=fm_line_end
                    decorator=decorator.clone()
                />
            }
            .into_any()
        });
        return FrontmatterDiffRender {
            table,
            strip_base,
            strip_target,
        };
    }

    if let Some(ext) = target_ext
        && let Some(data) = ext.data
    {
        let fm_line_end = u32::try_from(ext.raw_lines.len()).ok().filter(|&n| n > 0);
        let key_line_ranges = (!ext.key_line_ranges.is_empty()).then_some(ext.key_line_ranges);
        let table = view! {
            <FrontmatterSnapshotTable
                entries=data
                label=String::from("Frontmatter (target snapshot)")
                line_end=fm_line_end
                key_line_ranges=key_line_ranges
                side=AnnotationSide::New
                decorator=decorator.clone()
            />
        }
        .into_any();
        return FrontmatterDiffRender {
            table: Some(table),
            strip_base: Vec::new(),
            strip_target: ext.raw_lines,
        };
    }
    if let Some(ext) = base_ext
        && let Some(data) = ext.data
    {
        let fm_line_end = u32::try_from(ext.raw_lines.len()).ok().filter(|&n| n > 0);
        let key_line_ranges = (!ext.key_line_ranges.is_empty()).then_some(ext.key_line_ranges);
        let table = view! {
            <FrontmatterSnapshotTable
                entries=data
                label=String::from("Frontmatter (base snapshot)")
                line_end=fm_line_end
                key_line_ranges=key_line_ranges
                side=AnnotationSide::Old
                decorator=decorator
            />
        }
        .into_any();
        return FrontmatterDiffRender {
            table: Some(table),
            strip_base: ext.raw_lines,
            strip_target: Vec::new(),
        };
    }

    FrontmatterDiffRender {
        table: None,
        strip_base: Vec::new(),
        strip_target: Vec::new(),
    }
}

struct SplitCodeCellParams<'a> {
    side: AnnotationSide,
    emit_line_attrs: bool,
    dec: &'a LeafDecorator,
    ctx_old_dec: &'a LeafDecorator,
}

fn render_split_code_cell(
    line: PreviewCodeLine,
    highlighter: &mut CodeHighlighter,
    params: &SplitCodeCellParams<'_>,
) -> AnyView {
    let tokens_view = render_tokens_view(highlighter.highlight_line(&line.content));

    let line_num = match params.side {
        AnnotationSide::Old => line.old_line,
        AnnotationSide::New => line.new_line,
    };
    let line_span = line_num.map(|n| SourceLineRange::new(n, n));
    let line_attrs = if params.emit_line_attrs {
        SourceLineAttrs::from_range(line_span)
    } else {
        SourceLineAttrs::from_range(None)
    };
    let active_dec = if params.side == AnnotationSide::Old && line.kind == PreviewBlockKind::Context
    {
        params.ctx_old_dec
    } else {
        params.dec
    };
    let decoration = active_dec(LeafTarget {
        kind: MarkdownLeafKind::CodeLine,
        side: params.side,
        range: line_span,
        old_range: None,
    });
    let Some(LeafDecoration {
        action,
        below,
        extra_class,
    }) = decoration
    else {
        let cls = code_diff_line_class(line.kind);
        return view! {
            <div class=cls data-md-line=line_attrs.start data-md-line-end=line_attrs.end>
                <span class="md-diff-code-line__text">{tokens_view}</span>
            </div>
        }
        .into_any();
    };

    let line_cls = merge_leaf_class(code_diff_line_class_with_wrap(line.kind), extra_class);
    view! {
        <>
            <div class=line_cls data-md-line=line_attrs.start data-md-line-end=line_attrs.end>
                <span class="md-diff-code-line__text">{tokens_view}</span>
                {action.map(|a| view! { <span class="md-leaf-action">{a}</span> })}
            </div>
            {below.map(|render_below| {
                move || {
                    render_below().map(|content| view! { <div class="md-leaf-below">{content}</div> })
                }
            })}
        </>
    }
    .into_any()
}

fn render_split_markdown_pane(
    pane: SplitMarkdownPane,
    render_options: &RenderOptions,
    dec: &LeafDecorator,
    ctx_old_dec: &LeafDecorator,
) -> AnyView {
    let joined: String = pane
        .lines
        .iter()
        .map(|l| l.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if joined.trim().is_empty() && !pane.force_plain {
        return ().into_any();
    }
    let primary_nums: Vec<Option<u32>> = pane
        .lines
        .iter()
        .map(|l| match pane.side {
            AnnotationSide::Old => l.old_line,
            AnnotationSide::New => l.new_line,
        })
        .collect();
    let primary_range = range_from_line_numbers(&primary_nums);
    let block_attrs = if pane.emit_line_attrs {
        SourceLineAttrs::from_range(primary_range)
    } else {
        SourceLineAttrs::from_range(None)
    };
    let cls = diff_block_border_class(pane.kind);
    let active_dec = if pane.use_context_old_decorator {
        ctx_old_dec
    } else {
        dec
    };
    let plain = pane.force_plain
        || pane
            .lines
            .iter()
            .all(|l| is_non_renderable_md_line(&l.content));
    if plain {
        let decoration = active_dec(LeafTarget {
            kind: MarkdownLeafKind::Paragraph,
            side: pane.side,
            range: primary_range,
            old_range: None,
        });
        let pre_view = match decoration {
            Some(LeafDecoration {
                action,
                below,
                extra_class,
            }) => {
                let wrap_cls = merge_leaf_class("md-leaf-wrap", extra_class);
                view! {
                    <>
                        <div class=wrap_cls>
                            <pre class="md-plain-def">{joined.trim().to_owned()}</pre>
                            {action.map(|a| view! { <span class="md-leaf-action">{a}</span> })}
                        </div>
                        {below.map(|render_below| {
                            move || {
                                render_below()
                                    .map(|content| view! { <div class="md-leaf-below">{content}</div> })
                            }
                        })}
                    </>
                }
                .into_any()
            }
            None => view! {
                <pre class="md-plain-def">{joined.trim().to_owned()}</pre>
            }
            .into_any(),
        };
        view! {
            <div
                class=cls
                data-md-line=block_attrs.start
                data-md-line-end=block_attrs.end
            >
                {pre_view}
            </div>
        }
        .into_any()
    } else {
        view! {
            <div
                class=cls
                data-md-line=block_attrs.start
                data-md-line-end=block_attrs.end
            >
                <div class="md-rendered">
                    {render_markdown_annotated(AnnotatedTableRender {
                        markdown: &joined,
                        line_numbers: &primary_nums,
                        old_line_numbers: None,
                        side: pane.side,
                        options: render_options,
                        decorator: Some(active_dec.clone()),
                        emit_line_attrs: pane.emit_line_attrs,
                    })}
                </div>
            </div>
        }
        .into_any()
    }
}

fn render_split_preview(
    rows: Vec<SplitPreviewRow>,
    render_options: &RenderOptions,
    dec: &LeafDecorator,
    ctx_old_dec: &LeafDecorator,
) -> AnyView {
    let show_header = !rows.is_empty();
    let rendered_rows = rows
        .into_iter()
        .map(|row| match row {
            SplitPreviewRow::Markdown { left, right } => {
                let left_view = match left {
                    Some(pane) => view! {
                        <div class="md-split-cell md-split-cell--before">
                            {render_split_markdown_pane(pane, render_options, dec, ctx_old_dec)}
                        </div>
                    }
                    .into_any(),
                    None => view! {
                        <div class="md-split-cell md-split-cell--before md-split-cell--empty"></div>
                    }
                    .into_any(),
                };
                let right_view = match right {
                    Some(pane) => view! {
                        <div class="md-split-cell md-split-cell--after">
                            {render_split_markdown_pane(pane, render_options, dec, ctx_old_dec)}
                        </div>
                    }
                    .into_any(),
                    None => view! {
                        <div class="md-split-cell md-split-cell--after md-split-cell--empty"></div>
                    }
                    .into_any(),
                };
                view! {
                    <div class="md-split-row">
                        {left_view}
                        {right_view}
                    </div>
                }
                .into_any()
            }
            SplitPreviewRow::Code {
                lang,
                rows: code_rows,
                line_range,
            } => {
                let block_attrs = SourceLineAttrs::from_range(line_range);
                let mut old_highlighter = CodeHighlighter::new(lang.as_deref());
                let mut new_highlighter = CodeHighlighter::new(lang.as_deref());
                let rendered_code_rows = code_rows
                    .into_iter()
                    .map(|pair| {
                        let has_right = pair.right.is_some();
                        let left_cell = match pair.left {
                            Some(line) => {
                                let params = SplitCodeCellParams {
                                    side: AnnotationSide::Old,
                                    emit_line_attrs: !has_right,
                                    dec,
                                    ctx_old_dec,
                                };
                                let inner = render_split_code_cell(
                                    line,
                                    &mut old_highlighter,
                                    &params,
                                );
                                view! {
                                    <div class="md-split-code-cell md-split-code-cell--before">
                                        {inner}
                                    </div>
                                }
                                .into_any()
                            }
                            None => view! {
                                <div class="md-split-code-cell md-split-code-cell--before md-split-cell--empty"></div>
                            }
                            .into_any(),
                        };
                        let right_cell = match pair.right {
                            Some(line) => {
                                let params = SplitCodeCellParams {
                                    side: AnnotationSide::New,
                                    emit_line_attrs: true,
                                    dec,
                                    ctx_old_dec,
                                };
                                let inner = render_split_code_cell(
                                    line,
                                    &mut new_highlighter,
                                    &params,
                                );
                                view! {
                                    <div class="md-split-code-cell md-split-code-cell--after">
                                        {inner}
                                    </div>
                                }
                                .into_any()
                            }
                            None => view! {
                                <div class="md-split-code-cell md-split-code-cell--after md-split-cell--empty"></div>
                            }
                            .into_any(),
                        };
                        view! {
                            <div class="md-split-code-row">
                                {left_cell}
                                {right_cell}
                            </div>
                        }
                    })
                    .collect_view();
                view! {
                    <div class="md-split-span-full">
                        <div
                            class="md-diff-block md-diff-block--code"
                            data-md-line=block_attrs.start
                            data-md-line-end=block_attrs.end
                        >
                            <div class="md-diff-code-box md-diff-code-box--split">
                                {lang.map(|l| view! { <div class="md-code-lang">{l}</div> })}
                                {rendered_code_rows}
                            </div>
                        </div>
                    </div>
                }
                .into_any()
            }
            SplitPreviewRow::MermaidDiff {
                old_source,
                new_source,
                diff_lines,
                old_line_range,
                new_line_range,
            } => view! {
                <div class="md-split-span-full">
                    <MermaidDiffBlock
                        old_source=old_source
                        new_source=new_source
                        diff_lines=diff_lines
                        old_line_range=old_line_range
                        new_line_range=new_line_range
                        decorator=Some(dec.clone())
                    />
                </div>
            }
            .into_any(),
            SplitPreviewRow::MermaidMirrored {
                source,
                old_line_range,
                new_line_range,
            } => view! {
                <div class="md-split-row">
                    <div class="md-split-cell md-split-cell--before">
                        <MermaidDiagramBlock
                            source=source.clone()
                            line_range=old_line_range
                            side=AnnotationSide::Old
                            decorator=Some(ctx_old_dec.clone())
                            emit_line_attrs=false
                        />
                    </div>
                    <div class="md-split-cell md-split-cell--after">
                        <MermaidDiagramBlock
                            source=source
                            line_range=new_line_range
                            side=AnnotationSide::New
                            decorator=Some(dec.clone())
                            emit_line_attrs=true
                        />
                    </div>
                </div>
            }
            .into_any(),
            SplitPreviewRow::MermaidSingle {
                side,
                source,
                diff_status,
                line_range,
            } => {
                let diagram = view! {
                    <MermaidDiagramBlock
                        source=source
                        diff_status=diff_status
                        line_range=line_range
                        side=side
                        decorator=Some(dec.clone())
                        emit_line_attrs=true
                    />
                };
                match side {
                    AnnotationSide::Old => view! {
                        <div class="md-split-row">
                            <div class="md-split-cell md-split-cell--before">{diagram}</div>
                            <div class="md-split-cell md-split-cell--after md-split-cell--empty"></div>
                        </div>
                    }
                    .into_any(),
                    AnnotationSide::New => view! {
                        <div class="md-split-row">
                            <div class="md-split-cell md-split-cell--before md-split-cell--empty"></div>
                            <div class="md-split-cell md-split-cell--after">{diagram}</div>
                        </div>
                    }
                    .into_any(),
                }
            }
            SplitPreviewRow::Table {
                mode,
                line_range,
                placement,
            } => match placement {
                SplitTablePlacement::FullWidth => view! {
                    <div class="md-split-span-full">
                        <TableDiffBlock
                            mode=mode
                            options=render_options.clone()
                            decorator=Some(dec.clone())
                            context_old_decorator=Some(ctx_old_dec.clone())
                            split_layout=TableSplitLayout::SideBySide
                            line_range=line_range
                        />
                    </div>
                }
                .into_any(),
                SplitTablePlacement::LeftOnly => view! {
                    <div class="md-split-row">
                        <div class="md-split-cell md-split-cell--before">
                            <TableDiffBlock
                                mode=mode
                                options=render_options.clone()
                                decorator=Some(dec.clone())
                                line_range=line_range
                            />
                        </div>
                        <div class="md-split-cell md-split-cell--after md-split-cell--empty"></div>
                    </div>
                }
                .into_any(),
                SplitTablePlacement::RightOnly => view! {
                    <div class="md-split-row">
                        <div class="md-split-cell md-split-cell--before md-split-cell--empty"></div>
                        <div class="md-split-cell md-split-cell--after">
                            <TableDiffBlock
                                mode=mode
                                options=render_options.clone()
                                decorator=Some(dec.clone())
                                line_range=line_range
                            />
                        </div>
                    </div>
                }
                .into_any(),
            },
        })
        .collect_view();

    view! {
        <div class="md-split-preview">
            {show_header.then(|| view! {
                <div class="md-split-header">
                    <div class="md-split-header__cell">"Before"</div>
                    <div class="md-split-header__cell">"After"</div>
                </div>
            })}
            {rendered_rows}
        </div>
    }
    .into_any()
}

/// Interactive Markdown preview panel rendering diff blocks or full document with YAML frontmatter
/// and inline review commenting.
#[component]
pub fn MarkdownPreviewBody(
    file: Arc<DiffFile>,
    #[prop(into)] merged_chunks: Signal<Arc<Vec<MergedChunk>>>,
    base_commit: String,
    target_commit: String,
    #[prop(into)] content_mode: Signal<ContentViewMode>,
    #[prop(into)] render_mode: Signal<MarkdownRenderMode>,
    #[prop(into)] diff_mode: Signal<DiffViewMode>,
    #[prop(into)] visible_threads: Signal<Vec<JjCommentThread>>,
    active_composer: RwSignal<Option<ActiveComposer>>,
    on_create_thread: Callback<CreateThreadEvent>,
    on_reply: Callback<CommentReplyEvent>,
    on_toggle_resolve: Callback<(String, bool)>,
    #[prop(optional)] full_ready: Option<RwSignal<bool>>,
) -> impl IntoView {
    let base_content = RwSignal::new(Option::<String>::None);
    let target_content = RwSignal::new(Option::<String>::None);
    let base_doc: Memo<Option<Arc<DocStructure>>> = Memo::new(move |_| {
        base_content.with(|opt| opt.as_deref().map(|s| Arc::new(extract_doc_structure(s))))
    });
    let target_doc: Memo<Option<Arc<DocStructure>>> = Memo::new(move |_| {
        target_content.with(|opt| opt.as_deref().map(|s| Arc::new(extract_doc_structure(s))))
    });
    let loading = RwSignal::new(false);
    let fetch_error = RwSignal::new(Option::<String>::None);

    let file_status = file.status;
    let submit_old_path = comment_submit_path(&file, CommentSide::Old).to_owned();
    let submit_new_path = comment_submit_path(&file, CommentSide::New).to_owned();

    let base_commit_for_filter = base_commit.clone();
    let target_commit_for_filter = target_commit.clone();
    let filtered_threads = Memo::new(move |_| {
        let cm = content_mode.get();
        let rm = render_mode.get();
        visible_threads.with(|threads| {
            filter_markdown_threads(
                threads,
                cm,
                rm,
                file_status,
                &base_commit_for_filter,
                &target_commit_for_filter,
            )
        })
    });

    let need_base = file.status != FileStatus::Added && !base_commit.is_empty();
    let need_target = file.status != FileStatus::Deleted && !target_commit.is_empty();
    let base_path = file.old_path.clone().unwrap_or_else(|| file.path.clone());
    let target_path = file.path.clone();
    let alive = StoredValue::new_local(true);
    on_cleanup(move || {
        let _ = alive.try_set_value(false);
        if let Some(sig) = full_ready {
            let _ = sig.try_set(false);
        }
    });

    if need_base || need_target {
        loading.set(true);
        if let Some(sig) = full_ready {
            let _ = sig.try_set(false);
        }
        spawn_local(async move {
            let mut errs = Vec::new();
            if need_base {
                match api::fetch_blob_text(&base_path, &base_commit).await {
                    Ok(txt) => {
                        if !alive.try_get_value().unwrap_or(false) {
                            return;
                        }
                        let _ = base_content.try_set(Some(txt));
                    }
                    Err(err) => errs.push(err.to_string()),
                }
            }
            if !alive.try_get_value().unwrap_or(false) {
                return;
            }
            if need_target {
                match api::fetch_blob_text(&target_path, &target_commit).await {
                    Ok(txt) => {
                        if !alive.try_get_value().unwrap_or(false) {
                            return;
                        }
                        let _ = target_content.try_set(Some(txt));
                    }
                    Err(err) => errs.push(err.to_string()),
                }
            }
            if !alive.try_get_value().unwrap_or(false) {
                return;
            }
            if !errs.is_empty()
                && base_content.try_get_untracked().flatten().is_none()
                && target_content.try_get_untracked().flatten().is_none()
            {
                let _ = fetch_error.try_set(Some(errs.join("; ")));
            }
            let _ = loading.try_set(false);
            if let Some(sig) = full_ready {
                let _ = sig.try_set(true);
            }
        });
    } else if let Some(sig) = full_ready {
        let _ = sig.try_set(true);
    }

    let decorator_ctx = MarkdownDecoratorContext {
        submit_old_path,
        submit_new_path,
        base_content,
        target_content,
        merged_chunks,
        filtered_threads,
        active_composer,
        on_create_thread,
        on_reply,
        on_toggle_resolve,
    };

    view! {
        <div class="md-viewer-body">
            {move || {
                let whole = filtered_threads.with(|f| f.whole_file.clone());
                (!whole.is_empty()).then(|| view! {
                    <div class="file-threads-section md-whole-file-threads">
                        {whole.into_iter().map(|thread| {
                            view! {
                                <CommentThreadCard
                                    thread=thread
                                    on_reply=on_reply
                                    on_toggle_resolve=on_toggle_resolve
                                />
                            }
                        }).collect_view()}
                    </div>
                })
            }}
            {move || {
                if render_mode.get() == MarkdownRenderMode::Code {
                    return ().into_any();
                }

                let base = base_content.get();
                let target = target_content.get();

                if content_mode.get() == ContentViewMode::Full {
                    if loading.get() {
                        return view! { <div class="md-loading">"Loading full Markdown preview..."</div> }.into_any();
                    }
                    if let Some(err) = fetch_error.get() {
                        return view! { <div class="md-error">{err}</div> }.into_any();
                    }
                    let full_text = if file.status == FileStatus::Deleted {
                        base
                    } else {
                        target
                    };
                    let Some(doc) = full_text else {
                        return view! { <div class="md-muted">"Full preview unavailable."</div> }.into_any();
                    };
                    let full_side = if file.status == FileStatus::Deleted {
                        AnnotationSide::Old
                    } else {
                        AnnotationSide::New
                    };
                    let session = create_decorator_session(decorator_ctx.clone());
                    let view = view! {
                        <MarkdownDocument
                            content=doc
                            side=full_side
                            decorator=Some(session.decorator.clone())
                        />
                    }
                    .into_any();
                    session.finish_batch();
                    return view;
                }

                let mode = diff_mode.get();
                let raw_blocks = merged_chunks.with(|chunks| build_preview_blocks(chunks));
                let session = create_decorator_session(decorator_ctx.clone());
                let dec = session.decorator.clone();
                let ctx_old_dec = session.context_old_decorator.clone();

                let fm = render_frontmatter_for_diff(
                    base.as_deref(),
                    target.as_deref(),
                    file.status,
                    Some(dec.clone()),
                );
                let base_doc_opt = (file.status != FileStatus::Added)
                    .then(|| base_doc.get())
                    .flatten();
                let target_doc_opt = (file.status != FileStatus::Deleted)
                    .then(|| target_doc.get())
                    .flatten();
                let stripped = strip_frontmatter_blocks_with_counts(
                    raw_blocks,
                    FrontmatterStripInput {
                        base_fm_lines: base_doc_opt.as_deref().map_or(0, |d| d.frontmatter_lines),
                        target_fm_lines: target_doc_opt
                            .as_deref()
                            .map_or(0, |d| d.frontmatter_lines),
                        base_known: base_doc_opt.is_some(),
                        target_known: target_doc_opt.is_some(),
                        base_raw_lines: &fm.strip_base,
                        target_raw_lines: &fm.strip_target,
                    },
                );
                let table_pref = match mode {
                    DiffViewMode::Unified => TableDiffPreference::UnifiedWhenCompatible,
                    DiffViewMode::Split => TableDiffPreference::PreferSplit,
                };
                let render_items = build_render_items_with_context(
                    stripped,
                    base_doc_opt.as_deref(),
                    target_doc_opt.as_deref(),
                    table_pref,
                );
                let render_options = RenderOptions::default();

                if mode == DiffViewMode::Split {
                    let split_rows = pair_preview_blocks_for_split(render_items);
                    let split_body =
                        render_split_preview(split_rows, &render_options, &dec, &ctx_old_dec);
                    let preview_view = view! {
                        <div class="md-preview-stack">
                            {fm.table}
                            {split_body}
                        </div>
                    }
                    .into_any();
                    session.finish_batch();
                    return preview_view;
                }

                let render_blocks: Vec<PreviewRenderBlock> =
                    render_items.into_iter().map(|item| item.block).collect();

                let preview_view = view! {
                    <div class="md-preview-stack">
                        {fm.table}
                        {render_blocks.into_iter().map(|block| match block {
                            PreviewRenderBlock::FencedCode {
                                lang,
                                lines,
                                old_line_range,
                                new_line_range,
                                full_old_source,
                                full_new_source,
                            } => {
                                if is_mermaid_lang(lang.as_deref()) {
                                    let diff_lines: Vec<MermaidDiffLine> = lines
                                        .iter()
                                        .map(|l| MermaidDiffLine {
                                            kind: match l.kind {
                                                PreviewBlockKind::Context => {
                                                    MermaidDiffLineKind::Context
                                                }
                                                PreviewBlockKind::Add
                                                | PreviewBlockKind::Change => {
                                                    MermaidDiffLineKind::Add
                                                }
                                                PreviewBlockKind::Delete => {
                                                    MermaidDiffLineKind::Delete
                                                }
                                            },
                                            content: l.content.clone(),
                                            old_line: l.old_line,
                                            new_line: l.new_line,
                                        })
                                        .collect();
                                    let sources = reconstruct_mermaid_diff_sources(&diff_lines);
                                    let old_source = full_old_source.or(sources.old_source);
                                    let new_source = full_new_source.or(sources.new_source);
                                    let is_modified = sources.is_modified
                                        || (old_source.is_some()
                                            && new_source.is_some()
                                            && old_source != new_source);
                                    match (is_modified, old_source, new_source) {
                                        (true, Some(old_src), Some(new_src)) => {
                                            return view! {
                                                <MermaidDiffBlock
                                                    old_source=old_src
                                                    new_source=new_src
                                                    diff_lines=diff_lines
                                                    old_line_range=old_line_range
                                                    new_line_range=new_line_range
                                                    decorator=Some(dec.clone())
                                                />
                                            }
                                            .into_any();
                                        }
                                        (_, _, Some(new_src)) => {
                                            let status = diff_lines
                                                .iter()
                                                .any(|l| l.kind == MermaidDiffLineKind::Add)
                                                .then_some(MermaidDiffStatus::Added);
                                            return view! {
                                                <MermaidDiagramBlock
                                                    source=new_src
                                                    diff_status=status
                                                    line_range=new_line_range
                                                    old_line_range=old_line_range
                                                    side=AnnotationSide::New
                                                    decorator=Some(dec.clone())
                                                />
                                            }
                                            .into_any();
                                        }
                                        (_, Some(old_src), None) => {
                                            return view! {
                                                <MermaidDiagramBlock
                                                    source=old_src
                                                    diff_status=Some(MermaidDiffStatus::Deleted)
                                                    line_range=old_line_range
                                                    side=AnnotationSide::Old
                                                    decorator=Some(dec.clone())
                                                />
                                            }
                                            .into_any();
                                        }
                                        (_, None, None) => {}
                                    }
                                }

                                let block_attrs =
                                    SourceLineAttrs::from_range(new_line_range.or(old_line_range));
                                let mut highlighter = DiffCodeHighlighter::new(lang.as_deref());
                                let rendered_lines = lines
                                    .into_iter()
                                    .map(|line| {
                                        let line_attr = line.display_line().map(|n| n.to_string());
                                        let tokens = match line.kind {
                                            PreviewBlockKind::Delete => {
                                                highlighter.highlight_delete(&line.content)
                                            }
                                            PreviewBlockKind::Add | PreviewBlockKind::Change => {
                                                highlighter.highlight_add(&line.content)
                                            }
                                            PreviewBlockKind::Context => {
                                                highlighter.highlight_context(&line.content)
                                            }
                                        };
                                        let tokens_view = render_tokens_view(tokens);

                                        let (side, range, old_range) = match line.kind {
                                            PreviewBlockKind::Delete => (
                                                AnnotationSide::Old,
                                                line.old_line.map(|n| SourceLineRange::new(n, n)),
                                                None,
                                            ),
                                            PreviewBlockKind::Add | PreviewBlockKind::Change => (
                                                AnnotationSide::New,
                                                line.new_line.map(|n| SourceLineRange::new(n, n)),
                                                None,
                                            ),
                                            PreviewBlockKind::Context => (
                                                AnnotationSide::New,
                                                line.new_line.map(|n| SourceLineRange::new(n, n)),
                                                line.old_line.map(|n| SourceLineRange::new(n, n)),
                                            ),
                                        };
                                        let decoration = dec(LeafTarget {
                                            kind: MarkdownLeafKind::CodeLine,
                                            side,
                                            range,
                                            old_range,
                                        });
                                        let Some(LeafDecoration {
                                            action,
                                            below,
                                            extra_class,
                                        }) = decoration
                                        else {
                                            let cls = code_diff_line_class(line.kind);
                                            return view! {
                                                <div
                                                    class=cls
                                                    data-md-line=line_attr.clone()
                                                    data-md-line-end=line_attr
                                                >
                                                    {tokens_view}
                                                </div>
                                            }
                                            .into_any();
                                        };

                                        let line_cls = merge_leaf_class(
                                            code_diff_line_class_with_wrap(line.kind),
                                            extra_class,
                                        );
                                        view! {
                                            <>
                                                <div
                                                    class=line_cls
                                                    data-md-line=line_attr.clone()
                                                    data-md-line-end=line_attr
                                                >
                                                    {tokens_view}
                                                    {action.map(|a| view! { <span class="md-leaf-action">{a}</span> })}
                                                </div>
                                                {below.map(|render_below| {
                                                    move || render_below().map(|content| view! { <div class="md-leaf-below">{content}</div> })
                                                })}
                                            </>
                                        }
                                        .into_any()
                                    })
                                    .collect_view();
                                view! {
                                    <div
                                        class="md-diff-block md-diff-block--code"
                                        data-md-line=block_attrs.start
                                        data-md-line-end=block_attrs.end
                                    >
                                        <div class="md-diff-code-box">
                                            {lang.map(|l| view! { <div class="md-code-lang">{l}</div> })}
                                            {rendered_lines}
                                        </div>
                                    </div>
                                }.into_any()
                            }
                            PreviewRenderBlock::TableDiff { mode, line_range } => {
                                view! {
                                    <TableDiffBlock
                                        mode=mode
                                        options=render_options.clone()
                                        decorator=Some(dec.clone())
                                        line_range=line_range
                                    />
                                }
                                .into_any()
                            }
                            PreviewRenderBlock::Markdown {
                                kind,
                                lines,
                                force_plain,
                            } => {
                                let joined: String = lines
                                    .iter()
                                    .map(|l| l.content.as_str())
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                if joined.trim().is_empty() {
                                    return ().into_any();
                                }
                                let old_nums: Vec<Option<u32>> =
                                    lines.iter().map(|l| l.old_line).collect();
                                let new_nums: Vec<Option<u32>> =
                                    lines.iter().map(|l| l.new_line).collect();
                                let (side, primary_nums, old_nums_opt) = match kind {
                                    PreviewBlockKind::Delete => {
                                        (AnnotationSide::Old, old_nums.as_slice(), None)
                                    }
                                    PreviewBlockKind::Add | PreviewBlockKind::Change => {
                                        (AnnotationSide::New, new_nums.as_slice(), None)
                                    }
                                    PreviewBlockKind::Context => (
                                        AnnotationSide::New,
                                        new_nums.as_slice(),
                                        Some(old_nums.as_slice()),
                                    ),
                                };
                                let primary_range = range_from_line_numbers(primary_nums);
                                let old_range = old_nums_opt.and_then(range_from_line_numbers);
                                let block_attrs = SourceLineAttrs::from_range(primary_range);
                                let cls = diff_block_border_class(kind);
                                let plain = force_plain
                                    || lines
                                        .iter()
                                        .all(|l| is_non_renderable_md_line(&l.content));
                                if plain {
                                    let decoration = dec(LeafTarget {
                                        kind: MarkdownLeafKind::Paragraph,
                                        side,
                                        range: primary_range,
                                        old_range,
                                    });
                                    let pre_view = match decoration {
                                        Some(LeafDecoration {
                                            action,
                                            below,
                                            extra_class,
                                        }) => {
                                            let wrap_cls =
                                                merge_leaf_class("md-leaf-wrap", extra_class);
                                            view! {
                                                <>
                                                    <div class=wrap_cls>
                                                        <pre class="md-plain-def">{joined.trim().to_owned()}</pre>
                                                        {action.map(|a| view! { <span class="md-leaf-action">{a}</span> })}
                                                    </div>
                                                    {below.map(|render_below| {
                                                        move || render_below().map(|content| view! { <div class="md-leaf-below">{content}</div> })
                                                    })}
                                                </>
                                            }
                                            .into_any()
                                        }
                                        None => view! {
                                            <pre class="md-plain-def">{joined.trim().to_owned()}</pre>
                                        }
                                        .into_any(),
                                    };
                                    view! {
                                        <div
                                            class=cls
                                            data-md-line=block_attrs.start
                                            data-md-line-end=block_attrs.end
                                        >
                                            {pre_view}
                                        </div>
                                    }.into_any()
                                } else {
                                    view! {
                                        <div
                                            class=cls
                                            data-md-line=block_attrs.start
                                            data-md-line-end=block_attrs.end
                                        >
                                            <div class="md-rendered">
                                                {render_markdown_with_table_annotated(
                                                    &joined,
                                                    primary_nums,
                                                    old_nums_opt,
                                                    side,
                                                    &render_options,
                                                    Some(dec.clone()),
                                                )}
                                            </div>
                                        </div>
                                    }.into_any()
                                }
                            }
                        }).collect_view()}
                    </div>
                }.into_any();

                session.finish_batch();
                preview_view
            }}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::structure::build_render_blocks_with_context;
    use super::*;
    use tellit_md_render::{LineMapper, MdNode, parse_markdown};
    use tellit_types::{DiffLine, DiffLineKind};

    /// Verifies frontmatter stripping and fenced code grouping across diff lines.
    #[test]
    fn groups_fenced_code_blocks_and_strips_frontmatter_in_diff_preview() {
        let file = Arc::new(DiffFile {
            path: String::from("README.md"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 2,
            deletions: 1,
            is_generated: false,
            chunks: alloc::vec![tellit_types::DiffChunk {
                old_start: 1,
                old_lines: 6,
                new_start: 1,
                new_lines: 6,
                header: String::from("@@ -1,6 +1,6 @@"),
                lines: alloc::vec![
                    DiffLine {
                        kind: DiffLineKind::Context,
                        content: String::from("---"),
                        old_line_number: Some(1),
                        new_line_number: Some(1),
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Delete,
                        content: String::from("title: Old"),
                        old_line_number: Some(2),
                        new_line_number: None,
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Add,
                        content: String::from("title: New"),
                        old_line_number: None,
                        new_line_number: Some(2),
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Context,
                        content: String::from("---"),
                        old_line_number: Some(3),
                        new_line_number: Some(3),
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Context,
                        content: String::from("```rust"),
                        old_line_number: Some(4),
                        new_line_number: Some(4),
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Add,
                        content: String::from("let x = 1;"),
                        old_line_number: None,
                        new_line_number: Some(5),
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Context,
                        content: String::from("```"),
                        old_line_number: Some(5),
                        new_line_number: Some(6),
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                ],
                conflicts: Vec::new(),
            }],
            chunks_loaded: true,
            conflict_state: None,
        });
        let chunks = crate::components::text_diff::expanded::merge_chunks_for_file(&file, None);

        let raw = build_preview_blocks(&chunks);
        let base_fm = [
            String::from("---"),
            String::from("title: Old"),
            String::from("---"),
        ];
        let target_fm = [
            String::from("---"),
            String::from("title: New"),
            String::from("---"),
        ];
        let stripped = strip_frontmatter_blocks_with_counts(
            raw,
            FrontmatterStripInput {
                base_fm_lines: 0,
                target_fm_lines: 0,
                base_known: false,
                target_known: false,
                base_raw_lines: &base_fm,
                target_raw_lines: &target_fm,
            },
        );
        let rendered = build_render_blocks_with_context(stripped, None, None);
        assert_eq!(rendered.len(), 1);
        assert!(matches!(
            &rendered[0],
            PreviewRenderBlock::FencedCode {
                lang: Some(l),
                lines,
                old_line_range: Some(SourceLineRange { start: 4, end: 5 }),
                new_line_range: Some(SourceLineRange { start: 4, end: 6 }),
                ..
            } if l == "rust" && lines.len() == 1 && lines[0].kind == PreviewBlockKind::Add && lines[0].new_line == Some(5)
        ));
    }

    /// Verifies modified fenced code blocks keep shifted old and new line spans strictly separate.
    #[test]
    fn fenced_code_blocks_keep_old_and_new_line_ranges_separate() {
        let mk =
            |kind: DiffLineKind, content: &str, old_n: Option<u32>, new_n: Option<u32>| DiffLine {
                kind,
                content: String::from(content),
                old_line_number: old_n,
                new_line_number: new_n,
                syntax_spans: Vec::new(),
                word_diff: Vec::new(),
            };
        let file = Arc::new(DiffFile {
            path: String::from("DIAGRAM.md"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 1,
            is_generated: false,
            chunks: alloc::vec![tellit_types::DiffChunk {
                old_start: 10,
                old_lines: 4,
                new_start: 40,
                new_lines: 4,
                header: String::from("@@ -10,4 +40,4 @@"),
                lines: alloc::vec![
                    mk(DiffLineKind::Context, "```mermaid", Some(10), Some(40)),
                    mk(DiffLineKind::Context, "flowchart TD", Some(11), Some(41)),
                    mk(DiffLineKind::Delete, "  A --> B", Some(12), None),
                    mk(DiffLineKind::Add, "  A --> C", None, Some(42)),
                    mk(DiffLineKind::Context, "```", Some(13), Some(43)),
                ],
                conflicts: Vec::new(),
            }],
            chunks_loaded: true,
            conflict_state: None,
        });
        let chunks = crate::components::text_diff::expanded::merge_chunks_for_file(&file, None);
        let rendered = build_render_blocks_with_context(build_preview_blocks(&chunks), None, None);
        assert_eq!(rendered.len(), 1);
        assert!(matches!(
            &rendered[0],
            PreviewRenderBlock::FencedCode {
                lang: Some(l),
                old_line_range: Some(SourceLineRange { start: 10, end: 13 }),
                new_line_range: Some(SourceLineRange { start: 40, end: 43 }),
                ..
            } if l == "mermaid"
        ));
    }

    /// Verifies preview blocks split at chunk boundaries and preserve old and new line numbers.
    #[test]
    fn preview_blocks_split_at_chunk_boundaries_and_preserve_old_and_new_lines() {
        let mk =
            |kind: DiffLineKind, content: &str, old_n: Option<u32>, new_n: Option<u32>| DiffLine {
                kind,
                content: String::from(content),
                old_line_number: old_n,
                new_line_number: new_n,
                syntax_spans: Vec::new(),
                word_diff: Vec::new(),
            };
        let file = Arc::new(DiffFile {
            path: String::from("GUIDE.md"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 1,
            is_generated: false,
            chunks: alloc::vec![
                tellit_types::DiffChunk {
                    old_start: 10,
                    old_lines: 2,
                    new_start: 10,
                    new_lines: 1,
                    header: String::from("@@ -10,2 +10,1 @@"),
                    lines: alloc::vec![
                        mk(DiffLineKind::Context, "Chunk 1 context", Some(10), Some(10)),
                        mk(DiffLineKind::Delete, "Deleted paragraph", Some(11), None),
                    ],
                    conflicts: Vec::new(),
                },
                tellit_types::DiffChunk {
                    old_start: 50,
                    old_lines: 1,
                    new_start: 49,
                    new_lines: 2,
                    header: String::from("@@ -50,1 +49,2 @@"),
                    lines: alloc::vec![
                        mk(DiffLineKind::Context, "Chunk 2 context", Some(50), Some(49)),
                        mk(DiffLineKind::Add, "Added paragraph", None, Some(50)),
                    ],
                    conflicts: Vec::new(),
                },
            ],
            chunks_loaded: true,
            conflict_state: None,
        });
        let chunks = crate::components::text_diff::expanded::merge_chunks_for_file(&file, None);
        let blocks = build_preview_blocks(&chunks);
        // Chunks never merge across the hidden gap between line 11 and line 49.
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0].chunk_index, 0);
        assert_eq!(blocks[1].chunk_index, 0);
        assert_eq!(blocks[2].chunk_index, 1);
        assert_eq!(blocks[3].chunk_index, 1);

        let rendered = build_render_blocks_with_context(blocks, None, None);
        assert_eq!(rendered.len(), 4);

        // Deleted block preserves old_line (11) with new_line == None.
        let PreviewRenderBlock::Markdown {
            lines: del_lines, ..
        } = &rendered[1]
        else {
            panic!("expected deleted markdown block");
        };
        let del_nums: Vec<Option<u32>> = del_lines.iter().map(|l| l.old_line).collect();
        assert_eq!(del_nums, vec![Some(11)]);
        let del_nodes = parse_markdown("Deleted paragraph", LineMapper::Table(&del_nums), false);
        assert!(matches!(
            del_nodes[0],
            MdNode::Paragraph {
                line_range: Some(SourceLineRange { start: 11, end: 11 }),
                ..
            }
        ));

        // Second chunk preserves its exact new line numbers (49 and 50).
        let PreviewRenderBlock::Markdown {
            lines: add_lines, ..
        } = &rendered[3]
        else {
            panic!("expected added markdown block");
        };
        assert_eq!(add_lines[0].new_line, Some(50));
    }
}
