//! Inline review comment composers, thread cards, unresolved jump menu, and drawer sidebar.

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use leptos::ev;
use leptos::prelude::*;
use tellit_md_render::{LineMapper, MdNode, RenderOptions, parse_markdown, render_markdown_nodes};
use tellit_types::JjCommentThread;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Element, HtmlInputElement, HtmlTextAreaElement, KeyboardEvent, Node};

use crate::api;
use crate::state::{self, BodySegment};

/// Payload emitted when a user submits a comment composer form.
#[derive(Clone)]
pub struct CommentSubmitEvent {
    /// Trimmed Markdown comment body.
    pub body: String,
    /// Completion callback invoked with `Ok(())` on success or an error string on failure.
    pub on_done: Callback<Result<(), String>>,
}

/// Payload emitted when a user submits a reply inside an existing [`CommentThreadCard`].
#[derive(Clone)]
pub struct CommentReplyEvent {
    /// Target review thread UUID.
    pub thread_id: String,
    /// Trimmed reply body.
    pub body: String,
    /// Completion callback invoked with `Ok(())` on success or an error string on failure.
    pub on_done: Callback<Result<(), String>>,
}

const INTERACTIVE_DESCENDANT_SELECTOR: &str = "a, button, input, summary, label, select, textarea";

/// Parses comment prose as GFM Markdown without frontmatter stripping, line attributes, or heading IDs.
fn parse_comment_markdown(text: &str) -> Vec<MdNode> {
    parse_markdown(text, LineMapper::Table(&[]), false)
}

fn should_ignore_card_jump(
    has_interactive_ancestor: bool,
    has_non_collapsed_selection: bool,
) -> bool {
    has_interactive_ancestor || has_non_collapsed_selection
}

fn event_targets_interactive_descendant(ev: &ev::MouseEvent) -> bool {
    let Some(target) = ev.target() else {
        return false;
    };
    let element = target
        .dyn_ref::<Element>()
        .cloned()
        .or_else(|| target.dyn_ref::<Node>().and_then(Node::parent_element));
    element.is_some_and(|el| {
        el.closest(INTERACTIVE_DESCENDANT_SELECTOR)
            .ok()
            .flatten()
            .is_some()
    })
}

fn window_has_non_collapsed_selection() -> bool {
    web_sys::window()
        .and_then(|w| w.get_selection().ok().flatten())
        .is_some_and(|sel| !sel.is_collapsed())
}

#[component]
fn CommentBodyView(
    body: String,
    #[prop(default = None)] original_code: Option<String>,
) -> impl IntoView {
    let segments = state::parse_body_segments(&body);
    let orig_lines: Vec<String> = original_code
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|code| code.lines().map(str::to_owned).collect())
        .unwrap_or_default();

    view! {
        <div class="comment-body">
            {segments.into_iter().map(|seg| match seg {
                BodySegment::Text(text) => {
                    let rendered = render_markdown_nodes(
                        parse_comment_markdown(&text),
                        &RenderOptions::default(),
                    );
                    view! {
                        <div class="comment-body__md">{rendered}</div>
                    }.into_any()
                }
                BodySegment::Suggestion(suggested) => {
                    let orig = orig_lines.clone();
                    let sugg_lines: Vec<String> = suggested.lines().map(str::to_owned).collect();
                    view! {
                        <div class="suggestion-block">
                            <div class="suggestion-block__header">"Suggested change"</div>
                            <div class="suggestion-block__code">
                                {orig.into_iter().map(|line| view! {
                                    <div class="suggestion-line suggestion-line--del">
                                        <span class="suggestion-line__sigil">"-"</span>
                                        <code>{line}</code>
                                    </div>
                                }).collect_view()}
                                {sugg_lines.into_iter().map(|line| view! {
                                    <div class="suggestion-line suggestion-line--add">
                                        <span class="suggestion-line__sigil">"+"</span>
                                        <code>{line}</code>
                                    </div>
                                }).collect_view()}
                            </div>
                        </div>
                    }.into_any()
                }
            }).collect_view()}
        </div>
    }
}

/// Inline comment or reply composer supporting suggestion insertion and `Cmd/Ctrl+Enter` submit.
#[component]
pub fn CommentComposer(
    #[prop(into)] title: String,
    #[prop(default = "Submit")] submit_label: &'static str,
    #[prop(default = "Leave a comment...")] placeholder: &'static str,
    #[prop(default = None)] selected_code: Option<String>,
    #[prop(default = false)] embedded: bool,
    #[prop(default = true)] autofocus: bool,
    on_submit: Callback<CommentSubmitEvent>,
    on_cancel: Callback<()>,
) -> impl IntoView {
    let draft = RwSignal::new(String::new());
    let submitting = RwSignal::new(false);
    let submit_error = RwSignal::new(Option::<String>::None);
    let selected_code_for_suggest = selected_code.clone();
    let textarea_ref = NodeRef::<leptos::html::Textarea>::new();
    let focused_once = StoredValue::new_local(false);

    // Focus once on mount after the triggering click/keydown finishes so typing starts immediately
    // without stealing focus on later reactive updates.
    Effect::new(move |_| {
        if !autofocus || focused_once.get_value() {
            return;
        }
        if let Some(el) = textarea_ref.get() {
            focused_once.set_value(true);
            leptos::task::spawn_local(async move {
                let _ = JsFuture::from(js_sys::Promise::resolve(&JsValue::UNDEFINED)).await;
                if el.is_connected() {
                    let _ = el.focus();
                }
            });
        }
    });

    let trigger_submit = move || {
        if submitting.get_untracked() {
            return;
        }
        let body = draft.get_untracked().trim().to_string();
        if body.is_empty() {
            return;
        }
        submit_error.set(None);
        submitting.set(true);
        on_submit.run(CommentSubmitEvent {
            body,
            on_done: Callback::new(move |res: Result<(), String>| {
                submitting.try_set(false);
                match res {
                    Ok(()) => {
                        let _ = draft.try_set(String::new());
                    }
                    Err(err) => {
                        let _ = submit_error.try_set(Some(err));
                    }
                }
            }),
        });
    };

    let form_class = if embedded {
        "comment-form comment-form--embedded"
    } else {
        "comment-form"
    };

    view! {
        <form
            class=form_class
            on:submit=move |ev: ev::SubmitEvent| {
                ev.prevent_default();
                ev.stop_propagation();
                trigger_submit();
            }
            on:click=move |ev| ev.stop_propagation()
        >
            <div class="comment-form__header">
                <span class="comment-form__title">{title}</span>
                {selected_code_for_suggest.filter(|s| !s.is_empty()).map(|code| {
                    view! {
                        <button
                            type="button"
                            class="btn btn--ghost btn--xs"
                            title="Insert code suggestion block"
                            on:click=move |_| {
                                let snippet = alloc::format!("```suggestion\n{code}\n```");
                                draft.update(|cur| {
                                    if !cur.trim().is_empty() {
                                        cur.push_str("\n\n");
                                    }
                                    cur.push_str(&snippet);
                                });
                                if let Some(el) = textarea_ref.get_untracked() {
                                    let _ = el.focus();
                                }
                            }
                        >
                            "+ Suggestion"
                        </button>
                    }
                })}
            </div>

            <textarea
                node_ref=textarea_ref
                class="comment-form__textarea"
                rows=3
                placeholder=placeholder
                prop:value=move || draft.get()
                prop:disabled=move || submitting.get()
                on:input=move |ev| {
                    if let Some(target) = ev.target()
                        && let Ok(textarea) = target.dyn_into::<HtmlTextAreaElement>()
                    {
                        draft.set(textarea.value());
                        if submit_error.get_untracked().is_some() {
                            submit_error.set(None);
                        }
                    }
                }
                on:keydown=move |ev: KeyboardEvent| {
                    if ev.key() == "Enter" && (ev.meta_key() || ev.ctrl_key()) {
                        ev.prevent_default();
                        trigger_submit();
                    } else if ev.key() == "Escape" {
                        ev.prevent_default();
                        ev.stop_propagation();
                        on_cancel.run(());
                    }
                }
            ></textarea>

            {move || submit_error.get().map(|err| view! {
                <div class="inline-error">{err}</div>
            })}

            <div class="comment-form__actions">
                <span class="muted-label">"Ctrl/Cmd+Enter to submit"</span>
                <div class="comment-form__buttons">
                    <button
                        type="button"
                        class="btn btn--ghost"
                        prop:disabled=move || submitting.get()
                        on:click=move |_| on_cancel.run(())
                    >
                        "Cancel"
                    </button>
                    <button
                        type="submit"
                        class="btn btn--accent-sm"
                        prop:disabled=move || submitting.get() || draft.get().trim().is_empty()
                    >
                        {move || if submitting.get() { "Saving..." } else { submit_label }}
                    </button>
                </div>
            </div>
        </form>
    }
}

/// Interactive review thread card displaying root message, replies, resolve toggle, and prompt copy.
#[component]
pub fn CommentThreadCard(
    thread: JjCommentThread,
    #[prop(default = None)] code_snippet: Option<String>,
    on_reply: Callback<CommentReplyEvent>,
    on_toggle_resolve: Callback<(String, bool)>,
    #[prop(default = None)] on_jump: Option<Callback<JjCommentThread>>,
) -> impl IntoView {
    let collapsed = RwSignal::new(false);
    let replying = RwSignal::new(false);
    let copied = RwSignal::new(false);

    let thread_id = thread.id.clone();
    // Only inline thread cards carry the scroll target ID so drawer cards never collide with them.
    let dom_id = on_jump
        .is_none()
        .then(|| state::thread_element_id(&thread_id));
    let location = state::format_thread_location(&thread);
    let is_resolved = thread.resolved;
    let comments = thread.comments.clone();
    let msg_count = comments.len();
    let preview_line = comments
        .first()
        .and_then(|c| c.lines().next())
        .unwrap_or("")
        .to_owned();

    let thread_for_copy = thread.clone();
    let snippet_for_copy = code_snippet.clone();
    let thread_for_jump = thread.clone();

    let card_class = if is_resolved {
        "thread-card thread-card--resolved"
    } else {
        "thread-card thread-card--unresolved"
    };

    let tid_resolve = thread_id.clone();
    let tid_reply = thread_id;

    view! {
        <div
            id=dom_id
            class={if on_jump.is_some() {
                alloc::format!("{card_class} thread-card--clickable")
            } else {
                String::from(card_class)
            }}
            on:click=move |ev| {
                if let Some(ref jump) = on_jump {
                    if should_ignore_card_jump(
                        event_targets_interactive_descendant(&ev),
                        window_has_non_collapsed_selection(),
                    ) {
                        return;
                    }
                    jump.run(thread_for_jump.clone());
                }
            }
        >
            <div class="thread-card__header">
                <div class="thread-card__meta">
                    <button
                        type="button"
                        class="icon-btn"
                        title=move || if collapsed.get() { "Expand thread" } else { "Collapse thread" }
                        on:click=move |ev| {
                            ev.stop_propagation();
                            collapsed.update(|v| *v = !*v);
                        }
                    >
                        {move || if collapsed.get() { "▸" } else { "▾" }}
                    </button>
                    <span class={if is_resolved {
                        "thread-loc thread-loc--resolved"
                    } else {
                        "thread-loc thread-loc--unresolved"
                    }}>
                        {location}
                    </span>
                    {is_resolved.then(|| view! {
                        <span class="pill-tag pill-tag--ok">"Resolved"</span>
                    })}
                    {move || collapsed.get().then(|| {
                        let preview = preview_line.clone();
                        view! {
                            <span class="thread-card__collapsed-preview">
                                {alloc::format!("{preview} ({msg_count})")}
                            </span>
                        }
                    })}
                </div>

                <div class="thread-card__controls" on:click=move |ev| ev.stop_propagation()>
                    <button
                        type="button"
                        class="btn btn--ghost btn--xs"
                        title="Copy thread prompt for AI agent"
                        on:click=move |_| {
                            let prompt = state::format_thread_prompt(
                                &thread_for_copy,
                                snippet_for_copy.as_deref(),
                            );
                            leptos::task::spawn_local(async move {
                                if api::copy_to_clipboard(&prompt).await.is_ok() {
                                    let _ = copied.try_set(true);
                                    schedule_flag_reset(copied, 1500);
                                }
                            });
                        }
                    >
                        {move || if copied.get() { "Copied!" } else { "Copy Prompt" }}
                    </button>

                    <button
                        type="button"
                        class={if is_resolved {
                            "btn btn--ghost btn--xs"
                        } else {
                            "btn btn--xs"
                        }}
                        title={if is_resolved { "Reopen thread" } else { "Resolve thread" }}
                        on:click=move |ev| {
                            ev.stop_propagation();
                            on_toggle_resolve.run((tid_resolve.clone(), is_resolved));
                        }
                    >
                        {if is_resolved { "Reopen" } else { "Resolve" }}
                    </button>
                </div>
            </div>

            {move || (!collapsed.get()).then(|| {
                let items = comments.clone();
                let root_snippet = code_snippet.clone();
                let tid = tid_reply.clone();
                view! {
                    <div class="thread-card__messages">
                        {items.into_iter().enumerate().map(|(idx, body)| {
                            let is_root = idx == 0;
                            let snippet = is_root.then(|| root_snippet.clone()).flatten();
                            view! {
                                <div class={if is_root {
                                    "thread-msg thread-msg--root"
                                } else {
                                    "thread-msg thread-msg--reply"
                                }}>
                                    {(!is_root).then(|| view! {
                                        <div class="thread-msg__label">{alloc::format!("Reply {idx}")}</div>
                                    })}
                                    <CommentBodyView body=body original_code=snippet />
                                </div>
                            }
                        }).collect_view()}

                        <div class="thread-card__reply-box" on:click=move |ev| ev.stop_propagation()>
                            {move || if replying.get() {
                                let tid_submit = tid.clone();
                                view! {
                                    <CommentComposer
                                        title="Reply to thread"
                                        submit_label="Reply"
                                        placeholder="Write a reply..."
                                        embedded=true
                                        on_submit=Callback::new(move |evt: CommentSubmitEvent| {
                                            let on_done = evt.on_done;
                                            let wrapped_done = Callback::new(move |res: Result<(), String>| {
                                                if res.is_ok() {
                                                    let _ = replying.try_set(false);
                                                }
                                                on_done.run(res);
                                            });
                                            on_reply.run(CommentReplyEvent {
                                                thread_id: tid_submit.clone(),
                                                body: evt.body,
                                                on_done: wrapped_done,
                                            });
                                        })
                                        on_cancel=Callback::new(move |()| replying.set(false))
                                    />
                                }.into_any()
                            } else {
                                view! {
                                    <button
                                        type="button"
                                        class="reply-trigger-btn"
                                        on:click=move |_| replying.set(true)
                                    >
                                        "Write a reply..."
                                    </button>
                                }.into_any()
                            }}
                        </div>
                    </div>
                }
            })}
        </div>
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrawerFilter {
    All,
    Open,
    Resolved,
}

/// Collapsible right-hand drawer listing all review threads with filtering and prompt copy.
#[component]
pub fn CommentsDrawer(
    #[prop(into)] is_open: Signal<bool>,
    #[prop(into)] threads: Signal<Vec<JjCommentThread>>,
    #[prop(into)] show_resolved_inline: Signal<bool>,
    #[prop(into)] target_commit_id: Signal<String>,
    #[prop(into)] base_commit_id: Signal<String>,
    on_close: Callback<()>,
    on_toggle_show_resolved_inline: Callback<bool>,
    on_jump_to_thread: Callback<JjCommentThread>,
    on_reply: Callback<CommentReplyEvent>,
    on_toggle_resolve: Callback<(String, bool)>,
) -> impl IntoView {
    let filter = RwSignal::new(DrawerFilter::All);
    let copied_all = RwSignal::new(false);

    let sorted_threads = Memo::new(move |_| sort_threads_for_drawer(&threads.get()));

    move || {
        is_open.get().then(|| {
            let all = sorted_threads.get();
            let total_count = all.len();
            let open_count = all.iter().filter(|t| !t.resolved).count();
            let resolved_count = total_count.saturating_sub(open_count);
            let active_filter = filter.get();

            let visible: Vec<JjCommentThread> = all
                .iter()
                .filter(|t| match active_filter {
                    DrawerFilter::All => true,
                    DrawerFilter::Open => !t.resolved,
                    DrawerFilter::Resolved => t.resolved,
                })
                .cloned()
                .collect();

            view! {
                <aside class="comments-drawer" aria-label="Comments panel">
                    <div class="comments-drawer__header">
                        <div class="comments-drawer__title">
                            <span>"Comments"</span>
                            <span class="muted-label">{alloc::format!("({total_count})")}</span>
                            {(open_count > 0).then(|| view! {
                                <span class="pill-tag pill-tag--warn">
                                    {alloc::format!("{open_count} open")}
                                </span>
                            })}
                        </div>
                        <div class="comments-drawer__actions">
                            {(total_count > 0).then(|| view! {
                                <button
                                    type="button"
                                    class="btn btn--ghost btn--xs"
                                    title="Copy all comments prompt for AI agent"
                                    on:click=move |_| {
                                        let prompt = state::format_all_comments_prompt(
                                            &threads.get_untracked(),
                                            &target_commit_id.get_untracked(),
                                            &base_commit_id.get_untracked(),
                                        );
                                        leptos::task::spawn_local(async move {
                                            if api::copy_to_clipboard(&prompt).await.is_ok() {
                                                let _ = copied_all.try_set(true);
                                                schedule_flag_reset(copied_all, 1500);
                                            }
                                        });
                                    }
                                >
                                    {move || if copied_all.get() { "Copied!" } else { "Copy All" }}
                                </button>
                            })}
                            <button
                                type="button"
                                class="icon-btn"
                                title="Close comments panel"
                                aria-label="Close comments panel"
                                on:click=move |_| on_close.run(())
                            >
                                "×"
                            </button>
                        </div>
                    </div>

                    <div class="comments-drawer__filters">
                        <div class="segmented">
                            <button
                                type="button"
                                class={if active_filter == DrawerFilter::All {
                                    "segmented__btn segmented__btn--active"
                                } else {
                                    "segmented__btn"
                                }}
                                on:click=move |_| filter.set(DrawerFilter::All)
                            >
                                {alloc::format!("All ({total_count})")}
                            </button>
                            <button
                                type="button"
                                class={if active_filter == DrawerFilter::Open {
                                    "segmented__btn segmented__btn--active"
                                } else {
                                    "segmented__btn"
                                }}
                                on:click=move |_| filter.set(DrawerFilter::Open)
                            >
                                {alloc::format!("Open ({open_count})")}
                            </button>
                            <button
                                type="button"
                                class={if active_filter == DrawerFilter::Resolved {
                                    "segmented__btn segmented__btn--active"
                                } else {
                                    "segmented__btn"
                                }}
                                on:click=move |_| filter.set(DrawerFilter::Resolved)
                            >
                                {alloc::format!("Resolved ({resolved_count})")}
                            </button>
                        </div>
                        <label
                            class="viewed-toggle"
                            title="Show resolved comments written on the compared base or head commit inline"
                        >
                            <input
                                type="checkbox"
                                prop:checked=move || show_resolved_inline.get()
                                on:change=move |ev| {
                                    if let Some(target) = ev.target()
                                        && let Ok(input) = target.dyn_into::<HtmlInputElement>()
                                    {
                                        on_toggle_show_resolved_inline.run(input.checked());
                                    }
                                }
                            />
                            <span>"Show resolved in diff"</span>
                        </label>
                    </div>

                    <div class="comments-drawer__list">
                        {if visible.is_empty() {
                            view! {
                                <div class="empty-inline-note">
                                    {if total_count == 0 {
                                        "No comments on this revision yet."
                                    } else {
                                        "No comments match the active filter."
                                    }}
                                </div>
                            }.into_any()
                        } else {
                            visible.into_iter().map(|thread| {
                                view! {
                                    <CommentThreadCard
                                        thread=thread
                                        on_reply=on_reply
                                        on_toggle_resolve=on_toggle_resolve
                                        on_jump=Some(on_jump_to_thread)
                                    />
                                }
                            }).collect_view().into_any()
                        }}
                    </div>
                </aside>
            }
        })
    }
}

const COMMENTS_DROPDOWN_WIDTH_PX: f64 = 340.0;
const COMMENTS_DROPDOWN_VIEWPORT_MARGIN_PX: f64 = 12.0;
const MAX_COMMENT_PREVIEW_CHARS: usize = 240;

#[derive(Debug, Clone, Copy, PartialEq)]
struct PopoverClampInput {
    anchor_left: f64,
    anchor_right: f64,
    viewport_width: f64,
    preferred_width: f64,
    viewport_margin: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PopoverHorizontalLayout {
    width: f64,
    left_offset: f64,
}

fn compute_clamped_popover_layout(input: PopoverClampInput) -> PopoverHorizontalLayout {
    let margin = input.viewport_margin.max(0.0);
    let max_width = (input.viewport_width - 2.0 * margin).max(0.0);
    let width = input.preferred_width.min(max_width).max(0.0);
    let desired_left = input.anchor_right - width;
    let max_left = (input.viewport_width - margin - width).max(margin);
    let clamped_left = desired_left.clamp(margin, max_left);
    PopoverHorizontalLayout {
        width,
        left_offset: clamped_left - input.anchor_left,
    }
}

fn measure_comments_popover_layout(
    anchor_ref: NodeRef<leptos::html::Div>,
) -> Option<PopoverHorizontalLayout> {
    let el = anchor_ref.get_untracked()?;
    let window = web_sys::window()?;
    let viewport_width = window.inner_width().ok()?.as_f64()?;
    if !viewport_width.is_finite() || viewport_width <= 0.0 {
        return None;
    }
    let rect = el.get_bounding_client_rect();
    Some(compute_clamped_popover_layout(PopoverClampInput {
        anchor_left: rect.left(),
        anchor_right: rect.right(),
        viewport_width,
        preferred_width: COMMENTS_DROPDOWN_WIDTH_PX,
        viewport_margin: COMMENTS_DROPDOWN_VIEWPORT_MARGIN_PX,
    }))
}

fn format_comment_preview(body: &str) -> String {
    let mut out = String::new();
    let mut chars_written = 0usize;
    let mut truncated = false;

    for word in body.split_whitespace() {
        if !out.is_empty() {
            if chars_written >= MAX_COMMENT_PREVIEW_CHARS {
                truncated = true;
                break;
            }
            out.push(' ');
            chars_written += 1;
        }
        for ch in word.chars() {
            if chars_written >= MAX_COMMENT_PREVIEW_CHARS {
                truncated = true;
                break;
            }
            out.push(ch);
            chars_written += 1;
        }
        if truncated {
            break;
        }
    }
    if truncated {
        out.push_str("...");
    }
    out
}

/// Top-bar quick jump menu listing unresolved review threads for rapid navigation.
#[component]
pub fn UnresolvedJumpMenu(
    #[prop(into)] threads: Signal<Vec<JjCommentThread>>,
    on_jump_to_thread: Callback<JjCommentThread>,
    on_open_drawer: Callback<()>,
) -> impl IntoView {
    let is_open = RwSignal::new(false);
    let popover_layout = RwSignal::new(Option::<PopoverHorizontalLayout>::None);
    let anchor_ref = NodeRef::<leptos::html::Div>::new();

    let listener = window_event_listener(ev::mousedown, move |ev| {
        if !is_open.get_untracked() {
            return;
        }
        let Some(el) = anchor_ref.get_untracked() else {
            return;
        };
        let node: &Node = el.as_ref();
        let inside = ev
            .target()
            .and_then(|t| t.dyn_into::<Node>().ok())
            .is_some_and(|target| node.contains(Some(&target)));
        if !inside {
            is_open.set(false);
        }
    });
    let resize_listener = window_event_listener(ev::resize, move |_| {
        if is_open.get_untracked() {
            popover_layout.set(measure_comments_popover_layout(anchor_ref));
        }
    });
    on_cleanup(move || {
        listener.remove();
        resize_listener.remove();
    });

    view! {
        <div class="dropdown-anchor" node_ref=anchor_ref>
            <button
                type="button"
                class=move || {
                    let unresolved = threads.get().iter().filter(|t| !t.resolved).count();
                    if unresolved > 0 {
                        "btn btn--warn"
                    } else {
                        "btn btn--ghost"
                    }
                }
                title="Jump to unresolved review threads"
                on:click=move |_| {
                    let next_open = !is_open.get_untracked();
                    if next_open {
                        popover_layout.set(measure_comments_popover_layout(anchor_ref));
                    }
                    is_open.set(next_open);
                }
            >
                {move || {
                    let all = threads.get();
                    let unresolved = all.iter().filter(|t| !t.resolved).count();
                    let total = all.len();
                    if unresolved > 0 {
                        alloc::format!("{unresolved} unresolved")
                    } else if total > 0 {
                        alloc::format!("{total} resolved")
                    } else {
                        String::from("0 threads")
                    }
                }}
                <span class="chevron">"▾"</span>
            </button>

            {move || is_open.get().then(|| {
                let unresolved: Vec<JjCommentThread> = sort_threads_for_drawer(&threads.get())
                    .into_iter()
                    .filter(|t| !t.resolved)
                    .collect();

                view! {
                    <div
                        class="dropdown-popover dropdown-popover--right dropdown-popover--comments"
                        style=move || {
                            popover_layout.get().map(|layout| {
                                alloc::format!(
                                    "width: {:.1}px; left: {:.1}px; right: auto;",
                                    layout.width,
                                    layout.left_offset
                                )
                            })
                        }
                    >
                        <div class="dropdown-popover__header">
                            <span>"Unresolved Threads"</span>
                            <button
                                type="button"
                                class="btn btn--ghost btn--xs"
                                on:click=move |_| {
                                    is_open.set(false);
                                    on_open_drawer.run(());
                                }
                            >
                                "Open Comments"
                            </button>
                        </div>
                        <div class="dropdown-popover__list">
                            {if unresolved.is_empty() {
                                view! {
                                    <div class="empty-inline-note">"No unresolved threads."</div>
                                }.into_any()
                            } else {
                                unresolved.into_iter().map(|thread| {
                                    let loc = state::format_thread_location(&thread);
                                    let loc_title = loc.clone();
                                    let preview = thread
                                        .comments
                                        .first()
                                        .map(|c| format_comment_preview(c))
                                        .unwrap_or_default();
                                    let preview_title = preview.clone();
                                    let jump_thread = thread;
                                    view! {
                                        <button
                                            type="button"
                                            class="jump-thread-item"
                                            on:click=move |_| {
                                                is_open.set(false);
                                                on_jump_to_thread.run(jump_thread.clone());
                                            }
                                        >
                                            <span class="jump-thread-item__loc" title=loc_title>{loc}</span>
                                            <span class="jump-thread-item__preview" title=preview_title>{preview}</span>
                                        </button>
                                    }
                                }).collect_view().into_any()
                            }}
                        </div>
                    </div>
                }
            })}
        </div>
    }
}

/// Sorts threads with unresolved items first, then by file path, line start, and thread ID.
#[must_use]
pub fn sort_threads_for_drawer(threads: &[JjCommentThread]) -> Vec<JjCommentThread> {
    let mut sorted = threads.to_vec();
    sorted.sort_by(|a, b| {
        a.resolved
            .cmp(&b.resolved)
            .then_with(|| a.file_path.cmp(&b.file_path))
            .then_with(|| {
                let a_line = a.line_range.map_or(0, |r| r.start);
                let b_line = b.line_range.map_or(0, |r| r.start);
                a_line.cmp(&b_line)
            })
            .then_with(|| a.id.cmp(&b.id))
    });
    sorted
}

fn schedule_flag_reset(flag: RwSignal<bool>, delay_ms: i32) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, delay_ms);
    });
    leptos::task::spawn_local(async move {
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
        let _ = flag.try_set(false);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tellit_types::{CommentSide, LineRangeSpec};

    #[test]
    fn parses_prose_and_suggestion_blocks() {
        let parsed = state::parse_body_segments("Before\n```suggestion\nlet a = 2;\n```\nAfter");
        assert_eq!(
            parsed,
            vec![
                BodySegment::Text(String::from("Before")),
                BodySegment::Suggestion(String::from("let a = 2;")),
                BodySegment::Text(String::from("After")),
            ]
        );
    }

    #[test]
    fn sorts_unresolved_threads_before_resolved() {
        let resolved = JjCommentThread {
            id: String::from("1"),
            change_id: String::from("c"),
            commit_id: String::from("k1"),
            originated_commit_id: None,
            file_path: String::from("a.rs"),
            side: CommentSide::New,
            line_range: Some(LineRangeSpec { start: 1, end: 1 }),
            comments: alloc::vec![String::from("ok")],
            resolved: true,
        };
        let open = JjCommentThread {
            id: String::from("2"),
            change_id: String::from("c"),
            commit_id: String::from("k1"),
            originated_commit_id: None,
            file_path: String::from("z.rs"),
            side: CommentSide::New,
            line_range: Some(LineRangeSpec { start: 5, end: 5 }),
            comments: alloc::vec![String::from("fix")],
            resolved: false,
        };

        let sorted = sort_threads_for_drawer(&[resolved, open]);
        assert_eq!(sorted[0].id, "2");
        assert_eq!(sorted[1].id, "1");
    }

    /// Verifies comment previews collapse multi-line whitespace cleanly and bound oversized bodies
    /// on valid UTF-8 boundaries while leaving short text intact for CSS ellipsis truncation.
    #[test]
    fn formats_single_line_comment_previews_and_caps_oversized_bodies() {
        assert_eq!(format_comment_preview(""), "");
        assert_eq!(format_comment_preview("  \n\t\r\n  "), "");
        assert_eq!(
            format_comment_preview("\n\n  First line\n  Second\tline  "),
            "First line Second line"
        );
        assert_eq!(format_comment_preview("Short note"), "Short note");

        let long_ascii = "a".repeat(MAX_COMMENT_PREVIEW_CHARS + 50);
        let preview_ascii = format_comment_preview(&long_ascii);
        assert!(preview_ascii.ends_with("..."));
        assert_eq!(
            preview_ascii.strip_suffix("...").unwrap().chars().count(),
            MAX_COMMENT_PREVIEW_CHARS
        );

        let long_unicode = "あ".repeat(MAX_COMMENT_PREVIEW_CHARS + 10);
        let preview_unicode = format_comment_preview(&long_unicode);
        assert!(preview_unicode.ends_with("..."));
        assert_eq!(
            preview_unicode.strip_suffix("...").unwrap().chars().count(),
            MAX_COMMENT_PREVIEW_CHARS
        );
    }

    /// Verifies popover horizontal clamping keeps the comments dropdown within viewport margins on
    /// desktop, wrapped narrow headers, far-right anchors, and tiny mobile viewports.
    #[test]
    fn clamps_comments_popover_within_viewport_bounds() {
        // Wide desktop: right-aligns cleanly with anchor.
        let desktop = compute_clamped_popover_layout(PopoverClampInput {
            anchor_left: 980.0,
            anchor_right: 1100.0,
            viewport_width: 1440.0,
            preferred_width: 340.0,
            viewport_margin: 12.0,
        });
        assert_eq!(desktop.width, 340.0);
        assert_eq!(desktop.left_offset, -220.0);
        assert_eq!(980.0 + desktop.left_offset + desktop.width, 1100.0);

        // Wrapped topbar near left edge: clamps to 12px left margin instead of overflowing left.
        let wrapped_left = compute_clamped_popover_layout(PopoverClampInput {
            anchor_left: 100.0,
            anchor_right: 210.0,
            viewport_width: 600.0,
            preferred_width: 340.0,
            viewport_margin: 12.0,
        });
        assert_eq!(wrapped_left.width, 340.0);
        assert_eq!(wrapped_left.left_offset, -88.0);
        assert_eq!(100.0 + wrapped_left.left_offset, 12.0);

        // Anchor flush against right edge: respects 12px right margin.
        let far_right = compute_clamped_popover_layout(PopoverClampInput {
            anchor_left: 1320.0,
            anchor_right: 1435.0,
            viewport_width: 1440.0,
            preferred_width: 340.0,
            viewport_margin: 12.0,
        });
        assert_eq!(far_right.width, 340.0);
        assert_eq!(1320.0 + far_right.left_offset + far_right.width, 1428.0);

        // Tiny viewport narrower than preferred width: shrinks width and clamps to both margins.
        let narrow = compute_clamped_popover_layout(PopoverClampInput {
            anchor_left: 150.0,
            anchor_right: 280.0,
            viewport_width: 320.0,
            preferred_width: 340.0,
            viewport_margin: 12.0,
        });
        assert_eq!(narrow.width, 296.0);
        assert_eq!(150.0 + narrow.left_offset, 12.0);
        assert_eq!(150.0 + narrow.left_offset + narrow.width, 308.0);
    }

    /// Asserts that no node carries source line coordinates or a heading anchor ID.
    fn assert_no_line_coords_or_heading_ids(nodes: &[MdNode]) {
        for node in nodes {
            assert_eq!(node.line_range(), None, "unexpected line_range on {node:?}");
            match node {
                MdNode::Heading { id, children, .. } => {
                    assert_eq!(*id, None, "unexpected heading id on {node:?}");
                    assert_no_line_coords_or_heading_ids(children);
                }
                MdNode::Paragraph { children, .. }
                | MdNode::BlockQuote { children, .. }
                | MdNode::ListItem { children, .. }
                | MdNode::TableCell { children, .. }
                | MdNode::FootnoteDef { children, .. }
                | MdNode::Strong(children)
                | MdNode::Emphasis(children)
                | MdNode::Strikethrough(children)
                | MdNode::Link { children, .. } => {
                    assert_no_line_coords_or_heading_ids(children);
                }
                MdNode::List { items, .. } => {
                    assert_no_line_coords_or_heading_ids(items);
                }
                MdNode::CodeBlock {
                    code_line_numbers, ..
                } => {
                    assert!(
                        code_line_numbers.iter().all(Option::is_none),
                        "unexpected code_line_numbers on {node:?}"
                    );
                }
                MdNode::Table {
                    head,
                    head_line_range,
                    body,
                    ..
                } => {
                    assert_eq!(*head_line_range, None);
                    assert_no_line_coords_or_heading_ids(head);
                    for row in body {
                        assert_eq!(row.line_range, None);
                        assert_no_line_coords_or_heading_ids(&row.cells);
                    }
                }
                MdNode::Rule { .. }
                | MdNode::Text(_)
                | MdNode::InlineCode(_)
                | MdNode::Image { .. }
                | MdNode::FootnoteRef(_)
                | MdNode::SoftBreak
                | MdNode::HardBreak => {}
            }
        }
    }

    /// Appends all literal `MdNode::Text` runs in `nodes` into `out`.
    fn collect_text(nodes: &[MdNode], out: &mut String) {
        for node in nodes {
            match node {
                MdNode::Text(text) => out.push_str(text),
                MdNode::Heading { children, .. }
                | MdNode::Paragraph { children, .. }
                | MdNode::BlockQuote { children, .. }
                | MdNode::ListItem { children, .. }
                | MdNode::TableCell { children, .. }
                | MdNode::FootnoteDef { children, .. }
                | MdNode::Strong(children)
                | MdNode::Emphasis(children)
                | MdNode::Strikethrough(children)
                | MdNode::Link { children, .. } => collect_text(children, out),
                MdNode::List { items, .. } => collect_text(items, out),
                MdNode::Table { head, body, .. } => {
                    collect_text(head, out);
                    for row in body {
                        collect_text(&row.cells, out);
                    }
                }
                _ => {}
            }
        }
    }

    /// Keeps a leading thematic break as `MdNode::Rule` instead of stripping YAML frontmatter.
    #[test]
    fn parse_comment_markdown_keeps_leading_rule_instead_of_frontmatter() {
        let nodes = parse_comment_markdown("---\ntitle: Not frontmatter\n---\nBody");
        assert!(matches!(nodes.first(), Some(MdNode::Rule { .. })));
        assert_no_line_coords_or_heading_ids(&nodes);
    }

    /// Parses inline code and fenced code blocks with language tags without line metadata.
    #[test]
    fn parse_comment_markdown_parses_inline_and_fenced_code() {
        let nodes = parse_comment_markdown("Use `foo()`:\n\n```rust\nlet x = 1;\n```");
        assert_eq!(nodes.len(), 2);
        match &nodes[0] {
            MdNode::Paragraph { children, .. } => {
                assert!(
                    children
                        .iter()
                        .any(|n| matches!(n, MdNode::InlineCode(code) if code == "foo()"))
                );
            }
            other => panic!("expected paragraph, got {other:?}"),
        }
        match &nodes[1] {
            MdNode::CodeBlock {
                is_fenced,
                lang,
                code,
                ..
            } => {
                assert!(*is_fenced);
                assert_eq!(lang.as_deref(), Some("rust"));
                assert_eq!(code, "let x = 1;\n");
            }
            other => panic!("expected code block, got {other:?}"),
        }
        assert_no_line_coords_or_heading_ids(&nodes);
    }

    /// Omits line coordinates and heading IDs across nested GFM constructs.
    #[test]
    fn parse_comment_markdown_omits_line_coords_and_heading_ids_across_gfm() {
        let md = "\
# Heading

Paragraph with ~~strike~~ and note[^1].

- item
  - nested
- [x] done

> Quote with `code`

```python
print(1)
```

| Col | Val |
| --- | --- |
| a   | b   |

---

[^1]: Footnote body
";
        let nodes = parse_comment_markdown(md);
        assert!(nodes.iter().any(|n| matches!(n, MdNode::Heading { .. })));
        assert!(nodes.iter().any(|n| matches!(n, MdNode::List { .. })));
        assert!(nodes.iter().any(|n| matches!(n, MdNode::BlockQuote { .. })));
        assert!(nodes.iter().any(|n| matches!(n, MdNode::CodeBlock { .. })));
        assert!(nodes.iter().any(|n| matches!(n, MdNode::Table { .. })));
        assert!(nodes.iter().any(|n| matches!(n, MdNode::Rule { .. })));
        assert!(
            nodes
                .iter()
                .any(|n| matches!(n, MdNode::FootnoteDef { .. }))
        );
        assert_no_line_coords_or_heading_ids(&nodes);
    }

    /// Keeps raw inline and block HTML as literal text nodes instead of executable markup.
    #[test]
    fn parse_comment_markdown_keeps_raw_html_as_text() {
        let nodes = parse_comment_markdown("Hi <script>alert(1)</script>\n\n<div>raw</div>");
        let mut text = String::new();
        collect_text(&nodes, &mut text);
        assert!(text.contains("<script>"));
        assert!(text.contains("</script>"));
        assert!(text.contains("<div>raw</div>"));
        assert_no_line_coords_or_heading_ids(&nodes);
    }

    /// Guards clickable card jumps when targeting interactive descendants or active selections.
    #[test]
    fn should_ignore_card_jump_handles_interactive_targets_and_selections() {
        assert!(!should_ignore_card_jump(false, false));
        assert!(should_ignore_card_jump(true, false));
        assert!(should_ignore_card_jump(false, true));
        assert!(should_ignore_card_jump(true, true));
    }
}
