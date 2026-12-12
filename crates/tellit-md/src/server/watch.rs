//! Debounced non-recursive parent-directory file watcher powering `GET /api/watch` SSE updates.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::convert::Infallible;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicU64, Ordering};
use core::task::{Context, Poll};
use core::time::Duration;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use axum::response::sse::Event;
use notify::event::ModifyKind;
use notify::{Event as NotifyEvent, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tellit_md_types::DocumentWatchEvent;
use tokio::sync::{mpsc, watch as tokio_watch};
use tokio_stream::Stream;

use super::ValidatedTarget;

const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(150);
const CLIENT_QUEUE_CAPACITY: usize = 64;

#[derive(Default)]
struct ClientRegistry {
    clients: Mutex<Vec<mpsc::Sender<DocumentWatchEvent>>>,
}

impl ClientRegistry {
    fn subscribe(&self) -> mpsc::Receiver<DocumentWatchEvent> {
        let (tx, rx) = mpsc::channel(CLIENT_QUEUE_CAPACITY);
        if let Ok(mut guard) = self.clients.lock() {
            guard.push(tx);
        }
        rx
    }

    fn broadcast(&self, event: DocumentWatchEvent) {
        if let Ok(mut guard) = self.clients.lock() {
            guard.retain(|tx| match tx.try_send(event) {
                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => true,
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            });
        }
    }
}

/// Manages a non-recursive `notify` watch on the target document's parent directory, tracks the
/// monotonic document revision, and broadcasts debounced [`DocumentWatchEvent`] updates.
pub struct DocumentWatchHub {
    registry: Arc<ClientRegistry>,
    revision: Arc<AtomicU64>,
    shutdown_tx: tokio_watch::Sender<bool>,
}

impl DocumentWatchHub {
    /// Attaches a non-recursive OS watch on `target.canonical_parent` and spawns the debounce loop.
    ///
    /// If initializing or attaching the OS watcher fails (for example due to inotify watch
    /// limits), logs a warning (unless `quiet` is `true`) and continues serving without crashing.
    #[must_use]
    pub fn start(
        target: ValidatedTarget,
        shutdown_tx: tokio_watch::Sender<bool>,
        quiet: bool,
    ) -> Arc<Self> {
        let registry = Arc::new(ClientRegistry::default());
        let revision = Arc::new(AtomicU64::new(1));
        let (sig_tx, sig_rx) = mpsc::unbounded_channel::<()>();

        let watcher = create_parent_watcher(&target, sig_tx, quiet);
        if let Some(watcher) = watcher {
            let loop_registry = Arc::clone(&registry);
            let loop_revision = Arc::clone(&revision);
            let task_shutdown = shutdown_tx.subscribe();
            tokio::spawn(async move {
                run_debounce_loop(
                    watcher,
                    target.canonical_path,
                    sig_rx,
                    loop_registry,
                    loop_revision,
                    task_shutdown,
                    DEFAULT_DEBOUNCE,
                )
                .await;
            });
        }

        Arc::new(Self {
            registry,
            revision,
            shutdown_tx,
        })
    }

    /// Returns the current monotonic document revision (starts at `1`).
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    /// Opens a new SSE stream starting with [`DocumentWatchEvent::Connected`].
    #[must_use]
    pub fn subscribe(&self) -> DocumentWatchStream {
        DocumentWatchStream::new(self.registry.subscribe(), self.shutdown_tx.subscribe())
    }
}

fn create_parent_watcher(
    target: &ValidatedTarget,
    sig_tx: mpsc::UnboundedSender<()>,
    quiet: bool,
) -> Option<RecommendedWatcher> {
    let canonical_target = target.canonical_path.clone();
    let canonical_parent = target.canonical_parent.clone();
    let target_file_name = OsString::from(&target.file_name);

    let mut watcher = match notify::recommended_watcher(move |res: notify::Result<NotifyEvent>| {
        let Ok(event) = res else {
            return;
        };
        if !is_relevant_event_kind(&event.kind) {
            return;
        }
        if event.paths.iter().any(|path| {
            path_matches_target(
                path,
                &canonical_target,
                &canonical_parent,
                &target_file_name,
            )
        }) {
            let _ = sig_tx.send(());
        }
    }) {
        Ok(w) => w,
        Err(err) => {
            if !quiet {
                eprintln!("Warning: live-reload file watcher disabled: {err}");
            }
            return None;
        }
    };

    if let Err(err) = watcher.watch(&target.canonical_parent, RecursiveMode::NonRecursive) {
        if !quiet {
            eprintln!(
                "Warning: failed to watch directory {}: {err}",
                target.canonical_parent.display()
            );
        }
        return None;
    }

    Some(watcher)
}

async fn run_debounce_loop(
    _watcher: RecommendedWatcher,
    canonical_target: PathBuf,
    mut sig_rx: mpsc::UnboundedReceiver<()>,
    registry: Arc<ClientRegistry>,
    revision: Arc<AtomicU64>,
    mut shutdown_rx: tokio_watch::Receiver<bool>,
    debounce: Duration,
) {
    loop {
        tokio::select! {
            () = wait_for_shutdown(&mut shutdown_rx) => return,
            maybe_sig = sig_rx.recv() => {
                if maybe_sig.is_none() {
                    return;
                }
            }
        }

        let timer = tokio::time::sleep(debounce);
        tokio::pin!(timer);

        loop {
            tokio::select! {
                () = wait_for_shutdown(&mut shutdown_rx) => return,
                () = &mut timer => {
                    let exists = tokio::fs::metadata(&canonical_target)
                        .await
                        .is_ok_and(|meta| meta.is_file());
                    revision.fetch_add(1, Ordering::SeqCst);
                    let event = if exists {
                        DocumentWatchEvent::Changed
                    } else {
                        DocumentWatchEvent::Deleted
                    };
                    registry.broadcast(event);
                    break;
                }
                maybe_sig = sig_rx.recv() => match maybe_sig {
                    Some(()) => {
                        timer.as_mut().reset(tokio::time::Instant::now() + debounce);
                    }
                    None => return,
                }
            }
        }
    }
}

async fn wait_for_shutdown(shutdown_rx: &mut tokio_watch::Receiver<bool>) {
    while !*shutdown_rx.borrow_and_update() {
        if shutdown_rx.changed().await.is_err() {
            break;
        }
    }
}

fn is_relevant_event_kind(kind: &EventKind) -> bool {
    !matches!(
        kind,
        EventKind::Access(_) | EventKind::Modify(ModifyKind::Metadata(_))
    )
}

fn path_matches_target(
    path: &Path,
    canonical_target: &Path,
    canonical_parent: &Path,
    target_file_name: &OsStr,
) -> bool {
    if path == canonical_target {
        return true;
    }
    if path.file_name() != Some(target_file_name) {
        return false;
    }
    path.parent().is_some_and(|parent| {
        parent == canonical_parent
            || parent
                .canonicalize()
                .ok()
                .is_some_and(|canon| canon == canonical_parent)
    })
}

/// SSE stream emitting [`DocumentWatchEvent::Connected`] followed by live file updates.
pub struct DocumentWatchStream {
    rx: mpsc::Receiver<DocumentWatchEvent>,
    sent_initial: bool,
    closed: bool,
    shutdown_fut: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl DocumentWatchStream {
    fn new(
        rx: mpsc::Receiver<DocumentWatchEvent>,
        mut shutdown_rx: tokio_watch::Receiver<bool>,
    ) -> Self {
        let shutdown_fut = Box::pin(async move {
            wait_for_shutdown(&mut shutdown_rx).await;
        });
        Self {
            rx,
            sent_initial: false,
            closed: false,
            shutdown_fut,
        }
    }
}

impl Stream for DocumentWatchStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.closed {
            return Poll::Ready(None);
        }

        if self.shutdown_fut.as_mut().poll(cx).is_ready() {
            self.closed = true;
            return Poll::Ready(None);
        }

        if !self.sent_initial {
            self.sent_initial = true;
            return Poll::Ready(Some(Ok(
                Event::default().data(DocumentWatchEvent::Connected.as_str())
            )));
        }

        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(event)) => {
                Poll::Ready(Some(Ok(Event::default().data(event.as_str()))))
            }
            Poll::Ready(None) => {
                self.closed = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, MetadataKind, RenameMode};

    /// Verifies target path matching accepts direct and parent-matched filenames while ignoring siblings and nested files.
    #[test]
    fn matches_target_path_and_ignores_siblings_or_nested_paths() {
        let parent = Path::new("/tmp/docs");
        let target = Path::new("/tmp/docs/README.md");
        let name = OsStr::new("README.md");

        assert!(path_matches_target(target, target, parent, name));
        assert!(!path_matches_target(
            Path::new("/tmp/docs/other.md"),
            target,
            parent,
            name
        ));
        assert!(!path_matches_target(
            Path::new("/tmp/docs/sub/README.md"),
            target,
            parent,
            name
        ));
        assert!(!path_matches_target(
            Path::new("/tmp/other/README.md"),
            target,
            parent,
            name
        ));
    }

    /// Verifies event-kind filtering ignores access/metadata noise while allowing data writes and renames.
    #[test]
    fn filters_out_access_and_metadata_events() {
        assert!(!is_relevant_event_kind(&EventKind::Access(AccessKind::Any)));
        assert!(!is_relevant_event_kind(&EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::Any)
        )));
        assert!(is_relevant_event_kind(&EventKind::Modify(
            ModifyKind::Data(notify::event::DataChange::Content)
        )));
        assert!(is_relevant_event_kind(&EventKind::Modify(
            ModifyKind::Name(RenameMode::Any)
        )));
        assert!(is_relevant_event_kind(&EventKind::Create(
            notify::event::CreateKind::File
        )));
        assert!(is_relevant_event_kind(&EventKind::Remove(
            notify::event::RemoveKind::File
        )));
    }
}
