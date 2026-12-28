//! `dgfd`: the command line for dogfood.
//!
//! This binary only resolves the environment (XDG paths, config, working
//! directory), parses flags and renders results; the work happens in the
//! `dogfood` library.

use std::fmt::Write as _;
use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use dogfood::journal::{StopReason, UpdateOptions};
use dogfood::{Config, Dogfood, Event, Outcome, Paths, ResumeOptions, StartRequest, Strategy};

/// Keep chained cross-repo Rust work (A <- B <- C) in step.
#[derive(Parser)]
#[command(name = "dgfd", version, about)]
struct Cli {
    /// Run as if started in this directory.
    #[arg(short = 'C', global = true, value_name = "DIR")]
    dir: Option<PathBuf>,
    /// Log more (-v debug, -vv trace).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start work here against a parent project's branch.
    Start {
        /// The parent: a path, or the name of a clone in a search root.
        #[arg(short, long)]
        parent: String,
        /// The parent's branch to build against.
        #[arg(short = 'b', long = "parent-branch")]
        parent_branch: String,
        /// The branch to create here (default: `dgfd/<parent-branch>`).
        branch: Option<String>,
        /// Leave the repinned manifests uncommitted.
        #[arg(long)]
        no_commit: bool,
        /// Skip checking the build against the parent's local clone.
        #[arg(long)]
        no_check: bool,
    },
    /// Bring the whole chain up to date with each project's main branch,
    /// parents first; then repin, commit and push.
    Update {
        /// Continue a stopped update. A rebase or merge it stopped in is
        /// carried on once its conflicts are resolved and `git add`ed.
        #[arg(long = "continue", conflicts_with_all = ["rebase", "merge", "soft", "squash", "dry_run", "pin_only"])]
        resume: bool,
        /// Stop once everything checks, before repinning, committing and
        /// pushing; `--continue` later publishes. Nothing is repinned before
        /// it's pushed, so dependents keep resolving. With `--continue`:
        /// pause before publishing again (refused once a project is pushed).
        #[arg(long)]
        no_push: bool,
        /// Always rebase.
        #[arg(long, conflicts_with_all = ["merge", "soft"])]
        rebase: bool,
        /// Always merge.
        #[arg(long, conflicts_with = "soft")]
        merge: bool,
        /// Where a branch would be rebased, merge once and then replay its
        /// commits onto main, so conflicts are resolved only once. Without
        /// this, that's what a rebase that conflicts falls back to.
        #[arg(long)]
        soft: bool,
        /// Make this project's branch a single commit on main, for commits
        /// that are only save points. Can be repeated.
        #[arg(long, value_name = "PROJECT", conflicts_with_all = ["pin_only", "dry_run"])]
        squash: Vec<String>,
        /// Leave each branch where it is, without bringing it up to date
        /// with its main branch: only check, repin, commit and push.
        #[arg(long, conflicts_with_all = ["rebase", "merge", "soft"])]
        pin_only: bool,
        /// Show what would happen; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Abort the update in progress, resetting every project.
    Abort {
        /// Discard uncommitted changes too.
        #[arg(long)]
        force: bool,
    },
    /// Show the chain and how each project stands.
    Status,
    /// Record that this project builds against a parent's local clone.
    Link {
        /// The parent: a path, or the name of a clone in a search root.
        #[arg(short, long)]
        parent: String,
    },
    /// Forget a link recorded by `start` or `link`.
    Unlink {
        /// The parent: a path, or the name of a clone in a search root.
        #[arg(short, long)]
        parent: String,
    },
    /// Print where configuration and state live.
    Paths,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let filter = match cli.verbose {
        0 => "warn",
        1 => "dogfood=debug,dgfd=debug",
        _ => "trace",
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("DGFD_LOG")
                .unwrap_or_else(|_| filter.into()),
        )
        .with_writer(std::io::stderr)
        .without_time()
        .init();
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let paths = Paths::from_env(|k| std::env::var_os(k))?;
    let mut config = Config::load(&paths.config_file())?;
    if config.search_roots.is_empty()
        && let Some(home) = std::env::var_os("HOME")
    {
        let workspace = PathBuf::from(home).join("Workspace");
        if workspace.is_dir() {
            config.search_roots.push(workspace);
        }
    }
    let cwd = match cli.dir {
        Some(d) => d,
        None => std::env::current_dir().context("reading the working directory")?,
    };
    let strategy_default = config.strategy;
    let mut dogfood = Dogfood::new(config, paths)?;

    match cli.command {
        Command::Start {
            parent,
            parent_branch,
            branch,
            no_commit,
            no_check,
        } => start(
            &mut dogfood,
            &StartRequest {
                child: cwd,
                parent,
                parent_branch,
                branch,
                commit: !no_commit,
                check: !no_check,
            },
        ),
        Command::Update {
            resume,
            no_push,
            rebase,
            merge,
            soft,
            squash,
            pin_only,
            dry_run,
        } => {
            let strategy = if rebase {
                Strategy::Rebase
            } else if merge {
                Strategy::Merge
            } else if soft {
                Strategy::Soft
            } else {
                strategy_default
            };
            let run = if dry_run {
                UpdateRun::DryRun { strategy, pin_only }
            } else if resume {
                UpdateRun::Continue(ResumeOptions { push: !no_push })
            } else {
                UpdateRun::Start(UpdateOptions {
                    strategy,
                    push: !no_push,
                    integrate: !pin_only,
                    squash,
                })
            };
            // Log lines would run into the status line.
            update(&dogfood, &cwd, run, StatusLine::new(cli.verbose == 0))
        }
        Command::Abort { force } => abort(&dogfood, &cwd, force),
        Command::Status => {
            print_status(&dogfood.status(&cwd, strategy_default)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::Link { parent } => {
            let link = dogfood.link(&cwd, &parent)?;
            println!(
                "{} now builds against {}",
                link.child.display(),
                link.parent.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Unlink { parent } => {
            if dogfood.unlink(&cwd, &parent)? {
                println!("link removed");
            } else {
                println!("there was no such link");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Paths => {
            println!("config:   {}", dogfood.paths.config_file().display());
            println!("registry: {}", dogfood.paths.registry_file().display());
            println!(
                "journals: {}",
                dogfood.paths.state_dir.join("updates").display()
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// What `dgfd update` was asked to do.
enum UpdateRun {
    /// Show what an update would do.
    DryRun { strategy: Strategy, pin_only: bool },
    /// Continue the stopped update.
    Continue(ResumeOptions),
    /// Start a new update.
    Start(UpdateOptions),
}

/// The latest line of cargo's output, kept at the bottom of the terminal
/// until something is printed over it. Shown only when stderr is a terminal.
struct StatusLine {
    enabled: bool,
    shown: bool,
}

impl StatusLine {
    fn new(wanted: bool) -> Self {
        let dumb = std::env::var_os("TERM").is_none_or(|t| t == "dumb");
        Self {
            enabled: wanted && !dumb && std::io::stderr().is_terminal(),
            shown: false,
        }
    }

    fn show(&mut self, line: &str) {
        if self.enabled && !line.trim().is_empty() {
            let line = line.replace(char::is_control, " ");
            // With wrapping off, a long line is cut at the terminal's edge.
            Self::write(&format!("\r\x1b[K\x1b[?7l{line}\x1b[?7h"));
            self.shown = true;
        }
    }

    fn clear(&mut self) {
        if std::mem::take(&mut self.shown) {
            Self::write("\r\x1b[K");
        }
    }

    fn write(text: &str) {
        // Losing progress output is no reason to fail.
        std::io::stderr().write_all(text.as_bytes()).ok();
    }
}

impl Drop for StatusLine {
    fn drop(&mut self) {
        self.clear();
    }
}

fn update(
    dogfood: &Dogfood,
    cwd: &Path,
    run: UpdateRun,
    mut status_line: StatusLine,
) -> Result<ExitCode> {
    let mut print = |e: Event| {
        if let Event::CargoOutput { line, .. } = &e {
            status_line.show(line);
        } else {
            status_line.clear();
            println!("{}", describe(&e));
        }
    };
    let outcome = match run {
        UpdateRun::DryRun { strategy, pin_only } => {
            let mut status = dogfood.status(cwd, strategy)?;
            if pin_only {
                // Nothing is integrated, so no branch would be rebased or merged.
                status.projects.iter_mut().for_each(|p| p.plan = None);
            }
            print_status(&status);
            return Ok(ExitCode::SUCCESS);
        }
        UpdateRun::Continue(options) => dogfood.resume_with(cwd, options, &mut print)?,
        UpdateRun::Start(options) => dogfood.update(cwd, options, &mut print)?,
    };
    status_line.clear();
    Ok(render_outcome(&outcome, dogfood.config.resolve_lockfiles))
}

fn start(dogfood: &mut Dogfood, request: &StartRequest) -> Result<ExitCode> {
    let report = dogfood.start(request)?;
    println!(
        "on new branch `{}`, building against {} @ {}",
        report.branch,
        report.url,
        short(&report.rev)
    );
    if report.repinned > 0 {
        println!(
            "repinned {} dependency entr{}",
            report.repinned,
            if report.repinned == 1 { "y" } else { "ies" }
        );
    }
    if !report.patched.is_empty() {
        println!(
            "patched crates.io packages to the fork: {}",
            report.patched.join(", ")
        );
    }
    if !report.parent_pushed {
        println!(
            "note: {} isn't pushed at that commit yet; the pins resolve for others once it is",
            report.parent_root.display()
        );
    }
    if let Some(sha) = &report.committed {
        println!("committed {}", short(sha));
    }
    if let Some(check) = &report.check {
        if check.success {
            println!("check passed against the local clone");
        } else {
            println!(
                "check failed against the local clone:\n{}",
                check.diagnostics()
            );
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn abort(dogfood: &Dogfood, cwd: &Path, force: bool) -> Result<ExitCode> {
    let report = dogfood.abort(cwd, force)?;
    if report.reset.is_empty() {
        println!("aborted; nothing needed resetting");
    } else {
        println!("aborted; reset {}", report.reset.join(", "));
    }
    for (project, remote, branch) in &report.already_pushed {
        println!(
            "note: {project} was already pushed to {remote}/{branch}; abort doesn't undo that"
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn short(sha: &str) -> &str {
    sha.get(..10).unwrap_or(sha)
}

fn describe(e: &Event) -> String {
    match e {
        Event::Loading { project } => format!("[{project}] loading"),
        Event::CargoOutput { line, .. } => line.clone(),
        Event::Discovered { projects } => format!("chain: {}", projects.join(" -> ")),
        Event::Fetching { project, remote } => format!("[{project}] fetching {remote}"),
        Event::UpToDate { project } => format!("[{project}] already up to date"),
        Event::Integrating {
            project,
            strategy,
            onto,
            reason,
        } => {
            let verb = match strategy {
                Strategy::Merge => "merging",
                Strategy::Soft => "merging, then replaying onto,",
                Strategy::Rebase | Strategy::Auto => "rebasing onto",
            };
            format!("[{project}] {verb} {onto} ({reason})")
        }
        Event::Checking {
            project,
            workspace,
            patched,
        } => {
            let at = at(project, workspace.as_deref());
            match patched {
                0 => format!("[{at}] checking"),
                n => format!("[{at}] checking with {n} package(s) patched to local clones"),
            }
        }
        Event::LockUpdated {
            project,
            workspace,
            packages,
            kept,
        } => format!(
            "[{}] updated {} in Cargo.lock{}: a newer requirement conflicted with the locked version",
            at(project, workspace.as_deref()),
            packages.join(", "),
            if *kept { "" } else { " for the check" }
        ),
        Event::Checked { project, workspace } => {
            format!("[{}] check passed", at(project, workspace.as_deref()))
        }
        Event::LockfileResolved { project, path } => {
            format!("[{project}] resolved the conflict in {}", path.display())
        }
        Event::FormattingResolved {
            project,
            path,
            took,
        } => {
            let took = match took {
                dogfood::fmtmerge::Side::Ours => "ours",
                dogfood::fmtmerge::Side::Theirs => "theirs",
            };
            format!(
                "[{project}] resolved {}: the other side only reformatted it, so it took {took}",
                path.display()
            )
        }
        Event::Rebuilt {
            project,
            squashed,
            result,
        } => describe_rebuilt(project, *squashed, result),
        Event::MergeKept { project, reason } => {
            format!("[{project}] kept the merge commit: {reason}")
        }
        Event::Repinned { project, parents } => {
            format!("[{project}] repinned {}", parents.join(", "))
        }
        Event::Committed {
            project,
            sha,
            message,
        } => format!("[{project}] committed {} {message}", short(sha)),
        Event::Pushed {
            project,
            remote,
            branch,
            forced,
        } => {
            format!(
                "[{project}] pushed {remote}/{branch}{}",
                if *forced { " (with lease)" } else { "" }
            )
        }
        Event::Signed { project, commits } => format!("[{project}] signed {commits} commit(s)"),
        Event::AlreadyPushed { project } => format!("[{project}] already pushed"),
    }
}

fn describe_rebuilt(
    project: &str,
    squashed: bool,
    result: &dogfood::softrebase::Rebuilt,
) -> String {
    let mut out = if squashed {
        format!(
            "[{project}] squashed into {} commit(s)",
            result.commits.len()
        )
    } else {
        format!("[{project}] replayed {} commit(s)", result.commits.len())
    };
    for c in &result.commits {
        for f in &c.interim {
            let _ = write!(
                out,
                "\n  {} \"{}\" may not build alone: {} gets its resolution in a later commit",
                short(&c.id),
                c.subject,
                f.display()
            );
        }
    }
    for subject in &result.dropped {
        let _ = write!(out, "\n  left out, as it changes nothing now: {subject}");
    }
    out
}

/// A project, or one of its other workspaces: `bunsen`, `bunsen/validation`.
fn at(project: &str, workspace: Option<&Path>) -> String {
    match workspace {
        Some(w) => format!("{project}/{}", w.display()),
        None => project.to_owned(),
    }
}

fn render_outcome(outcome: &Outcome, resolve_lockfiles: bool) -> ExitCode {
    match outcome {
        Outcome::Finished { published } => {
            println!("done:");
            for (project, sha) in published {
                println!("  {project} @ {}", short(sha));
            }
            ExitCode::SUCCESS
        }
        Outcome::Stopped { project, reason } => {
            match reason {
                StopReason::Paused => {
                    println!("everything checks; stopped before publishing (--no-push)");
                    println!(
                        "nothing is repinned, committed or pushed: each child still pins \
                         what its parents last pushed"
                    );
                    println!("run `dgfd update --continue` to repin, commit and push");
                    return ExitCode::SUCCESS;
                }
                StopReason::Conflict { files } => {
                    println!("conflicts in {project}:");
                    for f in files {
                        println!("  {}", f.display());
                    }
                    if resolve_lockfiles && files.iter().any(|f| f.ends_with("Cargo.lock")) {
                        // Left because a manifest conflicts too.
                        println!(
                            "resolve and `git add` the other files; `dgfd update --continue` \
                             then settles Cargo.lock and finishes the rebase or merge"
                        );
                    } else {
                        println!(
                            "resolve and `git add` them; `dgfd update --continue` then \
                             finishes the rebase or merge"
                        );
                    }
                }
                StopReason::CheckFailed { diagnostics } => {
                    println!("{project} doesn't build against its updated parents:\n{diagnostics}");
                }
                StopReason::SigningFailed { message } => {
                    println!("{project}: signing failed:\n{message}");
                    println!(
                        "the commits are made and only need signing: unlock your signing key, then continue"
                    );
                }
                StopReason::Failed { message } => println!("{project}: {message}"),
            }
            println!("\nstart at {project}");
            println!("then `dgfd update --continue`, or `dgfd abort` to undo the update");
            ExitCode::from(2)
        }
    }
}

fn print_status(status: &dogfood::Status) {
    for p in &status.projects {
        let parents = if p.parents.is_empty() {
            String::new()
        } else {
            format!(" <- {}", p.parents.join(", "))
        };
        println!("{}{parents}", p.name);
        println!("  {}", p.root.display());
        println!(
            "  on {} vs {}: {} ahead, {} behind{}",
            p.branch.as_deref().unwrap_or("(detached)"),
            p.main_ref.as_deref().unwrap_or("(no main branch)"),
            p.ahead,
            p.behind,
            if p.dirty { ", uncommitted changes" } else { "" }
        );
        match &p.push_remote {
            Some(r) => println!("  publishes to {r}"),
            None => println!("  publishes to: unknown (set branch.<name>.pushRemote)"),
        }
        if let Some((strategy, reason)) = &p.plan {
            let verb = match strategy {
                Strategy::Merge => "merge",
                Strategy::Soft => "merge, then replay the commits",
                Strategy::Rebase | Strategy::Auto => "rebase",
            };
            println!("  update would {verb}: {reason}");
        }
    }
    for s in &status.skipped {
        tracing::debug!(child = %s.child, url = %s.url, reason = %s.reason, "not in the chain");
    }
    if let Some(j) = &status.journal {
        match j.stopped_at() {
            Some(p) => println!("update in progress, stopped at {p}"),
            None => println!("update in progress"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continue_accepts_no_push() {
        let cli = Cli::try_parse_from(["dgfd", "update", "--continue", "--no-push"]).unwrap();
        let Command::Update {
            resume, no_push, ..
        } = cli.command
        else {
            panic!("not an update")
        };
        assert!(resume && no_push);
    }

    #[test]
    fn continue_still_rejects_what_only_starts_an_update() {
        for flag in [
            "--rebase",
            "--merge",
            "--soft",
            "--squash=a",
            "--pin-only",
            "--dry-run",
        ] {
            assert!(
                Cli::try_parse_from(["dgfd", "update", "--continue", flag]).is_err(),
                "{flag}"
            );
        }
    }
}
