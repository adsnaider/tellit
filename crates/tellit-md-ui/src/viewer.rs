//! Host-independent Markdown viewer component with `Preview | Source` toggle and theme controls.
//!
//! This module has zero HTTP, SSE, or server-type dependencies so [`MarkdownViewer`] can be
//! embedded directly inside the `tellit-md` web app or a standalone browser extension.

use alloc::string::String;
use alloc::vec::Vec;

use leptos::prelude::*;
use tellit_md_render::{MarkdownDocument, MarkdownStyles, MarkdownTheme, RenderOptions};

/// Active presentation mode inside [`MarkdownViewer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewMode {
    /// Rendered GFM Markdown with frontmatter table, syntax highlighting, and Mermaid diagrams.
    #[default]
    Preview,
    /// Raw Markdown source text with 1-based line numbers.
    Source,
}

/// Optional status banner shown above the reading column in [`MarkdownViewer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerBanner {
    /// Target file was removed from disk; the last loaded snapshot remains visible.
    Deleted,
    /// Document fetch or rendering encountered an error.
    Error(String),
}

/// Optional connection-status pill rendered in the viewer topbar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusPill {
    /// Short label displayed inside the pill (such as `"Live"` or `"Offline"`).
    pub label: String,
    /// CSS modifier class (`"md-status-pill--live"`, `"md-status-pill--offline"`, or empty).
    pub modifier_class: &'static str,
}

/// Single 1-based line extracted for the raw Markdown Source view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLine {
    /// 1-based source line number.
    pub number: usize,
    /// Line content without trailing `\r` or `\n`.
    pub text: String,
}

/// Splits raw Markdown `content` into 1-based [`SourceLine`] entries, stripping trailing `\r`.
///
/// # Examples
///
/// ```
/// use tellit_md_ui::viewer::{SourceLine, split_source_lines};
///
/// let lines = split_source_lines("# Title\r\nBody\n");
/// assert_eq!(
///     lines,
///     vec![
///         SourceLine { number: 1, text: String::from("# Title") },
///         SourceLine { number: 2, text: String::from("Body") },
///     ]
/// );
/// ```
#[must_use]
pub fn split_source_lines(content: &str) -> Vec<SourceLine> {
    if content.is_empty() {
        return Vec::new();
    }
    content
        .lines()
        .enumerate()
        .map(|(idx, line)| SourceLine {
            number: idx + 1,
            text: String::from(line.strip_suffix('\r').unwrap_or(line)),
        })
        .collect()
}

/// Standalone Markdown document viewer with topbar filename, `Preview | Source` toggle,
/// line-numbered Source view, centered reading column, and theme toggle button.
#[component]
pub fn MarkdownViewer(
    #[prop(into)] file_name: Signal<String>,
    #[prop(into)] display_path: Signal<String>,
    #[prop(into)] content: Signal<String>,
    #[prop(into)] render_options: Signal<RenderOptions>,
    #[prop(into)] theme: Signal<MarkdownTheme>,
    on_toggle_theme: Callback<()>,
    #[prop(optional, into)] loading: Option<Signal<bool>>,
    #[prop(optional, into)] banner: Option<Signal<Option<ViewerBanner>>>,
    #[prop(optional, into)] status_pill: Option<Signal<Option<StatusPill>>>,
) -> impl IntoView {
    let view_mode = RwSignal::new(ViewMode::Preview);

    view! {
        <MarkdownStyles />
        <div class="md-app-shell">
            <header class="md-topbar">
                <div class="md-topbar__identity">
                    <span class="md-topbar__filename">
                        {move || {
                            let name = file_name.get();
                            if name.is_empty() {
                                String::from("tellit-md")
                            } else {
                                name
                            }
                        }}
                    </span>
                    <span class="md-topbar__path" title=move || display_path.get()>
                        {move || display_path.get()}
                    </span>
                    {move || {
                        status_pill.and_then(|sig| sig.get()).map(|pill| {
                            let cls = if pill.modifier_class.is_empty() {
                                String::from("md-status-pill")
                            } else {
                                alloc::format!("md-status-pill {}", pill.modifier_class)
                            };
                            view! { <span class=cls>{pill.label}</span> }
                        })
                    }}
                </div>
                <div class="md-topbar__controls">
                    <div class="md-segmented" role="group" aria-label="Document view mode">
                        <button
                            type="button"
                            class=move || {
                                if view_mode.get() == ViewMode::Preview {
                                    "md-segmented__btn md-segmented__btn--active"
                                } else {
                                    "md-segmented__btn"
                                }
                            }
                            aria-pressed=move || view_mode.get() == ViewMode::Preview
                            on:click=move |_| view_mode.set(ViewMode::Preview)
                        >
                            "Preview"
                        </button>
                        <button
                            type="button"
                            class=move || {
                                if view_mode.get() == ViewMode::Source {
                                    "md-segmented__btn md-segmented__btn--active"
                                } else {
                                    "md-segmented__btn"
                                }
                            }
                            aria-pressed=move || view_mode.get() == ViewMode::Source
                            on:click=move |_| view_mode.set(ViewMode::Source)
                        >
                            "Source"
                        </button>
                    </div>
                    <button
                        type="button"
                        class="md-icon-btn"
                        title=move || match theme.get() {
                            MarkdownTheme::Dark => "Switch to light theme",
                            MarkdownTheme::Light => "Switch to dark theme",
                        }
                        aria-label=move || match theme.get() {
                            MarkdownTheme::Dark => "Switch to light theme",
                            MarkdownTheme::Light => "Switch to dark theme",
                        }
                        on:click=move |_| on_toggle_theme.run(())
                    >
                        {move || match theme.get() {
                            MarkdownTheme::Dark => "☀",
                            MarkdownTheme::Light => "🌙",
                        }}
                    </button>
                </div>
            </header>

            {move || {
                banner.and_then(|sig| sig.get()).map(|active| match active {
                    ViewerBanner::Deleted => view! {
                        <div class="md-banner md-banner--warn" role="status">
                            "File was removed from disk. Showing the last loaded snapshot."
                        </div>
                    }
                    .into_any(),
                    ViewerBanner::Error(msg) => view! {
                        <div class="md-banner md-banner--error" role="alert">
                            {msg}
                        </div>
                    }
                    .into_any(),
                })
            }}

            <main class="md-app-main">
                <div class="md-reading-column">
                    {move || {
                        if loading.is_some_and(|sig| sig.get()) {
                            return view! {
                                <div class="md-loading-state">"Loading document..."</div>
                            }
                            .into_any();
                        }
                        let raw = content.get();
                        match view_mode.get() {
                            ViewMode::Preview => {
                                let opts = render_options.get();
                                view! { <MarkdownDocument content=raw options=opts /> }.into_any()
                            }
                            ViewMode::Source => {
                                let lines = split_source_lines(&raw);
                                view! {
                                    <div class="md-source-box">
                                        <table class="md-source-table">
                                            <tbody>
                                                {lines.into_iter().map(|line| {
                                                    let display = if line.text.is_empty() {
                                                        String::from("\u{00a0}")
                                                    } else {
                                                        line.text
                                                    };
                                                    view! {
                                                        <tr>
                                                            <td class="md-source-num">{line.number}</td>
                                                            <td class="md-source-code">{display}</td>
                                                        </tr>
                                                    }
                                                }).collect_view()}
                                            </tbody>
                                        </table>
                                    </div>
                                }
                                .into_any()
                            }
                        }
                    }}
                </div>
            </main>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies `split_source_lines` handles empty input, LF, CRLF, and blank lines with 1-based numbers.
    #[test]
    fn splits_source_lines_with_one_based_numbers_and_crlf() {
        assert!(split_source_lines("").is_empty());

        let lines = split_source_lines("# Heading\r\n\r\nParagraph\n");
        assert_eq!(
            lines,
            alloc::vec![
                SourceLine {
                    number: 1,
                    text: String::from("# Heading"),
                },
                SourceLine {
                    number: 2,
                    text: String::new(),
                },
                SourceLine {
                    number: 3,
                    text: String::from("Paragraph"),
                },
            ]
        );
    }
}
