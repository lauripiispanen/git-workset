mod config;
mod doctor;
mod error;
mod git;
mod plumbing;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};
use std::process::Command;

use config::{SubmoduleSharing, WorksetsConfig};
use plumbing::{ApplyOptions, ConfigSource, LfsMode, SubmoduleMode};

#[derive(Parser)]
#[command(
    name = "git-workset",
    version,
    about = "Named sparse-checkout profiles for git worktrees"
)]
struct Cli {
    /// Use this config file instead of the repo's .git-workset.toml.
    /// Applies to clone, carve, sync, and switch. Overrides any committed config.
    #[arg(short = 'f', long = "config", global = true, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Share one submodule object store across all worksets (default)
    #[arg(
        long,
        global = true,
        conflicts_with = "isolated_submodules",
        default_value_t = false
    )]
    shared_submodules: bool,

    /// Give each workset its own submodule clone
    #[arg(long, global = true, default_value_t = false)]
    isolated_submodules: bool,

    /// Print exactly one JSON document on stdout (apply, profiles, and errors).
    /// git's own output goes to stderr.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

impl Cli {
    /// The mode requested on the command line, if any.
    fn sharing_flag(&self) -> Option<SubmoduleSharing> {
        if self.shared_submodules {
            Some(SubmoduleSharing::Shared)
        } else if self.isolated_submodules {
            Some(SubmoduleSharing::Isolated)
        } else {
            None
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Create a .git-workset.toml template in the current repo
    Init,

    /// Clone a repo with only a workset's files (no full checkout)
    Clone {
        /// Repository URL
        url: String,
        /// Directory to clone into
        path: PathBuf,
        /// Workset profile name (use "a+b" to compose multiple)
        #[arg(short, long)]
        workset: String,
        /// Branch to clone
        #[arg(short, long)]
        branch: Option<String>,
        /// Clone with limited history depth
        #[arg(long)]
        depth: Option<u32>,
        /// Shorthand for --depth 1
        #[arg(long, conflicts_with = "depth")]
        shallow: bool,
    },

    /// Create a new worktree with a workset profile applied
    Carve {
        /// Path for the new worktree
        path: PathBuf,
        /// Branch or commit to check out (default: basename of path)
        commit_ish: Option<String>,
        /// Workset profile name (use "a+b" to compose multiple)
        #[arg(short, long)]
        workset: String,
        /// Create a new branch with the given name
        #[arg(short = 'b', conflicts_with = "force_branch")]
        new_branch: Option<String>,
        /// Create or reset a branch with the given name
        #[arg(short = 'B', conflicts_with = "new_branch")]
        force_branch: Option<String>,
    },

    /// Re-apply the active workset profile to the current worktree
    Sync,

    /// List all worktrees and their active workset profiles
    List,

    /// Switch the workset profile on the current worktree
    Switch {
        /// Workset profile name to switch to
        name: String,
    },

    /// Remove a worktree
    Remove {
        /// Path of the worktree to remove
        path: PathBuf,
        /// Remove even if the worktree has local modifications
        #[arg(long)]
        force: bool,
    },

    /// Check submodule plumbing for known damage (and optionally repair it)
    Doctor {
        /// Apply the repairs instead of only reporting them
        #[arg(long)]
        fix: bool,
    },

    /// Fetch more history for a shallow clone
    Deepen {
        /// Number of additional commits to fetch (omit for full history)
        #[arg(long)]
        by: Option<u32>,
    },

    /// Apply a profile's sparse patterns to an existing checkout, offline.
    /// Never fetches, clones or creates branches; by default it reports
    /// submodules and LFS patterns instead of acting on them.
    Apply {
        /// Workset profile name (use "a+b" to compose multiple)
        profile: String,
        /// Operate on this checkout instead of the current directory
        #[arg(short = 'C', value_name = "PATH")]
        dir: Option<PathBuf>,
        /// Read the config from this commit instead of HEAD
        #[arg(long, conflicts_with = "config")]
        rev: Option<String>,
        /// What to do about submodules
        #[arg(long, value_enum, default_value_t = SubmoduleMode::Report)]
        submodules: SubmoduleMode,
        /// What to do about LFS
        #[arg(long, value_enum, default_value_t = LfsMode::Report)]
        lfs: LfsMode,
        /// Do not record the active profile in the worktree's git dir
        #[arg(long)]
        no_marker: bool,
    },

    /// List the profiles a config defines, in file order
    Profiles {
        /// Read the config from this checkout instead of the current directory
        #[arg(short = 'C', value_name = "PATH")]
        dir: Option<PathBuf>,
        /// Read the config from this commit instead of HEAD
        #[arg(long, conflicts_with = "config")]
        rev: Option<String>,
    },
}

/// The submodule sharing mode recorded in a worktree at carve time.
pub(crate) fn persisted_sharing(worktree_path: &Path) -> Option<SubmoduleSharing> {
    let gitdir = git::worktree_git_dir(worktree_path).ok()?;
    let value = git::config_file_get(&gitdir.join("config.worktree"), "workset.submoduleSharing")?;
    SubmoduleSharing::parse(&value).ok()
}

pub(crate) fn record_sharing(worktree_path: &Path, mode: SubmoduleSharing) -> Result<()> {
    git::run_git(
        &[
            "config",
            "--worktree",
            "workset.submoduleSharing",
            mode.as_str(),
        ],
        worktree_path,
    )
}

/// Resolve the submodule sharing mode (§3.2). Highest wins:
/// CLI flag → mode already recorded in this worktree → git config →
/// `.git-workset.toml` → default (`shared`).
pub(crate) fn resolve_sharing(
    repo_root: &Path,
    config: &WorksetsConfig,
    cli: Option<SubmoduleSharing>,
    persisted: Option<SubmoduleSharing>,
) -> Result<SubmoduleSharing> {
    if let Some(mode) = cli {
        return Ok(mode);
    }
    if let Some(mode) = persisted {
        return Ok(mode);
    }
    if let Ok(value) =
        git::run_git_output(&["config", "--get", "workset.submoduleSharing"], repo_root)
    {
        if !value.is_empty() {
            return SubmoduleSharing::parse(&value)
                .context("Invalid git config value for workset.submoduleSharing");
        }
    }
    Ok(config.submodules.sharing)
}

/// Config for commands that act on an existing worktree: `-f` if given, else
/// this worktree's `.git-workset.toml` — the working-tree file so uncommitted
/// edits are picked up by `sync`, falling back to the one at its `HEAD`.
/// Never the main worktree's file.
fn load_worktree_config(cwd: &Path, config_override: Option<&Path>) -> Result<WorksetsConfig> {
    if let Some(p) = config_override {
        return WorksetsConfig::load_from_path(p);
    }
    let toplevel = git::show_toplevel(cwd)?;
    let file = toplevel.join(".git-workset.toml");
    if file.exists() {
        WorksetsConfig::load_from_path(&file)
    } else {
        WorksetsConfig::load_from_git(&toplevel, "HEAD")
    }
}

/// Warn about sparse patterns added outside git-workset (e.g. by
/// `git sparse-checkout add`) that applying `workset` is about to drop.
fn warn_dropped_patterns(cwd: &Path, workset: &config::Workset) {
    let (Some(current), Some(applied)) = (
        git::current_sparse_patterns(cwd),
        git::read_applied_patterns(cwd),
    ) else {
        return;
    };
    let next = git::build_sparse_args(workset)
        .map(|(_, p)| p)
        .unwrap_or_default();
    // Cone-mode listings drop trailing slashes the config may have.
    let norm = |p: &String| p.trim_end_matches('/').to_string();
    let known: Vec<String> = applied.iter().chain(next.iter()).map(norm).collect();
    let dropped: Vec<&String> = current
        .iter()
        .filter(|p| !known.contains(&norm(p)))
        .collect();
    if dropped.is_empty() || next.is_empty() {
        return;
    }
    eprintln!(
        "  warning: dropping sparse patterns added outside git-workset: {}",
        dropped
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    eprintln!("  (re-add them with `git sparse-checkout add`)");
}

fn print_submodule_summary(outcome: &git::SubmoduleOutcome) {
    if outcome.shared + outcome.cloned + outcome.skipped == 0 {
        return;
    }
    eprintln!(
        "  submodules: {} shared ({} cloned), {} skipped",
        outcome.shared, outcome.cloned, outcome.skipped
    );
}

fn main() {
    let cli = Cli::parse();
    let json = cli.json;
    let suggest_profiles_rev =
        cli.config.is_none() && matches!(&cli.command, Commands::Profiles { rev: None, .. });
    if let Err(err) = run(cli) {
        if json {
            println!("{}", error::to_json(&err));
        }
        eprintln!("Error: {}", error::human(&err, suggest_profiles_rev));
        std::process::exit(error::exit_code(&err));
    }
}

fn run(cli: Cli) -> Result<()> {
    let sharing_flag = cli.sharing_flag();
    let json = cli.json;

    // Resolve the explicit config path to absolute *now*, before any subcommand
    // changes the working directory.
    let config_override = match cli.config {
        Some(p) if p.is_absolute() || p.as_os_str() == "-" => Some(p),
        Some(p) => Some(std::env::current_dir()?.join(p)),
        None => None,
    };

    match cli.command {
        Commands::Apply {
            profile,
            dir,
            rev,
            submodules,
            lfs,
            no_marker,
        } => plumbing::cmd_apply(
            &profile,
            dir.as_deref(),
            &ConfigSource {
                file: config_override,
                rev,
            },
            &ApplyOptions {
                submodules,
                lfs,
                no_marker,
            },
            sharing_flag,
            json,
        ),
        Commands::Profiles { dir, rev } => plumbing::cmd_profiles(
            dir.as_deref(),
            &ConfigSource {
                file: config_override,
                rev,
            },
            json,
        ),
        Commands::Init => cmd_init(),
        Commands::Clone {
            url,
            path,
            workset,
            branch,
            depth,
            shallow,
        } => {
            let effective_depth = if shallow { Some(1) } else { depth };
            cmd_clone(
                &url,
                &path,
                &workset,
                branch.as_deref(),
                effective_depth,
                config_override.as_deref(),
                sharing_flag,
            )
        }
        Commands::Carve {
            path,
            commit_ish,
            workset,
            new_branch,
            force_branch,
        } => cmd_carve(
            &path,
            commit_ish.as_deref(),
            &workset,
            new_branch,
            force_branch,
            config_override.as_deref(),
            sharing_flag,
        ),
        Commands::Sync => cmd_sync(config_override.as_deref(), sharing_flag),
        Commands::List => cmd_list(),
        Commands::Switch { name } => cmd_switch(&name, config_override.as_deref(), sharing_flag),
        Commands::Remove { path, force } => cmd_remove(&path, force),
        Commands::Deepen { by } => cmd_deepen(by),
        Commands::Doctor { fix } => cmd_doctor(fix, config_override.as_deref(), sharing_flag),
    }
}

fn cmd_init() -> Result<()> {
    let repo_root = git::find_repo_root()?;
    let config_path = repo_root.join(".git-workset.toml");

    if config_path.exists() {
        anyhow::bail!("{} already exists", config_path.display());
    }

    let template = WorksetsConfig::template();
    let content = toml::to_string_pretty(&template).context("Failed to serialize template")?;
    std::fs::write(&config_path, &content)
        .with_context(|| format!("Failed to write {}", config_path.display()))?;

    eprintln!("Created {}", config_path.display());
    eprintln!("Edit it to define your workset profiles, then use `git workset carve` to create worktrees.");
    Ok(())
}

fn cmd_clone(
    url: &str,
    path: &PathBuf,
    workset_name: &str,
    branch: Option<&str>,
    depth: Option<u32>,
    config_override: Option<&Path>,
    sharing_flag: Option<SubmoduleSharing>,
) -> Result<()> {
    let abs_path = if path.is_absolute() {
        path.clone()
    } else {
        std::env::current_dir()?.join(path)
    };

    eprintln!("Cloning {} into {}", url, abs_path.display());

    // Resolve the config: either an explicit -f file, or a minimal probe of the
    // remote to read .git-workset.toml without a full checkout.
    let config = if let Some(cfg_path) = config_override {
        WorksetsConfig::load_from_path(cfg_path)?
    } else {
        eprintln!("Fetching workset config...");
        let tmp = abs_path.with_file_name(format!(
            ".{}-config-probe",
            abs_path.file_name().unwrap_or_default().to_string_lossy()
        ));
        // Minimal fetch: just enough to read the config file
        let mut probe_args = vec![
            "clone",
            "--depth",
            "1",
            "--no-checkout",
            "--filter=blob:none",
        ];
        if let Some(b) = branch {
            probe_args.push("--branch");
            probe_args.push(b);
        }
        probe_args.push(url);
        probe_args.push(tmp.to_str().unwrap());
        let probe_status = Command::new("git")
            .args(&probe_args)
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .stdout(git::stdout_to_stderr())
            .status()
            .context("Failed to probe remote")?;
        if !probe_status.success() {
            bail!("Failed to probe remote for config");
        }
        let rev = branch.unwrap_or("HEAD");
        let result = WorksetsConfig::load_from_git(&tmp, rev);
        let _ = std::fs::remove_dir_all(&tmp);
        result?
    };
    let workset = config.get_workset(workset_name)?;

    if let Some(desc) = &workset.description {
        eprintln!("Workset: {} ({})", workset_name, desc);
    }

    // 2. Sparse clone: init → sparse checkout → fetch → checkout
    //    Configuring sparse checkout before the first checkout avoids
    //    processing 91K+ files through smudge filters.
    git::sparse_clone(url, &abs_path, branch, depth, &workset)?;

    // 3. Enable worktree-scoped config
    git::enable_worktree_config(&abs_path)?;

    // 4. Initialize submodules. A fresh clone *is* the shared object store, so
    //    the submodules are cloned here regardless of mode — but they are
    //    hardened straight away so the first carve has nothing to repair.
    let sharing = resolve_sharing(&abs_path, &config, sharing_flag, None)?;
    eprintln!("\nInitializing submodules...");
    let outcome = git::init_submodules(&abs_path, &abs_path, &workset, sharing)?;
    print_submodule_summary(&outcome);
    record_sharing(&abs_path, sharing)?;

    // 5. Configure and pull LFS
    eprintln!("\nConfiguring LFS...");
    git::configure_lfs(&abs_path, &workset)?;

    // 6. Store workset marker
    git::store_workset_name(&abs_path, workset_name)?;

    eprintln!("\nDone! Sparse clone ready at {}", abs_path.display());
    Ok(())
}

fn cmd_carve(
    path: &PathBuf,
    commit_ish: Option<&str>,
    workset_name: &str,
    new_branch: Option<String>,
    force_branch: Option<String>,
    config_override: Option<&Path>,
    sharing_flag: Option<SubmoduleSharing>,
) -> Result<()> {
    let repo_root = git::find_repo_root()?;

    // Determine which ref to read the config from:
    // - explicit commit-ish if given
    // - the existing branch (when no -b/-B)
    // - HEAD (when -b/-B without commit-ish)
    let config_ref = commit_ish.unwrap_or("HEAD");
    let config = if let Some(cfg_path) = config_override {
        WorksetsConfig::load_from_path(cfg_path)?
    } else {
        WorksetsConfig::load_from_git(&repo_root, config_ref)?
    };
    let workset = config.get_workset(workset_name)?;

    let abs_path = if path.is_absolute() {
        path.clone()
    } else {
        std::env::current_dir()?.join(path)
    };

    // Build the branch description for the status message
    let branch_desc = if let Some(ref b) = new_branch {
        format!("new branch '{}' from {}", b, config_ref)
    } else if let Some(ref b) = force_branch {
        format!("branch '{}' (reset to {})", b, config_ref)
    } else if let Some(c) = commit_ish {
        format!("branch '{}'", c)
    } else {
        let basename = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        format!("new branch '{}' from HEAD", basename)
    };

    eprintln!(
        "Creating worktree at {} on {}",
        abs_path.display(),
        branch_desc
    );
    if let Some(desc) = &workset.description {
        eprintln!("Workset: {} ({})", workset_name, desc);
    }

    // 1. Create worktree with LFS smudge skipped
    let branch_mode = if let Some(ref b) = new_branch {
        git::WorktreeBranch::Create(b.clone())
    } else if let Some(ref b) = force_branch {
        git::WorktreeBranch::ForceCreate(b.clone())
    } else {
        match commit_ish {
            Some(c) => git::WorktreeBranch::Existing(c.to_string()),
            None => git::WorktreeBranch::Auto,
        }
    };
    git::add_worktree(&abs_path, branch_mode, commit_ish)?;

    // 2. Enable worktree-scoped config so LFS and submodule settings
    //    don't leak into the main repo's .git/config
    git::enable_worktree_config(&abs_path)?;

    // 3. Apply sparse checkout
    eprintln!("\nConfiguring sparse checkout...");
    git::apply_sparse_checkout(&abs_path, &workset)?;

    // 4. Initialize submodules
    let sharing = resolve_sharing(&repo_root, &config, sharing_flag, None)?;
    eprintln!("\nInitializing submodules...");
    let outcome = git::init_submodules(&abs_path, &repo_root, &workset, sharing)?;
    print_submodule_summary(&outcome);
    // Remember the mode so `sync`/`switch` never convert the worktree silently.
    record_sharing(&abs_path, sharing)?;

    // 5. Configure and pull LFS
    eprintln!("\nConfiguring LFS...");
    git::configure_lfs(&abs_path, &workset)?;

    // 5. Store workset marker
    git::store_workset_name(&abs_path, workset_name)?;

    eprintln!("\nDone! Worktree ready at {}", abs_path.display());
    Ok(())
}

fn cmd_sync(config_override: Option<&Path>, sharing_flag: Option<SubmoduleSharing>) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let repo_root = git::find_repo_root()?;

    let workset_name = git::read_workset_name(&cwd)?
        .context("No workset is active in this worktree. Use `worksets switch <name>` first.")?;

    let config = load_worktree_config(&cwd, config_override)?;
    let workset = config.get_workset(&workset_name)?;

    eprintln!("Syncing workset '{}' in {}", workset_name, cwd.display());

    git::enable_worktree_config(&cwd)?;
    let sharing = resolve_sharing(&repo_root, &config, sharing_flag, persisted_sharing(&cwd))?;
    warn_dropped_patterns(&cwd, &workset);
    git::apply_sparse_checkout(&cwd, &workset)?;
    let outcome = git::init_submodules(&cwd, &repo_root, &workset, sharing)?;
    print_submodule_summary(&outcome);
    record_sharing(&cwd, sharing)?;
    git::configure_lfs(&cwd, &workset)?;
    git::store_workset_name(&cwd, &workset_name)?;

    eprintln!("Done!");
    Ok(())
}

fn cmd_list() -> Result<()> {
    let worktrees = git::list_worktrees()?;

    if worktrees.is_empty() {
        eprintln!("No worktrees found.");
        return Ok(());
    }

    for (path, branch) in &worktrees {
        let workset = git::read_workset_name(path)
            .ok()
            .flatten()
            .unwrap_or_else(|| "-".to_string());

        println!("{:<50} {:<25} [{}]", path.display(), branch, workset,);
    }

    Ok(())
}

fn cmd_switch(
    name: &str,
    config_override: Option<&Path>,
    sharing_flag: Option<SubmoduleSharing>,
) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let repo_root = git::find_repo_root()?;
    let config = load_worktree_config(&cwd, config_override)?;
    let workset = config.get_workset(name)?;

    eprintln!("Switching to workset '{}' in {}", name, cwd.display());

    git::enable_worktree_config(&cwd)?;
    let sharing = resolve_sharing(&repo_root, &config, sharing_flag, persisted_sharing(&cwd))?;
    // Re-apply sparse checkout with new profile
    warn_dropped_patterns(&cwd, &workset);
    git::apply_sparse_checkout(&cwd, &workset)?;
    let outcome = git::init_submodules(&cwd, &repo_root, &workset, sharing)?;
    print_submodule_summary(&outcome);
    record_sharing(&cwd, sharing)?;
    git::configure_lfs(&cwd, &workset)?;

    git::store_workset_name(&cwd, name)?;

    eprintln!("Done! Switched to workset '{}'", name);
    Ok(())
}

fn cmd_remove(path: &PathBuf, force: bool) -> Result<()> {
    let abs_path = if path.is_absolute() {
        path.clone()
    } else {
        std::env::current_dir()?.join(path)
    };
    let repo_root = git::find_repo_root()?;

    eprintln!("Removing worktree at {}", abs_path.display());
    git::remove_worktree(&repo_root, &abs_path, force)?;
    eprintln!("Done!");
    Ok(())
}

fn cmd_doctor(
    fix: bool,
    config_override: Option<&Path>,
    sharing_flag: Option<SubmoduleSharing>,
) -> Result<()> {
    let repo_root = git::find_repo_root()?;
    let config = match config_override {
        Some(p) => WorksetsConfig::load_from_path(p)?,
        None => WorksetsConfig::load(&repo_root).unwrap_or_else(|_| WorksetsConfig::template()),
    };
    let sharing = resolve_sharing(&repo_root, &config, sharing_flag, None)?;

    let issues = doctor::run(&repo_root, sharing, fix)?;

    if issues.is_empty() {
        println!("doctor: no issues found");
        return Ok(());
    }

    for issue in &issues {
        let marker = if issue.fixed { "fixed" } else { "found" };
        println!("[{}] {}: {}", issue.code, marker, issue.message);
    }

    let unfixed = issues.iter().filter(|i| !i.fixed).count();
    if unfixed > 0 {
        if !fix {
            println!("\nRun `git workset doctor --fix` to repair.");
        }
        std::process::exit(1);
    }

    println!("\n{} issue(s) repaired.", issues.len());
    Ok(())
}

fn cmd_deepen(by: Option<u32>) -> Result<()> {
    let cwd = std::env::current_dir()?;
    match by {
        Some(n) => eprintln!("Fetching {} more commits of history...", n),
        None => eprintln!("Fetching full history (unshallowing)..."),
    }
    git::deepen(&cwd, by)?;
    eprintln!("Done!");
    Ok(())
}
