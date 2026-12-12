//! Leptos WebAssembly frontend for `tellit-md`.
//!
//! Combines the host-independent [`viewer::MarkdownViewer`] component with [`theme`] management
//! and [`api`] calls to `/api/document`, `/api/watch`, and `/api/heartbeat`.
//!
//! # Examples
//!
//! ```
//! use tellit_md_types::HeartbeatEvent;
//! use tellit_md_ui::{ConnectionState, build_render_options};
//!
//! let conn = ConnectionState::Connecting.on_heartbeat(HeartbeatEvent::Connected);
//! assert_eq!(conn, ConnectionState::Live);
//!
//! let opts = build_render_options(3);
//! assert_eq!(opts.asset_base_url.as_deref(), Some("/api/assets/"));
//! assert_eq!(opts.asset_cache_bust.as_deref(), Some("3"));
//! assert!(opts.heading_ids);
//! ```

extern crate alloc;

pub mod api;
pub mod theme;
pub mod viewer;

use alloc::string::{String, ToString};

use leptos::prelude::*;
use leptos::task::spawn_local;
use tellit_md_render::{MarkdownTheme, RenderOptions};
use tellit_md_types::{DocumentWatchEvent, HeartbeatEvent};

use crate::theme::ThemePreference;
use crate::viewer::{MarkdownViewer, StatusPill, ViewerBanner};

/// Browser-to-server `/api/heartbeat` SSE connection state.
///
/// # Examples
///
/// ```
/// use tellit_md_types::HeartbeatEvent;
/// use tellit_md_ui::ConnectionState;
///
/// assert_eq!(
///     ConnectionState::Connecting.on_heartbeat(HeartbeatEvent::Ping),
///     ConnectionState::Live
/// );
/// assert_eq!(ConnectionState::Offline.label(), "Offline");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    /// Initial state while opening `/api/heartbeat`.
    Connecting,
    /// Connected to `/api/heartbeat` and receiving server events.
    Live,
    /// Heartbeat stream closed or encountered a transport error.
    Offline,
}

impl ConnectionState {
    /// Transitions connection state upon receiving a [`HeartbeatEvent`].
    #[must_use]
    pub const fn on_heartbeat(self, _event: HeartbeatEvent) -> Self {
        Self::Live
    }

    /// Short human-readable label displayed in the topbar status pill.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting",
            Self::Live => "Live",
            Self::Offline => "Offline",
        }
    }

    fn status_pill(self) -> StatusPill {
        let modifier_class = match self {
            Self::Connecting => "",
            Self::Live => "md-status-pill--live",
            Self::Offline => "md-status-pill--offline",
        };
        StatusPill {
            label: String::from(self.label()),
            modifier_class,
        }
    }
}

/// Builds [`RenderOptions`] scoping local assets under `/api/assets/` with `revision` cache-busting
/// and enabling deduplicated GitHub-style heading IDs.
///
/// # Examples
///
/// ```
/// use tellit_md_ui::build_render_options;
///
/// let opts = build_render_options(7);
/// assert_eq!(opts.asset_base_url.as_deref(), Some("/api/assets/"));
/// assert_eq!(opts.asset_cache_bust.as_deref(), Some("7"));
/// assert!(opts.heading_ids);
/// ```
#[must_use]
pub fn build_render_options(revision: u64) -> RenderOptions {
    RenderOptions {
        asset_base_url: Some(String::from("/api/assets/")),
        asset_cache_bust: Some(revision.to_string()),
        heading_ids: true,
    }
}

fn update_document_title(file_name: &str) {
    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
        if file_name.is_empty() {
            doc.set_title("tellit-md");
        } else {
            doc.set_title(&alloc::format!("{file_name} - tellit-md"));
        }
    }
}

/// Atomic snapshot of the currently loaded document and its server revision.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DocumentSnapshot {
    file_name: String,
    display_path: String,
    content: String,
    revision: u64,
}

impl Default for DocumentSnapshot {
    fn default() -> Self {
        Self {
            file_name: String::new(),
            display_path: String::new(),
            content: String::new(),
            revision: 1,
        }
    }
}

fn next_fetch_req_id(slot: StoredValue<u64, LocalStorage>) -> u64 {
    let mut next = 0u64;
    let _ = slot.try_update_value(|id| {
        *id = id.wrapping_add(1);
        next = *id;
    });
    next
}

/// Root Leptos component for the standalone `tellit-md` local Markdown viewer.
#[component]
pub fn App() -> impl IntoView {
    let initial_pref = theme::load_theme_preference();
    let initial_theme = theme::resolve_theme(initial_pref);
    theme::apply_theme_to_document(initial_theme);

    let theme_pref = RwSignal::new(initial_pref);
    let resolved_theme = RwSignal::new(initial_theme);
    provide_context::<Signal<MarkdownTheme>>(resolved_theme.into());

    let snapshot = RwSignal::new(DocumentSnapshot::default());
    let loading = RwSignal::new(true);
    let connection = RwSignal::new(ConnectionState::Connecting);
    let banner = RwSignal::new(Option::<ViewerBanner>::None);

    let fetch_req_id = StoredValue::new_local(0u64);
    let heartbeat_handle = StoredValue::new_local(None::<api::SseSubscription>);
    let watch_handle = StoredValue::new_local(None::<api::SseSubscription>);
    let media_listener =
        StoredValue::new_local(theme::listen_system_theme_changes(move |prefers_dark| {
            if theme_pref.try_get_untracked() == Some(ThemePreference::Auto) {
                let next = ThemePreference::Auto.resolve(prefers_dark);
                theme::apply_theme_to_document(next);
                let _ = resolved_theme.try_set(next);
            }
        }));

    on_cleanup(move || {
        let _ = heartbeat_handle.try_set_value(None);
        let _ = watch_handle.try_set_value(None);
        let _ = media_listener.try_set_value(None);
    });

    let reload_document = move || {
        let req_id = next_fetch_req_id(fetch_req_id);

        spawn_local(async move {
            match api::fetch_document().await {
                Ok(doc) => {
                    if fetch_req_id.try_get_value() != Some(req_id) {
                        return;
                    }
                    update_document_title(&doc.file_name);
                    let _ = snapshot.try_set(DocumentSnapshot {
                        file_name: doc.file_name,
                        display_path: doc.display_path,
                        content: doc.content,
                        revision: doc.revision,
                    });
                    let _ = banner.try_set(None);
                    let _ = loading.try_set(false);
                }
                Err(err) => {
                    if fetch_req_id.try_get_value() != Some(req_id) {
                        return;
                    }
                    let _ = banner.try_set(Some(ViewerBanner::Error(err.to_string())));
                    let _ = loading.try_set(false);
                }
            }
        });
    };

    Effect::new(move |_| {
        reload_document();

        match api::subscribe_heartbeat(
            move |ev| {
                let _ = connection.try_update(|c| *c = c.on_heartbeat(ev));
            },
            move || {
                let _ = connection.try_set(ConnectionState::Offline);
            },
        ) {
            Ok(sub) => {
                let _ = heartbeat_handle.try_set_value(Some(sub));
            }
            Err(_) => {
                let _ = connection.try_set(ConnectionState::Offline);
            }
        }

        if let Ok(sub) = api::subscribe_watch(
            move |ev| match ev {
                DocumentWatchEvent::Connected => {}
                DocumentWatchEvent::Changed => reload_document(),
                DocumentWatchEvent::Deleted => {
                    // Invalidate any in-flight fetch so it cannot overwrite the Deleted banner.
                    let _ = next_fetch_req_id(fetch_req_id);
                    let _ = banner.try_set(Some(ViewerBanner::Deleted));
                }
            },
            || {},
        ) {
            let _ = watch_handle.try_set_value(Some(sub));
        }
    });

    let on_toggle_theme = Callback::new(move |()| {
        let next_pref = ThemePreference::toggle_from(resolved_theme.get_untracked());
        let next_resolved = theme::resolve_theme(next_pref);
        theme::save_theme_preference(next_pref);
        theme::apply_theme_to_document(next_resolved);
        theme_pref.set(next_pref);
        resolved_theme.set(next_resolved);
    });

    let file_name = Memo::new(move |_| snapshot.with(|doc| doc.file_name.clone()));
    let display_path = Memo::new(move |_| snapshot.with(|doc| doc.display_path.clone()));
    let content = Signal::derive(move || snapshot.with(|doc| doc.content.clone()));
    let render_options =
        Signal::derive(move || build_render_options(snapshot.with(|doc| doc.revision)));
    let status_pill = Signal::derive(move || Some(connection.get().status_pill()));

    view! {
        <MarkdownViewer
            file_name=file_name
            display_path=display_path
            content=content
            render_options=render_options
            theme=resolved_theme
            on_toggle_theme=on_toggle_theme
            loading=loading
            banner=banner
            status_pill=status_pill
        />
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies `ConnectionState` transitions and `build_render_options` configuration.
    #[test]
    fn connection_state_and_render_options_behave_as_expected() {
        assert_eq!(ConnectionState::Connecting.label(), "Connecting");
        assert_eq!(
            ConnectionState::Connecting.on_heartbeat(HeartbeatEvent::Connected),
            ConnectionState::Live
        );
        assert_eq!(ConnectionState::Live.label(), "Live");
        assert_eq!(ConnectionState::Offline.label(), "Offline");

        let opts = build_render_options(42);
        assert_eq!(opts.asset_base_url.as_deref(), Some("/api/assets/"));
        assert_eq!(opts.asset_cache_bust.as_deref(), Some("42"));
        assert!(opts.heading_ids);
    }
}
