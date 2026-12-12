//! Theme preference persistence, `prefers-color-scheme` resolution, and live DOM synchronization.
//!
//! Defaults to [`ThemePreference::Auto`] (following the OS color scheme), persists explicit
//! Light/Dark selections in `localStorage` under [`THEME_STORAGE_KEY`], listens for live OS theme
//! changes via `MediaQueryList`, and synchronizes `data-theme` on `document.documentElement`.

use tellit_md_render::MarkdownTheme;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Event, MediaQueryList, Storage};

/// `localStorage` key persisting the selected [`ThemePreference`].
pub const THEME_STORAGE_KEY: &str = "tellit-md.theme";

/// User-selected theme preference before resolving OS color scheme.
///
/// # Examples
///
/// ```
/// use tellit_md_render::MarkdownTheme;
/// use tellit_md_ui::theme::ThemePreference;
///
/// assert_eq!(ThemePreference::Auto.resolve(true), MarkdownTheme::Dark);
/// assert_eq!(ThemePreference::Auto.resolve(false), MarkdownTheme::Light);
/// assert_eq!(ThemePreference::from_storage("light"), ThemePreference::Light);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemePreference {
    /// Follow the operating system's `prefers-color-scheme` media query.
    #[default]
    Auto,
    /// Force the light palette.
    Light,
    /// Force the dark palette.
    Dark,
}

impl ThemePreference {
    /// Parses a persisted `localStorage` value, falling back to [`ThemePreference::Auto`].
    ///
    /// # Examples
    ///
    /// ```
    /// use tellit_md_ui::theme::ThemePreference;
    ///
    /// assert_eq!(ThemePreference::from_storage("dark"), ThemePreference::Dark);
    /// assert_eq!(ThemePreference::from_storage("LIGHT"), ThemePreference::Light);
    /// assert_eq!(ThemePreference::from_storage("unknown"), ThemePreference::Auto);
    /// ```
    #[must_use]
    pub fn from_storage(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("light") {
            Self::Light
        } else if trimmed.eq_ignore_ascii_case("dark") {
            Self::Dark
        } else {
            Self::Auto
        }
    }

    /// Returns the canonical lowercase string stored in `localStorage`.
    ///
    /// # Examples
    ///
    /// ```
    /// use tellit_md_ui::theme::ThemePreference;
    ///
    /// assert_eq!(ThemePreference::Auto.as_str(), "auto");
    /// assert_eq!(ThemePreference::Light.as_str(), "light");
    /// assert_eq!(ThemePreference::Dark.as_str(), "dark");
    /// ```
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    /// Resolves this preference into a concrete [`MarkdownTheme`] given `system_prefers_dark`.
    ///
    /// # Examples
    ///
    /// ```
    /// use tellit_md_render::MarkdownTheme;
    /// use tellit_md_ui::theme::ThemePreference;
    ///
    /// assert_eq!(ThemePreference::Light.resolve(true), MarkdownTheme::Light);
    /// assert_eq!(ThemePreference::Dark.resolve(false), MarkdownTheme::Dark);
    /// assert_eq!(ThemePreference::Auto.resolve(false), MarkdownTheme::Light);
    /// ```
    #[must_use]
    pub const fn resolve(self, system_prefers_dark: bool) -> MarkdownTheme {
        match self {
            Self::Dark => MarkdownTheme::Dark,
            Self::Light => MarkdownTheme::Light,
            Self::Auto => {
                if system_prefers_dark {
                    MarkdownTheme::Dark
                } else {
                    MarkdownTheme::Light
                }
            }
        }
    }

    /// Computes the opposite explicit preference when toggling from the currently rendered theme.
    ///
    /// # Examples
    ///
    /// ```
    /// use tellit_md_render::MarkdownTheme;
    /// use tellit_md_ui::theme::ThemePreference;
    ///
    /// assert_eq!(ThemePreference::toggle_from(MarkdownTheme::Dark), ThemePreference::Light);
    /// assert_eq!(ThemePreference::toggle_from(MarkdownTheme::Light), ThemePreference::Dark);
    /// ```
    #[must_use]
    pub const fn toggle_from(active: MarkdownTheme) -> Self {
        match active {
            MarkdownTheme::Dark => Self::Light,
            MarkdownTheme::Light => Self::Dark,
        }
    }
}

fn local_storage() -> Option<Storage> {
    web_sys::window()?.local_storage().ok()?
}

/// Loads the persisted [`ThemePreference`] from `localStorage`, defaulting to [`ThemePreference::Auto`].
#[must_use]
pub fn load_theme_preference() -> ThemePreference {
    local_storage()
        .and_then(|s| s.get_item(THEME_STORAGE_KEY).ok().flatten())
        .map_or(ThemePreference::Auto, |raw| {
            ThemePreference::from_storage(&raw)
        })
}

/// Persists `pref` into browser `localStorage`, ignoring storage errors.
pub fn save_theme_preference(pref: ThemePreference) {
    if let Some(storage) = local_storage() {
        let _ = storage.set_item(THEME_STORAGE_KEY, pref.as_str());
    }
}

/// Queries the browser's `prefers-color-scheme: dark` media query, defaulting to `true` outside a browser.
#[must_use]
pub fn system_prefers_dark() -> bool {
    web_sys::window()
        .and_then(|w| w.match_media("(prefers-color-scheme: dark)").ok().flatten())
        .is_none_or(|mq| mq.matches())
}

/// Resolves `pref` against the current browser color-scheme preference.
#[must_use]
pub fn resolve_theme(pref: ThemePreference) -> MarkdownTheme {
    pref.resolve(system_prefers_dark())
}

/// Writes `data-theme="dark"` or `data-theme="light"` onto `document.documentElement`.
pub fn apply_theme_to_document(theme: MarkdownTheme) {
    if let Some(root) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.document_element())
    {
        let _ = root.set_attribute("data-theme", theme.as_str());
    }
}

/// Active `MediaQueryList` listener that detaches its `"change"` callback on drop.
pub struct SystemThemeListener {
    media_query: MediaQueryList,
    on_change: Closure<dyn FnMut(Event)>,
}

impl Drop for SystemThemeListener {
    fn drop(&mut self) {
        let _ = self
            .media_query
            .remove_event_listener_with_callback("change", self.on_change.as_ref().unchecked_ref());
    }
}

/// Subscribes to live OS `prefers-color-scheme: dark` changes and invokes `on_change(prefers_dark)`.
#[must_use]
pub fn listen_system_theme_changes(
    mut on_change: impl FnMut(bool) + 'static,
) -> Option<SystemThemeListener> {
    let media_query = web_sys::window()?
        .match_media("(prefers-color-scheme: dark)")
        .ok()??;
    let mq_for_cb = media_query.clone();
    let callback = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        on_change(mq_for_cb.matches());
    });
    media_query
        .add_event_listener_with_callback("change", callback.as_ref().unchecked_ref())
        .ok()?;
    Some(SystemThemeListener {
        media_query,
        on_change: callback,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies storage round-tripping, case-insensitive parsing, and system-scheme resolution.
    #[test]
    fn theme_preference_parses_resolves_and_toggles() {
        assert_eq!(
            ThemePreference::from_storage("light"),
            ThemePreference::Light
        );
        assert_eq!(
            ThemePreference::from_storage(" DARK "),
            ThemePreference::Dark
        );
        assert_eq!(ThemePreference::from_storage("auto"), ThemePreference::Auto);
        assert_eq!(ThemePreference::from_storage(""), ThemePreference::Auto);
        assert_eq!(
            ThemePreference::from_storage("sepia"),
            ThemePreference::Auto
        );

        assert_eq!(ThemePreference::Auto.resolve(true), MarkdownTheme::Dark);
        assert_eq!(ThemePreference::Auto.resolve(false), MarkdownTheme::Light);
        assert_eq!(ThemePreference::Light.resolve(true), MarkdownTheme::Light);
        assert_eq!(ThemePreference::Dark.resolve(false), MarkdownTheme::Dark);

        assert_eq!(
            ThemePreference::toggle_from(MarkdownTheme::Dark),
            ThemePreference::Light
        );
        assert_eq!(
            ThemePreference::toggle_from(MarkdownTheme::Light),
            ThemePreference::Dark
        );
    }
}
