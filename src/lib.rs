//! Core CLI argument definitions, `.tellit/` review store persistence, and local HTTP server.

pub mod server;

use core::str::FromStr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use walkdir::WalkDir;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineRange {
    pub start: u32,
    pub end: u32,
}

impl FromStr for LineRange {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim();
        if let Ok(single) = s.parse::<u32>() {
            return Ok(LineRange {
                start: single,
                end: single,
            });
        }
        let delims = ["..=", "..", "-", ":", ","];
        for delim in delims {
            if let Some((start_str, end_str)) = s.split_once(delim) {
                let start: u32 = start_str
                    .trim()
                    .parse()
                    .map_err(|_| anyhow::anyhow!("Invalid start line in range: '{}'", start_str))?;
                let end: u32 = end_str
                    .trim()
                    .parse()
                    .map_err(|_| anyhow::anyhow!("Invalid end line in range: '{}'", end_str))?;
                if start > end {
                    anyhow::bail!(
                        "Start line ({}) cannot be greater than end line ({})",
                        start,
                        end
                    );
                }
                return Ok(LineRange { start, end });
            }
        }
        anyhow::bail!(
            "Invalid line range format: '{}'. Expected e.g. '10', '10..20', '10-20', '10:20'",
            s
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadData {
    pub filepath: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_range: Option<LineRange>,
    /// Commit hash that `filepath` and `line_range` anchor to when different from the storing commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_commit_id: Option<String>,
    pub comments: Vec<String>,
    pub resolved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadInfo {
    pub thread_id: String,
    pub change_id: String,
    pub commit_id: String,
    pub git_commit_hash: String,
    /// Commit hash that `filepath` and `line_range` anchor to when different from `commit_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_commit_id: Option<String>,
    pub filepath: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_range: Option<LineRange>,
    pub comments: Vec<String>,
    pub resolved: bool,
}

impl ThreadInfo {
    /// Returns the commit hash whose tree `filepath` and `line_range` refer to.
    ///
    /// Falls back to `commit_id` when `anchor_commit_id` is absent or blank.
    #[must_use]
    pub fn effective_anchor_commit_id(&self) -> &str {
        self.anchor_commit_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.commit_id.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalData {
    pub approved: bool,
    pub timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitGetResponse {
    pub threads: Vec<ThreadInfo>,
    pub approval: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitIdsGetResponse {
    pub threads: Vec<String>,
    pub approval: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeThreadsGetResponse {
    pub threads: Vec<ThreadInfo>,
    pub approval: bool,
    #[serde(default)]
    pub approved_commits: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeCommitsGetResponse {
    pub commits: Vec<String>,
    pub approval: bool,
    #[serde(default)]
    pub approved_commits: Vec<String>,
}

#[derive(Parser, Debug)]
#[command(
    name = "tellit",
    about = "Code review diff viewer and commenting tool for Jujutsu (jj)"
)]
pub struct Cli {
    #[arg(
        long,
        short,
        global = true,
        help = "Path to comments store directory (defaults to <main-repo>/.tellit)"
    )]
    pub store: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    #[command(about = "Launch the web diff viewer")]
    Launch(LaunchArgs),

    #[command(about = "Manage code review comments")]
    Comment(CommentArgs),
}

#[derive(Debug, Clone, Args)]
pub struct LaunchArgs {
    #[arg(help = "Commit-ish, change ID, or revision to review (default: @)")]
    pub commit_ish: Option<String>,

    #[arg(help = "Optional: compare with this commit/branch")]
    pub compare_with: Option<String>,

    #[arg(long, help = "Port to listen on")]
    pub port: Option<u16>,

    #[arg(long, help = "Host address to bind")]
    pub host: Option<String>,

    #[arg(long, help = "Do not automatically open browser")]
    pub no_open: bool,

    #[arg(long, help = "Keep server running even after browser disconnects")]
    pub keep_alive: bool,

    #[arg(long, help = "Run in background and print JSON info")]
    pub background: bool,
}

#[derive(Debug, Args)]
pub struct CommentArgs {
    #[arg(
        long,
        short = 'C',
        help = "Jujutsu change/revision to target (defaults to @)"
    )]
    pub change: Option<String>,

    #[command(subcommand)]
    pub action: CommentAction,
}

#[derive(Subcommand, Debug)]
pub enum CommentAction {
    #[command(about = "Add a new comment thread")]
    Add(Add),
    #[command(about = "Resolve or unresolve a comment thread")]
    Resolve(Resolve),
    #[command(about = "Reply to an existing comment thread")]
    Reply(Reply),
    #[command(about = "Retrieve comments, commit hashes, or thread IDs")]
    Get(Get),
    #[command(
        name = "get-all",
        about = "Get thread IDs for a change, commit, or revision as a JSON array"
    )]
    GetAll(GetAllArgs),
    #[command(about = "Approve or disapprove a commit or change")]
    Approve(ApproveArgs),
}

#[derive(Debug, Args)]
pub struct ApproveArgs {
    #[arg(help = "Target revision, change ID, or commit hash (defaults to @)")]
    pub target: Option<String>,

    #[arg(long, help = "Disapprove the commit/change instead of approving")]
    pub disapprove: bool,
}

#[derive(Debug, Args)]
pub struct Add {
    #[arg(long, short, help = "Filepath from repo root")]
    pub file: PathBuf,

    #[arg(long, short, help = "Line range (e.g. 10, 10..20, 10-20, 10:20)")]
    pub at: Option<LineRange>,

    #[arg(long, short, help = "Comment content")]
    pub content: String,

    #[arg(
        long,
        short = 'r',
        help = "Target revision (overrides global --change)"
    )]
    pub rev: Option<String>,
}

#[derive(Debug, Args)]
pub struct Resolve {
    #[arg(long, short, help = "Thread ID to resolve/unresolve")]
    pub thread: Option<String>,

    #[arg(value_name = "THREAD_ID")]
    pub thread_pos: Option<String>,

    #[arg(long, help = "Unresolve the comment thread instead of resolving")]
    pub unresolve: bool,
}

impl Resolve {
    pub fn get_thread_id(&self) -> Result<&str> {
        self.thread
            .as_deref()
            .or(self.thread_pos.as_deref())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Thread ID is required (pass via -t/--thread or positional argument)"
                )
            })
    }
}

#[derive(Debug, Args)]
pub struct Reply {
    #[arg(long, short, help = "Thread ID to reply to")]
    pub thread: Option<String>,

    #[arg(value_name = "THREAD_ID")]
    pub thread_pos: Option<String>,

    #[arg(long, short, help = "Content to reply")]
    pub content: Option<String>,

    #[arg(value_name = "CONTENT")]
    pub content_pos: Option<String>,
}

impl Reply {
    pub fn get_thread_id(&self) -> Result<&str> {
        self.thread
            .as_deref()
            .or(self.thread_pos.as_deref())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Thread ID is required (pass via -t/--thread or positional argument)"
                )
            })
    }

    pub fn get_content(&self) -> Result<&str> {
        self.content
            .as_deref()
            .or(self.content_pos.as_deref())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Content is required (pass via -c/--content or positional argument)"
                )
            })
    }
}

#[derive(Debug, Args)]
pub struct Get {
    #[command(subcommand)]
    pub target: GetTarget,
}

#[derive(Subcommand, Debug)]
pub enum GetTarget {
    #[command(about = "Get information about a thread ID as JSON")]
    Thread(GetThreadArgs),

    #[command(about = "Get git commit hashes for a Jujutsu change ID")]
    Change(GetChangeArgs),

    #[command(about = "Get thread IDs for a git commit hash")]
    Commit(GetCommitArgs),

    #[command(
        name = "all",
        about = "Get thread IDs for a change, commit, or revision as a JSON array"
    )]
    All(GetAllArgs),
}

#[derive(Debug, Args, Clone)]
pub struct GetAllArgs {
    #[arg(
        value_name = "TARGET",
        default_value = "@",
        help = "Change ID, commit hash, or revision (defaults to @)"
    )]
    pub target: String,

    #[arg(
        long,
        alias = "unresovled",
        conflicts_with = "resolved",
        help = "Only return unresolved comment thread IDs"
    )]
    pub unresolved: bool,

    #[arg(
        long,
        conflicts_with = "unresolved",
        help = "Only return resolved comment thread IDs"
    )]
    pub resolved: bool,
}

#[derive(Debug, Args)]
pub struct GetThreadArgs {
    #[arg(value_name = "THREAD_ID", help = "Thread ID (UUID)")]
    pub thread_id: String,
}

#[derive(Debug, Args)]
pub struct GetChangeArgs {
    #[arg(value_name = "CHANGE_ID", help = "Jujutsu change ID")]
    pub change_id: String,

    #[arg(long, help = "Output as JSON array")]
    pub json: bool,

    #[arg(long, help = "Output all threads for the change as JSON")]
    pub threads: bool,
}

#[derive(Debug, Args)]
pub struct GetCommitArgs {
    #[arg(value_name = "COMMIT_HASH", help = "Git commit hash")]
    pub commit_hash: String,

    #[arg(long, help = "Output as JSON array")]
    pub json: bool,

    #[arg(long, help = "Output all threads for the commit as JSON")]
    pub threads: bool,
}

/// Runs `jj` with `args` in the current working directory and returns its trimmed stdout.
///
/// Prepends `--no-pager` and `--ignore-working-copy` unless already present. Operation-pinned
/// invocations (`--at-op` or `--at-operation`) omit `--ignore-working-copy` because Jujutsu
/// rejects combining those flags.
///
/// # Errors
///
/// Returns an error if spawning `jj` fails or `jj` exits with a non-zero status.
///
/// # Examples
///
/// ```no_run
/// let root = tellit_cli::run_jj(&["root"])?;
/// assert!(!root.is_empty());
/// # Ok::<(), anyhow::Error>(())
/// ```
pub fn run_jj(args: &[&str]) -> Result<String> {
    run_jj_with_bin(Path::new("jj"), None, args, true)
}

/// Runs `jj` inside `repo_dir` with `args` and returns its trimmed standard output.
///
/// # Errors
///
/// Returns an error if spawning `jj` fails or `jj` exits with a non-zero status.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
///
/// let root = tellit_cli::run_jj_in(Path::new("."), &["root"])?;
/// assert!(!root.is_empty());
/// # Ok::<(), anyhow::Error>(())
/// ```
pub fn run_jj_in(repo_dir: &Path, args: &[&str]) -> Result<String> {
    run_jj_with_bin(Path::new("jj"), Some(repo_dir), args, true)
}

/// Runs `jj` inside `repo_dir` and strips only trailing newlines, preserving leading graph spaces.
///
/// # Errors
///
/// Returns an error if spawning `jj` fails or `jj` exits with a non-zero status.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
///
/// let log = tellit_cli::run_jj_raw_in(Path::new("."), &["log", "-n", "1"])?;
/// assert!(!log.is_empty());
/// # Ok::<(), anyhow::Error>(())
/// ```
pub fn run_jj_raw_in(repo_dir: &Path, args: &[&str]) -> Result<String> {
    run_jj_with_bin(Path::new("jj"), Some(repo_dir), args, false)
}

/// Prepends `--no-pager` and `--ignore-working-copy` to `args` when compatible and not already set.
fn effective_jj_args<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let flag_args = args.split(|&arg| arg == "--").next().unwrap_or(args);
    let has_no_pager = flag_args.contains(&"--no-pager");
    let has_ignore_wc_or_at_op = flag_args.iter().any(|&arg| {
        matches!(arg, "--ignore-working-copy" | "--at-op" | "--at-operation")
            || arg.starts_with("--at-op=")
            || arg.starts_with("--at-operation=")
    });

    let mut effective = Vec::with_capacity(args.len() + 2);
    if !has_no_pager {
        effective.push("--no-pager");
    }
    if !has_ignore_wc_or_at_op {
        effective.push("--ignore-working-copy");
    }
    effective.extend_from_slice(args);
    effective
}

const MAX_ETXTBSY_RETRIES: u32 = 10;

/// Spawns `jj_bin` with `args`, retrying transient `ExecutableFileBusy` errors.
///
/// On Unix, concurrent `Command::output` calls can briefly duplicate a freshly
/// written script's file descriptor across `fork` and `execvp`, triggering
/// `ETXTBSY` even after the writer closed its handle. Retrying with bounded
/// backoff gives the child process time to close the inherited descriptor.
fn spawn_jj_output(
    jj_bin: &Path,
    repo_dir: Option<&Path>,
    args: &[&str],
) -> std::io::Result<std::process::Output> {
    let mut attempt = 0u32;
    loop {
        let mut cmd = std::process::Command::new(jj_bin);
        cmd.args(args);
        if let Some(dir) = repo_dir {
            cmd.current_dir(dir);
        }
        match cmd.output() {
            Ok(output) => return Ok(output),
            Err(err)
                if err.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && attempt < MAX_ETXTBSY_RETRIES =>
            {
                std::thread::sleep(core::time::Duration::from_millis(1u64 << attempt.min(5)));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

fn run_jj_with_bin(
    jj_bin: &Path,
    repo_dir: Option<&Path>,
    args: &[&str],
    trim_leading: bool,
) -> Result<String> {
    let effective_args = effective_jj_args(args);
    let output = spawn_jj_output(jj_bin, repo_dir, &effective_args).with_context(|| {
        format!(
            "Failed to execute '{}'. Is jj installed and available in PATH?",
            jj_bin.display()
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("jj error: {}", stderr.trim());
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    if trim_leading {
        Ok(raw.trim().to_string())
    } else {
        Ok(raw.trim_end_matches(['\r', '\n']).to_string())
    }
}

pub fn get_workspace_root() -> Result<PathBuf> {
    let root = run_jj(&["root"])?;
    Ok(PathBuf::from(root))
}

/// Resolves the Jujutsu workspace root containing `repo_dir`.
///
/// # Errors
///
/// Returns an error if `repo_dir` is not inside a Jujutsu workspace or `jj` fails.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
///
/// let root = tellit_cli::get_workspace_root_in(Path::new("."))?;
/// assert!(root.is_absolute());
/// # Ok::<(), anyhow::Error>(())
/// ```
pub fn get_workspace_root_in(repo_dir: &Path) -> Result<PathBuf> {
    let root = run_jj_in(repo_dir, &["root"])?;
    Ok(PathBuf::from(root))
}

pub fn resolve_store(custom_store: Option<&Path>) -> Result<PathBuf> {
    if let Some(store) = custom_store {
        return Ok(store.to_path_buf());
    }
    let workspace_root = get_workspace_root()?;
    resolve_store_from_workspace_root(&workspace_root)
}

/// Resolves the `.tellit/` store directory for `repo_dir` without reading process-global CWD.
///
/// Follows `.jj/repo` pointer files in secondary Jujutsu workspaces back to the primary
/// repository root so all workspaces share one `.tellit/` store unless `custom_store` is set.
///
/// # Errors
///
/// Returns an error if `repo_dir` is not a Jujutsu workspace (when `custom_store` is `None`)
/// or if reading/canonicalizing a secondary workspace pointer fails.
///
/// # Examples
///
/// ```
/// use std::path::Path;
///
/// let custom = tellit_cli::resolve_store_in(Path::new("/repo"), Some(Path::new("/tmp/store")))?;
/// assert_eq!(custom, Path::new("/tmp/store"));
/// # Ok::<(), anyhow::Error>(())
/// ```
pub fn resolve_store_in(repo_dir: &Path, custom_store: Option<&Path>) -> Result<PathBuf> {
    if let Some(store) = custom_store {
        return Ok(store.to_path_buf());
    }
    let workspace_root = get_workspace_root_in(repo_dir)?;
    resolve_store_from_workspace_root(&workspace_root)
}

fn resolve_store_from_workspace_root(workspace_root: &Path) -> Result<PathBuf> {
    let jj_repo = workspace_root.join(".jj").join("repo");

    let repo_root = if jj_repo.is_file() {
        let content = std::fs::read_to_string(&jj_repo)
            .with_context(|| format!("Failed to read {}", jj_repo.display()))?;
        let trimmed = content.trim();
        let target_repo = if Path::new(trimmed).is_relative() {
            workspace_root.join(".jj").join(trimmed)
        } else {
            PathBuf::from(trimmed)
        };
        let canonical_repo = target_repo
            .canonicalize()
            .with_context(|| format!("Failed to canonicalize {}", target_repo.display()))?;
        canonical_repo
            .parent()
            .and_then(|p| p.parent())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Could not determine main repo root from {}",
                    canonical_repo.display()
                )
            })?
            .to_path_buf()
    } else {
        workspace_root.to_path_buf()
    };

    Ok(repo_root.join(".tellit"))
}

/// Resolved Jujutsu change ID and Git commit hash for a revision expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevisionIds {
    /// Full Jujutsu change ID.
    pub change_id: String,
    /// Full Git commit hash.
    pub commit_id: String,
}

pub(crate) const JJ_REV_INFO_TEMPLATE: &str = r#"change_id ++ "\t" ++ commit_id ++ "\n""#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RevInfoParseError {
    Empty,
    Multiple,
    Malformed,
}

pub fn get_rev_info(rev: &str) -> Result<(String, String)> {
    let rev_arg = format!("--revision={rev}");
    let stdout = run_jj(&[
        "log",
        &rev_arg,
        "--limit=2",
        "--no-graph",
        "-T",
        JJ_REV_INFO_TEMPLATE,
    ])?;
    parse_rev_info_anyhow(rev, &stdout).map(|ids| (ids.change_id, ids.commit_id))
}

/// Resolves `rev` inside `repo_dir` to its Jujutsu change ID and Git commit hash.
///
/// # Errors
///
/// Returns an error if `rev` cannot be resolved by `jj log` or matches multiple commits.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
///
/// let ids = tellit_cli::get_rev_info_in(Path::new("."), "@")?;
/// assert!(!ids.change_id.is_empty());
/// assert!(!ids.commit_id.is_empty());
/// # Ok::<(), anyhow::Error>(())
/// ```
pub fn get_rev_info_in(repo_dir: &Path, rev: &str) -> Result<RevisionIds> {
    let rev_arg = format!("--revision={rev}");
    let stdout = run_jj_in(
        repo_dir,
        &[
            "log",
            &rev_arg,
            "--limit=2",
            "--no-graph",
            "-T",
            JJ_REV_INFO_TEMPLATE,
        ],
    )?;
    parse_rev_info_anyhow(rev, &stdout)
}

pub(crate) fn parse_rev_info_output(
    stdout: &str,
) -> core::result::Result<RevisionIds, RevInfoParseError> {
    let mut rows = stdout.lines().map(str::trim).filter(|s| !s.is_empty());
    let Some(first) = rows.next() else {
        return Err(RevInfoParseError::Empty);
    };
    if rows.next().is_some() {
        return Err(RevInfoParseError::Multiple);
    }
    let Some((change_id, commit_id)) = first.split_once('\t') else {
        return Err(RevInfoParseError::Malformed);
    };
    let change_id = change_id.trim();
    let commit_id = commit_id.trim();
    if change_id.is_empty() || commit_id.is_empty() {
        return Err(RevInfoParseError::Malformed);
    }
    Ok(RevisionIds {
        change_id: change_id.to_string(),
        commit_id: commit_id.to_string(),
    })
}

fn parse_rev_info_anyhow(rev: &str, stdout: &str) -> Result<RevisionIds> {
    parse_rev_info_output(stdout).map_err(|err| match err {
        RevInfoParseError::Empty => anyhow::anyhow!(
            "Failed to get change ID and commit ID from jj for revision '{rev}'. Output was: {stdout:?}"
        ),
        RevInfoParseError::Multiple => anyhow::anyhow!(
            "Revision '{rev}' resolved to multiple commits; specify a single commit"
        ),
        RevInfoParseError::Malformed => anyhow::anyhow!(
            "Failed to parse change ID and commit ID from jj for revision '{rev}'. Output was: {stdout:?}"
        ),
    })
}

#[derive(Debug)]
pub struct FoundThread {
    pub path: PathBuf,
    pub thread_id: String,
    pub change_id: String,
    pub git_commit_hash: String,
}

pub fn find_thread_file(store: &Path, thread_query: &str) -> Result<FoundThread> {
    if !store.exists() {
        anyhow::bail!("Store directory does not exist: {}", store.display());
    }
    let query_clean = thread_query.trim().trim_end_matches(".json");
    let mut exact_match: Option<FoundThread> = None;
    let mut prefix_matches: Vec<FoundThread> = Vec::new();

    for entry in WalkDir::new(store)
        .min_depth(3)
        .max_depth(3)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("json") {
            let stem = match path.file_stem().and_then(|s| s.to_str()) {
                Some(s) => s,
                None => continue,
            };
            if stem == "approval" {
                continue;
            }
            let parent_commit = match path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
            {
                Some(s) => s,
                None => continue,
            };
            let grandparent_change = match path
                .parent()
                .and_then(|p| p.parent())
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
            {
                Some(s) => s,
                None => continue,
            };

            let found = FoundThread {
                path: path.to_path_buf(),
                thread_id: stem.to_string(),
                change_id: grandparent_change.to_string(),
                git_commit_hash: parent_commit.to_string(),
            };

            if stem == query_clean {
                exact_match = Some(found);
                break;
            } else if stem.starts_with(query_clean) {
                prefix_matches.push(found);
            }
        }
    }

    if let Some(found) = exact_match {
        return Ok(found);
    }

    match prefix_matches.len() {
        0 => anyhow::bail!("No comment thread found matching ID '{}'", thread_query),
        1 => Ok(prefix_matches.remove(0)),
        n => {
            let matches: Vec<String> = prefix_matches.into_iter().map(|m| m.thread_id).collect();
            anyhow::bail!(
                "Ambiguous thread ID '{}' matches {} threads: {}",
                thread_query,
                n,
                matches.join(", ")
            )
        }
    }
}

pub fn add_comment(
    store: &Path,
    workspace_root: &Path,
    rev: &str,
    file: &Path,
    at: Option<LineRange>,
    content: String,
) -> Result<String> {
    let current_dir = std::env::current_dir().unwrap_or_else(|_| workspace_root.to_path_buf());
    let (change_id, commit_id) = get_rev_info(rev)?;
    write_comment_thread(
        store,
        workspace_root,
        &current_dir,
        &change_id,
        &commit_id,
        None,
        file,
        at,
        content,
    )
}

/// Creates a `.tellit/` comment thread resolving `rev` and relative `file` paths inside `workspace_root`.
///
/// # Errors
///
/// Returns an error if `rev` cannot be resolved in `workspace_root` or writing the JSON file fails.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
///
/// let id = tellit_cli::add_comment_in(
///     Path::new("/repo/.tellit"),
///     Path::new("/repo"),
///     "@",
///     Path::new("src/lib.rs"),
///     None,
///     String::from("Looks good"),
/// )?;
/// assert!(!id.is_empty());
/// # Ok::<(), anyhow::Error>(())
/// ```
pub fn add_comment_in(
    store: &Path,
    workspace_root: &Path,
    rev: &str,
    file: &Path,
    at: Option<LineRange>,
    content: String,
) -> Result<String> {
    add_comment_anchored_in(store, workspace_root, rev, None, file, at, content)
}

/// Creates a `.tellit/` comment thread stored under `rev`'s originating change and commit,
/// optionally anchoring `file` and `at` to a different `anchor_rev`.
///
/// When `anchor_rev` is `None`, empty, or resolves to the same commit as `rev`, `anchor_commit_id`
/// is omitted from the serialized thread JSON.
///
/// # Errors
///
/// Returns an error if `rev` or `anchor_rev` cannot be resolved in `workspace_root`, or writing
/// the JSON file fails.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
///
/// let id = tellit_cli::add_comment_anchored_in(
///     Path::new("/repo/.tellit"),
///     Path::new("/repo"),
///     "@",
///     Some("@-"),
///     Path::new("src/lib.rs"),
///     None,
///     String::from("Why remove this?"),
/// )?;
/// assert!(!id.is_empty());
/// # Ok::<(), anyhow::Error>(())
/// ```
pub fn add_comment_anchored_in(
    store: &Path,
    workspace_root: &Path,
    rev: &str,
    anchor_rev: Option<&str>,
    file: &Path,
    at: Option<LineRange>,
    content: String,
) -> Result<String> {
    let ids = get_rev_info_in(workspace_root, rev)?;
    let anchor_commit_id = match anchor_rev.map(str::trim).filter(|s| !s.is_empty()) {
        Some(anchor) => {
            let anchor_ids = get_rev_info_in(workspace_root, anchor)?;
            (!commit_id_matches(&anchor_ids.commit_id, &ids.commit_id))
                .then_some(anchor_ids.commit_id)
        }
        None => None,
    };
    write_comment_thread(
        store,
        workspace_root,
        workspace_root,
        &ids.change_id,
        &ids.commit_id,
        anchor_commit_id,
        file,
        at,
        content,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_comment_thread(
    store: &Path,
    workspace_root: &Path,
    base_dir: &Path,
    change_id: &str,
    commit_id: &str,
    anchor_commit_id: Option<String>,
    file: &Path,
    at: Option<LineRange>,
    content: String,
) -> Result<String> {
    let rel_filepath = if file.is_absolute() {
        file.strip_prefix(workspace_root)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| file.to_string_lossy().to_string())
    } else {
        let abs = base_dir.join(file);
        if let Ok(rel) = abs.strip_prefix(workspace_root) {
            rel.to_string_lossy().to_string()
        } else {
            file.to_string_lossy().to_string()
        }
    };

    let thread_id = Uuid::new_v4().to_string();
    let thread_dir = store.join(change_id).join(commit_id);
    std::fs::create_dir_all(&thread_dir).with_context(|| {
        format!(
            "Failed to create thread directory: {}",
            thread_dir.display()
        )
    })?;

    let normalized_anchor = anchor_commit_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !commit_id_matches(s, commit_id));

    let thread_file = thread_dir.join(format!("{thread_id}.json"));
    let thread_data = ThreadData {
        filepath: rel_filepath,
        line_range: at,
        anchor_commit_id: normalized_anchor,
        comments: vec![content],
        resolved: false,
    };

    let json_bytes = serde_json::to_vec_pretty(&thread_data)
        .context("Failed to serialize thread data to JSON")?;
    std::fs::write(&thread_file, json_bytes)
        .with_context(|| format!("Failed to write thread file: {}", thread_file.display()))?;

    Ok(thread_id)
}

pub fn reply_comment(store: &Path, thread_id_query: &str, content: String) -> Result<String> {
    let found = find_thread_file(store, thread_id_query)?;
    let content_bytes = std::fs::read(&found.path)
        .with_context(|| format!("Failed to read thread file: {}", found.path.display()))?;
    let mut thread_data: ThreadData = serde_json::from_slice(&content_bytes)
        .with_context(|| format!("Failed to parse thread file: {}", found.path.display()))?;

    thread_data.comments.push(content);

    let updated_bytes = serde_json::to_vec_pretty(&thread_data)
        .context("Failed to serialize updated thread data")?;
    std::fs::write(&found.path, updated_bytes).with_context(|| {
        format!(
            "Failed to write updated thread file: {}",
            found.path.display()
        )
    })?;

    Ok(found.thread_id)
}

pub fn resolve_comment(
    store: &Path,
    thread_id_query: &str,
    unresolve: bool,
) -> Result<(String, bool)> {
    let found = find_thread_file(store, thread_id_query)?;
    let content_bytes = std::fs::read(&found.path)
        .with_context(|| format!("Failed to read thread file: {}", found.path.display()))?;
    let mut thread_data: ThreadData = serde_json::from_slice(&content_bytes)
        .with_context(|| format!("Failed to parse thread file: {}", found.path.display()))?;

    let new_resolved = !unresolve;
    thread_data.resolved = new_resolved;

    let updated_bytes = serde_json::to_vec_pretty(&thread_data)
        .context("Failed to serialize updated thread data")?;
    std::fs::write(&found.path, updated_bytes).with_context(|| {
        format!(
            "Failed to write updated thread file: {}",
            found.path.display()
        )
    })?;

    Ok((found.thread_id, new_resolved))
}

pub fn get_thread(store: &Path, thread_id_query: &str) -> Result<ThreadInfo> {
    let found = find_thread_file(store, thread_id_query)?;
    let content_bytes = std::fs::read(&found.path)
        .with_context(|| format!("Failed to read thread file: {}", found.path.display()))?;
    let thread_data: ThreadData = serde_json::from_slice(&content_bytes)
        .with_context(|| format!("Failed to parse thread file: {}", found.path.display()))?;

    Ok(ThreadInfo {
        thread_id: found.thread_id,
        change_id: found.change_id,
        commit_id: found.git_commit_hash.clone(),
        git_commit_hash: found.git_commit_hash,
        anchor_commit_id: thread_data.anchor_commit_id,
        filepath: thread_data.filepath,
        line_range: thread_data.line_range,
        comments: thread_data.comments,
        resolved: thread_data.resolved,
    })
}

fn commit_id_matches(a: &str, b: &str) -> bool {
    a == b || (a.len() >= 6 && b.starts_with(a)) || (b.len() >= 6 && a.starts_with(b))
}

fn matched_change_dirs(store: &Path, change_query: &str) -> Result<Vec<PathBuf>> {
    if !store.exists() {
        return Ok(Vec::new());
    }

    let mut exact_match: Option<PathBuf> = None;
    let mut matched_dirs = Vec::new();
    for entry in std::fs::read_dir(store)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == change_query {
                let path = entry.path();
                exact_match = Some(path.clone());
                matched_dirs.push(path);
            } else if name.starts_with(change_query)
                || (name.len() >= 6 && change_query.starts_with(&name))
            {
                matched_dirs.push(entry.path());
            }
        }
    }
    if change_query.len() < 6
        && let Some(exact) = exact_match
    {
        return Ok(vec![exact]);
    }
    matched_dirs.sort();
    Ok(matched_dirs)
}

fn is_approval_file_approved(approval_file: &Path) -> bool {
    if !approval_file.is_file() {
        return false;
    }
    if let Ok(bytes) = std::fs::read(approval_file)
        && let Ok(data) = serde_json::from_slice::<ApprovalData>(&bytes)
    {
        return data.approved;
    }
    // Non-JSON marker files represent legacy unrevoked approvals.
    true
}

#[derive(Debug)]
struct IndexedChangeDir {
    name: String,
    threads: Vec<ThreadInfo>,
    approved_commits: Vec<String>,
}

/// Single-pass in-memory index of `.tellit/<change_id>/<commit_id>/` threads and approvals.
#[derive(Debug, Default)]
pub struct StoreIndex {
    changes: Vec<IndexedChangeDir>,
    all_approved_commits: Vec<String>,
}

impl StoreIndex {
    /// Reads `store` in a single directory pass to answer change-thread and commit-approval
    /// queries without repeated filesystem walks.
    ///
    /// # Examples
    ///
    /// ```
    /// let dir = tempfile::tempdir()?;
    /// let commit_dir = dir.path().join("change123").join("commit456");
    /// std::fs::create_dir_all(&commit_dir)?;
    /// std::fs::write(
    ///     commit_dir.join("approval.json"),
    ///     r#"{"approved":true,"timestamp":"2026-01-01T00:00:00Z"}"#,
    /// )?;
    ///
    /// let index = tellit_cli::StoreIndex::load(dir.path());
    /// assert_eq!(index.change_approved_commits("change123"), vec!["commit456"]);
    /// assert!(index.is_commit_approved("commit456"));
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    #[must_use]
    pub fn load(store: &Path) -> Self {
        if !store.exists() {
            return Self::default();
        }
        let Ok(change_entries) = std::fs::read_dir(store) else {
            return Self::default();
        };

        let mut changes = Vec::new();
        let mut all_approved_commits = Vec::new();

        for change_entry in change_entries.filter_map(|e| e.ok()) {
            if !change_entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            let change_name = change_entry.file_name().to_string_lossy().into_owned();
            let mut threads = Vec::new();
            let mut approved_commits = Vec::new();

            let Ok(commit_entries) = std::fs::read_dir(change_entry.path()) else {
                continue;
            };
            for commit_entry in commit_entries.filter_map(|e| e.ok()) {
                if !commit_entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    continue;
                }
                let commit_id = commit_entry.file_name().to_string_lossy().into_owned();
                let commit_path = commit_entry.path();

                if is_approval_file_approved(&commit_path.join("approval.json")) {
                    approved_commits.push(commit_id.clone());
                    all_approved_commits.push(commit_id.clone());
                }

                let Ok(file_entries) = std::fs::read_dir(&commit_path) else {
                    continue;
                };
                for file_entry in file_entries.filter_map(|e| e.ok()) {
                    let path = file_entry.path();
                    if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("json")
                    {
                        continue;
                    }
                    let thread_id = path
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    if thread_id == "approval" {
                        continue;
                    }
                    if let Ok(bytes) = std::fs::read(&path)
                        && let Ok(thread_data) = serde_json::from_slice::<ThreadData>(&bytes)
                    {
                        threads.push(ThreadInfo {
                            thread_id,
                            change_id: change_name.clone(),
                            commit_id: commit_id.clone(),
                            git_commit_hash: commit_id.clone(),
                            anchor_commit_id: thread_data.anchor_commit_id,
                            filepath: thread_data.filepath,
                            line_range: thread_data.line_range,
                            comments: thread_data.comments,
                            resolved: thread_data.resolved,
                        });
                    }
                }
            }

            changes.push(IndexedChangeDir {
                name: change_name,
                threads,
                approved_commits,
            });
        }

        changes.sort_by(|a, b| a.name.cmp(&b.name));
        Self {
            changes,
            all_approved_commits,
        }
    }

    fn matching_change_dirs<'a>(&'a self, change_query: &str) -> Vec<&'a IndexedChangeDir> {
        let mut exact_match: Option<&'a IndexedChangeDir> = None;
        let mut matched = Vec::new();
        for dir in &self.changes {
            if dir.name == change_query {
                exact_match = Some(dir);
                matched.push(dir);
            } else if dir.name.starts_with(change_query)
                || (dir.name.len() >= 6 && change_query.starts_with(&dir.name))
            {
                matched.push(dir);
            }
        }
        if change_query.len() < 6
            && let Some(exact) = exact_match
        {
            return vec![exact];
        }
        matched
    }

    /// Returns all comment threads stored under change directories matching `change_query`,
    /// sorted by `thread_id`.
    #[must_use]
    pub fn change_threads(&self, change_query: &str) -> Vec<ThreadInfo> {
        let mut threads = Vec::new();
        for dir in self.matching_change_dirs(change_query) {
            threads.extend(dir.threads.iter().cloned());
        }
        threads.sort_by(|a, b| a.thread_id.cmp(&b.thread_id));
        threads
    }

    /// Returns sorted, deduplicated approved commit IDs under change directories matching
    /// `change_query`.
    #[must_use]
    pub fn change_approved_commits(&self, change_query: &str) -> Vec<String> {
        let mut approved = Vec::new();
        for dir in self.matching_change_dirs(change_query) {
            approved.extend(dir.approved_commits.iter().cloned());
        }
        approved.sort();
        approved.dedup();
        approved
    }

    /// Returns `true` when any commit matching `commit_query` (exact or 6+ char prefix) is
    /// approved anywhere in the indexed store.
    #[must_use]
    pub fn is_commit_approved(&self, commit_query: &str) -> bool {
        self.all_approved_commits
            .iter()
            .any(|id| commit_id_matches(id, commit_query))
    }
}

/// Returns sorted, deduplicated commit IDs approved under changes matching `change_query`.
///
/// Returns an empty list if `store` does not exist.
///
/// # Errors
///
/// Returns an error if reading the store directory or any matching change directory fails.
///
/// # Examples
///
/// ```
/// let dir = tempfile::tempdir()?;
/// let commit_dir = dir.path().join("change123").join("commit456");
/// std::fs::create_dir_all(&commit_dir)?;
/// std::fs::write(
///     commit_dir.join("approval.json"),
///     r#"{"approved":true,"timestamp":"2026-01-01T00:00:00Z"}"#,
/// )?;
///
/// let approved = tellit_cli::get_change_approved_commits(dir.path(), "change123")?;
/// assert_eq!(approved, vec!["commit456"]);
/// # Ok::<(), anyhow::Error>(())
/// ```
pub fn get_change_approved_commits(store: &Path, change_query: &str) -> Result<Vec<String>> {
    let mut approved_commits = Vec::new();
    for change_dir in matched_change_dirs(store, change_query)? {
        for entry in std::fs::read_dir(&change_dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && is_approval_file_approved(&entry.path().join("approval.json"))
            {
                approved_commits.push(entry.file_name().to_string_lossy().to_string());
            }
        }
    }
    approved_commits.sort();
    approved_commits.dedup();
    Ok(approved_commits)
}

pub fn get_change_commits(store: &Path, change_query: &str) -> Result<Vec<String>> {
    let mut commit_hashes = Vec::new();
    for change_dir in matched_change_dirs(store, change_query)? {
        for entry in std::fs::read_dir(&change_dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                let has_json = std::fs::read_dir(entry.path())?
                    .filter_map(|e| e.ok())
                    .any(|e| {
                        let p = e.path();
                        p.extension().and_then(|s| s.to_str()) == Some("json")
                            && p.file_stem().and_then(|s| s.to_str()) != Some("approval")
                    });
                if has_json {
                    commit_hashes.push(entry.file_name().to_string_lossy().to_string());
                }
            }
        }
    }
    commit_hashes.sort();
    commit_hashes.dedup();
    Ok(commit_hashes)
}

pub fn get_commit_threads(store: &Path, commit_query: &str) -> Result<Vec<String>> {
    if !store.exists() {
        return Ok(Vec::new());
    }

    let mut thread_ids = Vec::new();
    for entry in WalkDir::new(store)
        .min_depth(2)
        .max_depth(2)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_dir() {
            let commit_dir_name = entry.file_name().to_string_lossy();
            if commit_dir_name == commit_query || commit_dir_name.starts_with(commit_query) {
                for file_entry in std::fs::read_dir(entry.path())?.filter_map(|e| e.ok()) {
                    let path = file_entry.path();
                    if path.is_file()
                        && path.extension().and_then(|s| s.to_str()) == Some("json")
                        && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                        && stem != "approval"
                    {
                        thread_ids.push(stem.to_string());
                    }
                }
            }
        }
    }
    thread_ids.sort();
    thread_ids.dedup();
    Ok(thread_ids)
}

pub fn get_change_threads(store: &Path, change_query: &str) -> Result<Vec<ThreadInfo>> {
    let mut threads = Vec::new();
    for change_dir in matched_change_dirs(store, change_query)? {
        let change_id = change_dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        for commit_entry in std::fs::read_dir(&change_dir)? {
            let commit_entry = commit_entry?;
            if commit_entry.file_type()?.is_dir() {
                let commit_id = commit_entry.file_name().to_string_lossy().to_string();
                for file_entry in std::fs::read_dir(commit_entry.path())? {
                    let file_entry = file_entry?;
                    let path = file_entry.path();
                    if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
                        let thread_id = path
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        if thread_id == "approval" {
                            continue;
                        }
                        if let Ok(bytes) = std::fs::read(&path)
                            && let Ok(thread_data) = serde_json::from_slice::<ThreadData>(&bytes)
                        {
                            threads.push(ThreadInfo {
                                thread_id,
                                change_id: change_id.clone(),
                                commit_id: commit_id.clone(),
                                git_commit_hash: commit_id.clone(),
                                anchor_commit_id: thread_data.anchor_commit_id,
                                filepath: thread_data.filepath,
                                line_range: thread_data.line_range,
                                comments: thread_data.comments,
                                resolved: thread_data.resolved,
                            });
                        }
                    }
                }
            }
        }
    }
    threads.sort_by(|a, b| a.thread_id.cmp(&b.thread_id));
    Ok(threads)
}

pub fn get_commit_thread_infos(store: &Path, commit_query: &str) -> Result<Vec<ThreadInfo>> {
    if !store.exists() {
        return Ok(Vec::new());
    }

    let mut threads = Vec::new();
    for entry in WalkDir::new(store)
        .min_depth(2)
        .max_depth(2)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_dir() {
            let commit_dir_name = entry.file_name().to_string_lossy();
            if commit_dir_name == commit_query || commit_dir_name.starts_with(commit_query) {
                let change_id = entry
                    .path()
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                let commit_id = commit_dir_name.to_string();

                for file_entry in std::fs::read_dir(entry.path())?.filter_map(|e| e.ok()) {
                    let path = file_entry.path();
                    if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
                        let thread_id = path
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        if thread_id == "approval" {
                            continue;
                        }
                        if let Ok(bytes) = std::fs::read(&path)
                            && let Ok(thread_data) = serde_json::from_slice::<ThreadData>(&bytes)
                        {
                            threads.push(ThreadInfo {
                                thread_id,
                                change_id: change_id.clone(),
                                commit_id: commit_id.clone(),
                                git_commit_hash: commit_id.clone(),
                                anchor_commit_id: thread_data.anchor_commit_id,
                                filepath: thread_data.filepath,
                                line_range: thread_data.line_range,
                                comments: thread_data.comments,
                                resolved: thread_data.resolved,
                            });
                        }
                    }
                }
            }
        }
    }
    threads.sort_by(|a, b| a.thread_id.cmp(&b.thread_id));
    Ok(threads)
}

pub fn get_all_threads(
    store: &Path,
    target: &str,
    resolved_filter: Option<bool>,
) -> Result<Vec<String>> {
    if !store.exists() {
        return Ok(Vec::new());
    }

    let mut threads = Vec::new();

    // 1. Check if target matches any change directory in store
    let change_threads = get_change_threads(store, target).unwrap_or_default();
    if !change_threads.is_empty() {
        threads = change_threads;
    } else {
        // 2. Check if target matches any commit directory in store
        let commit_threads = get_commit_thread_infos(store, target).unwrap_or_default();
        if !commit_threads.is_empty() {
            threads = commit_threads;
        } else {
            // 3. Try resolving target as a Jujutsu revision (e.g. '@', '@-', bookmark, or revset)
            if let Ok((change_id, commit_id)) = get_rev_info(target) {
                let change_threads = get_change_threads(store, &change_id).unwrap_or_default();
                if !change_threads.is_empty() {
                    threads = change_threads;
                } else {
                    threads = get_commit_thread_infos(store, &commit_id).unwrap_or_default();
                }
            }
        }
    }

    let mut thread_ids: Vec<String> = threads
        .into_iter()
        .filter(|t| match resolved_filter {
            Some(expected) => t.resolved == expected,
            None => true,
        })
        .map(|t| t.thread_id)
        .collect();

    thread_ids.sort();
    thread_ids.dedup();
    Ok(thread_ids)
}

pub fn is_commit_approved(store: &Path, commit_query: &str) -> bool {
    if !store.exists() {
        return false;
    }
    for entry in WalkDir::new(store)
        .min_depth(2)
        .max_depth(2)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_dir() {
            let commit_name = entry.file_name().to_string_lossy();
            if commit_id_matches(&commit_name, commit_query)
                && is_approval_file_approved(&entry.path().join("approval.json"))
            {
                return true;
            }
        }
    }
    false
}

pub fn is_change_approved(store: &Path, change_query: &str) -> bool {
    let head_commits = match run_jj(&[
        "log",
        "-r",
        &format!("change_id({change_query})"),
        "--no-graph",
        "-T",
        "commit_id ++ \"\\n\"",
    ]) {
        Ok(out) if !out.trim().is_empty() => Some(out),
        _ => match run_jj(&[
            "log",
            "-r",
            change_query,
            "--no-graph",
            "-T",
            "commit_id ++ \"\\n\"",
        ]) {
            Ok(out) if !out.trim().is_empty() => Some(out),
            _ => None,
        },
    };

    head_commits.is_some_and(|out| {
        out.lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .any(|cid| is_commit_approved(store, cid))
    })
}

/// Result of recording or revoking commit approval in a `.tellit/` store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalOutcome {
    /// Resolved Jujutsu change ID.
    pub change_id: String,
    /// Resolved Git commit hash.
    pub commit_id: String,
    /// Resulting approval state (`true` when approved).
    pub approved: bool,
}

pub fn set_commit_approval(
    store: &Path,
    target: Option<&str>,
    disapprove: bool,
) -> Result<(String, String, bool)> {
    let outcome = set_commit_approval_with_dir(None, store, target, disapprove)?;
    Ok((outcome.change_id, outcome.commit_id, outcome.approved))
}

/// Records or revokes commit approval in `store`, resolving Jujutsu revisions relative to `repo_dir`.
///
/// # Errors
///
/// Returns an error if `target` cannot be resolved in `repo_dir` or `store`, or if writing
/// `approval.json` fails.
///
/// # Examples
///
/// ```
/// let dir = tempfile::tempdir()?;
/// let store = dir.path().join(".tellit");
/// std::fs::create_dir_all(store.join("chg12345").join("commit6789"))?;
///
/// let out = tellit_cli::set_commit_approval_in(dir.path(), &store, Some("commit6789"), false)?;
/// assert!(out.approved);
/// assert_eq!(out.change_id, "chg12345");
/// # Ok::<(), anyhow::Error>(())
/// ```
pub fn set_commit_approval_in(
    repo_dir: &Path,
    store: &Path,
    target: Option<&str>,
    disapprove: bool,
) -> Result<ApprovalOutcome> {
    set_commit_approval_with_dir(Some(repo_dir), store, target, disapprove)
}

fn set_commit_approval_with_dir(
    repo_dir: Option<&Path>,
    store: &Path,
    target: Option<&str>,
    disapprove: bool,
) -> Result<ApprovalOutcome> {
    let rev = target.unwrap_or("@");

    let rev_lookup = match repo_dir {
        Some(dir) => get_rev_info_in(dir, rev),
        None => get_rev_info(rev).map(|(change_id, commit_id)| RevisionIds {
            change_id,
            commit_id,
        }),
    };

    let (change_id, commit_id) = match rev_lookup {
        Ok(info) => (info.change_id, info.commit_id),
        Err(_) => {
            let change_rev_arg = format!("--revision=change_id({rev})");
            let log_res = run_jj_with_bin(
                Path::new("jj"),
                repo_dir,
                &[
                    "log",
                    &change_rev_arg,
                    "--limit=1",
                    "--no-graph",
                    "-T",
                    "change_id ++ \"\n\" ++ commit_id",
                ],
                true,
            );
            match log_res {
                Ok(out) => {
                    let lines: Vec<&str> = out
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .collect();
                    if lines.len() >= 2 {
                        (lines[0].to_string(), lines[1].to_string())
                    } else {
                        anyhow::bail!("Failed to resolve revision or change '{}'", rev);
                    }
                }
                Err(_) => {
                    let mut found: Option<(String, String)> = None;
                    if store.exists() {
                        for entry in WalkDir::new(store)
                            .min_depth(2)
                            .max_depth(2)
                            .into_iter()
                            .filter_map(|e| e.ok())
                        {
                            if entry.file_type().is_dir() {
                                let commit_name = entry.file_name().to_string_lossy();
                                let change_name = entry
                                    .path()
                                    .parent()
                                    .and_then(|p| p.file_name())
                                    .map(|s| s.to_string_lossy().to_string())
                                    .unwrap_or_default();
                                if commit_name == rev
                                    || (rev.len() >= 6 && commit_name.starts_with(rev))
                                    || change_name == rev
                                    || (rev.len() >= 6 && change_name.starts_with(rev))
                                {
                                    found = Some((change_name, commit_name.to_string()));
                                    break;
                                }
                            }
                        }
                    }
                    found.ok_or_else(|| {
                        anyhow::anyhow!(
                            "Could not resolve target '{}' to a Jujutsu revision or store commit",
                            rev
                        )
                    })?
                }
            }
        }
    };

    let commit_dir = store.join(&change_id).join(&commit_id);
    let approval_file = commit_dir.join("approval.json");

    if disapprove {
        if approval_file.exists() {
            let _ = std::fs::remove_file(&approval_file);
        }
        if store.exists() {
            for entry in WalkDir::new(store)
                .min_depth(2)
                .max_depth(2)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                if entry.file_type().is_dir() {
                    let commit_name = entry.file_name().to_string_lossy();
                    if commit_id_matches(&commit_name, &commit_id) {
                        let matching_approval = entry.path().join("approval.json");
                        if matching_approval.exists() {
                            let _ = std::fs::remove_file(&matching_approval);
                        }
                    }
                }
            }
        }
        Ok(ApprovalOutcome {
            change_id,
            commit_id,
            approved: false,
        })
    } else {
        std::fs::create_dir_all(&commit_dir)?;
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let data = ApprovalData {
            approved: true,
            timestamp: now_secs.to_string(),
            commit_id: Some(commit_id.clone()),
            change_id: Some(change_id.clone()),
        };
        let bytes = serde_json::to_vec_pretty(&data)?;
        std::fs::write(&approval_file, bytes)?;
        Ok(ApprovalOutcome {
            change_id,
            commit_id,
            approved: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_line_range_parsing() {
        assert_eq!(
            LineRange::from_str("10").unwrap(),
            LineRange { start: 10, end: 10 }
        );
        assert_eq!(
            LineRange::from_str("10..20").unwrap(),
            LineRange { start: 10, end: 20 }
        );
        assert_eq!(
            LineRange::from_str("10..=20").unwrap(),
            LineRange { start: 10, end: 20 }
        );
        assert_eq!(
            LineRange::from_str("10-20").unwrap(),
            LineRange { start: 10, end: 20 }
        );
        assert_eq!(
            LineRange::from_str("10:20").unwrap(),
            LineRange { start: 10, end: 20 }
        );
        assert_eq!(
            LineRange::from_str("10,20").unwrap(),
            LineRange { start: 10, end: 20 }
        );
        assert!(LineRange::from_str("20..10").is_err());
        assert!(LineRange::from_str("abc").is_err());
    }

    #[test]
    fn test_store_operations() {
        let dir = tempdir().unwrap();
        let store = dir.path().join(".tellit");

        let change_id = "change123";
        let commit_hash = "gitcommithash456";
        let target_dir = store.join(change_id).join(commit_hash);
        std::fs::create_dir_all(&target_dir).unwrap();

        let thread_id = "11111111-2222-3333-4444-555555555555";
        let thread_file = target_dir.join(format!("{}.json", thread_id));

        let initial_data = ThreadData {
            filepath: "src/main.rs".to_string(),
            line_range: Some(LineRange { start: 1, end: 5 }),
            anchor_commit_id: None,
            comments: vec!["Initial comment".to_string()],
            resolved: false,
        };
        std::fs::write(
            &thread_file,
            serde_json::to_vec_pretty(&initial_data).unwrap(),
        )
        .unwrap();

        // Test find exact
        let found = find_thread_file(&store, thread_id).unwrap();
        assert_eq!(found.thread_id, thread_id);
        assert_eq!(found.change_id, change_id);
        assert_eq!(found.git_commit_hash, commit_hash);

        // Test find prefix
        let found_prefix = find_thread_file(&store, "11111111").unwrap();
        assert_eq!(found_prefix.thread_id, thread_id);

        // Test reply
        reply_comment(&store, "11111111", "My reply".to_string()).unwrap();
        let thread_info = get_thread(&store, thread_id).unwrap();
        assert_eq!(thread_info.comments, vec!["Initial comment", "My reply"]);
        assert!(!thread_info.resolved);

        // Test resolve
        resolve_comment(&store, thread_id, false).unwrap();
        let thread_info = get_thread(&store, thread_id).unwrap();
        assert!(thread_info.resolved);

        // Test unresolve
        resolve_comment(&store, thread_id, true).unwrap();
        let thread_info = get_thread(&store, thread_id).unwrap();
        assert!(!thread_info.resolved);

        // Test get_change_commits
        let commits = get_change_commits(&store, "change123").unwrap();
        assert_eq!(commits, vec![commit_hash]);

        // Test get_commit_threads
        let threads = get_commit_threads(&store, commit_hash).unwrap();
        assert_eq!(threads, vec![thread_id]);

        // Test get_change_threads
        let change_threads = get_change_threads(&store, "change123").unwrap();
        assert_eq!(change_threads.len(), 1);
        assert_eq!(change_threads[0].thread_id, thread_id);
        assert_eq!(change_threads[0].commit_id, commit_hash);

        // Test get_commit_thread_infos
        let commit_threads = get_commit_thread_infos(&store, commit_hash).unwrap();
        assert_eq!(commit_threads.len(), 1);
        assert_eq!(commit_threads[0].thread_id, thread_id);

        // Test approval operations
        assert!(!is_commit_approved(&store, commit_hash));
        assert!(
            get_change_approved_commits(&store, "change123")
                .unwrap()
                .is_empty()
        );
        set_commit_approval(&store, Some(commit_hash), false).unwrap();
        assert!(is_commit_approved(&store, commit_hash));
        assert_eq!(
            get_change_approved_commits(&store, "change123").unwrap(),
            vec![commit_hash.to_string()]
        );
        assert_eq!(
            get_change_approved_commits(&store, "change").unwrap(),
            vec![commit_hash.to_string()]
        );

        // Test disapprove
        set_commit_approval(&store, Some(commit_hash), true).unwrap();
        assert!(!is_commit_approved(&store, commit_hash));
        assert!(
            get_change_approved_commits(&store, "change123")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_coexisting_prefix_and_full_change_store_lookup() {
        let dir = tempdir().unwrap();
        let store = dir.path().join(".tellit");

        let short_change = "shortchg";
        let full_change = "shortchgfullchangeid000000000000";
        let head_commit = "commithashhead111111";
        let earlier_commit = "commithashearlier222";

        let short_commit_dir = store.join(short_change).join(head_commit);
        let full_commit_dir = store.join(full_change).join(earlier_commit);
        std::fs::create_dir_all(&short_commit_dir).unwrap();
        std::fs::create_dir_all(&full_commit_dir).unwrap();

        std::fs::write(
            short_commit_dir.join("approval.json"),
            r#"{"approved":true,"timestamp":"2"}"#,
        )
        .unwrap();
        std::fs::write(
            full_commit_dir.join("approval.json"),
            r#"{"approved":true,"timestamp":"1"}"#,
        )
        .unwrap();

        let thread_a = ThreadData {
            filepath: "src/a.rs".to_string(),
            line_range: None,
            anchor_commit_id: None,
            comments: vec!["Thread on head".to_string()],
            resolved: false,
        };
        let thread_b = ThreadData {
            filepath: "src/b.rs".to_string(),
            line_range: None,
            anchor_commit_id: None,
            comments: vec!["Thread on earlier".to_string()],
            resolved: true,
        };
        std::fs::write(
            short_commit_dir.join("11111111-1111-1111-1111-111111111111.json"),
            serde_json::to_vec_pretty(&thread_a).unwrap(),
        )
        .unwrap();
        std::fs::write(
            full_commit_dir.join("22222222-2222-2222-2222-222222222222.json"),
            serde_json::to_vec_pretty(&thread_b).unwrap(),
        )
        .unwrap();

        let expected_commits = vec![earlier_commit.to_string(), head_commit.to_string()];
        for query in [full_change, short_change] {
            assert_eq!(
                get_change_approved_commits(&store, query).unwrap(),
                expected_commits
            );
            assert_eq!(get_change_commits(&store, query).unwrap(), expected_commits);
            let threads = get_change_threads(&store, query).unwrap();
            assert_eq!(threads.len(), 2);
        }

        // Duplicate commit dirs where one has approved=false and another has approved=true
        let false_dup_dir = store.join("otherchg").join(head_commit);
        std::fs::create_dir_all(&false_dup_dir).unwrap();
        std::fs::write(
            false_dup_dir.join("approval.json"),
            r#"{"approved":false,"timestamp":"1"}"#,
        )
        .unwrap();
        assert!(is_commit_approved(&store, head_commit));

        // Disapproving removes all matching approval.json files across store directories
        set_commit_approval(&store, Some(head_commit), true).unwrap();
        assert!(!is_commit_approved(&store, head_commit));
        assert!(!short_commit_dir.join("approval.json").exists());
        assert!(!false_dup_dir.join("approval.json").exists());
    }

    #[test]
    fn test_effective_jj_args() {
        assert_eq!(
            effective_jj_args(&["root"]),
            vec!["--no-pager", "--ignore-working-copy", "root"]
        );
        assert_eq!(
            effective_jj_args(&["log", "-r", "@"]),
            vec!["--no-pager", "--ignore-working-copy", "log", "-r", "@"]
        );

        // Avoids duplicating --ignore-working-copy or --no-pager when already present.
        assert_eq!(
            effective_jj_args(&["--ignore-working-copy", "root"]),
            vec!["--no-pager", "--ignore-working-copy", "root"]
        );
        assert_eq!(
            effective_jj_args(&["--no-pager", "root"]),
            vec!["--ignore-working-copy", "--no-pager", "root"]
        );
        assert_eq!(
            effective_jj_args(&["--no-pager", "--ignore-working-copy", "log", "-r", "@"]),
            vec!["--no-pager", "--ignore-working-copy", "log", "-r", "@"]
        );

        // Omits --ignore-working-copy when args already pin an operation.
        assert_eq!(
            effective_jj_args(&["--at-op", "@-", "log"]),
            vec!["--no-pager", "--at-op", "@-", "log"]
        );
        assert_eq!(
            effective_jj_args(&["--at-operation", "abc123", "log"]),
            vec!["--no-pager", "--at-operation", "abc123", "log"]
        );
        assert_eq!(
            effective_jj_args(&["--at-op=@-", "log"]),
            vec!["--no-pager", "--at-op=@-", "log"]
        );
        assert_eq!(
            effective_jj_args(&["--at-operation=abc123", "log"]),
            vec!["--no-pager", "--at-operation=abc123", "log"]
        );

        // Positional paths after `--` do not suppress global flags.
        assert_eq!(
            effective_jj_args(&["diff", "--", "--at-op", "--no-pager"]),
            vec![
                "--no-pager",
                "--ignore-working-copy",
                "diff",
                "--",
                "--at-op",
                "--no-pager"
            ]
        );
    }

    #[cfg(unix)]
    fn write_mock_jj_script(path: &Path, script: &str) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o755)
            .open(path)
            .unwrap();
        file.write_all(script.as_bytes()).unwrap();
        file.sync_all().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_run_jj_with_bin() {
        let dir = tempdir().unwrap();
        let script_path = dir.path().join("mock-jj");
        let script = "\
#!/bin/sh
if [ \"$1\" != \"--no-pager\" ]; then
    printf 'expected $1 to be --no-pager, got %s\\n' \"$1\" >&2
    exit 2
fi
if [ \"$2\" = \"--at-op\" ]; then
    printf '  pinned-op-output  \\n\\n'
    exit 0
fi
if [ \"$2\" != \"--ignore-working-copy\" ]; then
    printf 'expected $2 to be --ignore-working-copy, got %s\\n' \"$2\" >&2
    exit 2
fi
case \"$3\" in
    root)
        printf '\\n  /tmp/mock-workspace  \\n'
        exit 0
        ;;
    fail)
        printf '  Error: Revision `badrev` does not exist  \\n' >&2
        exit 1
        ;;
    *)
        printf 'unexpected subcommand: %s\\n' \"$3\" >&2
        exit 3
        ;;
esac
";
        write_mock_jj_script(&script_path, script);

        let stdout = run_jj_with_bin(&script_path, None, &["root"], true).unwrap();
        assert_eq!(stdout, "/tmp/mock-workspace");

        let raw_stdout = run_jj_with_bin(&script_path, None, &["root"], false).unwrap();
        assert_eq!(raw_stdout, "\n  /tmp/mock-workspace  ");

        let pinned = run_jj_with_bin(&script_path, None, &["--at-op", "@-", "log"], true).unwrap();
        assert_eq!(pinned, "pinned-op-output");

        let err = run_jj_with_bin(&script_path, None, &["fail"], true).unwrap_err();
        assert_eq!(
            err.to_string(),
            "jj error: Error: Revision `badrev` does not exist"
        );

        let missing_err =
            run_jj_with_bin(&dir.path().join("missing-jj"), None, &["root"], true).unwrap_err();
        assert!(missing_err.to_string().contains("Failed to execute"));
    }

    #[cfg(unix)]
    #[test]
    fn test_run_jj_with_bin_retries_executable_file_busy() {
        use core::sync::atomic::{AtomicBool, Ordering};

        let dir = tempdir().unwrap();
        let simple_script = "#!/bin/sh\nprintf '/tmp/mock-workspace\\n'\n";

        // (a) Deterministic transient ETXTBSY recovery while another handle briefly holds write access.
        let transient_path = dir.path().join("mock-jj-transient");
        write_mock_jj_script(&transient_path, simple_script);
        let hold_write = std::fs::OpenOptions::new()
            .append(true)
            .open(&transient_path)
            .unwrap();
        std::thread::scope(|s| {
            s.spawn(move || {
                std::thread::sleep(core::time::Duration::from_millis(5));
                drop(hold_write);
            });
            let stdout = run_jj_with_bin(&transient_path, None, &["root"], true).unwrap();
            assert_eq!(stdout, "/tmp/mock-workspace");
        });

        // (b) Bounded retry exhaustion when write access stays held across all attempts.
        #[cfg(target_os = "linux")]
        {
            let busy_path = dir.path().join("mock-jj-busy");
            write_mock_jj_script(&busy_path, simple_script);
            let _held = std::fs::OpenOptions::new()
                .append(true)
                .open(&busy_path)
                .unwrap();
            let err = run_jj_with_bin(&busy_path, None, &["root"], true).unwrap_err();
            assert_eq!(
                err.downcast_ref::<std::io::Error>().map(|e| e.kind()),
                Some(std::io::ErrorKind::ExecutableFileBusy)
            );
        }

        // (c) Concurrent missing-binary spawn race while creating and running fresh scripts.
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let _ = run_jj_with_bin(
                        Path::new("tellit-missing-jj-race-probe"),
                        None,
                        &["root"],
                        true,
                    );
                }
            });

            for i in 0..20 {
                let path = dir.path().join(format!("mock-jj-{i}"));
                write_mock_jj_script(&path, simple_script);
                let stdout = run_jj_with_bin(&path, None, &["root"], true).unwrap();
                assert_eq!(stdout, "/tmp/mock-workspace");
            }
            stop.store(true, Ordering::Relaxed);
        });
    }

    #[test]
    fn store_index_matches_direct_filesystem_lookups() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path();

        let full_change = "ysxkykzrroroabcdef1234567890abcd";
        let prefix_change = "ysxkykzrroro";
        let commit_a = "1111111111111111111111111111111111111111";
        let commit_b = "2222222222222222222222222222222222222222";
        let other_change = "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz";
        let commit_c = "3333333333333333333333333333333333333333";

        let dir_a = store.join(prefix_change).join(&commit_a[..12]);
        let dir_b = store.join(full_change).join(commit_b);
        let dir_c = store.join(other_change).join(commit_c);
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::create_dir_all(&dir_c).unwrap();

        std::fs::write(
            dir_a.join("approval.json"),
            r#"{"approved":true,"timestamp":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        std::fs::write(
            dir_b.join("approval.json"),
            r#"{"approved":false,"timestamp":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        std::fs::write(
            dir_c.join("approval.json"),
            r#"{"approved":true,"timestamp":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();

        let thread_json = |msg: &str, resolved: bool| {
            serde_json::to_string(&ThreadData {
                filepath: String::from("src/lib.rs"),
                line_range: Some(LineRange { start: 1, end: 2 }),
                anchor_commit_id: None,
                comments: vec![String::from(msg)],
                resolved,
            })
            .unwrap()
        };
        std::fs::write(dir_a.join("t-1.json"), thread_json("first", false)).unwrap();
        std::fs::write(dir_b.join("t-2.json"), thread_json("second", true)).unwrap();

        let index = StoreIndex::load(store);
        assert_eq!(
            index.change_threads(full_change),
            get_change_threads(store, full_change).unwrap()
        );
        assert_eq!(
            index.change_approved_commits(full_change),
            get_change_approved_commits(store, full_change).unwrap()
        );
        assert_eq!(
            index.change_approved_commits(other_change),
            get_change_approved_commits(store, other_change).unwrap()
        );
        assert_eq!(
            index.is_commit_approved(commit_a),
            is_commit_approved(store, commit_a)
        );
        assert!(index.is_commit_approved(commit_a));
        assert!(!index.is_commit_approved(commit_b));
        assert!(index.is_commit_approved(commit_c));
        assert!(!index.is_commit_approved("4444444444444444444444444444444444444444"));
    }

    /// Verifies legacy JSON decoding, anchored thread ownership under child B/B1, reply/resolve
    /// round-tripping, and clean isolation from parent change A across all store readers.
    #[test]
    fn anchored_threads_stay_owned_by_originating_change_and_preserve_legacy_json() {
        let dir = tempdir().unwrap();
        let store = dir.path().join(".tellit");
        let workspace = dir.path();

        let parent_change = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let parent_commit = "1111111111111111111111111111111111111111";
        let child_change = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let child_commit = "2222222222222222222222222222222222222222";

        // 1. Legacy JSON without `anchor_commit_id` decodes cleanly with effective anchor = commit_id.
        let legacy_dir = store.join(parent_change).join(parent_commit);
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(
            legacy_dir.join("legacy-1.json"),
            r#"{"filepath":"src/a.rs","line_range":{"start":1,"end":1},"comments":["Legacy"],"resolved":false}"#,
        )
        .unwrap();
        let legacy = get_thread(&store, "legacy-1").unwrap();
        assert_eq!(legacy.anchor_commit_id, None);
        assert_eq!(legacy.effective_anchor_commit_id(), parent_commit);

        // 2. Writing a left-side comment on child B/B1 anchored to parent A1 stores under B/B1
        //    with `anchor_commit_id = Some(parent_commit)`.
        let anchored_id = write_comment_thread(
            &store,
            workspace,
            workspace,
            child_change,
            child_commit,
            Some(String::from(parent_commit)),
            Path::new("src/a.rs"),
            Some(LineRange { start: 3, end: 5 }),
            String::from("Why remove this?"),
        )
        .unwrap();

        // Same-commit anchor is omitted from stored JSON.
        let same_commit_id = write_comment_thread(
            &store,
            workspace,
            workspace,
            child_change,
            child_commit,
            Some(String::from(child_commit)),
            Path::new("src/b.rs"),
            None,
            String::from("Looks good"),
        )
        .unwrap();
        let same_raw = std::fs::read_to_string(
            store
                .join(child_change)
                .join(child_commit)
                .join(format!("{same_commit_id}.json")),
        )
        .unwrap();
        assert!(!same_raw.contains("anchor_commit_id"));

        // 3. Replying and resolving preserves `anchor_commit_id`.
        reply_comment(&store, &anchored_id, String::from("Fixed")).unwrap();
        resolve_comment(&store, &anchored_id, false).unwrap();
        let loaded = get_thread(&store, &anchored_id).unwrap();
        assert_eq!(loaded.change_id, child_change);
        assert_eq!(loaded.commit_id, child_commit);
        assert_eq!(loaded.anchor_commit_id.as_deref(), Some(parent_commit));
        assert_eq!(loaded.effective_anchor_commit_id(), parent_commit);
        assert_eq!(loaded.comments, vec!["Why remove this?", "Fixed"]);
        assert!(loaded.resolved);

        // 4. Parent change A only sees its own legacy thread; child change B and commit B1 own
        //    both child threads across StoreIndex, get_change_threads, get_commit_thread_infos,
        //    and get_all_threads.
        let index = StoreIndex::load(&store);
        let parent_threads = index.change_threads(parent_change);
        assert_eq!(parent_threads.len(), 1);
        assert_eq!(parent_threads[0].thread_id, "legacy-1");
        assert_eq!(
            get_change_threads(&store, parent_change).unwrap(),
            parent_threads
        );
        assert_eq!(
            get_all_threads(&store, parent_change, None).unwrap(),
            vec![String::from("legacy-1")]
        );
        assert_eq!(
            get_commit_thread_infos(&store, parent_commit)
                .unwrap()
                .len(),
            1
        );

        let child_threads = index.change_threads(child_change);
        assert_eq!(child_threads.len(), 2);
        assert_eq!(
            get_change_threads(&store, child_change).unwrap(),
            child_threads
        );
        assert_eq!(
            get_commit_thread_infos(&store, child_commit).unwrap(),
            child_threads
        );
        assert_eq!(
            get_all_threads(&store, child_change, None).unwrap().len(),
            2
        );
        let anchored_from_index = child_threads
            .iter()
            .find(|t| t.thread_id == anchored_id)
            .unwrap();
        assert_eq!(
            anchored_from_index.anchor_commit_id.as_deref(),
            Some(parent_commit)
        );
    }

    /// Verifies `parse_rev_info_output` accepts a single commit row and classifies empty,
    /// malformed, and multi-commit outputs.
    #[test]
    fn parse_rev_info_output_requires_unique_commit() {
        let single = parse_rev_info_output("chg11111\tcommit1111\n").unwrap();
        assert_eq!(single.change_id, "chg11111");
        assert_eq!(single.commit_id, "commit1111");

        assert_eq!(parse_rev_info_output(""), Err(RevInfoParseError::Empty));
        assert_eq!(
            parse_rev_info_output("chg11111\n"),
            Err(RevInfoParseError::Malformed)
        );
        assert_eq!(
            parse_rev_info_output("\tcommit1111\n"),
            Err(RevInfoParseError::Malformed)
        );
        assert_eq!(
            parse_rev_info_output("chg11111\t\n"),
            Err(RevInfoParseError::Malformed)
        );
        assert_eq!(
            parse_rev_info_output("chg11111\tcommit1111\nchg22222\tcommit2222\n"),
            Err(RevInfoParseError::Multiple)
        );
    }
}
