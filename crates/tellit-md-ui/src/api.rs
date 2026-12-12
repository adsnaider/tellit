//! Browser HTTP and Server-Sent Events client calls to the local `tellit-md` server.

use alloc::string::String;
use core::str::FromStr;

use tellit_md_types::{ApiErrorResponse, DocumentResponse, DocumentWatchEvent, HeartbeatEvent};
use thiserror::Error;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::JsFuture;
use web_sys::{Event, EventSource, MessageEvent, Response};

/// Errors produced when communicating with the local `tellit-md` HTTP server.
#[derive(Debug, Error)]
pub enum ApiError {
    /// Browser `window` object is unavailable in the current execution environment.
    #[error("browser window is unavailable")]
    MissingWindow,
    /// Fetch or `EventSource` failed at the browser transport layer.
    #[error("network request failed: {0}")]
    Transport(String),
    /// Server responded with a non-success HTTP status code.
    #[error("{message} (HTTP {status})")]
    HttpStatus {
        /// Numeric HTTP status code.
        status: u16,
        /// Server-supplied error message or browser status text.
        message: String,
    },
    /// Server response body was not valid JSON matching the expected type.
    #[error("invalid JSON response: {0}")]
    Json(#[from] serde_json::Error),
}

fn format_js_error(value: &wasm_bindgen::JsValue) -> String {
    value
        .dyn_ref::<js_sys::Error>()
        .and_then(|err| err.message().as_string())
        .filter(|msg| !msg.is_empty())
        .or_else(|| value.as_string())
        .unwrap_or_else(|| String::from("unknown browser error"))
}

/// Fetches the current Markdown document snapshot from `GET /api/document`.
///
/// # Errors
///
/// Returns [`ApiError`] if the browser window is unavailable, the network request fails, the
/// server returns a non-2xx HTTP status, or the body is not valid [`DocumentResponse`] JSON.
pub async fn fetch_document() -> Result<DocumentResponse, ApiError> {
    let window = web_sys::window().ok_or(ApiError::MissingWindow)?;
    let resp_value = JsFuture::from(window.fetch_with_str("/api/document"))
        .await
        .map_err(|err| ApiError::Transport(format_js_error(&err)))?;
    let response: Response = resp_value
        .dyn_into()
        .map_err(|err| ApiError::Transport(format_js_error(&err)))?;

    let status = response.status();
    let status_text = response.status_text();
    let text_promise = response
        .text()
        .map_err(|err| ApiError::Transport(format_js_error(&err)))?;
    let text_value = JsFuture::from(text_promise)
        .await
        .map_err(|err| ApiError::Transport(format_js_error(&err)))?;
    let body = text_value.as_string().unwrap_or_default();

    if !response.ok() {
        let message = serde_json::from_str::<ApiErrorResponse>(&body)
            .ok()
            .map(|e| e.error)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if status_text.is_empty() {
                    String::from("request failed")
                } else {
                    status_text
                }
            });
        return Err(ApiError::HttpStatus { status, message });
    }

    Ok(serde_json::from_str(&body)?)
}

/// Active `EventSource` subscription that unregisters handlers and closes on drop.
pub struct SseSubscription {
    source: EventSource,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_error: Closure<dyn FnMut(Event)>,
}

impl Drop for SseSubscription {
    fn drop(&mut self) {
        self.source.set_onmessage(None);
        self.source.set_onerror(None);
        self.source.close();
    }
}

fn subscribe_sse(
    url: &str,
    mut on_payload: impl FnMut(&str) + 'static,
    mut on_error_cb: impl FnMut(&EventSource) + 'static,
) -> Result<SseSubscription, ApiError> {
    if web_sys::window().is_none() {
        return Err(ApiError::MissingWindow);
    }

    let source = EventSource::new(url).map_err(|err| ApiError::Transport(format_js_error(&err)))?;

    let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |msg: MessageEvent| {
        if let Some(payload) = msg.data().as_string() {
            on_payload(&payload);
        }
    });

    let error_source = source.clone();
    let on_error = Closure::<dyn FnMut(Event)>::new(move |_err: Event| {
        on_error_cb(&error_source);
    });

    source.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    source.set_onerror(Some(on_error.as_ref().unchecked_ref()));

    Ok(SseSubscription {
        source,
        _on_message: on_message,
        _on_error: on_error,
    })
}

/// Opens an `EventSource` connection to `/api/heartbeat` and invokes callbacks on state changes.
///
/// # Errors
///
/// Returns [`ApiError::MissingWindow`] outside a browser window or [`ApiError::Transport`] if
/// constructing the `EventSource` fails.
pub fn subscribe_heartbeat(
    mut on_event: impl FnMut(HeartbeatEvent) + 'static,
    mut on_disconnect: impl FnMut() + 'static,
) -> Result<SseSubscription, ApiError> {
    subscribe_sse(
        "/api/heartbeat",
        move |payload| {
            if let Ok(event) = HeartbeatEvent::from_str(payload) {
                on_event(event);
            }
        },
        move |source| {
            source.close();
            on_disconnect();
        },
    )
}

/// Opens an `EventSource` connection to `/api/watch` for live document change and deletion updates.
///
/// # Errors
///
/// Returns [`ApiError::MissingWindow`] outside a browser window or [`ApiError::Transport`] if
/// constructing the `EventSource` fails.
pub fn subscribe_watch(
    mut on_event: impl FnMut(DocumentWatchEvent) + 'static,
    mut on_error: impl FnMut() + 'static,
) -> Result<SseSubscription, ApiError> {
    subscribe_sse(
        "/api/watch",
        move |payload| {
            if let Ok(event) = DocumentWatchEvent::from_str(payload) {
                on_event(event);
            }
        },
        move |_source| {
            // Allow EventSource to reconnect automatically on transient drops.
            on_error();
        },
    )
}
