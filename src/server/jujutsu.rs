//! Jujutsu repository inspection, graph parsing, rebase-isolated diffing, and store access.

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::mem::size_of;
use core::ops::Range;
use core::time::Duration;
use std::collections::HashMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Output;
use std::sync::Mutex;

use tellit_types::{
    ApproveCommitResponse, CommentSide, ConflictBlock, ConflictResolvedLine, ConflictSection,
    DiffChunk, DiffFile, DiffLine, FileConflictState, HighlightedLine, JjChange, JjChangesResponse,
    JjCommentThread, JjCommit, JjDiffResponse, JjGraphRow, JjStatusResponse, LineCountResponse,
    LineRangeSpec, SyntaxSpan, WordDiffSegment,
};
use thiserror::Error;
use tokio::process::Command;

use super::diff_parser::{self, COMMIT_MESSAGE_PATH};
use crate::{LineRange, StoreIndex, ThreadInfo};

const JJ_LOG_NODE_MARKER: &str = "__TELLIT_NODE__";
const JJ_LOG_EDGE_MARKER: &str = "__TELLIT_EDGE__";
const ROOT_CHANGE_ID: &str = "00000000000000000000000000000000";
const UPWARD_CONNECTING_GLYPHS: &str = "│|:╯┘'╰└`├┤┴┼+";
const MAX_ETXTBSY_RETRIES: u32 = 10;
const MAX_BLOB_BYTES: usize = 16 * 1024 * 1024;
const DIFF_CACHE_MAX_ENTRIES: usize = 16;
const DIFF_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const RAW_DIFF_CACHE_MAX_ENTRIES: usize = 16;
const RAW_DIFF_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const FILE_DIFF_CACHE_MAX_ENTRIES: usize = 256;
const FILE_DIFF_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Default total diff-line threshold above which `GET /api/jj/diff` returns a summary response
/// and clients fetch individual file hunks lazily via `GET /api/jj/diff/file`.
pub const DEFAULT_DIFF_SUMMARY_THRESHOLD: usize = 2_000;

const JJ_SNAPSHOT_CONFLICT_CONFIG: &str = "ui.conflict-marker-style=snapshot";
const JJ_GIT_PATH_PREFIX_CONFIG: &str = "diff.git.show-path-prefix=true";
const JJ_FULL_CONTEXT_ARG: &str = "--context=1000000";
const RECHUNK_CONTEXT_LINES: usize = 3;

const JJ_CHANGE_FIELDS_EXPR: &str = r#"change_id ++ "\t" ++ change_id.shortest() ++ "\t" ++ commit_id ++ "\t" ++ if(current_working_copy, "1", "0") ++ "\t" ++ if(empty, "1", "0") ++ "\t" ++ if(immutable, "1", "0") ++ "\t" ++ if(conflict, "1", "0") ++ "\t" ++ if(root, "1", "0") ++ "\t" ++ bookmarks.map(|b| b.name()).join(",") ++ "\t" ++ parents.map(|p| p.commit_id()).join(",") ++ "\t" ++ if(author.name(), author.name(), author.email()) ++ "\t" ++ committer.timestamp().format("%Y-%m-%d %H:%M:%S") ++ "\t" ++ description.first_line()"#;

const JJ_COMMIT_META_TEMPLATE: &str = r#"commit_id ++ "\t" ++ change_id ++ "\t" ++ parents.map(|p| p.commit_id()).join(",") ++ "\t" ++ if(current_working_copy, "1", "0") ++ "\t" ++ if(conflict, "1", "0") ++ "\t" ++ description.escape_json() ++ "\n""#;

const JJ_EVOLOG_TEMPLATE: &str = r#"commit.commit_id() ++ "\t" ++ commit.committer().timestamp().format("%Y-%m-%d %H:%M:%S") ++ "\t" ++ if(commit.current_working_copy(), "1", "0") ++ "\t" ++ if(commit.conflict(), "1", "0") ++ "\t" ++ commit.parents().map(|p| p.commit_id()).join(",") ++ "\t" ++ commit.description().escape_json() ++ "\t" ++ commit.description().first_line() ++ "\n""#;

const JJ_EVOLOG_FALLBACK_TEMPLATE: &str = r#"commit_id ++ "\t" ++ committer.timestamp().format("%Y-%m-%d %H:%M:%S") ++ "\t" ++ if(current_working_copy, "1", "0") ++ "\t" ++ if(conflict, "1", "0") ++ "\t" ++ parents.map(|p| p.commit_id()).join(",") ++ "\t" ++ description.escape_json() ++ "\t" ++ description.first_line() ++ "\n""#;

/// Errors produced when inspecting Jujutsu repositories or updating `.tellit/` state.
#[derive(Debug, Error)]
pub enum JujutsuError {
    /// Spawning an external `jj` process failed.
    #[error("failed to execute {command}: {source}")]
    CommandSpawn {
        /// Program name that failed to spawn.
        command: &'static str,
        /// Underlying OS process launch error.
        #[source]
        source: io::Error,
    },
    /// External `jj` process exited with a non-zero status.
    #[error("{command} error: {stderr}")]
    CommandFailed {
        /// Program name that failed.
        command: &'static str,
        /// Trimmed stderr message from the failed command.
        stderr: String,
    },
    /// Request parameter failed validation (missing, empty, or unsafe path).
    #[error("{0}")]
    InvalidInput(String),
    /// Requested comment thread or revision could not be found.
    #[error("{0}")]
    NotFound(String),
    /// Underlying `.tellit/` review store operation failed.
    #[error("{0}")]
    Store(String),
    /// Filesystem or blocking task I/O error.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Resolved main repository root and `.jj/repo` directory for primary or secondary workspaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JjRepoPaths {
    /// Primary repository root directory containing the shared `.tellit/` store.
    pub main_repo_root: PathBuf,
    /// Shared `.jj/repo` metadata directory (holding `op_heads` and `store`).
    pub jj_repo_dir: PathBuf,
}

/// Raw repository file bytes and detected MIME type returned by `GET /api/blob/{*path}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobPayload {
    /// Unmodified file bytes at the requested revision.
    pub bytes: Vec<u8>,
    /// MIME content type for HTTP response headers.
    pub content_type: &'static str,
}

/// Result of counting lines for `GET /api/line-count/{*path}` with lookup-completeness metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineCountOutcome {
    /// Serialized old/new line count response payload.
    pub counts: LineCountResponse,
    /// `true` when every requested revision lookup succeeded without falling back to `0`.
    pub all_lookups_succeeded: bool,
}

/// Result of computing a diff for `GET /api/jj/diff` with working-copy watch metadata.
#[derive(Debug, Clone)]
pub struct DiffOutcome {
    /// Shared serialized diff payload returned to the client.
    pub response: Arc<JjDiffResponse>,
    /// `true` when this diff represents the current working-copy commit (`@`) against its parent.
    pub is_working_copy_parent_diff: bool,
    /// `true` when commit metadata resolved cleanly to immutable 40-char commit OIDs.
    pub cacheable: bool,
}

/// Result of computing a single file diff for `GET /api/jj/diff/file` with resolved commit IDs.
#[derive(Debug, Clone)]
pub struct DiffFileOutcome {
    /// Parsed and highlighted single-file diff entry (`chunks_loaded: true`).
    pub file: Arc<DiffFile>,
    /// Resolved target commit ID.
    pub commit: String,
    /// Effective base commit ID (parent OID or explicit interdiff base OID).
    pub base_commit: String,
    /// `true` when commit metadata resolved cleanly to immutable 40-char commit OIDs.
    pub cacheable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DiffCacheKey {
    commit: String,
    explicit_base: Option<String>,
    ignore_rebase: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FileDiffCacheKey {
    diff_key: DiffCacheKey,
    path: String,
}

#[derive(Debug, Clone)]
struct CachedDiffFile {
    file: Arc<DiffFile>,
    commit: String,
    base_commit: String,
}

#[derive(Debug, Clone)]
enum DiffFetchMode {
    Interdiff { from: String, to: String },
    DiffRange { from: String, to: String },
    DiffRevision { target: String },
}

struct SplitConflictTarget {
    file_idx: usize,
    path: String,
    old_path: Option<String>,
    conflict_state: FileConflictState,
}

#[derive(Debug)]
struct CachedRawDiff {
    raw_diff: Arc<String>,
    block_ranges: Arc<HashMap<String, Range<usize>>>,
    file_conflicts: Arc<HashMap<String, FileConflictState>>,
    fetch_mode: DiffFetchMode,
    summary: Arc<JjDiffResponse>,
    total_diff_lines: usize,
}

#[derive(Debug)]
struct LruEntry<K, V> {
    key: K,
    value: V,
    approx_bytes: usize,
}

/// Bounded in-memory LRU cache keyed by `K` with both entry-count and approximate-byte limits.
#[derive(Debug)]
struct BoundedLruCache<K, V> {
    /// Ordered from least-recently used (front) to most-recently used (back).
    entries: Vec<LruEntry<K, V>>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl<K: PartialEq, V: Clone> BoundedLruCache<K, V> {
    fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: Vec::new(),
            total_bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    fn get(&mut self, key: &K) -> Option<V> {
        let idx = self.entries.iter().position(|entry| &entry.key == key)?;
        let entry = self.entries.remove(idx);
        let value = entry.value.clone();
        self.entries.push(entry);
        Some(value)
    }

    fn insert(&mut self, key: K, value: V, approx_bytes: usize) {
        if self.max_entries == 0 || approx_bytes > self.max_bytes {
            return;
        }
        if let Some(existing_idx) = self.entries.iter().position(|entry| entry.key == key) {
            let removed = self.entries.remove(existing_idx);
            self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
        }
        while self.entries.len() >= self.max_entries
            || self.total_bytes.saturating_add(approx_bytes) > self.max_bytes
        {
            if self.entries.is_empty() {
                break;
            }
            let evicted = self.entries.remove(0);
            self.total_bytes = self.total_bytes.saturating_sub(evicted.approx_bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);
        self.entries.push(LruEntry {
            key,
            value,
            approx_bytes,
        });
    }
}

fn estimate_diff_file_bytes(file: &DiffFile) -> usize {
    let mut total = size_of::<DiffFile>()
        .saturating_add(file.path.len())
        .saturating_add(file.old_path.as_ref().map_or(0, String::len));
    for chunk in &file.chunks {
        total = total
            .saturating_add(size_of::<DiffChunk>())
            .saturating_add(chunk.header.len());
        for line in &chunk.lines {
            total = total
                .saturating_add(size_of::<DiffLine>())
                .saturating_add(line.content.len())
                .saturating_add(line.syntax_spans.len() * size_of::<SyntaxSpan>())
                .saturating_add(line.word_diff.len() * size_of::<WordDiffSegment>());
        }
        for block in &chunk.conflicts {
            total = total.saturating_add(size_of::<ConflictBlock>());
            for section in &block.sections {
                total = total
                    .saturating_add(size_of::<ConflictSection>())
                    .saturating_add(section.label.len());
                for line in &section.lines {
                    total = total
                        .saturating_add(size_of::<HighlightedLine>())
                        .saturating_add(line.content.len())
                        .saturating_add(line.syntax_spans.len() * size_of::<SyntaxSpan>());
                }
            }
            if let Some(resolved) = &block.resolved {
                for line in resolved {
                    total = total
                        .saturating_add(size_of::<ConflictResolvedLine>())
                        .saturating_add(line.content.len())
                        .saturating_add(line.syntax_spans.len() * size_of::<SyntaxSpan>());
                }
            }
        }
    }
    total
}

fn estimate_cached_diff_file_bytes(cached: &CachedDiffFile) -> usize {
    size_of::<CachedDiffFile>()
        .saturating_add(cached.commit.len())
        .saturating_add(cached.base_commit.len())
        .saturating_add(estimate_diff_file_bytes(&cached.file))
}

fn estimate_diff_bytes(diff: &JjDiffResponse) -> usize {
    let mut total = size_of::<JjDiffResponse>()
        .saturating_add(diff.commit.len())
        .saturating_add(diff.base_commit.len())
        .saturating_add(diff.commit_description.as_ref().map_or(0, String::len));
    for file in &diff.files {
        total = total.saturating_add(estimate_diff_file_bytes(file));
    }
    total
}

fn estimate_raw_diff_bytes(raw: &CachedRawDiff) -> usize {
    let index_bytes: usize = raw
        .block_ranges
        .keys()
        .map(|k| k.len() + size_of::<String>() + size_of::<Range<usize>>())
        .sum();
    let conflict_bytes: usize = raw
        .file_conflicts
        .keys()
        .map(|k| k.len() + size_of::<String>() + size_of::<FileConflictState>())
        .sum();
    size_of::<CachedRawDiff>()
        .saturating_add(raw.raw_diff.len())
        .saturating_add(index_bytes)
        .saturating_add(conflict_bytes)
        .saturating_add(estimate_diff_bytes(&raw.summary))
}

fn is_strict_40_hex_oid(raw: &str) -> bool {
    raw.len() == 40 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

fn build_diff_cache_key(
    target_meta: Option<&CommitMeta>,
    base_meta: Option<&CommitMeta>,
    normalized_base: Option<&str>,
    ignore_rebase: bool,
) -> Option<DiffCacheKey> {
    let target = target_meta?;
    if !is_strict_40_hex_oid(&target.commit_id) {
        return None;
    }
    let explicit_base = match normalized_base {
        Some(_) => {
            let base = base_meta?;
            if !is_strict_40_hex_oid(&base.commit_id) {
                return None;
            }
            Some(base.commit_id.clone())
        }
        None => {
            if target.parents.is_empty() || !target.parents.iter().all(|p| is_strict_40_hex_oid(p))
            {
                return None;
            }
            None
        }
    };
    Some(DiffCacheKey {
        commit: target.commit_id.clone(),
        explicit_base,
        ignore_rebase,
    })
}

#[derive(Debug, Clone)]
struct CommitMeta {
    commit_id: String,
    change_id: String,
    parents: Vec<String>,
    is_working_copy: bool,
    is_conflict: bool,
    description: String,
}

struct ResolvedDiffTargets {
    target_meta: Option<CommitMeta>,
    base_meta: Option<CommitMeta>,
    resolved_target: String,
    normalized_base: Option<String>,
    effective_base: String,
    is_inter_diff: bool,
    is_working_copy_parent_diff: bool,
    cache_key: Option<DiffCacheKey>,
}

fn jj_exact_file_fileset(posix_path: &str) -> String {
    let mut escaped = String::with_capacity(posix_path.len() + 12);
    escaped.push_str("root-file:\"");
    for ch in posix_path.chars() {
        if ch == '\\' || ch == '"' {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped.push('"');
    escaped
}

struct ParsedChangeRow {
    change: JjChange,
    is_root: bool,
}

struct RawEvologEntry {
    commit_id: String,
    timestamp: String,
    is_working_copy: bool,
    is_conflict: bool,
    parents: Vec<String>,
    description: String,
    first_line: String,
}

/// Asynchronous Jujutsu and `.tellit/` review service bound to a repository directory.
#[derive(Debug, Clone)]
pub struct JujutsuService {
    repo_path: PathBuf,
    store_override: Option<PathBuf>,
    diff_cache: Arc<Mutex<BoundedLruCache<DiffCacheKey, Arc<JjDiffResponse>>>>,
    raw_diff_cache: Arc<Mutex<BoundedLruCache<DiffCacheKey, Arc<CachedRawDiff>>>>,
    file_diff_cache: Arc<Mutex<BoundedLruCache<FileDiffCacheKey, CachedDiffFile>>>,
}

impl JujutsuService {
    /// Creates a service operating on `repo_path` with an optional custom `.tellit/` path.
    #[must_use]
    pub fn new(repo_path: PathBuf, store_override: Option<PathBuf>) -> Self {
        Self {
            repo_path,
            store_override,
            diff_cache: Arc::new(Mutex::new(BoundedLruCache::with_limits(
                DIFF_CACHE_MAX_ENTRIES,
                DIFF_CACHE_MAX_BYTES,
            ))),
            raw_diff_cache: Arc::new(Mutex::new(BoundedLruCache::with_limits(
                RAW_DIFF_CACHE_MAX_ENTRIES,
                RAW_DIFF_CACHE_MAX_BYTES,
            ))),
            file_diff_cache: Arc::new(Mutex::new(BoundedLruCache::with_limits(
                FILE_DIFF_CACHE_MAX_ENTRIES,
                FILE_DIFF_CACHE_MAX_BYTES,
            ))),
        }
    }

    /// Returns the workspace root directory configured for this service.
    #[must_use]
    pub fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    /// Resolves the `.tellit/` store directory for this workspace.
    #[must_use]
    pub fn store_dir(&self) -> PathBuf {
        if let Some(ref custom) = self.store_override {
            return custom.clone();
        }
        if let Some(paths) = resolve_jj_repo_paths(&self.repo_path) {
            return paths.main_repo_root.join(".tellit");
        }
        self.repo_path.join(".tellit")
    }

    /// Detects whether `repo_path` is a Jujutsu workspace and resolves optional initial revisions.
    pub async fn detect_status(
        &self,
        commit_ish: Option<&str>,
        compare_with: Option<&str>,
    ) -> JjStatusResponse {
        let target_arg = commit_ish.unwrap_or("@");
        let trimmed_base = compare_with.map(str::trim).filter(|s| !s.is_empty());

        let (root_res, initial_target, initial_base) = tokio::join!(
            self.run_jj(&["root"]),
            self.resolve_initial_target_commit(target_arg),
            async {
                match trimmed_base {
                    Some(base) => Some(self.resolve_revision_to_commit_id(base).await),
                    None => None,
                }
            }
        );

        let Ok(root) = root_res else {
            return JjStatusResponse::not_jj();
        };
        if root.is_empty() {
            return JjStatusResponse::not_jj();
        }

        JjStatusResponse::jj(root).with_initial_revisions(Some(initial_target), initial_base)
    }

    /// Lists Jujutsu revisions and DAG graph rows, or looks up a single change/revset `query`.
    ///
    /// # Errors
    ///
    /// Returns [`JujutsuError`] if running `jj log` fails.
    pub async fn get_changes(
        &self,
        query: Option<&str>,
    ) -> Result<JjChangesResponse, JujutsuError> {
        if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
            let Some(change) = self.get_single_change(q).await? else {
                return Ok(JjChangesResponse {
                    changes: Vec::new(),
                    graph_rows: Vec::new(),
                });
            };
            let graph_rows = alloc::vec![JjGraphRow::standalone(&change)];
            return Ok(JjChangesResponse {
                changes: alloc::vec![change],
                graph_rows,
            });
        }

        self.get_changes_graph().await
    }

    /// Fetches the evolution log (`jj evolog`) for `change_id`, enriched with review state.
    ///
    /// # Errors
    ///
    /// Returns [`JujutsuError`] if `change_id` is empty or running `jj` fails.
    pub async fn get_commits_for_change(
        &self,
        change_id: &str,
    ) -> Result<Vec<JjCommit>, JujutsuError> {
        let trimmed = change_id.trim();
        if trimmed.is_empty() {
            return Err(JujutsuError::InvalidInput(String::from(
                "changeId is required",
            )));
        }

        let raw = self.run_evolog_raw(trimmed).await?;
        let mut entries_by_id: HashMap<String, usize> = HashMap::new();
        let mut entries: Vec<RawEvologEntry> = Vec::new();
        let mut meta_cache: HashMap<String, CommitMeta> = HashMap::new();

        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            let Some(entry) = parse_evolog_line(line) else {
                continue;
            };
            meta_cache.insert(
                entry.commit_id.clone(),
                CommitMeta {
                    commit_id: entry.commit_id.clone(),
                    change_id: String::from(trimmed),
                    parents: entry.parents.clone(),
                    is_working_copy: entry.is_working_copy,
                    is_conflict: entry.is_conflict,
                    description: entry.description.clone(),
                },
            );
            if let Some(&prev_idx) = entries_by_id.get(&entry.commit_id) {
                // Keep the latest occurrence at the end of causal evolution order.
                entries.remove(prev_idx);
                entries_by_id.clear();
                for (idx, item) in entries.iter().enumerate() {
                    entries_by_id.insert(item.commit_id.clone(), idx);
                }
            }
            entries_by_id.insert(entry.commit_id.clone(), entries.len());
            entries.push(entry);
        }

        let store = self.store_dir();
        let change_key = String::from(trimmed);
        let (threads, approved_commits) = tokio::task::spawn_blocking(move || {
            let threads = crate::get_change_threads(&store, &change_key).unwrap_or_default();
            let approved =
                crate::get_change_approved_commits(&store, &change_key).unwrap_or_default();
            (threads, approved)
        })
        .await
        .map_err(|err| JujutsuError::Io(io::Error::other(err)))?;

        let mut commits: Vec<JjCommit> = entries
            .into_iter()
            .map(|entry| JjCommit {
                short_commit_id: short_id(&entry.commit_id),
                commit_id: entry.commit_id,
                parent_commit_ids: entry.parents,
                timestamp: entry.timestamp,
                description: if entry.first_line.is_empty() {
                    String::from("(no description set)")
                } else {
                    entry.first_line
                },
                is_working_copy: entry.is_working_copy,
                is_conflict: entry.is_conflict,
                comment_count: 0,
                unresolved_comment_count: 0,
                approved: false,
                clean_rebase_approved: false,
                clean_rebase_source_commit_id: None,
                clean_rebase_source_commit_number: None,
            })
            .collect();

        apply_threads_to_evolog_commits(&mut commits, &threads);

        for commit in &mut commits {
            commit.approved = approved_commits
                .iter()
                .any(|id| commit_id_matches(id, &commit.commit_id));
        }

        for i in 0..commits.len() {
            if commits[i].approved {
                continue;
            }
            let target_id = commits[i].commit_id.clone();
            let Some(target_meta) = self.cached_commit_meta(&target_id, &mut meta_cache).await
            else {
                continue;
            };
            if target_meta.parents.is_empty() || target_meta.is_conflict {
                continue;
            }

            for j in (0..i).rev() {
                if !commits[j].approved && !commits[j].clean_rebase_approved {
                    continue;
                }
                let earlier_id = commits[j].commit_id.clone();
                let Some(earlier_meta) =
                    self.cached_commit_meta(&earlier_id, &mut meta_cache).await
                else {
                    continue;
                };
                if earlier_meta.parents.is_empty() || earlier_meta.is_conflict {
                    continue;
                }

                if self
                    .is_clean_rebase_between_commits(&earlier_meta, &target_meta)
                    .await
                {
                    let source_id = commits[j]
                        .clean_rebase_source_commit_id
                        .clone()
                        .unwrap_or(earlier_id);
                    let source_number = commits[j]
                        .clean_rebase_source_commit_number
                        .unwrap_or(j + 1);
                    commits[i].clean_rebase_approved = true;
                    commits[i].clean_rebase_source_commit_id = Some(source_id);
                    commits[i].clean_rebase_source_commit_number = Some(source_number);
                    break;
                }
            }
        }

        Ok(commits)
    }

    async fn resolve_diff_targets(
        &self,
        target: &str,
        base: Option<&str>,
        ignore_rebase: bool,
    ) -> Result<ResolvedDiffTargets, JujutsuError> {
        let trimmed_target = target.trim();
        if trimmed_target.is_empty() {
            return Err(JujutsuError::InvalidInput(String::from(
                "target commit or revision is required",
            )));
        }

        let eager_base_ref = base.map(str::trim).filter(|s| {
            !s.is_empty()
                && !matches!(*s, "parent" | "@-" | "@^")
                && !is_direct_parent_expr(s, trimmed_target)
        });

        let (target_meta, eager_base_meta) = match eager_base_ref {
            Some(base_ref) => tokio::join!(
                self.fetch_commit_meta(trimmed_target),
                self.fetch_commit_meta(base_ref),
            ),
            None => (self.fetch_commit_meta(trimmed_target).await, None),
        };
        let resolved_target = target_meta
            .as_ref()
            .map_or_else(|| String::from(trimmed_target), |m| m.commit_id.clone());

        let normalized_base =
            normalize_interdiff_base(base, trimmed_target, &resolved_target).map(String::from);
        let base_meta = match normalized_base.as_deref() {
            Some(base_ref) if eager_base_ref == Some(base_ref) => eager_base_meta,
            Some(base_ref) => self.fetch_commit_meta(base_ref).await,
            None => None,
        };

        let is_inter_diff = normalized_base.is_some();
        let is_working_copy_parent_diff =
            !is_inter_diff && target_meta.as_ref().is_some_and(|m| m.is_working_copy);
        let cache_key = build_diff_cache_key(
            target_meta.as_ref(),
            base_meta.as_ref(),
            normalized_base.as_deref(),
            ignore_rebase,
        );
        let effective_base = match normalized_base.as_deref() {
            Some(base_ref) => base_meta
                .as_ref()
                .map_or_else(|| String::from(base_ref), |m| m.commit_id.clone()),
            None => target_meta
                .as_ref()
                .and_then(|m| m.parents.first().cloned())
                .unwrap_or_else(|| alloc::format!("{resolved_target}-")),
        };

        Ok(ResolvedDiffTargets {
            target_meta,
            base_meta,
            resolved_target,
            normalized_base,
            effective_base,
            is_inter_diff,
            is_working_copy_parent_diff,
            cache_key,
        })
    }

    async fn resolve_commit_descriptions(
        &self,
        resolved: &ResolvedDiffTargets,
    ) -> (String, String) {
        tokio::join!(
            async {
                match resolved.target_meta {
                    Some(ref meta) => meta.description.clone(),
                    None => self.get_commit_description(&resolved.resolved_target).await,
                }
            },
            async {
                if resolved.is_inter_diff {
                    match resolved.base_meta {
                        Some(ref meta) => meta.description.clone(),
                        None => {
                            self.get_commit_description(
                                resolved.normalized_base.as_deref().unwrap_or_default(),
                            )
                            .await
                        }
                    }
                } else {
                    String::new()
                }
            }
        )
    }

    /// Computes a structured diff for `target` (optionally compared from `base`), isolating upstream rebases.
    ///
    /// Diffs with total hunk lines at or below `summary_threshold` (default `2_000`, or bypassed
    /// when `eager` is `true`) are parsed and highlighted eagerly; larger diffs return a fast
    /// summary (`chunks: []`, `chunks_loaded: false`) while caching raw diff slices for O(1)
    /// per-file hydration via [`Self::get_diff_file`].
    ///
    /// # Errors
    ///
    /// Returns [`JujutsuError`] if `target` is empty or `jj diff` fails.
    pub async fn get_diff(
        &self,
        target: &str,
        base: Option<&str>,
        ignore_rebase: bool,
        eager: bool,
        summary_threshold: Option<usize>,
    ) -> Result<DiffOutcome, JujutsuError> {
        let resolved = self
            .resolve_diff_targets(target, base, ignore_rebase)
            .await?;
        let threshold = if eager {
            usize::MAX
        } else {
            summary_threshold.unwrap_or(DEFAULT_DIFF_SUMMARY_THRESHOLD)
        };

        if let Some(ref key) = resolved.cache_key {
            let cached_full = self
                .diff_cache
                .lock()
                .ok()
                .and_then(|mut guard| guard.get(key));
            if let Some(cached) = cached_full {
                return Ok(DiffOutcome {
                    response: cached,
                    is_working_copy_parent_diff: resolved.is_working_copy_parent_diff,
                    cacheable: true,
                });
            }

            let cached_raw = self
                .raw_diff_cache
                .lock()
                .ok()
                .and_then(|mut guard| guard.get(key));
            if let Some(cached_raw) = cached_raw {
                if cached_raw.total_diff_lines > threshold {
                    return Ok(DiffOutcome {
                        response: Arc::clone(&cached_raw.summary),
                        is_working_copy_parent_diff: resolved.is_working_copy_parent_diff,
                        cacheable: true,
                    });
                }

                // Caller requested eager/full mode for a diff whose raw text is already cached.
                let raw_arc = Arc::clone(&cached_raw.raw_diff);
                let ranges_arc = Arc::clone(&cached_raw.block_ranges);
                let conflicts_arc = Arc::clone(&cached_raw.file_conflicts);
                let commit_msg = cached_raw.summary.files.first().cloned();
                let (mut files, split_targets) = tokio::task::spawn_blocking(move || {
                    let mut parsed = diff_parser::parse_unified_git_diff(&raw_arc, &conflicts_arc);
                    if let Some(msg) = commit_msg {
                        parsed.insert(0, msg);
                    }
                    let split_targets =
                        collect_split_conflict_targets(&parsed, &raw_arc, &ranges_arc);
                    (parsed, split_targets)
                })
                .await
                .map_err(|err| JujutsuError::Io(io::Error::other(err)))?;

                if !split_targets.is_empty() {
                    self.recover_split_conflict_files(
                        &mut files,
                        &split_targets,
                        &cached_raw.fetch_mode,
                    )
                    .await;
                }

                let response = Arc::new(JjDiffResponse {
                    commit: cached_raw.summary.commit.clone(),
                    base_commit: cached_raw.summary.base_commit.clone(),
                    commit_description: cached_raw.summary.commit_description.clone(),
                    files,
                    is_empty: cached_raw.summary.is_empty,
                    is_rebase_diff: cached_raw.summary.is_rebase_diff,
                    rebase_ignored: cached_raw.summary.rebase_ignored,
                    rebase_conflict: cached_raw.summary.rebase_conflict,
                });
                if let Ok(mut diff_guard) = self.diff_cache.lock() {
                    let bytes = estimate_diff_bytes(&response);
                    diff_guard.insert(key.clone(), Arc::clone(&response), bytes);
                }
                return Ok(DiffOutcome {
                    response,
                    is_working_copy_parent_diff: resolved.is_working_copy_parent_diff,
                    cacheable: true,
                });
            }
        }

        let mut is_rebase_diff = false;
        let mut rebase_ignored = false;
        let mut rebase_conflict = false;
        let mut isolated_diff: Option<(String, HashMap<String, FileConflictState>, DiffFetchMode)> =
            None;

        if let (Some(_), Some(b_meta), Some(t_meta)) = (
            resolved.normalized_base.as_deref(),
            resolved.base_meta.as_ref(),
            resolved.target_meta.as_ref(),
        ) && b_meta.change_id == t_meta.change_id
            && !b_meta.parents.is_empty()
            && !t_meta.parents.is_empty()
            && b_meta.parents != t_meta.parents
        {
            is_rebase_diff = true;
            if ignore_rebase {
                if let Some((isolated, conflicts)) = self
                    .run_jj_interdiff_with_types(&b_meta.commit_id, &t_meta.commit_id, None)
                    .await
                {
                    rebase_ignored = true;
                    rebase_conflict = !conflicts.is_empty() || t_meta.is_conflict;
                    isolated_diff = Some((
                        isolated,
                        conflicts,
                        DiffFetchMode::Interdiff {
                            from: b_meta.commit_id.clone(),
                            to: t_meta.commit_id.clone(),
                        },
                    ));
                } else {
                    rebase_conflict = true;
                }
            }
        }
        let interdiff_failed = is_rebase_diff && ignore_rebase && !rebase_ignored;

        let (raw_diff, file_conflicts, fetch_mode) = match isolated_diff {
            Some(triple) => triple,
            None => {
                let from_commit = resolved.normalized_base.as_deref().map(|base_ref| {
                    resolved
                        .base_meta
                        .as_ref()
                        .map_or(base_ref, |m| m.commit_id.as_str())
                });
                let mode = match from_commit {
                    Some(from) => DiffFetchMode::DiffRange {
                        from: String::from(from),
                        to: resolved.resolved_target.clone(),
                    },
                    None => DiffFetchMode::DiffRevision {
                        target: resolved.resolved_target.clone(),
                    },
                };
                let (raw, conflicts) = self
                    .run_jj_diff_with_types(from_commit, &resolved.resolved_target, None)
                    .await?;
                (raw, conflicts, mode)
            }
        };

        let (target_desc, base_desc) = self.resolve_commit_descriptions(&resolved).await;
        let commit_description = Some(target_desc.clone());
        let is_inter_diff = resolved.is_inter_diff;

        enum ParsedDiffKind {
            Full {
                files: Vec<DiffFile>,
                split_targets: Vec<SplitConflictTarget>,
            },
            Summary {
                files: Vec<DiffFile>,
                raw_diff: String,
                block_ranges: HashMap<String, Range<usize>>,
                file_conflicts: HashMap<String, FileConflictState>,
                total_diff_lines: usize,
            },
        }

        let parsed = tokio::task::spawn_blocking(move || {
            let commit_msg_file =
                diff_parser::build_commit_message_file(&base_desc, &target_desc, is_inter_diff);
            let mut summary = diff_parser::summarize_unified_git_diff(&raw_diff);
            if summary.total_diff_lines <= threshold {
                let mut files = diff_parser::parse_unified_git_diff(&raw_diff, &file_conflicts);
                files.insert(0, commit_msg_file);
                let split_targets =
                    collect_split_conflict_targets(&files, &raw_diff, &summary.block_ranges);
                ParsedDiffKind::Full {
                    files,
                    split_targets,
                }
            } else {
                apply_file_conflicts(&mut summary.files, &file_conflicts);
                summary.files.insert(0, commit_msg_file);
                ParsedDiffKind::Summary {
                    files: summary.files,
                    raw_diff,
                    block_ranges: summary.block_ranges,
                    file_conflicts,
                    total_diff_lines: summary.total_diff_lines,
                }
            }
        })
        .await
        .map_err(|err| JujutsuError::Io(io::Error::other(err)))?;

        match parsed {
            ParsedDiffKind::Full {
                mut files,
                split_targets,
            } => {
                if !split_targets.is_empty() {
                    self.recover_split_conflict_files(&mut files, &split_targets, &fetch_mode)
                        .await;
                }
                let is_empty = files
                    .iter()
                    .all(|f| f.path == COMMIT_MESSAGE_PATH && f.additions == 0 && f.deletions == 0);
                let response = Arc::new(JjDiffResponse {
                    commit: resolved.resolved_target,
                    base_commit: resolved.effective_base,
                    commit_description,
                    files,
                    is_empty,
                    is_rebase_diff,
                    rebase_ignored,
                    rebase_conflict,
                });
                let cacheable = resolved.cache_key.is_some() && !interdiff_failed;
                if cacheable
                    && let Some(key) = resolved.cache_key
                    && let Ok(mut guard) = self.diff_cache.lock()
                {
                    let bytes = estimate_diff_bytes(&response);
                    guard.insert(key, Arc::clone(&response), bytes);
                }
                Ok(DiffOutcome {
                    response,
                    is_working_copy_parent_diff: resolved.is_working_copy_parent_diff,
                    cacheable,
                })
            }
            ParsedDiffKind::Summary {
                files,
                raw_diff,
                block_ranges,
                file_conflicts,
                total_diff_lines,
            } => {
                let is_empty = files
                    .iter()
                    .all(|f| f.path == COMMIT_MESSAGE_PATH && f.additions == 0 && f.deletions == 0);
                let response = Arc::new(JjDiffResponse {
                    commit: resolved.resolved_target,
                    base_commit: resolved.effective_base,
                    commit_description,
                    files,
                    is_empty,
                    is_rebase_diff,
                    rebase_ignored,
                    rebase_conflict,
                });
                let cacheable = resolved.cache_key.is_some() && !interdiff_failed;
                if cacheable
                    && let Some(key) = resolved.cache_key
                    && let Ok(mut guard) = self.raw_diff_cache.lock()
                {
                    let cached = Arc::new(CachedRawDiff {
                        raw_diff: Arc::new(raw_diff),
                        block_ranges: Arc::new(block_ranges),
                        file_conflicts: Arc::new(file_conflicts),
                        fetch_mode,
                        summary: Arc::clone(&response),
                        total_diff_lines,
                    });
                    let bytes = estimate_raw_diff_bytes(&cached);
                    guard.insert(key, cached, bytes);
                }
                Ok(DiffOutcome {
                    response,
                    is_working_copy_parent_diff: resolved.is_working_copy_parent_diff,
                    cacheable,
                })
            }
        }
    }

    async fn try_get_diff_file_from_caches(
        &self,
        key: &DiffCacheKey,
        clean_path: &str,
        is_commit_msg: bool,
    ) -> Result<Option<DiffFileOutcome>, JujutsuError> {
        // 1. Check full parsed diff cache first.
        let cached_full = self
            .diff_cache
            .lock()
            .ok()
            .and_then(|mut guard| guard.get(key));
        if let Some(full) = cached_full {
            let Some(found) = full.files.iter().find(|f| f.path == clean_path) else {
                return Err(JujutsuError::NotFound(alloc::format!(
                    "file '{clean_path}' not found in diff"
                )));
            };
            return Ok(Some(DiffFileOutcome {
                file: Arc::new(found.clone()),
                commit: full.commit.clone(),
                base_commit: full.base_commit.clone(),
                cacheable: true,
            }));
        }

        // 2. Check per-file parsed diff cache.
        let file_key = FileDiffCacheKey {
            diff_key: key.clone(),
            path: String::from(clean_path),
        };
        let cached_file = self
            .file_diff_cache
            .lock()
            .ok()
            .and_then(|mut guard| guard.get(&file_key));
        if let Some(cached_file) = cached_file {
            return Ok(Some(DiffFileOutcome {
                file: cached_file.file,
                commit: cached_file.commit,
                base_commit: cached_file.base_commit,
                cacheable: true,
            }));
        }

        // 3. Check raw diff cache for O(1) single-file slice extraction.
        let cached_raw = self
            .raw_diff_cache
            .lock()
            .ok()
            .and_then(|mut guard| guard.get(key));
        if let Some(cached_raw) = cached_raw {
            if is_commit_msg {
                if let Some(msg) = cached_raw
                    .summary
                    .files
                    .iter()
                    .find(|f| f.path == COMMIT_MESSAGE_PATH)
                {
                    return Ok(Some(DiffFileOutcome {
                        file: Arc::new(msg.clone()),
                        commit: cached_raw.summary.commit.clone(),
                        base_commit: cached_raw.summary.base_commit.clone(),
                        cacheable: true,
                    }));
                }
            } else {
                let Some(range) = cached_raw.block_ranges.get(clean_path).cloned() else {
                    return Err(JujutsuError::NotFound(alloc::format!(
                        "file '{clean_path}' not found in diff"
                    )));
                };
                let raw_arc = Arc::clone(&cached_raw.raw_diff);
                let conflict_state = cached_raw.file_conflicts.get(clean_path).copied();
                let (parsed, needs_recovery) = tokio::task::spawn_blocking(move || {
                    let block = &raw_arc[range];
                    let needs_recovery = conflict_state.is_some()
                        && diff_parser::has_unclosed_conflict_markers(block);
                    let parsed = diff_parser::parse_single_file_block(block, conflict_state);
                    (parsed, needs_recovery)
                })
                .await
                .map_err(|err| JujutsuError::Io(io::Error::other(err)))?;
                let Some(mut file) = parsed else {
                    return Err(JujutsuError::NotFound(alloc::format!(
                        "file '{clean_path}' not found in diff"
                    )));
                };
                if needs_recovery
                    && let Some(state) = conflict_state
                    && let Some(recovered) = self
                        .refetch_and_rechunk_conflict_file(
                            &cached_raw.fetch_mode,
                            clean_path,
                            file.old_path.as_deref(),
                            state,
                        )
                        .await
                {
                    file = recovered;
                }
                let file_arc = Arc::new(file);
                let commit = cached_raw.summary.commit.clone();
                let base_commit = cached_raw.summary.base_commit.clone();
                if let Ok(mut file_guard) = self.file_diff_cache.lock() {
                    let entry = CachedDiffFile {
                        file: Arc::clone(&file_arc),
                        commit: commit.clone(),
                        base_commit: base_commit.clone(),
                    };
                    let bytes = estimate_cached_diff_file_bytes(&entry);
                    file_guard.insert(file_key, entry, bytes);
                }
                return Ok(Some(DiffFileOutcome {
                    file: file_arc,
                    commit,
                    base_commit,
                    cacheable: true,
                }));
            }
        }

        Ok(None)
    }

    /// Parses and returns a single [`DiffFile`] (including `"Commit Message"`) for `GET /api/jj/diff/file`.
    ///
    /// # Errors
    ///
    /// Returns [`JujutsuError::InvalidInput`] for invalid paths/targets, [`JujutsuError::NotFound`]
    /// when `raw_path` is not part of the diff, or command/I/O errors.
    pub async fn get_diff_file(
        &self,
        target: &str,
        base: Option<&str>,
        ignore_rebase: bool,
        raw_path: &str,
    ) -> Result<DiffFileOutcome, JujutsuError> {
        let trimmed_target = target.trim();
        if trimmed_target.is_empty() {
            return Err(JujutsuError::InvalidInput(String::from(
                "target commit or revision is required",
            )));
        }

        let trimmed_path = raw_path.trim();
        if trimmed_path.is_empty() {
            return Err(JujutsuError::InvalidInput(String::from("path is required")));
        }

        let is_commit_msg = trimmed_path == COMMIT_MESSAGE_PATH;
        let clean_path = if is_commit_msg {
            String::from(COMMIT_MESSAGE_PATH)
        } else {
            validate_repo_relative_path(trimmed_path)?
                .to_string_lossy()
                .replace('\\', "/")
        };

        // Fast path: when target (and optional interdiff base) are already full 40-char commit
        // OIDs, probe the in-memory caches directly without spawning `jj log` subprocesses.
        let fast_key = if is_strict_40_hex_oid(trimmed_target) {
            match normalize_interdiff_base(base, trimmed_target, trimmed_target) {
                None => Some(DiffCacheKey {
                    commit: trimmed_target.to_ascii_lowercase(),
                    explicit_base: None,
                    ignore_rebase,
                }),
                Some(base_ref) if is_strict_40_hex_oid(base_ref) => Some(DiffCacheKey {
                    commit: trimmed_target.to_ascii_lowercase(),
                    explicit_base: Some(base_ref.to_ascii_lowercase()),
                    ignore_rebase,
                }),
                Some(_) => None,
            }
        } else {
            None
        };

        if let Some(ref key) = fast_key
            && let Some(hit) = self
                .try_get_diff_file_from_caches(key, &clean_path, is_commit_msg)
                .await?
        {
            return Ok(hit);
        }

        let resolved = self
            .resolve_diff_targets(target, base, ignore_rebase)
            .await?;

        if let Some(ref key) = resolved.cache_key
            && fast_key.as_ref() != Some(key)
            && let Some(hit) = self
                .try_get_diff_file_from_caches(key, &clean_path, is_commit_msg)
                .await?
        {
            return Ok(hit);
        }

        // 4. Cold fallback: build commit message or fetch single-file diff directly.
        if is_commit_msg {
            let (target_desc, base_desc) = self.resolve_commit_descriptions(&resolved).await;
            let file_arc = Arc::new(diff_parser::build_commit_message_file(
                &base_desc,
                &target_desc,
                resolved.is_inter_diff,
            ));
            let cacheable = resolved.cache_key.is_some();
            if let Some(key) = resolved.cache_key
                && let Ok(mut guard) = self.file_diff_cache.lock()
            {
                let entry = CachedDiffFile {
                    file: Arc::clone(&file_arc),
                    commit: resolved.resolved_target.clone(),
                    base_commit: resolved.effective_base.clone(),
                };
                let bytes = estimate_cached_diff_file_bytes(&entry);
                guard.insert(
                    FileDiffCacheKey {
                        diff_key: key,
                        path: clean_path,
                    },
                    entry,
                    bytes,
                );
            }
            return Ok(DiffFileOutcome {
                file: file_arc,
                commit: resolved.resolved_target,
                base_commit: resolved.effective_base,
                cacheable,
            });
        }

        let fileset = jj_exact_file_fileset(&clean_path);
        let mut isolated_diff: Option<(String, HashMap<String, FileConflictState>, DiffFetchMode)> =
            None;
        let mut interdiff_failed = false;
        if let (Some(_), Some(b_meta), Some(t_meta)) = (
            resolved.normalized_base.as_deref(),
            resolved.base_meta.as_ref(),
            resolved.target_meta.as_ref(),
        ) && b_meta.change_id == t_meta.change_id
            && !b_meta.parents.is_empty()
            && !t_meta.parents.is_empty()
            && b_meta.parents != t_meta.parents
            && ignore_rebase
        {
            isolated_diff = self
                .run_jj_interdiff_with_types(&b_meta.commit_id, &t_meta.commit_id, Some(&fileset))
                .await
                .map(|(raw, conflicts)| {
                    (
                        raw,
                        conflicts,
                        DiffFetchMode::Interdiff {
                            from: b_meta.commit_id.clone(),
                            to: t_meta.commit_id.clone(),
                        },
                    )
                });
            interdiff_failed = isolated_diff.is_none();
        }

        let (raw_single, file_conflicts, fetch_mode) = match isolated_diff {
            Some(triple) => triple,
            None => {
                let from_commit = resolved.normalized_base.as_deref().map(|base_ref| {
                    resolved
                        .base_meta
                        .as_ref()
                        .map_or(base_ref, |m| m.commit_id.as_str())
                });
                let mode = match from_commit {
                    Some(from) => DiffFetchMode::DiffRange {
                        from: String::from(from),
                        to: resolved.resolved_target.clone(),
                    },
                    None => DiffFetchMode::DiffRevision {
                        target: resolved.resolved_target.clone(),
                    },
                };
                let (raw, conflicts) = self
                    .run_jj_diff_with_types(from_commit, &resolved.resolved_target, Some(&fileset))
                    .await?;
                (raw, conflicts, mode)
            }
        };

        let conflict_state = file_conflicts.get(&clean_path).copied();
        let target_path_for_parse = clean_path.clone();
        let (parsed, needs_recovery) = tokio::task::spawn_blocking(move || {
            let Some(block) =
                diff_parser::extract_file_block_by_path(&raw_single, &target_path_for_parse)
            else {
                return (None, false);
            };
            let needs_recovery =
                conflict_state.is_some() && diff_parser::has_unclosed_conflict_markers(block);
            let parsed = diff_parser::parse_single_file_block(block, conflict_state);
            (parsed, needs_recovery)
        })
        .await
        .map_err(|err| JujutsuError::Io(io::Error::other(err)))?;

        let Some(mut file) = parsed else {
            return Err(JujutsuError::NotFound(alloc::format!(
                "file '{clean_path}' not found in diff"
            )));
        };
        if needs_recovery
            && let Some(state) = conflict_state
            && let Some(recovered) = self
                .refetch_and_rechunk_conflict_file(
                    &fetch_mode,
                    &clean_path,
                    file.old_path.as_deref(),
                    state,
                )
                .await
        {
            file = recovered;
        }
        let file_arc = Arc::new(file);
        let cacheable = resolved.cache_key.is_some() && !interdiff_failed;
        if cacheable
            && let Some(key) = resolved.cache_key
            && let Ok(mut guard) = self.file_diff_cache.lock()
        {
            let file_key = FileDiffCacheKey {
                diff_key: key,
                path: clean_path,
            };
            let entry = CachedDiffFile {
                file: Arc::clone(&file_arc),
                commit: resolved.resolved_target.clone(),
                base_commit: resolved.effective_base.clone(),
            };
            let bytes = estimate_cached_diff_file_bytes(&entry);
            guard.insert(file_key, entry, bytes);
        }

        Ok(DiffFileOutcome {
            file: file_arc,
            commit: resolved.resolved_target,
            base_commit: resolved.effective_base,
            cacheable,
        })
    }

    /// Reads raw file bytes for `raw_path` at Jujutsu revision `raw_rev` (or `working`/`.`).
    ///
    /// # Errors
    ///
    /// Returns [`JujutsuError::InvalidInput`] for invalid paths/revisions or oversized files,
    /// [`JujutsuError::NotFound`] if the file does not exist at `raw_rev`, or command/I/O errors.
    pub async fn get_blob_content(
        &self,
        raw_path: &str,
        raw_rev: Option<&str>,
    ) -> Result<BlobPayload, JujutsuError> {
        let clean_path = validate_repo_relative_path(raw_path)?;
        if clean_path == Path::new(COMMIT_MESSAGE_PATH) {
            return Err(JujutsuError::NotFound(String::from(
                "blob content not available for virtual commit message",
            )));
        }

        let rev = normalize_blob_rev(raw_rev)?;
        let content_type = blob_content_type(&clean_path);

        if rev == "working" || rev == "." {
            let repo_path = self.repo_path.clone();
            let bytes =
                tokio::task::spawn_blocking(move || read_working_file(&repo_path, &clean_path))
                    .await
                    .map_err(|err| JujutsuError::Io(io::Error::other(err)))??;
            return Ok(BlobPayload {
                bytes,
                content_type,
            });
        }

        let rel_posix = clean_path.to_string_lossy().replace('\\', "/");
        let rev_arg = alloc::format!("--revision={rev}");
        let args = [
            "--no-pager",
            "--ignore-working-copy",
            "--color=never",
            "--config",
            JJ_SNAPSHOT_CONFLICT_CONFIG,
            "file",
            "show",
            &rev_arg,
            "--",
            &rel_posix,
        ];
        let output = run_command_with_retry("jj", &self.repo_path, &args).await?;
        if !output.status.success() {
            return Err(JujutsuError::NotFound(alloc::format!(
                "file '{rel_posix}' not found at revision '{rev}'"
            )));
        }
        if output.stdout.len() > MAX_BLOB_BYTES {
            return Err(JujutsuError::InvalidInput(String::from(
                "file exceeds 16 MiB display limit",
            )));
        }

        Ok(BlobPayload {
            bytes: output.stdout,
            content_type,
        })
    }

    /// Counts total lines for `raw_path` at `old_ref` (`old_path` if renamed) and/or `new_ref`.
    ///
    /// # Errors
    ///
    /// Returns [`JujutsuError::InvalidInput`] if any path or revision argument fails validation.
    pub async fn get_line_count(
        &self,
        raw_path: &str,
        old_ref: Option<&str>,
        new_ref: Option<&str>,
        old_path: Option<&str>,
    ) -> Result<LineCountOutcome, JujutsuError> {
        let clean_new = validate_repo_relative_path(raw_path)?;
        let new_str = clean_new.to_string_lossy().replace('\\', "/");
        if new_str == COMMIT_MESSAGE_PATH {
            return Ok(LineCountOutcome {
                counts: LineCountResponse {
                    old_line_count: Some(0),
                    new_line_count: Some(0),
                },
                all_lookups_succeeded: false,
            });
        }

        let clean_old = match old_path.map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => validate_repo_relative_path(p)?
                .to_string_lossy()
                .replace('\\', "/"),
            None => new_str.clone(),
        };

        let old_rev = match old_ref.map(str::trim).filter(|s| !s.is_empty()) {
            Some(r) => Some(normalize_blob_rev(Some(r))?),
            None => None,
        };
        let new_rev = match new_ref.map(str::trim).filter(|s| !s.is_empty()) {
            Some(r) => Some(normalize_blob_rev(Some(r))?),
            None => None,
        };

        let ((old_line_count, old_ok), (new_line_count, new_ok)) = tokio::join!(
            async {
                match old_rev.as_deref() {
                    Some(rev) => match self.get_blob_content(&clean_old, Some(rev)).await {
                        Ok(blob) => (Some(count_blob_lines(&blob.bytes)), true),
                        Err(_) => (Some(0), false),
                    },
                    None => (None, true),
                }
            },
            async {
                match new_rev.as_deref() {
                    Some(rev) => match self.get_blob_content(&new_str, Some(rev)).await {
                        Ok(blob) => (Some(count_blob_lines(&blob.bytes)), true),
                        Err(_) => (Some(0), false),
                    },
                    None => (None, true),
                }
            }
        );

        Ok(LineCountOutcome {
            counts: LineCountResponse {
                old_line_count,
                new_line_count,
            },
            all_lookups_succeeded: old_ok && new_ok,
        })
    }

    /// Loads `.tellit/` comment threads mapped to `old` (base) and `new` (target) sides.
    ///
    /// # Errors
    ///
    /// Returns [`JujutsuError`] if `target` is empty or the blocking task fails.
    pub async fn get_comments_for_diff(
        &self,
        target: &str,
        base: Option<&str>,
    ) -> Result<Vec<JjCommentThread>, JujutsuError> {
        let trimmed_target = target.trim();
        if trimmed_target.is_empty() {
            return Err(JujutsuError::InvalidInput(String::from(
                "target commit or revision is required",
            )));
        }

        let eager_base_ref = base.map(str::trim).filter(|s| {
            !s.is_empty()
                && !matches!(*s, "parent" | "@-" | "@^")
                && !is_direct_parent_expr(s, trimmed_target)
        });

        let (target_meta, eager_base_meta) = match eager_base_ref {
            Some(base_ref) => tokio::join!(
                self.fetch_commit_meta(trimmed_target),
                self.fetch_commit_meta(base_ref),
            ),
            None => (self.fetch_commit_meta(trimmed_target).await, None),
        };
        let target_commit_id = target_meta
            .as_ref()
            .map_or_else(|| String::from(trimmed_target), |m| m.commit_id.clone());
        let target_change_id = target_meta.as_ref().map(|m| m.change_id.clone());

        let normalized_base = normalize_interdiff_base(base, trimmed_target, &target_commit_id);
        let base_meta = match normalized_base {
            Some(base_ref) if eager_base_ref == Some(base_ref) => eager_base_meta,
            Some(base_ref) => self.fetch_commit_meta(base_ref).await,
            None => None,
        };
        let base_commit_id = resolve_comment_base_commit_id(
            normalized_base,
            base_meta.as_ref(),
            target_meta.as_ref(),
            &target_commit_id,
        );

        let store = self.store_dir();
        let change_id_for_store = target_change_id.clone();
        let target_commit_for_store = target_commit_id.clone();

        let (change_threads, target_only_threads) = tokio::task::spawn_blocking(move || {
            let change_threads = change_id_for_store
                .as_deref()
                .and_then(|cid| crate::get_change_threads(&store, cid).ok())
                .unwrap_or_default();
            let target_threads = if change_id_for_store.is_none() {
                crate::get_commit_thread_infos(&store, &target_commit_for_store).unwrap_or_default()
            } else {
                Vec::new()
            };
            (change_threads, target_threads)
        })
        .await
        .map_err(|err| JujutsuError::Io(io::Error::other(err)))?;

        Ok(map_threads_for_diff(
            &target_commit_id,
            base_commit_id.as_deref(),
            change_threads,
            target_only_threads,
        ))
    }

    /// Creates a new `.tellit/` comment thread on `commit_id` (optionally anchored to
    /// `anchor_commit_id`) and returns its UUID.
    ///
    /// # Errors
    ///
    /// Returns [`JujutsuError::InvalidInput`] if `commit_id`, `anchor_commit_id`, `file_path`,
    /// `line_range`, or `content` is invalid or does not resolve to a unique commit, or another
    /// [`JujutsuError`] if running `jj` or writing to `.tellit/` fails.
    pub async fn add_comment(
        &self,
        commit_id: &str,
        anchor_commit_id: Option<&str>,
        file_path: &str,
        line_range: Option<LineRangeSpec>,
        content: &str,
    ) -> Result<String, JujutsuError> {
        let trimmed_commit = validate_comment_rev_syntax("commitId", commit_id)?;
        let trimmed_anchor = match anchor_commit_id {
            Some(raw) => Some(validate_comment_rev_syntax("anchorCommitId", raw)?),
            None => None,
        };
        if content.trim().is_empty() {
            return Err(JujutsuError::InvalidInput(String::from(
                "non-empty content is required",
            )));
        }

        let clean_path = validate_repo_relative_path(file_path)?;
        let range = match line_range {
            Some(spec) => {
                if spec.start == 0 || spec.end == 0 || spec.start > spec.end {
                    return Err(JujutsuError::InvalidInput(String::from(
                        "invalid lineRange: expected 1-based start <= end",
                    )));
                }
                Some(LineRange {
                    start: spec.start,
                    end: spec.end,
                })
            }
            None => None,
        };

        let (target_ids, resolved_anchor) = match trimmed_anchor {
            Some(anchor_rev) => {
                let (target_ids, anchor_ids) = tokio::try_join!(
                    self.resolve_unique_comment_rev("commitId", trimmed_commit),
                    self.resolve_unique_comment_rev("anchorCommitId", anchor_rev),
                )?;
                (target_ids, Some(anchor_ids.commit_id))
            }
            None => (
                self.resolve_unique_comment_rev("commitId", trimmed_commit)
                    .await?,
                None,
            ),
        };

        let store = self.store_dir();
        let repo_root = self.repo_path.clone();
        let content_owned = String::from(content);

        tokio::task::spawn_blocking(move || {
            crate::write_comment_thread(
                &store,
                &repo_root,
                &repo_root,
                &target_ids.change_id,
                &target_ids.commit_id,
                resolved_anchor,
                &clean_path,
                range,
                content_owned,
            )
            .map_err(|err| JujutsuError::Store(err.to_string()))
        })
        .await
        .map_err(|err| JujutsuError::Io(io::Error::other(err)))?
    }

    async fn resolve_unique_comment_rev(
        &self,
        field: &str,
        trimmed_rev: &str,
    ) -> Result<crate::RevisionIds, JujutsuError> {
        let rev_arg = alloc::format!("--revision={trimmed_rev}");
        let output = match self
            .run_jj(&[
                "log",
                &rev_arg,
                "--limit=2",
                "--no-graph",
                "-T",
                crate::JJ_REV_INFO_TEMPLATE,
            ])
            .await
        {
            Ok(out) => out,
            Err(JujutsuError::CommandFailed { stderr, .. })
                if is_jj_revision_input_error(&stderr) =>
            {
                return Err(JujutsuError::InvalidInput(alloc::format!(
                    "invalid {field} '{trimmed_rev}': {stderr}"
                )));
            }
            Err(err) => return Err(err),
        };

        crate::parse_rev_info_output(&output).map_err(|err| match err {
            crate::RevInfoParseError::Empty => JujutsuError::InvalidInput(alloc::format!(
                "{field} '{trimmed_rev}' did not resolve to any commit"
            )),
            crate::RevInfoParseError::Multiple => JujutsuError::InvalidInput(alloc::format!(
                "{field} '{trimmed_rev}' resolved to multiple commits; specify a single commit"
            )),
            crate::RevInfoParseError::Malformed => JujutsuError::Store(alloc::format!(
                "unexpected jj log output for {field} '{trimmed_rev}'"
            )),
        })
    }

    /// Appends a reply to an existing `.tellit/` comment thread and returns the canonical UUID.
    ///
    /// # Errors
    ///
    /// Returns [`JujutsuError`] if `content` is empty, the thread is missing, or writing fails.
    pub async fn reply_comment(
        &self,
        thread_id: &str,
        content: &str,
    ) -> Result<String, JujutsuError> {
        let trimmed_id = thread_id.trim();
        if trimmed_id.is_empty() || content.trim().is_empty() {
            return Err(JujutsuError::InvalidInput(String::from(
                "threadId and non-empty content are required",
            )));
        }

        let store = self.store_dir();
        let id_owned = String::from(trimmed_id);
        let content_owned = String::from(content);
        tokio::task::spawn_blocking(move || {
            crate::reply_comment(&store, &id_owned, content_owned).map_err(map_store_lookup_error)
        })
        .await
        .map_err(|err| JujutsuError::Io(io::Error::other(err)))?
    }

    /// Marks an existing `.tellit/` thread resolved or unresolved.
    ///
    /// # Errors
    ///
    /// Returns [`JujutsuError`] if the thread is missing or writing fails.
    pub async fn resolve_comment(
        &self,
        thread_id: &str,
        unresolve: bool,
    ) -> Result<tellit_types::ResolveCommentResponse, JujutsuError> {
        let trimmed_id = thread_id.trim();
        if trimmed_id.is_empty() {
            return Err(JujutsuError::InvalidInput(String::from(
                "threadId is required",
            )));
        }

        let store = self.store_dir();
        let id_owned = String::from(trimmed_id);
        let (canonical_id, resolved) = tokio::task::spawn_blocking(move || {
            crate::resolve_comment(&store, &id_owned, unresolve).map_err(map_store_lookup_error)
        })
        .await
        .map_err(|err| JujutsuError::Io(io::Error::other(err)))??;

        Ok(tellit_types::ResolveCommentResponse {
            thread_id: canonical_id,
            resolved,
        })
    }

    /// Records or revokes approval for `target` in `.tellit/`.
    ///
    /// # Errors
    ///
    /// Returns [`JujutsuError`] if `target` is empty, cannot be resolved, or writing fails.
    pub async fn set_approval(
        &self,
        target: &str,
        disapprove: bool,
    ) -> Result<ApproveCommitResponse, JujutsuError> {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return Err(JujutsuError::InvalidInput(String::from(
                "commitId is required",
            )));
        }

        let store = self.store_dir();
        let repo_root = self.repo_path.clone();
        let target_owned = String::from(trimmed);
        let outcome = tokio::task::spawn_blocking(move || {
            crate::set_commit_approval_in(&repo_root, &store, Some(&target_owned), disapprove)
                .map_err(|err| JujutsuError::Store(err.to_string()))
        })
        .await
        .map_err(|err| JujutsuError::Io(io::Error::other(err)))??;

        Ok(ApproveCommitResponse {
            change_id: outcome.change_id,
            commit_id: outcome.commit_id,
            approved: outcome.approved,
        })
    }

    async fn get_changes_graph(&self) -> Result<JjChangesResponse, JujutsuError> {
        let template = alloc::format!(
            "\"{JJ_LOG_NODE_MARKER}\\t\" ++ {JJ_CHANGE_FIELDS_EXPR} ++ \"\\n{JJ_LOG_EDGE_MARKER}\\n\""
        );
        let output = self.run_jj_raw(&["log", "-T", &template]).await?;
        let mut parsed = parse_jj_log_graph(&output);
        let mut meta_cache: HashMap<String, CommitMeta> = HashMap::new();

        // Load the entire `.tellit/` store in a single pass rather than walking it per change.
        let store = self.store_dir();
        let store_index = tokio::task::spawn_blocking(move || StoreIndex::load(&store))
            .await
            .map_err(|err| JujutsuError::Io(io::Error::other(err)))?;

        for change in &mut parsed.changes {
            let threads = store_index.change_threads(&change.change_id);
            let approved_commits = store_index.change_approved_commits(&change.change_id);
            let direct_approved = store_index.is_commit_approved(&change.commit_id);
            self.populate_change_review_state(
                change,
                &threads,
                &approved_commits,
                direct_approved,
                &mut meta_cache,
            )
            .await;
        }

        // Sync enriched `JjChange` values back into `graph_rows`.
        let enriched_by_commit: HashMap<&str, &JjChange> = parsed
            .changes
            .iter()
            .map(|c| (c.commit_id.as_str(), c))
            .collect();
        for row in &mut parsed.graph_rows {
            if let JjGraphRow::Commit { change, .. } = row
                && let Some(&updated) = enriched_by_commit.get(change.commit_id.as_str())
            {
                **change = updated.clone();
            }
        }

        Ok(parsed)
    }

    async fn get_single_change(&self, query: &str) -> Result<Option<JjChange>, JujutsuError> {
        let template = alloc::format!("{JJ_CHANGE_FIELDS_EXPR} ++ \"\\n\"");
        let output = if is_plain_id_token(query) {
            let change_rev = alloc::format!("--revision=change_id({query})");
            match self
                .run_jj(&[
                    "log",
                    &change_rev,
                    "--limit=1",
                    "--no-graph",
                    "-T",
                    &template,
                ])
                .await
            {
                Ok(out) if !out.is_empty() => out,
                _ => {
                    let direct_rev = alloc::format!("--revision={query}");
                    match self
                        .run_jj(&[
                            "log",
                            &direct_rev,
                            "--limit=1",
                            "--no-graph",
                            "-T",
                            &template,
                        ])
                        .await
                    {
                        Ok(out) => out,
                        Err(_) => return Ok(None),
                    }
                }
            }
        } else {
            let direct_rev = alloc::format!("--revision={query}");
            match self
                .run_jj(&[
                    "log",
                    &direct_rev,
                    "--limit=1",
                    "--no-graph",
                    "-T",
                    &template,
                ])
                .await
            {
                Ok(out) => out,
                Err(_) => return Ok(None),
            }
        };

        let Some(first_line) = output.lines().find(|l| !l.trim().is_empty()) else {
            return Ok(None);
        };
        let parts: Vec<&str> = first_line.split('\t').collect();
        let Some(parsed) = parse_jj_change_fields(&parts) else {
            return Ok(None);
        };

        let mut change = parsed.change;
        let store = self.store_dir();
        let cid = change.change_id.clone();
        let commit_id = change.commit_id.clone();
        let (threads, approved_commits, direct_approved) = tokio::task::spawn_blocking(move || {
            let index = StoreIndex::load(&store);
            let threads = index.change_threads(&cid);
            let approved = index.change_approved_commits(&cid);
            let direct_approved = index.is_commit_approved(&commit_id);
            (threads, approved, direct_approved)
        })
        .await
        .map_err(|err| JujutsuError::Io(io::Error::other(err)))?;

        let mut meta_cache = HashMap::new();
        self.populate_change_review_state(
            &mut change,
            &threads,
            &approved_commits,
            direct_approved,
            &mut meta_cache,
        )
        .await;

        Ok(Some(change))
    }

    async fn populate_change_review_state(
        &self,
        change: &mut JjChange,
        threads: &[ThreadInfo],
        approved_commits: &[String],
        direct_store_approved: bool,
        meta_cache: &mut HashMap<String, CommitMeta>,
    ) {
        change.comment_count = threads.len();
        change.unresolved_comment_count = threads.iter().filter(|t| !t.resolved).count();

        let is_directly_approved = direct_store_approved
            || approved_commits
                .iter()
                .any(|id| commit_id_matches(id, &change.commit_id));

        if is_directly_approved {
            change.approved = true;
            change.clean_rebase_approved = false;
            return;
        }

        change.approved = false;
        change.clean_rebase_approved = false;

        if approved_commits.is_empty() || change.parent_commit_ids.is_empty() || change.is_conflict
        {
            return;
        }
        let Some(target_meta) = self.cached_commit_meta(&change.commit_id, meta_cache).await else {
            return;
        };
        if target_meta.parents.is_empty() || target_meta.is_conflict {
            return;
        }

        for earlier_id in approved_commits.iter().rev() {
            let Some(earlier_meta) = self.cached_commit_meta(earlier_id, meta_cache).await else {
                continue;
            };
            if earlier_meta.parents.is_empty() || earlier_meta.is_conflict {
                continue;
            }
            if self
                .is_clean_rebase_between_commits(&earlier_meta, &target_meta)
                .await
            {
                change.clean_rebase_approved = true;
                return;
            }
        }
    }

    async fn resolve_initial_target_commit(&self, commitish: &str) -> String {
        if commitish == "@" || commitish == "HEAD" {
            let template = r#"commit_id ++ "\t" ++ change_id ++ "\t" ++ if(empty, "1", "0") ++ "\t" ++ if(root, "1", "0") ++ "\t" ++ description.first_line() ++ "\n""#;
            if let Ok(output) = self
                .run_jj(&[
                    "log",
                    "--revision=ancestors(@, 20)",
                    "--no-graph",
                    "-T",
                    template,
                ])
                .await
            {
                let mut first_non_root: Option<String> = None;
                let store = self.store_dir();
                for line in output.lines().filter(|l| !l.trim().is_empty()) {
                    let parts: Vec<&str> = line.split('\t').collect();
                    if parts.len() < 4 {
                        continue;
                    }
                    let commit_id = parts[0];
                    let change_id = parts[1];
                    let is_empty = parts[2] == "1";
                    let is_root = parts[3] == "1" || change_id == ROOT_CHANGE_ID;
                    let desc = parts[4..].join("\t");
                    if commit_id.is_empty() || change_id.is_empty() || is_root {
                        continue;
                    }
                    if first_non_root.is_none() {
                        first_non_root = Some(String::from(commit_id));
                    }
                    if !(is_empty && desc.trim().is_empty()) {
                        return String::from(commit_id);
                    }
                    let store_clone = store.clone();
                    let cid_owned = String::from(change_id);
                    let has_threads = tokio::task::spawn_blocking(move || {
                        crate::get_change_threads(&store_clone, &cid_owned)
                            .is_ok_and(|t| !t.is_empty())
                    })
                    .await
                    .unwrap_or(false);
                    if has_threads {
                        return String::from(commit_id);
                    }
                }
                if let Some(fallback) = first_non_root {
                    return fallback;
                }
            }
            return String::from(commitish);
        }

        self.resolve_revision_to_commit_id(commitish).await
    }

    async fn resolve_revision_to_commit_id(&self, rev: &str) -> String {
        if is_plain_id_token(rev) {
            let change_rev = alloc::format!("--revision=change_id({rev})");
            if let Ok(out) = self
                .run_jj(&[
                    "log",
                    &change_rev,
                    "--limit=1",
                    "--no-graph",
                    "-T",
                    "commit_id",
                ])
                .await
                && !out.is_empty()
            {
                return out;
            }
        }
        let direct_rev = alloc::format!("--revision={rev}");
        if let Ok(out) = self
            .run_jj(&[
                "log",
                &direct_rev,
                "--limit=1",
                "--no-graph",
                "-T",
                "commit_id",
            ])
            .await
            && !out.is_empty()
        {
            return out;
        }
        String::from(rev)
    }

    async fn run_evolog_raw(&self, change_id: &str) -> Result<String, JujutsuError> {
        let candidates = if is_plain_id_token(change_id) {
            alloc::vec![
                alloc::format!("--revision=change_id({change_id})"),
                alloc::format!("--revision={change_id}"),
            ]
        } else {
            alloc::vec![alloc::format!("--revision={change_id}")]
        };

        for rev_arg in &candidates {
            if let Ok(out) = self
                .run_jj_raw(&[
                    "evolog",
                    rev_arg,
                    "--reversed",
                    "--no-graph",
                    "-T",
                    JJ_EVOLOG_TEMPLATE,
                ])
                .await
            {
                return Ok(out);
            }
        }

        for rev_arg in &candidates {
            if let Ok(out) = self
                .run_jj_raw(&[
                    "log",
                    rev_arg,
                    "--reversed",
                    "--no-graph",
                    "-T",
                    JJ_EVOLOG_FALLBACK_TEMPLATE,
                ])
                .await
            {
                return Ok(out);
            }
        }

        Ok(String::new())
    }

    async fn cached_commit_meta(
        &self,
        rev: &str,
        cache: &mut HashMap<String, CommitMeta>,
    ) -> Option<CommitMeta> {
        if let Some(existing) = cache.get(rev) {
            return Some(existing.clone());
        }
        let fetched = self.fetch_commit_meta(rev).await?;
        cache.insert(String::from(rev), fetched.clone());
        cache.insert(fetched.commit_id.clone(), fetched.clone());
        Some(fetched)
    }

    async fn fetch_commit_meta(&self, rev: &str) -> Option<CommitMeta> {
        let rev_arg = alloc::format!("--revision={rev}");
        let output = self
            .run_jj(&[
                "log",
                &rev_arg,
                "--limit=1",
                "--no-graph",
                "-T",
                JJ_COMMIT_META_TEMPLATE,
            ])
            .await
            .ok()?;
        let line = output.lines().find(|l| !l.trim().is_empty())?;
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 6 {
            return None;
        }
        let commit_id = parts[0].trim();
        let change_id = parts[1].trim();
        if commit_id.is_empty() || change_id.is_empty() {
            return None;
        }
        let parents = parts[2]
            .split(',')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        let is_working_copy = parts[3].trim() == "1";
        let is_conflict = parts[4].trim() == "1";
        let description = serde_json::from_str::<String>(parts[5]).unwrap_or_default();
        Some(CommitMeta {
            commit_id: String::from(commit_id),
            change_id: String::from(change_id),
            parents,
            is_working_copy,
            is_conflict,
            description,
        })
    }

    async fn get_commit_description(&self, rev: &str) -> String {
        let rev_arg = alloc::format!("--revision={rev}");
        self.run_jj(&[
            "log",
            &rev_arg,
            "--limit=1",
            "--no-graph",
            "-T",
            "description",
        ])
        .await
        .unwrap_or_default()
    }

    async fn run_jj_interdiff_with_types(
        &self,
        from_commit: &str,
        to_commit: &str,
        fileset: Option<&str>,
    ) -> Option<(String, HashMap<String, FileConflictState>)> {
        let from_arg = alloc::format!("--from={from_commit}");
        let to_arg = alloc::format!("--to={to_commit}");

        let mut git_args = alloc::vec![
            "--config",
            JJ_SNAPSHOT_CONFLICT_CONFIG,
            "--config",
            JJ_GIT_PATH_PREFIX_CONFIG,
            "interdiff",
            from_arg.as_str(),
            to_arg.as_str(),
            "--git",
        ];
        let mut types_args =
            alloc::vec!["interdiff", from_arg.as_str(), to_arg.as_str(), "--types",];
        if let Some(fs) = fileset {
            git_args.push("--");
            git_args.push(fs);
            types_args.push("--");
            types_args.push(fs);
        }

        let (git_res, types_res) =
            tokio::join!(self.run_jj_raw(&git_args), self.run_jj_raw(&types_args));
        let raw_git = git_res.ok()?;
        let raw_diff = strip_jj_interdiff_description_block(&raw_git).to_owned();
        let raw_types = types_res.ok()?;
        Some((raw_diff, parse_jj_diff_types(&raw_types)))
    }

    async fn run_jj_diff_with_types(
        &self,
        from_commit: Option<&str>,
        target_commit: &str,
        fileset: Option<&str>,
    ) -> Result<(String, HashMap<String, FileConflictState>), JujutsuError> {
        let rev_arg;
        let from_arg;
        let to_arg;
        let mut git_args = alloc::vec![
            "--config",
            JJ_SNAPSHOT_CONFLICT_CONFIG,
            "--config",
            JJ_GIT_PATH_PREFIX_CONFIG,
            "diff",
        ];
        let mut types_args = alloc::vec!["diff"];

        match from_commit {
            Some(from) => {
                from_arg = alloc::format!("--from={from}");
                to_arg = alloc::format!("--to={target_commit}");
                git_args.push(from_arg.as_str());
                git_args.push(to_arg.as_str());
                types_args.push(from_arg.as_str());
                types_args.push(to_arg.as_str());
            }
            None => {
                rev_arg = alloc::format!("--revision={target_commit}");
                git_args.push(rev_arg.as_str());
                types_args.push(rev_arg.as_str());
            }
        }
        git_args.push("--git");
        types_args.push("--types");

        if let Some(fs) = fileset {
            git_args.push("--");
            git_args.push(fs);
            types_args.push("--");
            types_args.push(fs);
        }

        let (git_res, types_res) =
            tokio::join!(self.run_jj_raw(&git_args), self.run_jj_raw(&types_args));
        let raw_diff = git_res?;
        let raw_types = types_res?;
        Ok((raw_diff, parse_jj_diff_types(&raw_types)))
    }

    async fn fetch_full_context_file_diff(
        &self,
        fetch_mode: &DiffFetchMode,
        path: &str,
        old_path: Option<&str>,
    ) -> Option<String> {
        let new_fs = jj_exact_file_fileset(path);
        let old_fs = old_path.filter(|&o| o != path).map(jj_exact_file_fileset);
        let from_arg;
        let to_arg;
        let rev_arg;

        let mut args = alloc::vec![
            "--config",
            JJ_SNAPSHOT_CONFLICT_CONFIG,
            "--config",
            JJ_GIT_PATH_PREFIX_CONFIG,
        ];
        match fetch_mode {
            DiffFetchMode::Interdiff { from, to } => {
                from_arg = alloc::format!("--from={from}");
                to_arg = alloc::format!("--to={to}");
                args.push("interdiff");
                args.push(from_arg.as_str());
                args.push(to_arg.as_str());
            }
            DiffFetchMode::DiffRange { from, to } => {
                from_arg = alloc::format!("--from={from}");
                to_arg = alloc::format!("--to={to}");
                args.push("diff");
                args.push(from_arg.as_str());
                args.push(to_arg.as_str());
            }
            DiffFetchMode::DiffRevision { target } => {
                rev_arg = alloc::format!("--revision={target}");
                args.push("diff");
                args.push(rev_arg.as_str());
            }
        }
        args.push("--git");
        args.push(JJ_FULL_CONTEXT_ARG);
        args.push("--");
        if let Some(ref old_fs) = old_fs {
            args.push(old_fs.as_str());
        }
        args.push(new_fs.as_str());

        let raw = self.run_jj_raw(&args).await.ok()?;
        if matches!(fetch_mode, DiffFetchMode::Interdiff { .. }) {
            Some(strip_jj_interdiff_description_block(&raw).to_owned())
        } else {
            Some(raw)
        }
    }

    async fn refetch_and_rechunk_conflict_file(
        &self,
        fetch_mode: &DiffFetchMode,
        path: &str,
        old_path: Option<&str>,
        conflict_state: FileConflictState,
    ) -> Option<DiffFile> {
        let raw_full = self
            .fetch_full_context_file_diff(fetch_mode, path, old_path)
            .await?;
        let target_path = String::from(path);
        tokio::task::spawn_blocking(move || {
            let block = diff_parser::extract_file_block_by_path(&raw_full, &target_path)?;
            if diff_parser::has_unclosed_conflict_markers(block) {
                return None;
            }
            let mut file =
                diff_parser::rechunk_full_context_diff_block(block, RECHUNK_CONTEXT_LINES)?;
            file.conflict_state = Some(conflict_state);
            Some(file)
        })
        .await
        .ok()?
    }

    async fn recover_split_conflict_files(
        &self,
        files: &mut [DiffFile],
        targets: &[SplitConflictTarget],
        fetch_mode: &DiffFetchMode,
    ) {
        for target in targets {
            if let Some(recovered) = self
                .refetch_and_rechunk_conflict_file(
                    fetch_mode,
                    &target.path,
                    target.old_path.as_deref(),
                    target.conflict_state,
                )
                .await
            {
                files[target.file_idx] = recovered;
            }
        }
    }

    async fn is_clean_rebase_between_commits(
        &self,
        earlier: &CommitMeta,
        target: &CommitMeta,
    ) -> bool {
        // Reject conflicted commits up front: `jj interdiff` between an unconflicted revision and
        // its unresolved conflicted rebase produces empty output.
        if earlier.is_conflict
            || target.is_conflict
            || earlier.parents.is_empty()
            || target.parents.is_empty()
        {
            return false;
        }
        if normalize_desc_for_compare(&earlier.description)
            != normalize_desc_for_compare(&target.description)
        {
            return false;
        }
        if !is_hex_oid(&earlier.commit_id) || !is_hex_oid(&target.commit_id) {
            return false;
        }

        let from_arg = alloc::format!("--from={}", earlier.commit_id);
        let to_arg = alloc::format!("--to={}", target.commit_id);
        let subcommand = if earlier.parents != target.parents {
            "interdiff"
        } else {
            "diff"
        };
        self.run_jj_raw(&[subcommand, &from_arg, &to_arg, "--types"])
            .await
            .is_ok_and(|out| out.trim().is_empty())
    }

    async fn run_jj(&self, args: &[&str]) -> Result<String, JujutsuError> {
        let out = self.run_jj_raw(args).await?;
        Ok(out.trim().to_string())
    }

    async fn run_jj_raw(&self, args: &[&str]) -> Result<String, JujutsuError> {
        let mut effective = Vec::with_capacity(args.len() + 3);
        effective.push("--no-pager");
        effective.push("--ignore-working-copy");
        effective.push("--color=never");
        effective.extend_from_slice(args);

        let output = run_command_with_retry("jj", &self.repo_path, &effective).await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(JujutsuError::CommandFailed {
                command: "jj",
                stderr,
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end_matches(['\r', '\n'])
            .to_string())
    }
}

/// Lists repository-relative paths modified in the current working-copy commit (`@`) without
/// snapshotting the working copy.
pub async fn list_working_copy_diff_files(repo_path: &Path) -> Option<Vec<PathBuf>> {
    let args = [
        "--no-pager",
        "--ignore-working-copy",
        "--color=never",
        "diff",
        "--revision=@",
        "--name-only",
    ];
    let output = run_command_with_retry("jj", repo_path, &args).await.ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let paths = stdout
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect();
    Some(paths)
}

/// Resolves the root directory of the active Jujutsu workspace containing `repo_dir`.
#[must_use]
pub fn find_jj_workspace_root(repo_dir: &Path) -> Option<PathBuf> {
    let start_dir = repo_dir
        .canonicalize()
        .unwrap_or_else(|_| repo_dir.to_path_buf());
    let mut cur = start_dir.as_path();
    loop {
        if cur.join(".jj").is_dir() {
            return Some(cur.to_path_buf());
        }
        cur = cur.parent()?;
    }
}

/// Resolves `.jj/repo` and main repository root for both primary and secondary workspaces.
#[must_use]
pub fn resolve_jj_repo_paths(repo_dir: &Path) -> Option<JjRepoPaths> {
    let start_dir = repo_dir
        .canonicalize()
        .unwrap_or_else(|_| repo_dir.to_path_buf());
    let mut cur = start_dir.as_path();
    loop {
        let jj_dir = cur.join(".jj");
        let jj_repo = jj_dir.join("repo");
        if jj_repo.is_file() {
            let target = std::fs::read_to_string(&jj_repo).ok()?;
            let trimmed = target.trim();
            if trimmed.is_empty() {
                return None;
            }
            let target_path = Path::new(trimmed);
            let resolved = if target_path.is_relative() {
                jj_dir.join(target_path)
            } else {
                target_path.to_path_buf()
            };
            let canonical_repo = resolved.canonicalize().unwrap_or(resolved);
            let main_repo_root = canonical_repo.parent()?.parent()?.to_path_buf();
            return Some(JjRepoPaths {
                main_repo_root,
                jj_repo_dir: canonical_repo,
            });
        }
        if jj_repo.is_dir() {
            return Some(JjRepoPaths {
                main_repo_root: cur.to_path_buf(),
                jj_repo_dir: jj_repo,
            });
        }
        cur = cur.parent()?;
    }
}

async fn run_command_with_retry(
    program: &'static str,
    dir: &Path,
    args: &[&str],
) -> Result<Output, JujutsuError> {
    let mut attempt = 0u32;
    loop {
        let mut cmd = Command::new(program);
        cmd.args(args).current_dir(dir).kill_on_drop(true);
        match cmd.output().await {
            Ok(output) => return Ok(output),
            Err(err)
                if err.kind() == io::ErrorKind::ExecutableFileBusy
                    && attempt < MAX_ETXTBSY_RETRIES =>
            {
                tokio::time::sleep(Duration::from_millis(1u64 << attempt.min(5))).await;
                attempt += 1;
            }
            Err(err) => {
                return Err(JujutsuError::CommandSpawn {
                    command: program,
                    source: err,
                });
            }
        }
    }
}

/// Parses `jj log` graph output emitted with `JJ_LOG_NODE_MARKER` and `JJ_LOG_EDGE_MARKER`.
#[must_use]
pub fn parse_jj_log_graph(raw_output: &str) -> JjChangesResponse {
    let lines: Vec<&str> = raw_output.lines().collect();
    let mut changes: Vec<JjChange> = Vec::new();
    let mut graph_rows: Vec<JjGraphRow> = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }

        if let Some(node_idx) = line.find(JJ_LOG_NODE_MARKER) {
            let raw_prefix = line[..node_idx].trim_end();
            let graph_cols: Vec<char> = raw_prefix.chars().collect();
            let mut parts_iter = line[node_idx..].split('\t');
            let _marker = parts_iter.next();
            let parts: Vec<&str> = parts_iter.collect();
            let parsed = parse_jj_change_fields(&parts);

            let next_line = lines.get(i + 1).copied().unwrap_or("");
            let edge_idx = next_line.find(JJ_LOG_EDGE_MARKER);

            let Some(parsed) = parsed else {
                if edge_idx.is_some() {
                    i += 1;
                }
                i += 1;
                continue;
            };
            if parsed.is_root {
                if edge_idx.is_some() {
                    i += 1;
                }
                i += 1;
                continue;
            }

            let change = parsed.change;
            let mut down_cols: Vec<usize> = Vec::new();
            let mut edge_connector_cols: Option<Vec<char>> = None;

            if let Some(e_idx) = edge_idx {
                i += 1;
                let edge_prefix = next_line[..e_idx].trim_end();
                let edge_chars: Vec<char> = edge_prefix.chars().collect();
                if edge_chars
                    .iter()
                    .all(|c| matches!(c, '│' | '|' | ':' | ' '))
                {
                    for (col, &ch) in edge_chars.iter().enumerate() {
                        if matches!(ch, '│' | '|' | ':') {
                            down_cols.push(col);
                        }
                    }
                } else {
                    for (col, &ch) in edge_chars.iter().enumerate() {
                        if UPWARD_CONNECTING_GLYPHS.contains(ch) {
                            down_cols.push(col);
                        }
                    }
                    edge_connector_cols = Some(edge_chars);
                }
            }

            changes.push(change.clone());
            graph_rows.push(JjGraphRow::Commit {
                key: change.commit_id.clone(),
                graph_cols,
                down_cols,
                change: alloc::boxed::Box::new(change),
            });

            if let Some(conn_cols) = edge_connector_cols {
                let row_idx = graph_rows.len();
                graph_rows.push(JjGraphRow::Connector {
                    key: alloc::format!("connector-{row_idx}"),
                    graph_cols: conn_cols,
                    is_elided: false,
                    bridges_elided: false,
                });
            }

            i += 1;
            continue;
        }

        if line.contains(JJ_LOG_EDGE_MARKER) {
            i += 1;
            continue;
        }

        let bridges_elided = line.contains("(elided revisions)");
        let without_elided = if let Some(idx) = line.find("(elided revisions)") {
            &line[..idx]
        } else {
            line
        };
        let trimmed_right = without_elided.trim_end();
        let is_pure_spacer = !trimmed_right.is_empty()
            && trimmed_right
                .chars()
                .all(|c| matches!(c, '│' | '|' | ':' | ' '));

        if trimmed_right.is_empty() || (!bridges_elided && is_pure_spacer) {
            i += 1;
            continue;
        }

        let row_idx = graph_rows.len();
        let graph_cols: Vec<char> = trimmed_right.chars().collect();
        let is_elided = graph_cols.contains(&'~');
        graph_rows.push(JjGraphRow::Connector {
            key: alloc::format!("connector-{row_idx}"),
            graph_cols,
            is_elided,
            bridges_elided,
        });
        i += 1;
    }

    // Prune downward stems when the following row has no glyph in that column.
    let len = graph_rows.len();
    for r in 0..len {
        let next_cols: Option<Vec<char>> = if r + 1 < len {
            Some(match &graph_rows[r + 1] {
                JjGraphRow::Commit { graph_cols, .. }
                | JjGraphRow::Connector { graph_cols, .. } => graph_cols.clone(),
            })
        } else {
            None
        };
        if let JjGraphRow::Commit { down_cols, .. } = &mut graph_rows[r] {
            match next_cols {
                Some(cols) => {
                    down_cols.retain(|&col| cols.get(col).copied().unwrap_or(' ') != ' ');
                }
                None => down_cols.clear(),
            }
        }
    }

    JjChangesResponse {
        changes,
        graph_rows,
    }
}

fn parse_jj_change_fields(parts: &[&str]) -> Option<ParsedChangeRow> {
    if parts.len() < 12 {
        return None;
    }
    let change_id = parts[0].trim();
    let shortest_change_id = parts[1].trim();
    let commit_id = parts[2].trim();
    if change_id.is_empty() || commit_id.is_empty() {
        return None;
    }

    let is_working_copy = parts[3] == "1";
    let is_empty = parts[4] == "1";
    let is_immutable = parts[5] == "1";
    let is_conflict = parts[6] == "1";
    let is_root = parts[7] == "1" || change_id == ROOT_CHANGE_ID;

    let bookmarks: Vec<String> = parts[8]
        .split(',')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let parent_commit_ids: Vec<String> = parts[9]
        .split(',')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let author = String::from(parts[10].trim());
    let timestamp = String::from(parts[11].trim());
    let raw_desc = parts[12..].join("\t");
    let trimmed_desc = raw_desc.trim();
    let has_description = !trimmed_desc.is_empty();

    let change = JjChange {
        change_id: String::from(change_id),
        short_change_id: short_id(change_id),
        shortest_change_id: if shortest_change_id.is_empty() {
            change_id.chars().take(1).collect()
        } else {
            String::from(shortest_change_id)
        },
        commit_id: String::from(commit_id),
        short_commit_id: short_id(commit_id),
        is_working_copy,
        is_empty,
        has_description,
        is_immutable,
        is_conflict,
        bookmarks,
        parent_commit_ids,
        author,
        timestamp,
        description: if has_description {
            String::from(trimmed_desc)
        } else {
            String::from("(no description set)")
        },
        comment_count: 0,
        unresolved_comment_count: 0,
        approved: false,
        clean_rebase_approved: false,
    };

    Some(ParsedChangeRow { change, is_root })
}

/// Strips the leading synthetic `JJ-COMMIT-DESCRIPTION` diff block emitted by `jj interdiff --git`
/// whenever the compared commit descriptions differ.
fn strip_jj_interdiff_description_block(raw: &str) -> &str {
    let mut lines = raw.split_inclusive('\n');
    let (Some(l1), Some(l2), Some(l3)) = (lines.next(), lines.next(), lines.next()) else {
        return raw;
    };
    if l1.trim_end_matches(['\r', '\n'])
        != "diff --git a/JJ-COMMIT-DESCRIPTION b/JJ-COMMIT-DESCRIPTION"
        || l2.trim_end_matches(['\r', '\n']) != "--- JJ-COMMIT-DESCRIPTION"
        || l3.trim_end_matches(['\r', '\n']) != "+++ JJ-COMMIT-DESCRIPTION"
    {
        return raw;
    }

    let mut offset = l1.len() + l2.len() + l3.len();
    for line in lines {
        if line.starts_with("diff --git ") {
            return &raw[offset..];
        }
        offset += line.len();
    }
    ""
}

/// Expands a Jujutsu rename path segment (`prefix{old => new}suffix`) to its target path.
///
/// Jujutsu always places rename braces on whole `/`-delimited path-component boundaries, so
/// nested or literal braces inside component names are skipped via depth tracking.
fn expand_jj_rename_target_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel_arrow) = raw[search_from..].find(" => ") {
        let arrow = search_from + rel_arrow;
        let after_arrow = arrow + " => ".len();

        let mut open = None;
        let mut depth = 0usize;
        for idx in (0..arrow).rev() {
            match bytes[idx] {
                b'}' => depth += 1,
                b'{' => {
                    if depth > 0 {
                        depth -= 1;
                    } else if idx == 0 || bytes[idx - 1] == b'/' {
                        open = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }

        let mut close = None;
        let mut depth = 0usize;
        for (idx, &b) in bytes.iter().enumerate().skip(after_arrow) {
            match b {
                b'{' => depth += 1,
                b'}' => {
                    if depth > 0 {
                        depth -= 1;
                    } else if idx + 1 == bytes.len() || bytes[idx + 1] == b'/' {
                        close = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }

        if let (Some(open), Some(close)) = (open, close) {
            let prefix = &raw[..open];
            let new_part = &raw[after_arrow..close];
            let suffix = &raw[close + 1..];
            if new_part.is_empty()
                && (prefix.is_empty() || prefix.ends_with('/'))
                && let Some(trimmed_suffix) = suffix.strip_prefix('/')
            {
                return alloc::format!("{prefix}{trimmed_suffix}");
            }
            return alloc::format!("{prefix}{new_part}{suffix}");
        }

        search_from = after_arrow;
    }

    String::from(raw)
}

/// Parses `jj diff --types` / `jj interdiff --types` output into per-file conflict states.
fn parse_jj_diff_types(raw: &str) -> HashMap<String, FileConflictState> {
    let mut conflicts = HashMap::new();
    for raw_line in raw.lines() {
        let line = raw_line.trim_end_matches('\r');
        let bytes = line.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' {
            continue;
        }
        let valid_code = |b: u8| b.is_ascii_uppercase() || b == b'-';
        if !valid_code(bytes[0]) || !valid_code(bytes[1]) {
            continue;
        }
        let state = match (bytes[0], bytes[1]) {
            (b'C', b'C') => FileConflictState::BothConflicted,
            (b'C', _) => FileConflictState::Resolved,
            (_, b'C') => FileConflictState::Unresolved,
            _ => continue,
        };
        #[cfg(windows)]
        let normalized_path = line[3..].replace('\\', "/");
        #[cfg(windows)]
        let path = expand_jj_rename_target_path(&normalized_path);
        #[cfg(not(windows))]
        let path = expand_jj_rename_target_path(&line[3..]);
        if !path.is_empty() {
            conflicts.insert(path, state);
        }
    }
    conflicts
}

fn apply_file_conflicts(
    files: &mut [DiffFile],
    file_conflicts: &HashMap<String, FileConflictState>,
) {
    if file_conflicts.is_empty() {
        return;
    }
    for file in files {
        if let Some(&state) = file_conflicts.get(&file.path) {
            file.conflict_state = Some(state);
        }
    }
}

fn collect_split_conflict_targets(
    files: &[DiffFile],
    raw_diff: &str,
    block_ranges: &HashMap<String, Range<usize>>,
) -> Vec<SplitConflictTarget> {
    let mut targets = Vec::new();
    for (file_idx, file) in files.iter().enumerate() {
        let Some(conflict_state) = file.conflict_state else {
            continue;
        };
        let Some(range) = block_ranges.get(&file.path) else {
            continue;
        };
        if diff_parser::has_unclosed_conflict_markers(&raw_diff[range.clone()]) {
            targets.push(SplitConflictTarget {
                file_idx,
                path: file.path.clone(),
                old_path: file.old_path.clone(),
                conflict_state,
            });
        }
    }
    targets
}

fn parse_evolog_line(line: &str) -> Option<RawEvologEntry> {
    let parts: Vec<&str> = line.split('\t').collect();
    if parts.len() < 6 {
        return None;
    }
    let commit_id = parts[0].trim();
    if commit_id.is_empty() {
        return None;
    }
    let timestamp = String::from(parts[1].trim());
    let is_working_copy = parts[2] == "1";
    let is_conflict = parts[3] == "1";
    let parents: Vec<String> = parts[4]
        .split(',')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let description = serde_json::from_str::<String>(parts[5]).unwrap_or_default();
    let first_line = parts[6..].join("\t").trim().to_string();

    Some(RawEvologEntry {
        commit_id: String::from(commit_id),
        timestamp,
        is_working_copy,
        is_conflict,
        parents,
        description,
        first_line,
    })
}

fn insert_thread(
    ordered_ids: &mut Vec<String>,
    by_id: &mut HashMap<String, JjCommentThread>,
    thread: ThreadInfo,
    side: CommentSide,
    overwrite: bool,
) {
    let exists = by_id.contains_key(&thread.thread_id);
    if exists && !overwrite {
        return;
    }
    if !exists {
        ordered_ids.push(thread.thread_id.clone());
    }
    by_id.insert(thread.thread_id.clone(), thread_info_to_wire(thread, side));
}

fn resolve_comment_base_commit_id(
    normalized_base: Option<&str>,
    base_meta: Option<&CommitMeta>,
    target_meta: Option<&CommitMeta>,
    target_commit_id: &str,
) -> Option<String> {
    let candidate = match normalized_base {
        Some(base_ref) => {
            Some(base_meta.map_or_else(|| String::from(base_ref), |m| m.commit_id.clone()))
        }
        None => target_meta.and_then(|m| m.parents.first().cloned()),
    };
    candidate.filter(|base_cid| {
        let trimmed = base_cid.trim();
        !trimmed.is_empty() && !commit_id_matches(trimmed, target_commit_id)
    })
}

fn apply_threads_to_evolog_commits(commits: &mut Vec<JjCommit>, threads: &[ThreadInfo]) {
    // Prepend historical revisions referenced in `.tellit/` by directory commit that are absent
    // from evolog; anchor commits never synthesize fake revisions.
    let mut historical: Vec<JjCommit> = Vec::new();
    for thread in threads {
        let exists = commits
            .iter()
            .chain(historical.iter())
            .any(|c| commit_id_matches(&c.commit_id, &thread.commit_id));
        if !exists {
            historical.push(JjCommit {
                commit_id: thread.commit_id.clone(),
                short_commit_id: short_id(&thread.commit_id),
                parent_commit_ids: Vec::new(),
                timestamp: String::new(),
                description: String::from("(historical revision)"),
                is_working_copy: false,
                is_conflict: false,
                comment_count: 0,
                unresolved_comment_count: 0,
                approved: false,
                clean_rebase_approved: false,
                clean_rebase_source_commit_id: None,
                clean_rebase_source_commit_number: None,
            });
        }
    }
    if !historical.is_empty() {
        historical.append(commits);
        *commits = historical;
    }

    for thread in threads {
        if let Some(commit) = commits
            .iter_mut()
            .find(|c| commit_id_matches(&c.commit_id, &thread.commit_id))
        {
            commit.comment_count += 1;
            if !thread.resolved {
                commit.unresolved_comment_count += 1;
            }
        }
    }
}

fn has_distinct_anchor_commit(thread: &ThreadInfo) -> bool {
    thread
        .anchor_commit_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|a| !a.is_empty() && !commit_id_matches(a, &thread.commit_id))
}

fn map_threads_for_diff(
    target_commit_id: &str,
    base_commit_id: Option<&str>,
    change_threads: Vec<ThreadInfo>,
    target_only_threads: Vec<ThreadInfo>,
) -> Vec<JjCommentThread> {
    let source_threads = if change_threads.is_empty() {
        target_only_threads
    } else {
        change_threads
    };
    let mut ordered_ids: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, JjCommentThread> = HashMap::new();

    if let Some(base_cid) = base_commit_id {
        for t in &source_threads {
            if commit_id_matches(t.effective_anchor_commit_id(), base_cid) {
                insert_thread(
                    &mut ordered_ids,
                    &mut by_id,
                    t.clone(),
                    CommentSide::Old,
                    true,
                );
            }
        }
    }

    for t in &source_threads {
        if commit_id_matches(t.effective_anchor_commit_id(), target_commit_id) {
            insert_thread(
                &mut ordered_ids,
                &mut by_id,
                t.clone(),
                CommentSide::New,
                false,
            );
        }
    }
    for t in source_threads {
        let fallback_side = if has_distinct_anchor_commit(&t) {
            CommentSide::Old
        } else {
            CommentSide::New
        };
        insert_thread(&mut ordered_ids, &mut by_id, t, fallback_side, false);
    }

    ordered_ids
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect()
}

fn thread_info_to_wire(thread: ThreadInfo, side: CommentSide) -> JjCommentThread {
    let effective_anchor = String::from(thread.effective_anchor_commit_id());
    let originated_commit_id = has_distinct_anchor_commit(&thread).then_some(thread.commit_id);
    JjCommentThread {
        id: thread.thread_id,
        change_id: thread.change_id,
        commit_id: effective_anchor,
        originated_commit_id,
        file_path: thread.filepath,
        side,
        line_range: thread.line_range.map(|lr| LineRangeSpec {
            start: lr.start,
            end: lr.end,
        }),
        comments: thread.comments,
        resolved: thread.resolved,
    }
}

/// Validates and normalizes a repository-relative path, rejecting traversal, absolute paths, and `.git`/`.jj` metadata.
///
/// # Errors
///
/// Returns [`JujutsuError::InvalidInput`] if `raw` is empty, contains NUL bytes, is absolute,
/// traverses upward with `..`, or targets internal `.git` or `.jj` directories.
pub fn validate_repo_relative_path(raw: &str) -> Result<PathBuf, JujutsuError> {
    if raw.contains('\0') {
        return Err(JujutsuError::InvalidInput(String::from(
            "filePath cannot contain NUL bytes",
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(JujutsuError::InvalidInput(String::from(
            "filePath cannot be empty",
        )));
    }
    if trimmed == COMMIT_MESSAGE_PATH {
        return Ok(PathBuf::from(COMMIT_MESSAGE_PATH));
    }
    let normalized = trimmed.replace('\\', "/");
    let path = Path::new(&normalized);
    if path.is_absolute() || normalized.starts_with('/') {
        return Err(JujutsuError::InvalidInput(String::from(
            "filePath must be repository-relative",
        )));
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(seg) => {
                if seg == ".git" || seg == ".jj" {
                    return Err(JujutsuError::InvalidInput(String::from(
                        "filePath cannot target repository metadata directories",
                    )));
                }
                clean.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(JujutsuError::InvalidInput(String::from(
                    "filePath cannot escape the repository root",
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(JujutsuError::InvalidInput(String::from(
            "filePath cannot be empty",
        )));
    }
    Ok(clean)
}

const MAX_COMMENT_REV_LEN: usize = 256;

fn validate_comment_rev_syntax<'a>(field: &str, raw: &'a str) -> Result<&'a str, JujutsuError> {
    if raw.chars().any(char::is_control) {
        return Err(JujutsuError::InvalidInput(alloc::format!(
            "{field} contains invalid control characters"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(JujutsuError::InvalidInput(alloc::format!(
            "{field} cannot be empty"
        )));
    }
    if trimmed.len() > MAX_COMMENT_REV_LEN {
        return Err(JujutsuError::InvalidInput(alloc::format!(
            "{field} exceeds maximum length of {MAX_COMMENT_REV_LEN} bytes"
        )));
    }
    if trimmed.starts_with('-') {
        return Err(JujutsuError::InvalidInput(alloc::format!(
            "{field} cannot start with '-'"
        )));
    }
    Ok(trimmed)
}

fn is_jj_revision_input_error(stderr: &str) -> bool {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.lines().any(|line| {
        let l = line.trim_start();
        l.starts_with("config error:")
            || l.starts_with("internal error:")
            || l.starts_with("error: there is no jj repo")
            || l.starts_with("there is no jj repo")
    }) {
        return false;
    }
    lower.contains("failed to parse revset")
        || (lower.contains("revision ")
            && (lower.contains("doesn't exist") || lower.contains("does not exist")))
        || lower.contains("is ambiguous")
        || lower.contains("not a valid revision")
        || lower.contains("not a valid hexadecimal prefix")
        || lower.contains("doesn't have a working-copy commit")
        || lower.contains("resolved to more than one")
        || lower.contains("invalid commit id")
        || lower.contains("invalid change id")
}

fn normalize_blob_rev(raw_rev: Option<&str>) -> Result<String, JujutsuError> {
    let Some(trimmed) = raw_rev.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(String::from("@"));
    };
    if trimmed.starts_with('-') {
        return Err(JujutsuError::InvalidInput(String::from(
            "revision parameter cannot start with '-'",
        )));
    }
    if trimmed.chars().any(|c| c.is_control() || c == '\0') {
        return Err(JujutsuError::InvalidInput(String::from(
            "revision parameter contains invalid control characters",
        )));
    }
    let trailing_carets = trimmed.chars().rev().take_while(|&c| c == '^').count();
    if trailing_carets > 0 {
        let base = &trimmed[..trimmed.len() - trailing_carets];
        let mut out = String::with_capacity(trimmed.len());
        out.push_str(base);
        for _ in 0..trailing_carets {
            out.push('-');
        }
        return Ok(out);
    }
    Ok(String::from(trimmed))
}

fn count_blob_lines(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    if bytes.ends_with(b"\n") {
        newlines
    } else {
        newlines + 1
    }
}

fn read_working_file(repo_path: &Path, clean_path: &Path) -> Result<Vec<u8>, JujutsuError> {
    let repo_root = repo_path.canonicalize().map_err(JujutsuError::Io)?;
    let target_path = repo_root.join(clean_path);
    let canonical_file = target_path.canonicalize().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            JujutsuError::NotFound(alloc::format!(
                "file '{}' not found in working copy",
                clean_path.display()
            ))
        } else {
            JujutsuError::Io(err)
        }
    })?;
    if !canonical_file.starts_with(&repo_root) {
        return Err(JujutsuError::InvalidInput(String::from(
            "filePath cannot escape the repository root",
        )));
    }
    let meta = std::fs::metadata(&canonical_file)?;
    if !meta.is_file() {
        return Err(JujutsuError::NotFound(alloc::format!(
            "'{}' is not a regular file",
            clean_path.display()
        )));
    }
    if meta.len() > MAX_BLOB_BYTES as u64 {
        return Err(JujutsuError::InvalidInput(String::from(
            "file exceeds 16 MiB display limit",
        )));
    }
    Ok(std::fs::read(&canonical_file)?)
}

fn blob_content_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        Some("svg") => "image/svg+xml",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("tiff" | "tif") => "image/tiff",
        Some("avif") => "image/avif",
        Some("heic") => "image/heic",
        Some("heif") => "image/heif",
        _ => "application/octet-stream",
    }
}

fn map_store_lookup_error(err: anyhow::Error) -> JujutsuError {
    let msg = err.to_string();
    if msg.contains("No comment thread found") || msg.contains("Store directory does not exist") {
        JujutsuError::NotFound(msg)
    } else {
        JujutsuError::Store(msg)
    }
}

fn is_direct_parent_expr(trimmed: &str, target: &str) -> bool {
    !target.is_empty()
        && trimmed.len() == target.len() + 1
        && trimmed.starts_with(target)
        && matches!(trimmed.as_bytes().last(), Some(b'^' | b'-'))
}

fn normalize_interdiff_base<'a>(
    base: Option<&'a str>,
    raw_target: &str,
    resolved_target: &str,
) -> Option<&'a str> {
    let trimmed = base.map(str::trim).filter(|s| !s.is_empty())?;
    if matches!(trimmed, "parent" | "@-" | "@^")
        || is_direct_parent_expr(trimmed, raw_target)
        || is_direct_parent_expr(trimmed, resolved_target)
    {
        return None;
    }
    Some(trimmed)
}

fn normalize_desc_for_compare(desc: &str) -> String {
    desc.replace("\r\n", "\n").trim_end().to_owned()
}

fn is_plain_id_token(raw: &str) -> bool {
    !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn is_hex_oid(raw: &str) -> bool {
    (raw.len() == 40 || raw.len() == 64) && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

fn commit_id_matches(a: &str, b: &str) -> bool {
    a == b || (a.len() >= 6 && b.len() >= 6 && (a.starts_with(b) || b.starts_with(a)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_jj_log_graph_with_elision_branches_and_root_removal() {
        let raw = format!(
            "\
@  {node}\tkkmpptxz\tk\t11111111aaaa\t1\t0\t0\t0\t0\tmain\t22222222bbbb\tAlice\t2026-11-17 10:00:00\tfeat: tip
│  {edge}
├─╮
│ ○  {node}\tzzzzzzzz\tz\t33333333cccc\t0\t1\t0\t0\t0\t\t22222222bbbb\tBob\t2026-11-17 09:00:00\t
│ │  {edge}
├─╯
~  (elided revisions)
◆  {node}\t00000000000000000000000000000000\t0\t000000000000\t0\t1\t1\t0\t1\t\t\t\t1970-01-01 00:00:00\t
   {edge}
",
            node = JJ_LOG_NODE_MARKER,
            edge = JJ_LOG_EDGE_MARKER,
        );

        let parsed = parse_jj_log_graph(&raw);
        assert_eq!(parsed.changes.len(), 2);
        assert_eq!(parsed.changes[0].change_id, "kkmpptxz");
        assert_eq!(parsed.changes[0].shortest_change_id, "k");
        assert!(parsed.changes[0].is_working_copy);
        assert_eq!(parsed.changes[0].bookmarks, vec!["main"]);
        assert_eq!(parsed.changes[0].author, "Alice");

        assert_eq!(parsed.changes[1].change_id, "zzzzzzzz");
        assert!(!parsed.changes[1].has_description);
        assert_eq!(parsed.changes[1].description, "(no description set)");

        // Root commit must be stripped and elision row preserved.
        assert!(parsed.graph_rows.iter().any(|r| matches!(
            r,
            JjGraphRow::Connector {
                is_elided: true,
                bridges_elided: true,
                ..
            }
        )));
    }

    /// Verifies interdiff mapping places both older-commit threads and anchored base threads on Old.
    #[test]
    fn maps_threads_onto_old_and_new_sides_for_interdiff() {
        let old_rev_thread = ThreadInfo {
            thread_id: String::from("t-base"),
            change_id: String::from("chg1"),
            commit_id: String::from("base1111"),
            git_commit_hash: String::from("base1111"),
            anchor_commit_id: None,
            filepath: String::from("src/lib.rs"),
            line_range: Some(LineRange { start: 4, end: 6 }),
            comments: alloc::vec![String::from("Old note")],
            resolved: false,
        };
        let anchored_old_thread = ThreadInfo {
            thread_id: String::from("t-interdiff-old"),
            change_id: String::from("chg1"),
            commit_id: String::from("targ2222"),
            git_commit_hash: String::from("targ2222"),
            anchor_commit_id: Some(String::from("base1111")),
            filepath: String::from("src/lib.rs"),
            line_range: Some(LineRange { start: 7, end: 7 }),
            comments: alloc::vec![String::from("Left-side interdiff note")],
            resolved: false,
        };
        let target_thread = ThreadInfo {
            thread_id: String::from("t-target"),
            change_id: String::from("chg1"),
            commit_id: String::from("targ2222"),
            git_commit_hash: String::from("targ2222"),
            anchor_commit_id: None,
            filepath: String::from("src/lib.rs"),
            line_range: Some(LineRange { start: 10, end: 10 }),
            comments: alloc::vec![String::from("New note")],
            resolved: true,
        };

        let mapped = map_threads_for_diff(
            "targ2222",
            Some("base1111"),
            alloc::vec![old_rev_thread, anchored_old_thread, target_thread],
            Vec::new(),
        );
        assert_eq!(mapped.len(), 3);
        assert_eq!(mapped[0].id, "t-base");
        assert_eq!(mapped[0].side, CommentSide::Old);
        assert_eq!(mapped[0].commit_id, "base1111");
        assert_eq!(mapped[0].originated_commit_id, None);
        assert_eq!(mapped[1].id, "t-interdiff-old");
        assert_eq!(mapped[1].side, CommentSide::Old);
        assert_eq!(mapped[1].commit_id, "base1111");
        assert_eq!(mapped[1].originated_commit_id.as_deref(), Some("targ2222"));
        assert_eq!(mapped[2].id, "t-target");
        assert_eq!(mapped[2].side, CommentSide::New);
        assert_eq!(mapped[2].commit_id, "targ2222");
        assert_eq!(mapped[2].originated_commit_id, None);
    }

    /// Verifies anchored left-side deletion comments stay isolated to child B across amends,
    /// parent rebases, and evolog attribution without synthesizing fake parent commits.
    #[test]
    fn maps_anchored_deletion_threads_across_amends_rebases_and_evolog() {
        let deletion_thread = ThreadInfo {
            thread_id: String::from("t-del"),
            change_id: String::from("chg-child"),
            commit_id: String::from("child1111"),
            git_commit_hash: String::from("child1111"),
            anchor_commit_id: Some(String::from("parent1111")),
            filepath: String::from("docs/guide.md"),
            line_range: Some(LineRange { start: 3, end: 5 }),
            comments: alloc::vec![String::from("Why delete this?")],
            resolved: false,
        };
        let head_thread = ThreadInfo {
            thread_id: String::from("t-head"),
            change_id: String::from("chg-child"),
            commit_id: String::from("child1111"),
            git_commit_hash: String::from("child1111"),
            anchor_commit_id: None,
            filepath: String::from("docs/guide.md"),
            line_range: Some(LineRange { start: 8, end: 8 }),
            comments: alloc::vec![String::from("Clarify heading")],
            resolved: false,
        };

        // 1. Child diff A1 -> B1 places the anchored deletion thread on Old and head thread on New.
        let child_diff = map_threads_for_diff(
            "child1111",
            Some("parent1111"),
            alloc::vec![deletion_thread.clone(), head_thread.clone()],
            Vec::new(),
        );
        assert_eq!(child_diff.len(), 2);
        assert_eq!(child_diff[0].id, "t-del");
        assert_eq!(child_diff[0].change_id, "chg-child");
        assert_eq!(child_diff[0].side, CommentSide::Old);
        assert_eq!(child_diff[0].commit_id, "parent1111");
        assert_eq!(
            child_diff[0].originated_commit_id.as_deref(),
            Some("child1111")
        );
        assert_eq!(child_diff[1].id, "t-head");
        assert_eq!(child_diff[1].side, CommentSide::New);
        assert_eq!(child_diff[1].commit_id, "child1111");
        assert_eq!(child_diff[1].originated_commit_id, None);

        // 2. Amending B1 -> B2 with the same parent A1 keeps the deletion thread inline on Old.
        let after_amend = map_threads_for_diff(
            "child2222",
            Some("parent1111"),
            alloc::vec![deletion_thread.clone(), head_thread.clone()],
            Vec::new(),
        );
        assert_eq!(after_amend[0].id, "t-del");
        assert_eq!(after_amend[0].side, CommentSide::Old);
        assert_eq!(after_amend[0].commit_id, "parent1111");

        // 3. Amending parent A1 -> A2 and rebasing B onto A2 keeps the anchored deletion thread
        //    on Old (preserving Old-side line and renamed-file matching) while unanchored threads
        //    stay on New.
        let after_parent_rebase = map_threads_for_diff(
            "child2222",
            Some("parent2222"),
            alloc::vec![deletion_thread.clone(), head_thread.clone()],
            Vec::new(),
        );
        assert_eq!(after_parent_rebase.len(), 2);
        assert_eq!(after_parent_rebase[0].id, "t-del");
        assert_eq!(after_parent_rebase[0].change_id, "chg-child");
        assert_eq!(after_parent_rebase[0].commit_id, "parent1111");
        assert_eq!(
            after_parent_rebase[0].originated_commit_id.as_deref(),
            Some("child1111")
        );
        assert_eq!(after_parent_rebase[0].side, CommentSide::Old);
        assert_eq!(after_parent_rebase[1].id, "t-head");
        assert_eq!(after_parent_rebase[1].side, CommentSide::New);

        // 4. Same-change evolog interdiff B1 -> B2 keeps the A1-anchored deletion thread on Old,
        //    maps the unanchored B1 thread to Old (matching base B1), and keeps B2 threads on New.
        let head_v2_thread = ThreadInfo {
            thread_id: String::from("t-head-v2"),
            change_id: String::from("chg-child"),
            commit_id: String::from("child2222"),
            git_commit_hash: String::from("child2222"),
            anchor_commit_id: None,
            filepath: String::from("docs/guide.md"),
            line_range: Some(LineRange { start: 10, end: 10 }),
            comments: alloc::vec![String::from("Latest note")],
            resolved: false,
        };
        let evolog_interdiff = map_threads_for_diff(
            "child2222",
            Some("child1111"),
            alloc::vec![deletion_thread.clone(), head_thread.clone(), head_v2_thread],
            Vec::new(),
        );
        assert_eq!(evolog_interdiff.len(), 3);
        let evolog_del = evolog_interdiff.iter().find(|t| t.id == "t-del").unwrap();
        assert_eq!(evolog_del.side, CommentSide::Old);
        assert_eq!(evolog_del.commit_id, "parent1111");
        assert_eq!(
            evolog_del.originated_commit_id.as_deref(),
            Some("child1111")
        );
        let evolog_b1 = evolog_interdiff.iter().find(|t| t.id == "t-head").unwrap();
        assert_eq!(evolog_b1.side, CommentSide::Old);
        assert_eq!(evolog_b1.commit_id, "child1111");
        assert_eq!(evolog_b1.originated_commit_id, None);
        let evolog_b2 = evolog_interdiff
            .iter()
            .find(|t| t.id == "t-head-v2")
            .unwrap();
        assert_eq!(evolog_b2.side, CommentSide::New);

        // 5. Explicit cross-change interdiff C1 -> B1 keeps the A1-anchored thread on Old while
        //    unanchored B1 stays on New.
        let cross_change_interdiff = map_threads_for_diff(
            "child1111",
            Some("other3333"),
            alloc::vec![deletion_thread.clone(), head_thread.clone()],
            Vec::new(),
        );
        assert_eq!(cross_change_interdiff.len(), 2);
        let cross_del = cross_change_interdiff
            .iter()
            .find(|t| t.id == "t-del")
            .unwrap();
        assert_eq!(cross_del.side, CommentSide::Old);
        assert_eq!(cross_del.commit_id, "parent1111");
        let cross_head = cross_change_interdiff
            .iter()
            .find(|t| t.id == "t-head")
            .unwrap();
        assert_eq!(cross_head.side, CommentSide::New);

        // 6. Evolog attribution counts both threads on `child1111` and never synthesizes `parent1111`.
        let mut evolog_commits = alloc::vec![JjCommit {
            commit_id: String::from("child1111"),
            short_commit_id: String::from("child111"),
            parent_commit_ids: alloc::vec![String::from("parent1111")],
            timestamp: String::from("2026-12-28 00:00:00"),
            description: String::from("child commit"),
            is_working_copy: true,
            is_conflict: false,
            comment_count: 0,
            unresolved_comment_count: 0,
            approved: false,
            clean_rebase_approved: false,
            clean_rebase_source_commit_id: None,
            clean_rebase_source_commit_number: None,
        }];
        apply_threads_to_evolog_commits(&mut evolog_commits, &[deletion_thread, head_thread]);
        assert_eq!(evolog_commits.len(), 1);
        assert_eq!(evolog_commits[0].commit_id, "child1111");
        assert_eq!(evolog_commits[0].comment_count, 2);
        assert_eq!(evolog_commits[0].unresolved_comment_count, 2);
    }

    /// Verifies `is_jj_revision_input_error` classifies revset/revision failures as client input
    /// errors while preserving repo, config, internal, store, and empty failures as server errors.
    #[test]
    fn classifies_jj_revision_input_vs_server_errors() {
        for client_err in [
            "Error: Failed to parse revset: Syntax error",
            "Error: Failed to parse revset: Invalid commit ID prefix",
            "Error: Revision `deadbeef` doesn't exist",
            "Error: Revision `foo@origin` doesn't exist\nHint: Did you mean `main@origin`?",
            "Error: Commit ID prefix `a` is ambiguous",
            "Error: Change ID prefix `k` is ambiguous",
            "Error: Workspace `missing` doesn't have a working-copy commit",
            "Error: Revision `@` resolved to more than one revision",
            "Error: `xyz` is not a valid revision",
            "Error: `xyz` is not a valid hexadecimal prefix",
            "Error: Invalid commit ID",
            "Error: Invalid change ID",
            "Error: Revision `\"config error:\"` doesn't exist",
            "Error: Failed to parse revset: Syntax error\n1 | there is no jj repo",
        ] {
            assert!(
                is_jj_revision_input_error(client_err),
                "expected client input error for stderr: {client_err:?}"
            );
        }

        for server_err in [
            "",
            "   ",
            "Error: There is no jj repo in \".\"",
            "Config error: Invalid type or value for user.name",
            "Internal error: failed to load commit object",
            "Error: Failed to read commit from git backend: object not found",
            "Error: Store file doesn't exist",
            "error: unexpected argument '--foo' found",
        ] {
            assert!(
                !is_jj_revision_input_error(server_err),
                "expected server error for stderr: {server_err:?}"
            );
        }
    }

    #[test]
    fn resolves_comment_base_commit_for_parent_interdiff_and_self_diff() {
        let mk_meta = |commit_id: &str, change_id: &str, parents: Vec<&str>| CommitMeta {
            commit_id: String::from(commit_id),
            change_id: String::from(change_id),
            parents: parents.into_iter().map(String::from).collect(),
            is_working_copy: false,
            is_conflict: false,
            description: String::new(),
        };

        let target = mk_meta("head2222", "chg-head", alloc::vec!["parent1111"]);
        let explicit_base = mk_meta("base0000", "chg-head", alloc::vec!["parent1111"]);

        // Parent diff falls back to the target's first parent.
        assert_eq!(
            resolve_comment_base_commit_id(None, None, Some(&target), "head2222").as_deref(),
            Some("parent1111"),
        );

        // Explicit interdiff uses the resolved base commit ID.
        assert_eq!(
            resolve_comment_base_commit_id(
                Some("base0000"),
                Some(&explicit_base),
                Some(&target),
                "head2222",
            )
            .as_deref(),
            Some("base0000"),
        );

        // Self-diff guard suppresses base commit loading when base resolves to target.
        let self_base = resolve_comment_base_commit_id(
            Some("head2222"),
            Some(&target),
            Some(&target),
            "head2222",
        );
        assert_eq!(self_base, None);

        // Guarded self-diff maps target threads strictly onto New.
        let target_thread = ThreadInfo {
            thread_id: String::from("t-self"),
            change_id: String::from("chg-head"),
            commit_id: String::from("head2222"),
            git_commit_hash: String::from("head2222"),
            anchor_commit_id: None,
            filepath: String::from("src/lib.rs"),
            line_range: Some(LineRange { start: 1, end: 1 }),
            comments: alloc::vec![String::from("Keep on New")],
            resolved: false,
        };
        let mapped = map_threads_for_diff(
            "head2222",
            self_base.as_deref(),
            alloc::vec![target_thread],
            Vec::new(),
        );
        assert_eq!(mapped.len(), 1);
        assert_eq!(mapped[0].side, CommentSide::New);

        // Root commit with no parents returns None.
        let root = mk_meta("00000000", "chg-root", Vec::new());
        assert_eq!(
            resolve_comment_base_commit_id(None, None, Some(&root), "00000000"),
            None,
        );
    }

    #[test]
    fn validates_repo_relative_comment_paths() {
        assert_eq!(
            validate_repo_relative_path("src/main.rs").unwrap(),
            PathBuf::from("src/main.rs")
        );
        assert_eq!(
            validate_repo_relative_path(COMMIT_MESSAGE_PATH).unwrap(),
            PathBuf::from(COMMIT_MESSAGE_PATH)
        );
        assert!(validate_repo_relative_path("../secret").is_err());
        assert!(validate_repo_relative_path("/etc/passwd").is_err());
        assert!(validate_repo_relative_path("   ").is_err());
    }

    #[test]
    fn normalizes_only_explicit_parent_interdiff_bases() {
        assert_eq!(
            normalize_interdiff_base(Some("parent"), "abc", "abcdef"),
            None
        );
        assert_eq!(normalize_interdiff_base(Some("@-"), "abc", "abcdef"), None);
        assert_eq!(
            normalize_interdiff_base(Some("abc^"), "abc", "abcdef"),
            None
        );
        assert_eq!(
            normalize_interdiff_base(Some("abcdef-"), "abc", "abcdef"),
            None
        );
        assert_eq!(
            normalize_interdiff_base(Some("@--"), "@", "abcdef"),
            Some("@--")
        );
        assert_eq!(
            normalize_interdiff_base(Some("feature-"), "abc", "abcdef"),
            Some("feature-")
        );
    }

    fn sample_diff(commit: &str, base: &str, payload_len: usize) -> Arc<JjDiffResponse> {
        Arc::new(JjDiffResponse {
            commit: String::from(commit),
            base_commit: String::from(base),
            commit_description: None,
            files: alloc::vec![DiffFile {
                path: String::from("src/lib.rs"),
                old_path: None,
                status: tellit_types::FileStatus::Modified,
                additions: 1,
                deletions: 0,
                is_generated: false,
                chunks: alloc::vec![DiffChunk {
                    header: String::from("@@ -1,0 +1,1 @@"),
                    old_start: 1,
                    old_lines: 0,
                    new_start: 1,
                    new_lines: 1,
                    lines: alloc::vec![DiffLine {
                        kind: tellit_types::DiffLineKind::Add,
                        content: "x".repeat(payload_len),
                        old_line_number: None,
                        new_line_number: Some(1),
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    }],
                    conflicts: Vec::new(),
                }],
                chunks_loaded: true,
                conflict_state: None,
            }],
            is_empty: false,
            is_rebase_diff: false,
            rebase_ignored: false,
            rebase_conflict: false,
        })
    }

    #[test]
    fn diff_lru_cache_enforces_lru_order_entry_limit_and_byte_budget() {
        let oid_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let oid_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let oid_c = "cccccccccccccccccccccccccccccccccccccccc";
        let base = "0000000000000000000000000000000000000000";

        let key_a = DiffCacheKey {
            commit: String::from(oid_a),
            explicit_base: None,
            ignore_rebase: true,
        };
        let key_b = DiffCacheKey {
            commit: String::from(oid_b),
            explicit_base: None,
            ignore_rebase: true,
        };
        let key_c = DiffCacheKey {
            commit: String::from(oid_c),
            explicit_base: Some(String::from(base)),
            ignore_rebase: true,
        };

        let d_a = sample_diff(oid_a, base, 100);
        let d_b = sample_diff(oid_b, base, 100);
        let d_c = sample_diff(oid_c, base, 100);
        let single_size = estimate_diff_bytes(&d_a);

        // Max 2 entries: promote A via get(), then insert C -> B is evicted, A and C remain.
        let mut cache = BoundedLruCache::with_limits(2, single_size * 10);
        cache.insert(key_a.clone(), Arc::clone(&d_a), estimate_diff_bytes(&d_a));
        cache.insert(key_b.clone(), Arc::clone(&d_b), estimate_diff_bytes(&d_b));
        assert!(cache.get(&key_a).is_some());
        cache.insert(key_c.clone(), Arc::clone(&d_c), estimate_diff_bytes(&d_c));
        assert!(cache.get(&key_a).is_some());
        assert!(cache.get(&key_b).is_none());
        assert!(cache.get(&key_c).is_some());

        // Byte budget smaller than 2 entries evicts LRU when inserting a second entry.
        let mut budget_cache = BoundedLruCache::with_limits(8, single_size + 16);
        budget_cache.insert(key_a.clone(), Arc::clone(&d_a), estimate_diff_bytes(&d_a));
        budget_cache.insert(key_b.clone(), Arc::clone(&d_b), estimate_diff_bytes(&d_b));
        assert!(budget_cache.get(&key_a).is_none());
        assert!(budget_cache.get(&key_b).is_some());

        // Oversized single entry exceeding total budget is not cached and does not wipe existing.
        let huge = sample_diff(oid_c, base, 8192);
        let huge_bytes = estimate_diff_bytes(&huge);
        budget_cache.insert(key_c.clone(), huge, huge_bytes);
        assert!(budget_cache.get(&key_c).is_none());
        assert!(budget_cache.get(&key_b).is_some());
    }

    #[test]
    fn diff_cache_key_rejects_missing_metadata_and_non_oid_refs() {
        let oid_target = "1111111111111111111111111111111111111111";
        let oid_parent = "2222222222222222222222222222222222222222";
        let oid_parent_2 = "3333333333333333333333333333333333333333";
        let valid_target = CommitMeta {
            commit_id: String::from(oid_target),
            change_id: String::from("chg1"),
            parents: alloc::vec![String::from(oid_parent)],
            is_working_copy: false,
            is_conflict: false,
            description: String::new(),
        };
        let valid_base = CommitMeta {
            commit_id: String::from(oid_parent),
            change_id: String::from("chg0"),
            parents: Vec::new(),
            is_working_copy: false,
            is_conflict: false,
            description: String::new(),
        };

        // Single-commit diff (`None`) and explicit-base interdiff (`Some(parent)`) must not collide.
        let single_key = build_diff_cache_key(Some(&valid_target), None, None, true)
            .expect("single-commit diff key must be valid");
        let interdiff_key = build_diff_cache_key(
            Some(&valid_target),
            Some(&valid_base),
            Some(oid_parent),
            true,
        )
        .expect("explicit-base interdiff key must be valid");
        assert_ne!(single_key, interdiff_key);
        assert_eq!(single_key.explicit_base, None);
        assert_eq!(interdiff_key.explicit_base.as_deref(), Some(oid_parent));

        // 2-parent merge commit caches cleanly under `None` and stays distinct from `Some(parent_1)`.
        let merge_target = CommitMeta {
            parents: alloc::vec![String::from(oid_parent), String::from(oid_parent_2)],
            ..valid_target.clone()
        };
        let merge_single_key = build_diff_cache_key(Some(&merge_target), None, None, true)
            .expect("merge commit single diff key must be valid");
        let merge_vs_p1_key = build_diff_cache_key(
            Some(&merge_target),
            Some(&valid_base),
            Some(oid_parent),
            true,
        )
        .expect("merge commit explicit-base key must be valid");
        assert_ne!(merge_single_key, merge_vs_p1_key);

        // Missing target metadata (transient `fetch_commit_meta` failure) must not cache.
        assert!(build_diff_cache_key(None, None, None, true).is_none());
        // Missing explicit base metadata must not cache.
        assert!(build_diff_cache_key(Some(&valid_target), None, Some("@-"), true).is_none());
        // Target with no parent OID (root fallback `{oid}-`) must not cache.
        assert!(build_diff_cache_key(Some(&valid_base), None, None, true).is_none());
        // Merge commit with a non-OID parent must not cache.
        let bad_merge = CommitMeta {
            parents: alloc::vec![String::from(oid_parent), String::from("short")],
            ..valid_target.clone()
        };
        assert!(build_diff_cache_key(Some(&bad_merge), None, None, true).is_none());
        // Short non-40-char commit ID must not cache.
        let short_target = CommitMeta {
            commit_id: String::from("111111111111"),
            ..valid_target
        };
        assert!(build_diff_cache_key(Some(&short_target), None, None, true).is_none());
    }

    #[tokio::test]
    async fn get_diff_file_oid_fast_path_serves_caches_without_spawning_jj() {
        let oid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let oid_upper = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let base = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let raw = concat!(
            "diff --git a/src/a.rs b/src/a.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/src/a.rs\n",
            "+++ b/src/a.rs\n",
            "@@ -1,1 +1,2 @@\n",
            " fn main() {}\n",
            "+fn added() {}\n",
        );
        let summary = diff_parser::summarize_unified_git_diff(raw);
        let key = DiffCacheKey {
            commit: String::from(oid),
            explicit_base: None,
            ignore_rebase: true,
        };
        let summary_resp = Arc::new(JjDiffResponse {
            commit: String::from(oid),
            base_commit: String::from(base),
            commit_description: None,
            files: summary.files,
            is_empty: false,
            is_rebase_diff: false,
            rebase_ignored: false,
            rebase_conflict: false,
        });
        let mut file_conflicts = HashMap::new();
        file_conflicts.insert(String::from("src/a.rs"), FileConflictState::Resolved);
        let cached_raw = Arc::new(CachedRawDiff {
            raw_diff: Arc::new(String::from(raw)),
            block_ranges: Arc::new(summary.block_ranges),
            file_conflicts: Arc::new(file_conflicts),
            fetch_mode: DiffFetchMode::DiffRevision {
                target: String::from(oid),
            },
            summary: summary_resp,
            total_diff_lines: summary.total_diff_lines,
        });

        // Nonexistent repo directory guarantees any `jj` subprocess spawn would fail.
        let svc = JujutsuService::new(PathBuf::from("/nonexistent-tellit-fastpath-test"), None);
        {
            let mut guard = svc.raw_diff_cache.lock().expect("raw_diff_cache lock");
            let bytes = estimate_raw_diff_bytes(&cached_raw);
            guard.insert(key.clone(), cached_raw, bytes);
        }

        // First call extracts from `raw_diff_cache` without spawning `jj` and populates `file_diff_cache`.
        let from_raw = svc
            .get_diff_file(oid, Some("parent"), true, "src/a.rs")
            .await
            .expect("raw_diff_cache fast path should succeed");
        assert!(from_raw.cacheable);
        assert_eq!(from_raw.commit, oid);
        assert_eq!(from_raw.base_commit, base);
        assert!(from_raw.file.chunks_loaded);
        assert_eq!(from_raw.file.chunks.len(), 1);
        assert_eq!(
            from_raw.file.conflict_state,
            Some(FileConflictState::Resolved)
        );

        // Clear `raw_diff_cache` and verify `file_diff_cache` fast path (including uppercase OID).
        {
            let mut guard = svc.raw_diff_cache.lock().expect("raw_diff_cache lock");
            guard.entries.clear();
            guard.total_bytes = 0;
        }
        let from_file_cache = svc
            .get_diff_file(oid_upper, None, true, "src/a.rs")
            .await
            .expect("file_diff_cache fast path should succeed");
        assert!(from_file_cache.cacheable);
        assert_eq!(from_file_cache.commit, oid);
        assert_eq!(from_file_cache.base_commit, base);
        assert_eq!(from_file_cache.file.path, "src/a.rs");
        assert_eq!(
            from_file_cache.file.conflict_state,
            Some(FileConflictState::Resolved)
        );
    }

    /// Verifies `parse_jj_diff_types` classifies conflict transitions, handles spaces and rename
    /// brace expansions (including component-boundary braces and literal non-renamed paths), and
    /// ignores non-conflicted or malformed lines.
    #[test]
    fn parses_jj_diff_types_conflicts_spaces_and_renames() {
        let raw = "\
FF src/clean.rs
CF src/resolved.rs
C- dir with space/deleted.txt
FC src/new_conflict.rs
-C src/added_conflict.rs
CC src/still_conflicted.rs
CL links/resolved_symlink
CF {orig.txt => moved with space.txt}
FC src/{a/old.txt => b/new.txt}
CC src/{ => sub}/file.txt
CF src/{sub => }/out.txt
CF {dir => }/root.txt
CF routes/{{old_id} => {new_id}}/page.rs
FC templates/{{{old}}.rs => {{new}}.rs}
CC {dir}/{a/{old} => b/{new}}/f.txt
CF {dir}/{{a}/{b} => {c}/{d}}/f.txt
CF dir/{a{b.txt => c}d.txt}
FC has{a => b}.txt

malformed line
";
        let parsed = parse_jj_diff_types(raw);
        assert!(!parsed.contains_key("src/clean.rs"));
        assert_eq!(
            parsed.get("src/resolved.rs"),
            Some(&FileConflictState::Resolved)
        );
        assert_eq!(
            parsed.get("dir with space/deleted.txt"),
            Some(&FileConflictState::Resolved)
        );
        assert_eq!(
            parsed.get("src/new_conflict.rs"),
            Some(&FileConflictState::Unresolved)
        );
        assert_eq!(
            parsed.get("src/added_conflict.rs"),
            Some(&FileConflictState::Unresolved)
        );
        assert_eq!(
            parsed.get("src/still_conflicted.rs"),
            Some(&FileConflictState::BothConflicted)
        );
        assert_eq!(
            parsed.get("links/resolved_symlink"),
            Some(&FileConflictState::Resolved)
        );
        assert_eq!(
            parsed.get("moved with space.txt"),
            Some(&FileConflictState::Resolved)
        );
        assert_eq!(
            parsed.get("src/b/new.txt"),
            Some(&FileConflictState::Unresolved)
        );
        assert_eq!(
            parsed.get("src/sub/file.txt"),
            Some(&FileConflictState::BothConflicted)
        );
        assert_eq!(
            parsed.get("src/out.txt"),
            Some(&FileConflictState::Resolved)
        );
        assert_eq!(parsed.get("root.txt"), Some(&FileConflictState::Resolved));
        assert_eq!(
            parsed.get("routes/{new_id}/page.rs"),
            Some(&FileConflictState::Resolved)
        );
        assert_eq!(
            parsed.get("templates/{{new}}.rs"),
            Some(&FileConflictState::Unresolved)
        );
        assert_eq!(
            parsed.get("{dir}/b/{new}/f.txt"),
            Some(&FileConflictState::BothConflicted)
        );
        assert_eq!(
            parsed.get("{dir}/{c}/{d}/f.txt"),
            Some(&FileConflictState::Resolved)
        );
        assert_eq!(
            parsed.get("dir/c}d.txt"),
            Some(&FileConflictState::Resolved)
        );
        assert_eq!(
            parsed.get("has{a => b}.txt"),
            Some(&FileConflictState::Unresolved)
        );
        assert_eq!(parsed.len(), 17);
    }

    /// Verifies `strip_jj_interdiff_description_block` removes synthetic `JJ-COMMIT-DESCRIPTION`
    /// blocks while preserving subsequent file blocks and real tracked files of the same name.
    #[test]
    fn strips_synthetic_jj_interdiff_description_block_only() {
        let desc_only = "\
diff --git a/JJ-COMMIT-DESCRIPTION b/JJ-COMMIT-DESCRIPTION
--- JJ-COMMIT-DESCRIPTION
+++ JJ-COMMIT-DESCRIPTION
@@ -1,1 +1,1 @@
-old desc
+new desc
";
        assert_eq!(strip_jj_interdiff_description_block(desc_only), "");

        let desc_and_file = "\
diff --git a/JJ-COMMIT-DESCRIPTION b/JJ-COMMIT-DESCRIPTION\r
--- JJ-COMMIT-DESCRIPTION\r
+++ JJ-COMMIT-DESCRIPTION\r
@@ -1,1 +1,2 @@\r
-old desc\r
+new desc\r
+diff --git a/quoted.txt b/quoted.txt\r
diff --git a/src/lib.rs b/src/lib.rs\r
index 1111111..2222222 100644\r
--- a/src/lib.rs\r
+++ b/src/lib.rs\r
@@ -1,1 +1,1 @@\r
-old\r
+new\r
";
        let stripped = strip_jj_interdiff_description_block(desc_and_file);
        assert!(stripped.starts_with("diff --git a/src/lib.rs b/src/lib.rs"));

        let real_tracked_file = "\
diff --git a/JJ-COMMIT-DESCRIPTION b/JJ-COMMIT-DESCRIPTION
index 1111111..2222222 100644
--- a/JJ-COMMIT-DESCRIPTION
+++ b/JJ-COMMIT-DESCRIPTION
@@ -1,1 +1,1 @@
-real old
+real new
";
        assert_eq!(
            strip_jj_interdiff_description_block(real_tracked_file),
            real_tracked_file
        );
    }

    /// Verifies `parse_evolog_line` decodes the conflict flag alongside parents and descriptions.
    #[test]
    fn parses_evolog_line_with_conflict_flag() {
        let clean = parse_evolog_line(
            "aaaa1111\t2026-12-29 10:00:00\t0\t0\tpppp1111\t\"feat: clean\\n\"\tfeat: clean",
        )
        .expect("clean evolog line must parse");
        assert_eq!(clean.commit_id, "aaaa1111");
        assert!(!clean.is_working_copy);
        assert!(!clean.is_conflict);
        assert_eq!(clean.parents, alloc::vec!["pppp1111"]);
        assert_eq!(clean.description, "feat: clean\n");
        assert_eq!(clean.first_line, "feat: clean");

        let conflicted = parse_evolog_line(
            "bbbb2222\t2026-12-29 10:05:00\t1\t1\tpppp1111,pppp2222\t\"merge\\n\"\tmerge",
        )
        .expect("conflicted evolog line must parse");
        assert_eq!(conflicted.commit_id, "bbbb2222");
        assert!(conflicted.is_working_copy);
        assert!(conflicted.is_conflict);
        assert_eq!(conflicted.parents, alloc::vec!["pppp1111", "pppp2222"]);
        assert_eq!(conflicted.first_line, "merge");

        assert!(parse_evolog_line("too\tfew\tcolumns\t0\t\"\"").is_none());
    }
}
