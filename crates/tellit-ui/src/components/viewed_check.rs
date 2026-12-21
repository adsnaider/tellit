//! Custom circular check toggles for marking files and folders as viewed.

use alloc::string::String;

use leptos::prelude::*;

/// Visual and accessibility state for a file or folder viewed toggle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewedCheckState {
    /// The file (or every file in the folder) is not marked viewed.
    Unchecked,
    /// Some, but not all, files in the folder are marked viewed.
    Partial,
    /// The file (or every file in the folder) is marked viewed.
    Checked,
}

impl ViewedCheckState {
    /// Converts a binary file viewed flag into [`ViewedCheckState`].
    #[must_use]
    pub const fn from_bool(is_viewed: bool) -> Self {
        if is_viewed {
            Self::Checked
        } else {
            Self::Unchecked
        }
    }

    /// Computes folder viewed state from viewed and total file counts.
    #[must_use]
    pub const fn from_counts(viewed: usize, total: usize) -> Self {
        if total == 0 || viewed == 0 {
            Self::Unchecked
        } else if viewed >= total {
            Self::Checked
        } else {
            Self::Partial
        }
    }

    /// Returns the ARIA `aria-checked` attribute value matching this state.
    #[must_use]
    pub const fn aria_checked(self) -> &'static str {
        match self {
            Self::Unchecked => "false",
            Self::Partial => "mixed",
            Self::Checked => "true",
        }
    }

    /// Returns the CSS class list for the circular indicator span.
    #[must_use]
    pub const fn indicator_class(self) -> &'static str {
        match self {
            Self::Unchecked => "viewed-check__circle",
            Self::Partial => "viewed-check__circle viewed-check__circle--partial",
            Self::Checked => "viewed-check__circle viewed-check__circle--checked",
        }
    }

    /// Returns the target viewed flag when toggling from this state.
    ///
    /// Clicking an `Unchecked` or `Partial` folder marks all of its files viewed; clicking a
    /// `Checked` folder clears them.
    #[must_use]
    pub const fn next_mark_viewed(self) -> bool {
        !matches!(self, Self::Checked)
    }
}

/// Decorative circular indicator rendered inside viewed toggle buttons.
#[component]
pub fn ViewedCheckIndicator(#[prop(into)] state: Signal<ViewedCheckState>) -> impl IntoView {
    view! {
        <span class=move || state.get().indicator_class() aria-hidden="true">
            {move || match state.get() {
                ViewedCheckState::Checked => view! {
                    <svg
                        class="viewed-check__icon"
                        viewBox="0 0 12 12"
                        width="10"
                        height="10"
                        fill="none"
                    >
                        <path
                            d="M2.5 6.2L5 8.7L9.5 3.5"
                            stroke="currentColor"
                            stroke-width="1.8"
                            stroke-linecap="round"
                            stroke-linejoin="round"
                        />
                    </svg>
                }
                .into_any(),
                ViewedCheckState::Partial => view! {
                    <svg
                        class="viewed-check__icon"
                        viewBox="0 0 12 12"
                        width="10"
                        height="10"
                        fill="none"
                    >
                        <path
                            d="M3 6H9"
                            stroke="currentColor"
                            stroke-width="1.8"
                            stroke-linecap="round"
                        />
                    </svg>
                }
                .into_any(),
                ViewedCheckState::Unchecked => view! {
                    <svg
                        class="viewed-check__icon viewed-check__icon--preview"
                        viewBox="0 0 12 12"
                        width="10"
                        height="10"
                        fill="none"
                    >
                        <path
                            d="M2.5 6.2L5 8.7L9.5 3.5"
                            stroke="currentColor"
                            stroke-width="1.6"
                            stroke-linecap="round"
                            stroke-linejoin="round"
                        />
                    </svg>
                }
                .into_any(),
            }}
        </span>
    }
}

/// Accessible circular checkbox button for toggling a file or folder's viewed state.
#[component]
pub fn ViewedCheckButton(
    #[prop(into)] state: Signal<ViewedCheckState>,
    #[prop(into)] aria_label: Signal<String>,
    #[prop(into)] title: Signal<String>,
    #[prop(default = false)] stop_propagation: bool,
    on_toggle: Callback<()>,
) -> impl IntoView {
    view! {
        <button
            type="button"
            role="checkbox"
            class="viewed-check"
            aria-checked=move || state.get().aria_checked()
            aria-label=move || aria_label.get()
            title=move || title.get()
            on:click=move |ev: web_sys::MouseEvent| {
                if stop_propagation {
                    ev.stop_propagation();
                }
                on_toggle.run(());
            }
        >
            <ViewedCheckIndicator state=state />
        </button>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies state mapping, ARIA values, indicator classes, and toggle transitions.
    #[test]
    fn viewed_check_state_maps_counts_aria_and_next_action() {
        assert_eq!(
            ViewedCheckState::from_bool(false),
            ViewedCheckState::Unchecked
        );
        assert_eq!(ViewedCheckState::from_bool(true), ViewedCheckState::Checked);

        assert_eq!(
            ViewedCheckState::from_counts(0, 0),
            ViewedCheckState::Unchecked
        );
        assert_eq!(
            ViewedCheckState::from_counts(0, 3),
            ViewedCheckState::Unchecked
        );
        assert_eq!(
            ViewedCheckState::from_counts(1, 3),
            ViewedCheckState::Partial
        );
        assert_eq!(
            ViewedCheckState::from_counts(3, 3),
            ViewedCheckState::Checked
        );

        assert_eq!(ViewedCheckState::Unchecked.aria_checked(), "false");
        assert_eq!(ViewedCheckState::Partial.aria_checked(), "mixed");
        assert_eq!(ViewedCheckState::Checked.aria_checked(), "true");

        assert_eq!(
            ViewedCheckState::Unchecked.indicator_class(),
            "viewed-check__circle"
        );
        assert_eq!(
            ViewedCheckState::Partial.indicator_class(),
            "viewed-check__circle viewed-check__circle--partial"
        );
        assert_eq!(
            ViewedCheckState::Checked.indicator_class(),
            "viewed-check__circle viewed-check__circle--checked"
        );

        assert!(ViewedCheckState::Unchecked.next_mark_viewed());
        assert!(ViewedCheckState::Partial.next_mark_viewed());
        assert!(!ViewedCheckState::Checked.next_mark_viewed());
    }
}
