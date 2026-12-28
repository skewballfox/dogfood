//! `git softrebase`: rebase a branch, resolving its conflicts once.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::Parser;
use softrebase::{Error, Git, Merge, Rebuilt};

/// Rebase the current branch by merging once: resolve conflicts in a single
/// merge, then replay the branch's commits so they end at exactly that
/// result.
#[derive(Parser)]
#[command(name = "git softrebase", version)]
struct Cli {
    /// What to rebase onto (`main`, `origin/main`). If HEAD is already a
    /// finished merge of it, only rebuild the commits.
    #[arg(required_unless_present = "resume")]
    onto: Option<String>,
    /// Carry on once the merge's conflicts are resolved and `git add`ed.
    /// Repeat `--squash` and `-m` if you gave them.
    #[arg(long = "continue", conflicts_with = "onto")]
    resume: bool,
    /// Make the branch a single commit, for commits that are only save
    /// points.
    #[arg(long)]
    squash: bool,
    /// The squashed commit's message (default: every commit's, in order).
    #[arg(short, long, requires = "squash")]
    message: Option<String>,
    /// The work tree (default: the current directory).
    #[arg(short = 'C', long, default_value = ".", value_name = "DIR")]
    dir: PathBuf,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    run(&cli).unwrap_or_else(|e| {
        eprintln!("git softrebase: {e:#}");
        ExitCode::FAILURE
    })
}

fn run(cli: &Cli) -> Result<ExitCode> {
    let git = Git::open(&cli.dir)?;
    let (merge, onto) = if let Some(onto) = &cli.onto {
        let target = git.resolve(onto)?;
        // Finished by hand, or kept from before: HEAD merges it already.
        let merge = match git.parents("HEAD")?.as_slice() {
            [_, merged] if *merged == target => Merge::Merged,
            _ => git.merge(onto, None)?,
        };
        (merge, target)
    } else {
        if !git.merging()? {
            bail!(
                "no merge is in progress; if you have committed it, run `git softrebase{} HEAD^2`",
                if cli.squash { " --squash" } else { "" }
            );
        }
        let onto = git.resolve("MERGE_HEAD")?;
        (git.finish_merge()?, onto)
    };
    match &merge {
        Merge::Conflicts(files) => {
            print_conflicts(files, cli.squash);
            return Ok(ExitCode::FAILURE);
        }
        Merge::FastForwarded => {
            println!("no commits of its own; fast-forwarded");
            return Ok(ExitCode::SUCCESS);
        }
        Merge::UpToDate if !cli.squash => {
            println!("already up to date");
            return Ok(ExitCode::SUCCESS);
        }
        Merge::UpToDate | Merge::Merged => {}
    }
    let rebuilt = if cli.squash {
        softrebase::squash(&git, &onto, cli.message.as_deref())
    } else {
        softrebase::replay(&git)
    };
    match rebuilt {
        Ok(rebuilt) => {
            print_rebuilt(&rebuilt);
            Ok(ExitCode::SUCCESS)
        }
        Err(Error::Unsupported(why)) if merge == Merge::Merged => {
            bail!("kept the merge commit: {why}")
        }
        Err(e) => Err(e.into()),
    }
}

fn print_conflicts(files: &[PathBuf], squash: bool) {
    println!("conflicts:");
    for f in files {
        println!("  {}", f.display());
    }
    println!(
        "resolve and `git add` them, then `git softrebase --continue{}`; \
         `git merge --abort` to give up",
        if squash { " --squash" } else { "" }
    );
}

fn short(id: &str) -> &str {
    id.get(..10).unwrap_or(id)
}

fn print_rebuilt(r: &Rebuilt) {
    println!("{} commit(s) on {}", r.commits.len(), short(&r.onto));
    for c in &r.commits {
        println!("  {} {}", short(&c.id), c.subject);
        for f in &c.interim {
            println!(
                "    may not build alone: {} gets its resolution in a later commit",
                f.display()
            );
        }
    }
    for subject in &r.dropped {
        println!("  left out, as it changes nothing now: {subject}");
    }
    if r.was != r.head {
        println!("undo with `git reset --keep {}`", short(&r.was));
    }
}
