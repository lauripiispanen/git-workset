use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::config::{SubmoduleSharing, Workset};
use crate::error::Kind;

/// Oldest git that honours `extensions.worktreeConfig`.
const MIN_WORKTREE_CONFIG_VERSION: (u32, u32) = (2, 20);

/// Find the root of the main git repository (not a worktree).
pub fn find_repo_root() -> Result<PathBuf> {
    find_repo_root_from(&std::env::current_dir()?)
}

/// Like `find_repo_root`, for the repository containing `cwd`.
pub fn find_repo_root_from(cwd: &Path) -> Result<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--git-common-dir"])
        .current_dir(cwd)
        .output()
        .context("Failed to run git")?;
    if !output.status.success() {
        bail!("Not inside a git repository");
    }
    let git_common_dir = String::from_utf8(output.stdout)?.trim().to_string();
    // Relative paths are relative to `cwd`, not to the process.
    let common_path = cwd.join(&git_common_dir);

    // git-common-dir returns the .git directory; we want the parent
    let root = if common_path.ends_with(".git") {
        common_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| cwd.to_path_buf())
    } else {
        // bare repo or worktree — resolve to absolute
        let abs = std::fs::canonicalize(&common_path)?;
        abs.parent().map(|p| p.to_path_buf()).unwrap_or(abs)
    };

    // Always hand back an absolute path: submodule sharing builds paths that
    // are used from other working directories.
    Ok(abs_path(&root))
}

/// Get the current worktree's git dir (e.g. .git/worktrees/<name>)
pub fn worktree_git_dir(worktree_path: &Path) -> Result<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--git-dir"])
        .current_dir(worktree_path)
        .output()
        .context("Failed to run git")?;
    if !output.status.success() {
        bail!("Not a git worktree: {}", worktree_path.display());
    }
    let dir = String::from_utf8(output.stdout)?.trim().to_string();
    let path = PathBuf::from(&dir);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(worktree_path.join(path))
    }
}

/// Stdout reserved for git-workset's own output: child processes write theirs
/// to stderr instead.
pub(crate) fn stdout_to_stderr() -> Stdio {
    Stdio::from(std::io::stderr())
}

pub(crate) fn run_git(args: &[&str], cwd: &Path) -> Result<()> {
    let display_args = args.join(" ");
    eprintln!("  git {}", display_args);
    let status = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .stdout(stdout_to_stderr())
        .status()
        .with_context(|| format!("Failed to run: git {}", display_args))?;
    if !status.success() {
        bail!(
            "git {} failed with exit code {:?}",
            display_args,
            status.code()
        );
    }
    Ok(())
}

/// Like `run_git`, but capture output instead of inheriting stdio. Used for
/// steps that are allowed to fail and fall back, so a failed attempt does not
/// spray git's error text over the console before we print our own warning.
pub(crate) fn try_git(args: &[&str], cwd: &Path) -> Result<()> {
    let display_args = args.join(" ");
    eprintln!("  git {}", display_args);
    let output = Command::new("git")
        .args(args)
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .current_dir(cwd)
        .output()
        .with_context(|| format!("Failed to run: git {}", display_args))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git {} failed: {}", display_args, stderr.trim());
    }
    Ok(())
}

/// Run git against an explicit gitdir. Submodule gitdirs are addressed this
/// way so the commands work even when the main checkout of the submodule is
/// missing.
pub(crate) fn gitdir_args<'a>(gitdir: &'a str, args: &[&'a str]) -> Vec<&'a str> {
    let mut v = vec!["--git-dir", gitdir];
    v.extend_from_slice(args);
    v
}

pub(crate) fn run_git_output(args: &[&str], cwd: &Path) -> Result<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .with_context(|| format!("Failed to run: git {}", args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

/// Clone via init → sparse → fetch → checkout to avoid processing excluded
/// files. This is much faster than clone → sparse → checkout because sparse
/// checkout is configured before any checkout happens, so git never iterates
/// the full tree through smudge filters.
pub fn sparse_clone(
    url: &str,
    path: &Path,
    branch: Option<&str>,
    depth: Option<u32>,
    workset: &Workset,
) -> Result<()> {
    let path_str = path.to_str().context("Invalid path")?;

    // 1. git init
    run_git(&["init", path_str], &std::env::current_dir()?)?;

    // 2. Add remote
    run_git(&["remote", "add", "origin", url], path)?;

    // 3. Configure sparse checkout BEFORE any fetch/checkout
    //    Skip if both include and exclude are empty (full tree).
    if !workset.is_full_tree() {
        apply_sparse_checkout(path, workset)?;
    }

    // 4. Fetch (optionally shallow)
    let depth_str;
    let mut fetch_args = vec!["fetch"];
    if let Some(d) = depth {
        depth_str = d.to_string();
        fetch_args.push("--depth");
        fetch_args.push(&depth_str);
    }
    let refspec = branch.unwrap_or("HEAD");
    fetch_args.push("origin");
    fetch_args.push(refspec);

    let fetch_status = Command::new("git")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .args(&fetch_args)
        .current_dir(path)
        .stdout(stdout_to_stderr())
        .status()
        .context("Failed to fetch")?;
    if !fetch_status.success() {
        bail!("git fetch failed");
    }

    // 5. Set up branch tracking and checkout
    if let Some(b) = branch {
        // Create local branch tracking the remote
        let remote_ref = format!("origin/{}", b);
        run_git(&["checkout", "-b", b, &remote_ref], path)?;
    } else {
        run_git(&["checkout", "FETCH_HEAD"], path)?;
    }

    Ok(())
}

/// Deepen a shallow clone or fully unshallow it.
pub fn deepen(repo_path: &Path, depth: Option<u32>) -> Result<()> {
    match depth {
        Some(n) => {
            let n_str = n.to_string();
            run_git(&["fetch", "--deepen", &n_str], repo_path)
        }
        None => run_git(&["fetch", "--unshallow"], repo_path),
    }
}

/// How to handle branch creation when adding a worktree.
pub enum WorktreeBranch {
    /// Check out an existing branch or commit.
    Existing(String),
    /// Create a new branch (`-b`).
    Create(String),
    /// Create or reset a branch (`-B`).
    ForceCreate(String),
    /// Let git decide (default: new branch named after the path basename).
    Auto,
}

/// Create a worktree, skipping LFS smudge.
pub fn add_worktree(path: &Path, branch: WorktreeBranch, commit_ish: Option<&str>) -> Result<()> {
    let path_str = path.to_str().context("Invalid path")?;

    let mut args: Vec<String> = vec!["worktree".into(), "add".into()];

    match &branch {
        WorktreeBranch::Create(name) => {
            args.push("-b".into());
            args.push(name.clone());
        }
        WorktreeBranch::ForceCreate(name) => {
            args.push("-B".into());
            args.push(name.clone());
        }
        _ => {}
    }

    args.push(path_str.into());

    match &branch {
        WorktreeBranch::Existing(b) => args.push(b.clone()),
        WorktreeBranch::Create(_) | WorktreeBranch::ForceCreate(_) => {
            if let Some(c) = commit_ish {
                args.push(c.into());
            }
        }
        WorktreeBranch::Auto => {}
    }

    let display_args = args.join(" ");
    eprintln!("  GIT_LFS_SKIP_SMUDGE=1 git {}", display_args);
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let status = Command::new("git")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .args(&arg_refs)
        .stdout(stdout_to_stderr())
        .status()
        .context("Failed to create worktree")?;
    if !status.success() {
        bail!("git worktree add failed");
    }
    Ok(())
}

/// Anchor a no-cone include at the repo root so `a` means `/a`, as in cone
/// mode, rather than any `a` anywhere. Entries that already start with `/` or
/// use glob syntax are taken as written.
fn anchor_no_cone(include: &str) -> String {
    if include.starts_with('/') || include.contains(['*', '?', '[', '!']) {
        include.to_string()
    } else {
        format!("/{}", include.trim_end_matches('/'))
    }
}

/// The sparse-checkout mode and patterns for a workset, or `None` for a full
/// tree. Excludes force no-cone mode and become negated patterns.
pub fn build_sparse_args(workset: &Workset) -> Option<(bool, Vec<String>)> {
    if workset.is_full_tree() {
        return None;
    }
    let use_cone = workset.sparse_cone && workset.exclude.is_empty();
    if use_cone {
        return Some((true, workset.include.to_vec()));
    }

    let mut patterns: Vec<String> = workset.include.iter().map(|i| anchor_no_cone(i)).collect();
    if !workset.exclude.is_empty() {
        // In no-cone mode, ensure we have a catch-all include
        if patterns.is_empty() {
            patterns.push("/*".to_string());
        }
        for dir in &workset.exclude {
            patterns.push(format!("!/{}/", dir.trim_matches('/')));
        }
        // Later patterns win, so these come after the excludes.
        for dir in &workset.reinclude {
            patterns.push(format!("/{}/", dir.trim_matches('/')));
        }
    }

    Some((false, patterns))
}

/// The worktree's current sparse patterns, or `None` if it is not sparse.
pub fn current_sparse_patterns(worktree_path: &Path) -> Option<Vec<String>> {
    let out = run_git_output(&["sparse-checkout", "list"], worktree_path).ok()?;
    Some(out.lines().map(|l| l.to_string()).collect())
}

/// Apply sparse checkout configuration to a worktree.
/// If both include and exclude are empty, sparse checkout is skipped (full tree).
pub fn apply_sparse_checkout(worktree_path: &Path, workset: &Workset) -> Result<()> {
    let Some((use_cone, patterns)) = build_sparse_args(workset) else {
        // No sparse checkout — disable it if it was previously enabled
        let _ = run_git(&["sparse-checkout", "disable"], worktree_path);
        return Ok(());
    };

    if use_cone {
        run_git(&["sparse-checkout", "init", "--cone"], worktree_path)?;
    } else {
        run_git(&["sparse-checkout", "init"], worktree_path)?;
    }

    let mut args: Vec<&str> = vec!["sparse-checkout", "set"];
    let pattern_refs: Vec<&str> = patterns.iter().map(|s| s.as_str()).collect();
    args.extend(&pattern_refs);

    if !use_cone {
        args.push("--no-cone");
    }

    run_git(&args, worktree_path)?;
    Ok(())
}

/// Enable worktree-scoped config so we can set per-worktree settings
/// without affecting the main repo's .git/config.
pub fn enable_worktree_config(worktree_path: &Path) -> Result<()> {
    run_git(
        &["config", "extensions.worktreeConfig", "true"],
        worktree_path,
    )?;
    // Override any global/repo submodule.recurse=true so that fetch only
    // recurses into active submodules, not all registered ones.
    run_git(
        &[
            "config",
            "--worktree",
            "fetch.recurseSubmodules",
            "on-demand",
        ],
        worktree_path,
    )?;
    run_git(
        &["config", "--worktree", "submodule.recurse", "false"],
        worktree_path,
    )
}

/// Parse .gitmodules and return (name, path) pairs for all submodules.
pub(crate) fn parse_submodule_entries(worktree_path: &Path) -> Result<Vec<(String, String)>> {
    if !worktree_path.join(".gitmodules").exists() {
        return Ok(vec![]);
    }

    let output = run_git_output(
        &[
            "config",
            "--file",
            ".gitmodules",
            "--get-regexp",
            r"submodule\..*\.path",
        ],
        worktree_path,
    )?;

    Ok(output
        .lines()
        .filter_map(|line| {
            // Format: "submodule.<name>.path <path>"
            let (key, path) = line.split_once(' ')?;
            let name = key.strip_prefix("submodule.")?.strip_suffix(".path")?;
            Some((name.to_string(), path.to_string()))
        })
        .collect())
}

/// The content of `path` at `rev`, read from the object store (fetching the
/// blob from a promisor remote if needed), or `None` if the commit's tree has
/// no such file.
///
/// Absent and unreadable are told apart by `ls-tree`, which only needs tree
/// objects — present even in a blobless clone with no remote. A listed path
/// whose blob cannot be read is `FetchFailed`, never "absent".
pub fn read_blob_at(cwd: &Path, rev: &str, path: &str) -> Result<Option<String>> {
    let spec = format!("{}:{}", rev, path);
    let commit = format!("{}^{{commit}}", rev);
    if run_git_output(&["rev-parse", "--verify", "--quiet", &commit], cwd).is_err() {
        return Err(Kind::ConfigMissing {
            source: spec,
            reason: format!("'{}' is not a commit in this repository", rev),
        }
        .into());
    }
    let listed = run_git_output(&["ls-tree", "--name-only", &commit, "--", path], cwd)?;
    if listed.is_empty() {
        return Ok(None);
    }
    let output = Command::new("git")
        .args(["cat-file", "blob", &spec])
        .current_dir(cwd)
        .output()
        .context("Failed to run git cat-file")?;
    if !output.status.success() {
        return Err(Kind::FetchFailed {
            source: spec,
            git_stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        }
        .into());
    }
    Ok(Some(
        String::from_utf8(output.stdout).with_context(|| format!("Invalid UTF-8 in {}", spec))?,
    ))
}

/// (name, path) pairs from `.gitmodules` at `rev`, read from the object store
/// so it works before the first checkout.
pub fn parse_submodule_entries_at(cwd: &Path, rev: &str) -> Result<Vec<(String, String)>> {
    if read_blob_at(cwd, rev, ".gitmodules")?.is_none() {
        return Ok(vec![]);
    }
    // The blob is local now, so this cannot fetch.
    let blob = format!("{}:.gitmodules", rev);
    let output = run_git_output(
        &[
            "config",
            "--blob",
            &blob,
            "--get-regexp",
            r"submodule\..*\.path",
        ],
        cwd,
    )?;
    Ok(output
        .lines()
        .filter_map(|line| {
            let (key, path) = line.split_once(' ')?;
            let name = key.strip_prefix("submodule.")?.strip_suffix(".path")?;
            Some((name.to_string(), path.to_string()))
        })
        .collect())
}

/// Oldest git with `git sparse-checkout check-rules`.
const MIN_CHECK_RULES_VERSION: (u32, u32) = (2, 42);

/// Which of `paths` fall inside the sparse patterns: `Some(true/false)`, or
/// `None` when it cannot be decided exactly. Uses git's own rules
/// (`git sparse-checkout check-rules`, git 2.42+). On older git, cone mode is
/// decided here; no-cone patterns are too rich to re-implement, so their
/// answer is `None` rather than a guess.
pub fn paths_in_sparse(
    cwd: &Path,
    sparse: Option<&(bool, Vec<String>)>,
    paths: &[String],
) -> Result<Vec<Option<bool>>> {
    if paths.is_empty() {
        return Ok(vec![]);
    }
    if let Some(answer) = sparse_without_check_rules(git_version()?, sparse, paths) {
        return Ok(answer);
    }
    let (cone, patterns) = sparse.expect("handled above when not sparse");
    Ok(check_rules(cwd, *cone, patterns, paths)?
        .into_iter()
        .map(Some)
        .collect())
}

/// The answer when `check-rules` is not needed or not available.
fn sparse_without_check_rules(
    version: (u32, u32),
    sparse: Option<&(bool, Vec<String>)>,
    paths: &[String],
) -> Option<Vec<Option<bool>>> {
    let Some((cone, patterns)) = sparse else {
        return Some(vec![Some(true); paths.len()]);
    };
    if version >= MIN_CHECK_RULES_VERSION {
        return None;
    }
    Some(
        paths
            .iter()
            .map(|p| cone.then(|| in_cone_fallback(p, patterns)))
            .collect(),
    )
}

fn check_rules(cwd: &Path, cone: bool, patterns: &[String], paths: &[String]) -> Result<Vec<bool>> {
    use std::io::Write;

    let rules = tempfile_in_git_dir(cwd, "workset-rules", &patterns.join("\n"))?;
    let mode = if cone { "--cone" } else { "--no-cone" };
    let mut child = Command::new("git")
        .args(["sparse-checkout", "check-rules", mode, "--rules-file"])
        .arg(&rules)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to run git sparse-checkout check-rules")?;
    child
        .stdin
        .take()
        .context("no stdin")?
        .write_all(paths.join("\n").as_bytes())?;
    let output = child.wait_with_output()?;
    let _ = std::fs::remove_file(&rules);
    if !output.status.success() {
        bail!(
            "git sparse-checkout check-rules failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let matched: Vec<&str> = std::str::from_utf8(&output.stdout)?.lines().collect();
    Ok(paths
        .iter()
        .map(|p| matched.contains(&p.as_str()))
        .collect())
}

/// Cone semantics: a path is in the cone if it is under an included
/// directory, or is a direct child of the root or of an ancestor of one.
fn in_cone_fallback(path: &str, dirs: &[String]) -> bool {
    let path = path.trim_matches('/');
    let parent = path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
    dirs.iter().any(|d| {
        let d = d.trim_matches('/');
        path == d
            || path.starts_with(&format!("{}/", d))
            || parent.is_empty()
            || d == parent
            || d.starts_with(&format!("{}/", parent))
    })
}

/// Write a scratch file inside this worktree's git dir.
fn tempfile_in_git_dir(cwd: &Path, name: &str, content: &str) -> Result<PathBuf> {
    let path = worktree_git_dir(cwd)?.join(format!("{}.{}", name, std::process::id()));
    std::fs::write(&path, content)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(path)
}

/// The installed git version as (major, minor).
pub fn git_version() -> Result<(u32, u32)> {
    let out = run_git_output(&["--version"], &std::env::current_dir()?)?;
    // "git version 2.43.0" / "git version 2.39.3 (Apple Git-145)"
    let nums = out
        .split_whitespace()
        .find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .with_context(|| format!("Could not parse git version from '{}'", out))?;
    let mut parts = nums.split('.');
    let major: u32 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .with_context(|| format!("Could not parse git version from '{}'", out))?;
    let minor: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    Ok((major, minor))
}

/// Absolute path of the main clone's `.git` directory.
pub(crate) fn main_git_dir(main_repo: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(run_git_output(
        &["rev-parse", "--absolute-git-dir"],
        main_repo,
    )?))
}

/// Absolute gitdir backing a submodule checkout in the main worktree.
pub fn submodule_gitdir(main_repo: &Path, sub_path: &str) -> Result<PathBuf> {
    let checkout = main_repo.join(sub_path);
    if !checkout.join(".git").exists() {
        bail!(
            "submodule '{}' is not checked out in the main worktree",
            sub_path
        );
    }
    Ok(PathBuf::from(run_git_output(
        &["rev-parse", "--absolute-git-dir"],
        &checkout,
    )?))
}

/// Locate the shared gitdir for a submodule, initializing it in the main
/// worktree if it does not exist yet.
pub fn ensure_submodule_gitdir(
    main_repo: &Path,
    name: &str,
    sub_path: &str,
    shallow: bool,
) -> Result<PathBuf> {
    if let Ok(dir) = submodule_gitdir(main_repo, sub_path) {
        if dir.join("HEAD").exists() {
            return Ok(dir);
        }
    }

    // The checkout may be deinit'd while the object store is still there.
    let guess = main_git_dir(main_repo)?.join("modules").join(name);
    if guess.join("HEAD").exists() {
        return Ok(guess);
    }

    eprintln!("  initializing shared submodule store for {}", sub_path);
    let mut args = vec!["submodule", "update", "--init"];
    if shallow {
        args.push("--depth");
        args.push("1");
    }
    args.push("--");
    args.push(sub_path);
    try_git(&args, main_repo)?;

    submodule_gitdir(main_repo, sub_path)
}

/// An absolute path safe to hand to git as a config value.
///
/// `fs::canonicalize` returns verbatim (`\\?\C:\...`) paths on Windows, which
/// git does not understand. Strip that prefix for plain drive paths.
pub(crate) fn abs_path(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim(resolved)
}

#[cfg(windows)]
fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy().to_string();
    match text.strip_prefix(r"\\?\") {
        // \\?\UNC\server\share has no plain equivalent — leave it alone.
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => path,
    }
}

#[cfg(not(windows))]
fn strip_verbatim(path: PathBuf) -> PathBuf {
    path
}

/// A working directory outside any repository.
///
/// `git config -f <file>` still performs repository discovery from the cwd,
/// and setup dies with `Invalid path` if the discovered repo has a broken
/// `core.worktree` — which is exactly the state we are trying to repair. Run
/// these commands from somewhere git will find nothing.
fn neutral_cwd() -> PathBuf {
    let tmp = std::env::temp_dir();
    if tmp.is_dir() {
        tmp
    } else {
        PathBuf::from("/")
    }
}

fn config_file_command(file: &str) -> Command {
    let cwd = neutral_cwd();
    let mut cmd = Command::new("git");
    cmd.env("GIT_CEILING_DIRECTORIES", &cwd)
        .current_dir(cwd)
        .args(["config", "-f", file]);
    cmd
}

pub(crate) fn config_file_get(file: &Path, key: &str) -> Option<String> {
    if !file.exists() {
        return None;
    }
    let output = config_file_command(file.to_str()?)
        .args(["--get", key])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

pub(crate) fn config_file_set(file: &Path, key: &str, value: &str) -> Result<()> {
    let file_str = file.to_str().context("Invalid config path")?;
    eprintln!("  git config -f {} {} {}", file_str, key, value);
    let status = config_file_command(file_str)
        .args([key, value])
        .stdout(stdout_to_stderr())
        .status()
        .with_context(|| format!("Failed to set {} in {}", key, file_str))?;
    if !status.success() {
        bail!("git config -f {} {} failed", file_str, key);
    }
    Ok(())
}

pub(crate) fn config_file_unset(file: &Path, key: &str) -> Result<()> {
    let file_str = file.to_str().context("Invalid config path")?;
    eprintln!("  git config -f {} --unset {}", file_str, key);
    let status = config_file_command(file_str)
        .args(["--unset", key])
        .stdout(stdout_to_stderr())
        .status()
        .with_context(|| format!("Failed to unset {} in {}", key, file_str))?;
    if !status.success() {
        bail!("git config -f {} --unset {} failed", file_str, key);
    }
    Ok(())
}

/// Move `core.worktree` out of a submodule's shared `config` and into
/// per-worktree config, so that a plain `git submodule update` run inside any
/// one checkout can no longer redirect the others.
///
/// Idempotent: safe to call on an already-hardened gitdir. When
/// `main_worktree` is given and no `core.worktree` is recorded anywhere, the
/// main checkout's value is (re)written so the main clone keeps resolving.
pub fn harden_submodule_config(subgit: &Path, main_worktree: Option<&Path>) -> Result<()> {
    let shared = subgit.join("config");
    let per_worktree = subgit.join("config.worktree");

    if !shared.exists() {
        bail!("not a git directory: {}", subgit.display());
    }

    config_file_set(&shared, "extensions.worktreeConfig", "true")?;

    match config_file_get(&shared, "core.worktree") {
        Some(value) => {
            if config_file_get(&per_worktree, "core.worktree").is_none() {
                config_file_set(&per_worktree, "core.worktree", &value)?;
            }
            config_file_unset(&shared, "core.worktree")?;
        }
        None => {
            if config_file_get(&per_worktree, "core.worktree").is_none() {
                if let Some(main_wt) = main_worktree {
                    if main_wt.exists() {
                        let abs = abs_path(main_wt);
                        config_file_set(
                            &per_worktree,
                            "core.worktree",
                            abs.to_str().context("Invalid worktree path")?,
                        )?;
                    }
                }
            }
        }
    }

    Ok(())
}

fn object_present(subgit: &str, pin: &str) -> bool {
    Command::new("git")
        .args(gitdir_args(
            subgit,
            &["cat-file", "-e", &format!("{}^{{commit}}", pin)],
        ))
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Make sure the pinned commit exists in the shared store, fetching it if not.
pub fn ensure_pin_present(subgit: &Path, pin: &str, shallow: bool) -> Result<()> {
    let subgit_str = subgit.to_str().context("Invalid gitdir path")?;
    if object_present(subgit_str, pin) {
        return Ok(());
    }

    eprintln!(
        "  fetching missing submodule commit {}",
        &pin[..8.min(pin.len())]
    );
    let mut fetch: Vec<&str> = vec!["fetch"];
    if shallow {
        fetch.push("--depth");
        fetch.push("1");
    }
    fetch.push("origin");
    fetch.push(pin);
    let cwd = subgit.to_path_buf();
    let _ = try_git(&gitdir_args(subgit_str, &fetch), &cwd);

    if !object_present(subgit_str, pin) {
        // Some servers refuse to serve an arbitrary SHA; fall back to all refs.
        let _ = try_git(&gitdir_args(subgit_str, &["fetch", "origin"]), &cwd);
    }

    if !object_present(subgit_str, pin) {
        bail!("commit {} is not available in the submodule remote", pin);
    }
    Ok(())
}

/// Attach a workset's submodule checkout as a worktree of the shared gitdir.
pub fn attach_submodule_worktree(
    main_repo: &Path,
    name: &str,
    sub_path: &str,
    workset_path: &Path,
    pin: &str,
    shallow: bool,
) -> Result<()> {
    let subgit = ensure_submodule_gitdir(main_repo, name, sub_path, shallow)?;
    harden_submodule_config(&subgit, Some(&main_repo.join(sub_path)))?;
    ensure_pin_present(&subgit, pin, shallow)?;

    let subgit_str = subgit.to_str().context("Invalid gitdir path")?;
    let target = workset_path.join(sub_path);
    let target_str = target.to_str().context("Invalid submodule path")?;

    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // Clear stale registrations so re-carving at a path that was rm -rf'd works.
    let _ = try_git(&gitdir_args(subgit_str, &["worktree", "prune"]), main_repo);

    if let Err(e) = try_git(
        &gitdir_args(
            subgit_str,
            &["worktree", "add", "--detach", target_str, pin],
        ),
        main_repo,
    ) {
        // Leave nothing half-attached behind for the isolated fallback.
        let _ = try_git(
            &gitdir_args(subgit_str, &["worktree", "remove", "--force", target_str]),
            main_repo,
        );
        let _ = try_git(&gitdir_args(subgit_str, &["worktree", "prune"]), main_repo);
        return Err(e);
    }

    pin_worktree_core_worktree(&target)?;
    Ok(())
}

/// Record an absolute `core.worktree` in a linked worktree's own config, so a
/// clobbered value in the shared config cannot break this checkout.
fn pin_worktree_core_worktree(checkout: &Path) -> Result<()> {
    let wt_gitdir = PathBuf::from(run_git_output(
        &["rev-parse", "--absolute-git-dir"],
        checkout,
    )?);
    let abs = abs_path(checkout);
    config_file_set(
        &wt_gitdir.join("config.worktree"),
        "core.worktree",
        abs.to_str().context("Invalid worktree path")?,
    )
}

/// Detach a workset's submodule checkout from the shared gitdir.
pub fn detach_submodule_worktree(
    main_repo: &Path,
    sub_path: &str,
    workset_sub_path: &Path,
) -> Result<()> {
    let subgit = submodule_gitdir(main_repo, sub_path)?;
    let subgit_str = subgit.to_str().context("Invalid gitdir path")?;
    let target = workset_sub_path
        .to_str()
        .context("Invalid submodule path")?;
    try_git(
        &gitdir_args(subgit_str, &["worktree", "remove", "--force", target]),
        main_repo,
    )
}

/// Is this checkout a worktree of the shared submodule gitdir already?
fn is_shared_checkout(subgit: &Path, checkout: &Path) -> bool {
    if !checkout.join(".git").exists() {
        return false;
    }
    match run_git_output(&["rev-parse", "--absolute-git-dir"], checkout) {
        Ok(dir) => PathBuf::from(dir).starts_with(subgit.join("worktrees")),
        Err(_) => false,
    }
}

fn is_dirty(checkout: &Path) -> bool {
    match run_git_output(&["status", "--porcelain"], checkout) {
        Ok(out) => !out.trim().is_empty(),
        Err(_) => false,
    }
}

/// Counts for the per-carve summary line.
#[derive(Debug, Default)]
pub struct SubmoduleOutcome {
    pub shared: usize,
    pub cloned: usize,
    pub skipped: usize,
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Initialize submodules according to workset config and the resolved
/// object-store sharing mode.
pub fn init_submodules(
    worktree_path: &Path,
    main_repo: &Path,
    workset: &Workset,
    sharing: SubmoduleSharing,
) -> Result<SubmoduleOutcome> {
    let entries = parse_submodule_entries(worktree_path)?;
    let mut outcome = SubmoduleOutcome::default();

    let mut wanted: Vec<(String, String)> = Vec::new();
    let wt_config = worktree_git_dir(worktree_path)?.join("config.worktree");

    for (name, path) in &entries {
        let active_key = format!("submodule.{}.active", name);
        if !workset.submodules.skip.iter().any(|s| s == path)
            && config_file_get(&wt_config, &active_key).as_deref() == Some("false")
        {
            // Written by an earlier profile that skipped it; left in place it
            // would make the update below a silent no-op.
            config_file_unset(&wt_config, &active_key)?;
        }
        if workset.submodules.skip.iter().any(|s| s == path) {
            eprintln!("  skipping submodule: {}", path);
            outcome.skipped += 1;
            // Mark as inactive in worktree-scoped config so git pull/fetch
            // won't try to access it
            run_git(
                &[
                    "config",
                    "--worktree",
                    &format!("submodule.{}.active", name),
                    "false",
                ],
                worktree_path,
            )?;
        } else {
            wanted.push((name.clone(), path.clone()));
        }
    }

    if wanted.is_empty() {
        return Ok(outcome);
    }

    // The main worktree *is* the shared store — there is nothing to attach to.
    let mut mode = sharing;
    if mode == SubmoduleSharing::Shared && same_path(worktree_path, main_repo) {
        mode = SubmoduleSharing::Isolated;
    }
    if mode == SubmoduleSharing::Shared {
        match git_version() {
            Ok(v) if v < MIN_WORKTREE_CONFIG_VERSION => {
                eprintln!(
                    "  warning: git {}.{} does not support extensions.worktreeConfig \
                     (needs {}.{}); falling back to isolated submodules",
                    v.0, v.1, MIN_WORKTREE_CONFIG_VERSION.0, MIN_WORKTREE_CONFIG_VERSION.1
                );
                mode = SubmoduleSharing::Isolated;
            }
            _ => {}
        }
    }

    let mut isolated: Vec<String> = Vec::new();

    if mode == SubmoduleSharing::Shared {
        // Refuse the whole operation before deleting anything if a duplicate
        // clone we would migrate has uncommitted work in it.
        let dupes = duplicate_gitdirs(worktree_path, &wanted)?;
        for (path, _) in &dupes {
            let checkout = worktree_path.join(path);
            if is_dirty(&checkout) {
                bail!(
                    "submodule '{}' has local modifications in {} and cannot be migrated \
                     to a shared object store.\nCommit or stash them, or re-run with \
                     --isolated-submodules.",
                    path,
                    checkout.display()
                );
            }
        }

        for (name, path) in &wanted {
            match share_submodule(
                worktree_path,
                main_repo,
                name,
                path,
                workset.submodules.shallow,
            ) {
                Ok(()) => outcome.shared += 1,
                Err(e) => {
                    eprintln!(
                        "  warning: sharing submodule '{}' failed ({}); using an isolated clone",
                        path, e
                    );
                    isolated.push(path.clone());
                }
            }
        }
    } else {
        isolated = wanted.iter().map(|(_, p)| p.clone()).collect();
    }

    if !isolated.is_empty() {
        // Init and update only the wanted submodules by passing explicit paths.
        // This is necessary because worktrees share .git/config with the main
        // worktree, so submodules initialized there would otherwise all get cloned.
        let mut args = vec!["submodule", "update", "--init"];
        if workset.submodules.shallow {
            args.push("--depth");
            args.push("1");
        }
        args.push("--");
        let refs: Vec<&str> = isolated.iter().map(|s| s.as_str()).collect();
        args.extend(&refs);
        run_git(&args, worktree_path)?;
        outcome.cloned += isolated.len();

        // Hardening is beneficial in isolated mode too: it protects both this
        // clone and the main one from a stray `git submodule update`.
        for path in &isolated {
            if let Ok(dir) = submodule_gitdir(worktree_path, path) {
                let _ = harden_submodule_config(&dir, Some(&worktree_path.join(path)));
            }
            if let Ok(dir) = submodule_gitdir(main_repo, path) {
                let _ = harden_submodule_config(&dir, Some(&main_repo.join(path)));
            }
        }
    }

    Ok(outcome)
}

/// Duplicate (isolated) submodule gitdirs living under this worktree's own
/// gitdir — the v0.3.x layout, and what `sync` migrates away from.
fn duplicate_gitdirs(
    worktree_path: &Path,
    wanted: &[(String, String)],
) -> Result<Vec<(String, PathBuf)>> {
    let wt_gitdir = worktree_git_dir(worktree_path)?;
    let modules = wt_gitdir.join("modules");
    if !modules.exists() {
        return Ok(vec![]);
    }
    Ok(wanted
        .iter()
        .filter_map(|(name, path)| {
            let dir = modules.join(name);
            if dir.join("HEAD").exists() {
                Some((path.clone(), dir))
            } else {
                None
            }
        })
        .collect())
}

/// Attach one submodule to the shared object store, migrating away from an
/// isolated clone if this worktree still has one.
fn share_submodule(
    worktree_path: &Path,
    main_repo: &Path,
    name: &str,
    sub_path: &str,
    shallow: bool,
) -> Result<()> {
    let checkout = worktree_path.join(sub_path);

    // Already attached (e.g. a repeated `sync`): just make sure the checkout
    // keeps resolving, and leave whatever the user has checked out alone.
    if let Ok(subgit) = submodule_gitdir(main_repo, sub_path) {
        if is_shared_checkout(&subgit, &checkout) {
            harden_submodule_config(&subgit, Some(&main_repo.join(sub_path)))?;
            pin_worktree_core_worktree(&checkout)?;
            return Ok(());
        }
    }

    let wt_gitdir = worktree_git_dir(worktree_path)?;
    let duplicate = wt_gitdir.join("modules").join(name);
    if duplicate.join("HEAD").exists() {
        eprintln!("  migrating '{}' to the shared object store", sub_path);
        if checkout.exists() {
            std::fs::remove_dir_all(&checkout)
                .with_context(|| format!("Failed to remove {}", checkout.display()))?;
        }
        std::fs::remove_dir_all(&duplicate)
            .with_context(|| format!("Failed to remove {}", duplicate.display()))?;
        std::fs::create_dir_all(&checkout)?;
    }

    let pin = run_git_output(&["rev-parse", &format!("HEAD:{}", sub_path)], worktree_path)
        .with_context(|| format!("Could not resolve the pinned commit for '{}'", sub_path))?;

    attach_submodule_worktree(main_repo, name, sub_path, worktree_path, &pin, shallow)
}

/// Configure LFS fetch include/exclude and pull.
/// Uses --worktree scoped config so the main repo is unaffected.
pub fn configure_lfs(worktree_path: &Path, workset: &Workset) -> Result<()> {
    configure_lfs_filters(worktree_path, workset)?;

    if !workset.include_lfs.is_empty() {
        hydrate_lfs_in_worktree(worktree_path, workset)?;
    } else if !workset.exclude_lfs.is_empty() {
        // Preserve the legacy exclude-only behaviour: without an include list,
        // git-lfs decides what to fetch from the checkout.
        run_git(&["lfs", "pull"], worktree_path)?;
    }

    Ok(())
}

#[derive(Debug)]
struct LfsPointerFile {
    path: PathBuf,
    relative: String,
    oid: String,
}

/// Hydrate only matching pointer files already present in this worktree. This
/// deliberately does not ask git-lfs to enumerate the commit tree: that can
/// force blobless clones to fetch every excluded promisor blob.
fn hydrate_lfs_in_worktree(worktree_path: &Path, workset: &Workset) -> Result<()> {
    let pointers = find_lfs_pointers(worktree_path, workset)?;
    if pointers.is_empty() {
        return Ok(());
    }

    let common_dir = common_git_dir(worktree_path)?;
    let mut hydrated = Vec::new();
    let mut uncached = Vec::new();

    for pointer in &pointers {
        let object = lfs_object_path(&common_dir, &pointer.oid);
        if object.is_file() {
            replace_with_cached_object(&object, &pointer.path).with_context(|| {
                format!(
                    "Failed to hydrate {} from the shared LFS cache",
                    pointer.relative
                )
            })?;
            hydrated.push(pointer.path.clone());
        } else {
            uncached.push(pointer);
        }
    }

    for pointer in uncached {
        if smudge_lfs_pointer(worktree_path, pointer).unwrap_or(false) {
            hydrated.push(pointer.path.clone());
        }
    }

    refresh_index_paths(worktree_path, &hydrated)?;

    let mut remaining = Vec::new();
    for pointer in &pointers {
        if read_lfs_pointer_oid(&pointer.path)?.is_some() {
            remaining.push(pointer.relative.as_str());
        }
    }
    if !remaining.is_empty() {
        let shown = remaining
            .iter()
            .take(5)
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        let more = remaining.len().saturating_sub(5);
        let suffix = if more == 0 {
            String::new()
        } else {
            format!(", and {} more", more)
        };
        bail!(
            "failed to hydrate {} LFS pointer file(s); still pointers: {}{}",
            remaining.len(),
            shown,
            suffix
        );
    }

    Ok(())
}

fn common_git_dir(worktree_path: &Path) -> Result<PathBuf> {
    let dir = PathBuf::from(run_git_output(
        &["rev-parse", "--git-common-dir"],
        worktree_path,
    )?);
    let dir = if dir.is_absolute() {
        dir
    } else {
        worktree_path.join(dir)
    };
    Ok(abs_path(&dir))
}

fn lfs_object_path(common_dir: &Path, oid: &str) -> PathBuf {
    common_dir
        .join("lfs")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(oid)
}

fn find_lfs_pointers(worktree_path: &Path, workset: &Workset) -> Result<Vec<LfsPointerFile>> {
    fn walk(
        root: &Path,
        dir: &Path,
        workset: &Workset,
        found: &mut Vec<LfsPointerFile>,
    ) -> Result<()> {
        let mut entries = std::fs::read_dir(dir)
            .with_context(|| format!("Failed to read {}", dir.display()))?
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());

        for entry in entries {
            let path = entry.path();
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                // A checked-out submodule has its own .git file or directory.
                if !path.join(".git").exists() {
                    walk(root, &path, workset, found)?;
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }

            let relative_path = path
                .strip_prefix(root)
                .with_context(|| format!("{} is outside {}", path.display(), root.display()))?;
            let relative = relative_path
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            if !workset
                .include_lfs
                .iter()
                .any(|pattern| lfs_path_matches(&relative, pattern))
                || workset
                    .exclude_lfs
                    .iter()
                    .any(|pattern| lfs_path_matches(&relative, pattern))
            {
                continue;
            }
            if let Some(oid) = read_lfs_pointer_oid(&path)? {
                found.push(LfsPointerFile {
                    path,
                    relative,
                    oid,
                });
            }
        }
        Ok(())
    }

    let root = show_toplevel(worktree_path)?;
    let mut found = Vec::new();
    walk(&root, &root, workset, &mut found)?;
    Ok(found)
}

fn read_lfs_pointer_oid(path: &Path) -> Result<Option<String>> {
    let file =
        std::fs::File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(1025).read_to_end(&mut bytes)?;
    Ok(lfs_pointer_oid(&bytes))
}

fn lfs_pointer_oid(bytes: &[u8]) -> Option<String> {
    const MAX_POINTER_SIZE: usize = 1024;
    const VERSION: &str = "version https://git-lfs.github.com/spec/v1";
    if bytes.len() > MAX_POINTER_SIZE {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut lines = text.lines().map(|line| line.trim_end_matches('\r'));
    if lines.next()? != VERSION {
        return None;
    }

    let mut oid = None;
    let mut size = false;
    for line in lines {
        if let Some(value) = line.strip_prefix("oid sha256:") {
            if oid.is_some()
                || value.len() != 64
                || !value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return None;
            }
            oid = Some(value.to_string());
        } else if let Some(value) = line.strip_prefix("size ") {
            if size || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            size = true;
        } else if !line.is_empty() && !line.starts_with("ext-") {
            return None;
        }
    }
    if !size {
        return None;
    }
    oid
}

fn normalise_lfs_pattern(pattern: &str) -> String {
    let trimmed = pattern.trim();
    let directory_only = trimmed.ends_with('/') || trimmed.ends_with('\\');
    let mut normalised = trimmed
        .trim()
        .replace('\\', "/")
        .trim_matches('/')
        .trim_start_matches("./")
        .to_string();
    if directory_only && !normalised.is_empty() && !normalised.ends_with("/**") {
        normalised.push_str("/**");
    }
    normalised
}

fn lfs_path_matches(path: &str, pattern: &str) -> bool {
    let pattern = normalise_lfs_pattern(pattern);
    if pattern.is_empty() {
        return false;
    }
    if pattern.contains('/') {
        glob_matches(&pattern, path)
    } else {
        path.split('/').any(|part| glob_matches(&pattern, part))
    }
}

fn glob_matches(pattern: &str, path: &str) -> bool {
    fn matches(
        p: &[char],
        s: &[char],
        pi: usize,
        si: usize,
        memo: &mut [Vec<Option<bool>>],
    ) -> bool {
        if let Some(result) = memo[pi][si] {
            return result;
        }
        let result = if pi == p.len() {
            si == s.len()
        } else if p[pi] == '*' {
            let double = p.get(pi + 1) == Some(&'*');
            let after = if double {
                let mut next = pi + 2;
                while p.get(next) == Some(&'*') {
                    next += 1;
                }
                next
            } else {
                pi + 1
            };
            if double && p.get(after) == Some(&'/') {
                matches(p, s, after + 1, si, memo)
                    || (si..s.len()).any(|i| s[i] == '/' && matches(p, s, after + 1, i + 1, memo))
            } else {
                (si..=s.len())
                    .any(|i| (double || !s[si..i].contains(&'/')) && matches(p, s, after, i, memo))
            }
        } else if p[pi] == '?' {
            si < s.len() && s[si] != '/' && matches(p, s, pi + 1, si + 1, memo)
        } else if p[pi] == '[' {
            match_char_class(p, pi, s.get(si).copied()).is_some_and(|(matched, next)| {
                matched && s[si] != '/' && matches(p, s, next, si + 1, memo)
            })
        } else {
            si < s.len() && p[pi] == s[si] && matches(p, s, pi + 1, si + 1, memo)
        };
        memo[pi][si] = Some(result);
        result
    }

    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = path.chars().collect();
    let mut memo = vec![vec![None; s.len() + 1]; p.len() + 1];
    matches(&p, &s, 0, 0, &mut memo)
}

fn match_char_class(pattern: &[char], start: usize, value: Option<char>) -> Option<(bool, usize)> {
    let value = value?;
    let end = pattern[start + 1..].iter().position(|c| *c == ']')? + start + 1;
    let mut i = start + 1;
    let negate = pattern.get(i).is_some_and(|c| *c == '!' || *c == '^');
    if negate {
        i += 1;
    }
    let mut found = false;
    while i < end {
        if i + 2 < end && pattern[i + 1] == '-' {
            found |= pattern[i] <= value && value <= pattern[i + 2];
            i += 3;
        } else {
            found |= pattern[i] == value;
            i += 1;
        }
    }
    Some((found != negate, end + 1))
}

static LFS_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn replace_with_cached_object(source: &Path, destination: &Path) -> Result<()> {
    let permissions = std::fs::metadata(destination)?.permissions();
    let parent = destination
        .parent()
        .context("LFS pointer has no parent directory")?;
    let temp = create_lfs_temp_path(parent)?;
    let result = (|| -> Result<()> {
        let mut input = std::fs::File::open(source)?;
        let mut output = std::fs::OpenOptions::new().write(true).open(&temp)?;
        std::io::copy(&mut input, &mut output)?;
        output.flush()?;
        output.sync_all()?;
        drop(output);
        std::fs::set_permissions(&temp, permissions)?;
        replace_file(&temp, destination)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn create_lfs_temp_path(parent: &Path) -> Result<PathBuf> {
    loop {
        let sequence = LFS_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(
            ".git-workset-lfs-{}-{}",
            std::process::id(),
            sequence
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to create {}", path.display()))
            }
        }
    }
}

fn replace_file(temp: &Path, destination: &Path) -> Result<()> {
    #[cfg(windows)]
    if destination.exists() {
        let parent = destination
            .parent()
            .context("LFS destination has no parent directory")?;
        let sequence = LFS_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let backup = parent.join(format!(
            ".git-workset-lfs-backup-{}-{}",
            std::process::id(),
            sequence
        ));
        std::fs::rename(destination, &backup)?;
        if let Err(error) = std::fs::rename(temp, destination) {
            let _ = std::fs::rename(&backup, destination);
            return Err(error)
                .with_context(|| format!("Failed to replace {}", destination.display()));
        }
        let mut permissions = std::fs::metadata(&backup)?.permissions();
        permissions.set_readonly(false);
        let _ = std::fs::set_permissions(&backup, permissions);
        let _ = std::fs::remove_file(backup);
        return Ok(());
    }
    std::fs::rename(temp, destination)
        .with_context(|| format!("Failed to replace {}", destination.display()))
}

fn smudge_lfs_pointer(worktree_path: &Path, pointer: &LfsPointerFile) -> Result<bool> {
    use std::process::Stdio;

    let pointer_content = std::fs::read(&pointer.path)?;
    let permissions = std::fs::metadata(&pointer.path)?.permissions();
    let parent = pointer
        .path
        .parent()
        .context("LFS pointer has no parent directory")?;
    let temp = create_lfs_temp_path(parent)?;
    let output_file = std::fs::OpenOptions::new().write(true).open(&temp)?;
    let mut child = match Command::new("git")
        .args(["lfs", "smudge"])
        .arg(&pointer.relative)
        .env_remove("GIT_LFS_SKIP_SMUDGE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(worktree_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(output_file))
        .stderr(stdout_to_stderr())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => {
            let _ = std::fs::remove_file(&temp);
            return Ok(false);
        }
    };
    if child
        .stdin
        .take()
        .context("git lfs smudge has no stdin")?
        .write_all(&pointer_content)
        .is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&temp);
        return Ok(false);
    }
    let status = child.wait()?;
    if !status.success() || read_lfs_pointer_oid(&temp)?.is_some() {
        let _ = std::fs::remove_file(&temp);
        return Ok(false);
    }
    let result = (|| -> Result<()> {
        std::fs::set_permissions(&temp, permissions)?;
        replace_file(&temp, &pointer.path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result?;
    Ok(true)
}

fn refresh_index_paths(worktree_path: &Path, paths: &[PathBuf]) -> Result<()> {
    let root = show_toplevel(worktree_path)?;
    let mut batch = Vec::new();
    let mut bytes = 0usize;
    for path in paths {
        let relative = path
            .strip_prefix(&root)
            .with_context(|| format!("{} is outside {}", path.display(), root.display()))?;
        let length = relative.as_os_str().len();
        if !batch.is_empty() && (batch.len() >= 64 || bytes + length > 8192) {
            refresh_index_batch(worktree_path, &batch)?;
            batch.clear();
            bytes = 0;
        }
        batch.push(relative.to_path_buf());
        bytes += length;
    }
    if !batch.is_empty() {
        refresh_index_batch(worktree_path, &batch)?;
    }
    Ok(())
}

fn refresh_index_batch(worktree_path: &Path, paths: &[PathBuf]) -> Result<()> {
    let mut command = Command::new("git");
    command
        .args(["update-index", "--refresh", "--"])
        .args(paths)
        .current_dir(worktree_path)
        .stdout(stdout_to_stderr());
    let status = command
        .status()
        .context("Failed to refresh the git index after LFS hydration")?;
    // For LFS paths the working file is expected to differ from the indexed
    // pointer. Git reports those paths as "needs update" (exit 1) here; the LFS
    // clean filter validates them when status is next requested. Other errors
    // still fail this operation.
    if status.code().is_some_and(|code| code > 1) || status.code().is_none() {
        bail!("git update-index --refresh failed after LFS hydration");
    }
    Ok(())
}

/// Write `lfs.fetchinclude`/`lfs.fetchexclude` without pulling anything.
pub fn configure_lfs_filters(worktree_path: &Path, workset: &Workset) -> Result<()> {
    if !workset.include_lfs.is_empty() {
        let include_val = workset.include_lfs.join(",");
        run_git(
            &["config", "--worktree", "lfs.fetchinclude", &include_val],
            worktree_path,
        )?;
    }

    if !workset.exclude_lfs.is_empty() {
        let exclude_val = workset.exclude_lfs.join(",");
        run_git(
            &["config", "--worktree", "lfs.fetchexclude", &exclude_val],
            worktree_path,
        )?;
    }
    Ok(())
}

/// Store which workset name is active in this worktree, and the sparse
/// patterns it applied so a later `switch` can tell them from ones added by
/// hand.
pub fn store_workset_name(worktree_path: &Path, workset_name: &str) -> Result<()> {
    let git_dir = worktree_git_dir(worktree_path)?;
    let marker = git_dir.join("workset");
    std::fs::write(&marker, workset_name)
        .with_context(|| format!("Failed to write {}", marker.display()))?;
    let applied = current_sparse_patterns(worktree_path).unwrap_or_default();
    let record = git_dir.join("workset-patterns");
    std::fs::write(&record, applied.join("\n"))
        .with_context(|| format!("Failed to write {}", record.display()))?;
    Ok(())
}

/// The sparse patterns git-workset last applied to this worktree, if recorded.
pub fn read_applied_patterns(worktree_path: &Path) -> Option<Vec<String>> {
    let record = worktree_git_dir(worktree_path)
        .ok()?
        .join("workset-patterns");
    let content = std::fs::read_to_string(record).ok()?;
    Some(content.lines().map(|l| l.to_string()).collect())
}

/// Top of the working tree containing `cwd`.
pub fn show_toplevel(cwd: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(run_git_output(
        &["rev-parse", "--show-toplevel"],
        cwd,
    )?))
}

/// Read the active workset name for a worktree.
pub fn read_workset_name(worktree_path: &Path) -> Result<Option<String>> {
    let git_dir = worktree_git_dir(worktree_path)?;
    let marker = git_dir.join("workset");
    match std::fs::read_to_string(&marker) {
        Ok(name) => Ok(Some(name.trim().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context("Failed to read workset marker"),
    }
}

/// List all worktrees with their paths and branches.
pub fn list_worktrees() -> Result<Vec<(PathBuf, String)>> {
    list_worktrees_in(&std::env::current_dir()?)
}

/// List all worktrees of the repo containing `cwd`.
pub fn list_worktrees_in(cwd: &Path) -> Result<Vec<(PathBuf, String)>> {
    let output = run_git_output(&["worktree", "list", "--porcelain"], cwd)?;
    let mut worktrees = Vec::new();
    let mut current_path: Option<PathBuf> = None;
    let mut current_branch = String::new();

    for line in output.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current_path = Some(PathBuf::from(path));
            current_branch.clear();
        } else if let Some(branch) = line.strip_prefix("branch refs/heads/") {
            current_branch = branch.to_string();
        } else if line.starts_with("HEAD ") {
            // detached HEAD — use the SHA
            if current_branch.is_empty() {
                if let Some(sha) = line.strip_prefix("HEAD ") {
                    current_branch = format!("(detached {})", &sha[..8.min(sha.len())]);
                }
            }
        } else if line.is_empty() {
            if let Some(path) = current_path.take() {
                worktrees.push((path, std::mem::take(&mut current_branch)));
            }
        }
    }
    // Handle last entry if no trailing blank line
    if let Some(path) = current_path {
        worktrees.push((path, current_branch));
    }

    Ok(worktrees)
}

/// Remove a worktree, detaching its submodule worktrees first.
///
/// `git worktree remove` refuses outright on any worktree that contains
/// submodules, so the submodule checkouts have to be unregistered before the
/// superproject worktree goes. That in turn leaves the submodule directories
/// missing, which reads as a modification — hence the forced removal in step 2.
pub fn remove_worktree(main_repo: &Path, path: &Path, force: bool) -> Result<()> {
    let path_str = path.to_str().context("Invalid path")?;

    // Read .gitmodules while the worktree still exists.
    let entries = parse_submodule_entries(path).unwrap_or_default();

    if !force {
        let dirty = run_git_output(&["status", "--porcelain", "--ignore-submodules=all"], path)
            .unwrap_or_default();
        if !dirty.trim().is_empty() {
            bail!(
                "{} contains modified or untracked files. \
                 Commit or stash them, or re-run with --force.",
                path.display()
            );
        }
    }

    // 1. detach each submodule worktree
    for (_, sub_path) in &entries {
        let sub_checkout = path.join(sub_path);
        if sub_checkout.exists() {
            if let Err(e) = detach_submodule_worktree(main_repo, sub_path, &sub_checkout) {
                eprintln!("  note: could not detach submodule '{}': {}", sub_path, e);
            }
        }
    }

    // 2. now the superproject worktree no longer "contains submodules"
    run_git(&["worktree", "remove", "--force", path_str], main_repo)?;

    // 3. belt and braces — clear both registries
    let _ = run_git(&["worktree", "prune"], main_repo);
    for (_, sub_path) in &entries {
        if let Ok(subgit) = submodule_gitdir(main_repo, sub_path) {
            if let Some(s) = subgit.to_str() {
                let _ = try_git(&gitdir_args(s, &["worktree", "prune"]), main_repo);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{in_cone_fallback, lfs_path_matches, lfs_pointer_oid, sparse_without_check_rules};

    /// On git < 2.42 a no-cone profile cannot be decided, and says so
    /// instead of guessing `in_cone`.
    #[test]
    fn old_git_no_cone_is_unknown() {
        let sparse = (false, vec!["/docs".to_string()]);
        let paths = vec!["ext/lib".to_string(), "docs/theme".to_string()];
        assert_eq!(
            sparse_without_check_rules((2, 39), Some(&sparse), &paths),
            Some(vec![None, None])
        );
        // Cone mode is still decided exactly.
        let cone = (true, vec!["docs".to_string()]);
        assert_eq!(
            sparse_without_check_rules((2, 39), Some(&cone), &paths),
            Some(vec![Some(false), Some(true)])
        );
        // New git defers to check-rules.
        assert_eq!(
            sparse_without_check_rules((2, 42), Some(&sparse), &paths),
            None
        );
    }

    /// Must agree with `git sparse-checkout check-rules --cone`.
    #[test]
    fn cone_fallback_matches_git() {
        let dirs = vec!["src/server".to_string()];
        for (path, expected) in [
            ("src/server/x/lib", true),
            ("src/lib", true),  // sibling file of an included dir's parent
            ("toplib", true),   // root files are always in the cone
            ("ext/lib", false), // under a directory that is not an ancestor
            ("assets/lib", false),
        ] {
            assert_eq!(in_cone_fallback(path, &dirs), expected, "{}", path);
        }
    }

    #[test]
    fn lfs_globs_match_git_lfs_paths() {
        for (path, pattern, expected) in [
            (
                "server/gradle/wrapper/gradle-wrapper.jar",
                "server/gradle/wrapper/gradle-wrapper.jar",
                true,
            ),
            (
                "server/libs/manually-managed/a.jar",
                "server/libs/manually-managed/*",
                true,
            ),
            (
                "server/libs/manually-managed/nested/a.jar",
                "server/libs/manually-managed/*",
                false,
            ),
            (
                "server/config/bot_configs/one/two.json",
                "server/config/bot_configs/**",
                true,
            ),
            (
                "server/config/bot_configs/one/two.json",
                "server/config/bot_configs/",
                true,
            ),
            ("bin/tool", "/bin/**/", true),
            ("server/config/bot.json", "server/config/**/bot.json", true),
            ("client/a.json", "*.json", true),
            ("client/nested/a.json", "*.json", true),
            ("client/nested/a.json", "./client/nested/*.json", true),
            ("assets/file7.png", "file[0-9].png", true),
            ("assets/filex.png", "file[!x].png", false),
            ("server/a.json", "client/*.json", false),
        ] {
            assert_eq!(
                lfs_path_matches(path, pattern),
                expected,
                "{path} vs {pattern}"
            );
        }
    }

    #[test]
    fn lfs_pointer_parser_requires_a_valid_pointer() {
        let oid = "d1c93b6617a6bea28ff8b77d025a93be24f3be3c1558d2d91be47b005ed90701";
        let pointer =
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 25\n");
        assert_eq!(lfs_pointer_oid(pointer.as_bytes()).as_deref(), Some(oid));
        let extended = format!(
            "version https://git-lfs.github.com/spec/v1\r\next-sha256 abc\r\noid sha256:{oid}\r\nsize 25\r\n"
        );
        assert_eq!(lfs_pointer_oid(extended.as_bytes()).as_deref(), Some(oid));
        assert!(lfs_pointer_oid(b"ordinary file").is_none());
        assert!(lfs_pointer_oid(
            b"version https://git-lfs.github.com/spec/v2\noid sha256:d1c93b6617a6bea28ff8b77d025a93be24f3be3c1558d2d91be47b005ed90701\nsize 25\n"
        )
        .is_none());
        assert!(lfs_pointer_oid(
            b"version https://git-lfs.github.com/spec/v1\noid sha256:abcd\nsize 2\n"
        )
        .is_none());
        assert!(lfs_pointer_oid(
            b"version https://git-lfs.github.com/spec/v1\noid sha256:D1C93B6617A6BEA28FF8B77D025A93BE24F3BE3C1558D2D91BE47B005ED90701\nsize 25\n"
        )
        .is_none());
        assert!(lfs_pointer_oid(
            b"version https://git-lfs.github.com/spec/v1\noid sha256:d1c93b6617a6bea28ff8b77d025a93be24f3be3c1558d2d91be47b005ed90701\nsize nope\n"
        )
        .is_none());
        assert!(lfs_pointer_oid(
            b"version https://git-lfs.github.com/spec/v1\noid sha256:d1c93b6617a6bea28ff8b77d025a93be24f3be3c1558d2d91be47b005ed90701\nsize 25\nsize 25\n"
        )
        .is_none());
        assert!(
            lfs_pointer_oid(b"version https://git-lfs.github.com/spec/v1\nsize 25\n").is_none()
        );
        assert!(lfs_pointer_oid(&[b'x'; 1025]).is_none());
    }
}
