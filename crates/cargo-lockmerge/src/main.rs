//! `cargo lockmerge`: resolve `Cargo.lock` merge conflicts.

use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use lockmerge::resolve::How;
use lockmerge::{Cargo, Git, Outcome, Resolved, Unresolved};

/// The merge driver's name in git config and attributes.
const DRIVER: &str = "cargo-lock";

#[derive(Parser)]
#[command(name = "cargo lockmerge", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Resolve the conflicted Cargo.lock files in a work tree git stopped in.
    Fix {
        /// The work tree (default: the current directory).
        #[arg(short = 'C', long, default_value = ".")]
        dir: PathBuf,
        /// Then continue the rebase, merge or cherry-pick, resolving again
        /// each time it stops on lock files only.
        #[arg(long = "continue")]
        and_continue: bool,
    },
    /// Install the merge driver for every repository (or just this one),
    /// so git merges Cargo.lock files itself.
    Install {
        /// Only for the repository in the current directory.
        #[arg(long)]
        local: bool,
    },
    /// Run as git's merge driver: `driver %O %A %B %P` (installed by
    /// `install`). Writes the result to OURS; exits 1 to leave a conflict.
    #[command(hide = true)]
    Driver {
        base: PathBuf,
        ours: PathBuf,
        theirs: PathBuf,
        /// The path being merged, for messages.
        path: Option<String>,
    },
}

fn main() -> ExitCode {
    // As `cargo lockmerge ...`, cargo passes the subcommand name first.
    let mut args: Vec<OsString> = std::env::args_os().collect();
    if args.get(1).is_some_and(|a| a == "lockmerge") {
        args.remove(1);
    }
    let cli = Cli::parse_from(args);
    let result = match cli.command {
        Cmd::Fix { dir, and_continue } => fix(&dir, and_continue),
        Cmd::Install { local } => install(local),
        Cmd::Driver {
            base,
            ours,
            theirs,
            path,
        } => driver(&base, &ours, &theirs, path.as_deref()),
    };
    result.unwrap_or_else(|e| {
        eprintln!("cargo lockmerge: {e:#}");
        ExitCode::FAILURE
    })
}

fn cargo() -> Cargo {
    Cargo {
        // Set when cargo runs us as a subcommand: use that same cargo.
        program: std::env::var_os("CARGO").map_or_else(|| "cargo".into(), PathBuf::from),
        ..Cargo::default()
    }
}

fn fix(dir: &Path, and_continue: bool) -> Result<ExitCode> {
    let git = Git::open(dir)?;
    let cargo = cargo();
    let mut report = |r: &Resolved| println!("resolved {}{}", r.path.display(), describe(&r.how));
    if and_continue {
        return Ok(
            match lockmerge::resolve_and_continue(&git, &cargo, &mut report)? {
                Outcome::Finished => {
                    println!("done");
                    ExitCode::SUCCESS
                }
                Outcome::Resolved => ExitCode::SUCCESS,
                Outcome::Empty => {
                    println!(
                        "with its lock resolved, the commit being replayed changes nothing; \
                     `git rebase --skip` (or `git cherry-pick --skip`) drops it"
                    );
                    ExitCode::FAILURE
                }
                Outcome::Paused => {
                    println!("the operation stopped; carry on with git when you're ready");
                    ExitCode::SUCCESS
                }
                Outcome::Conflicts { files, unresolved } => {
                    print_remaining(&files, &unresolved);
                    ExitCode::FAILURE
                }
            },
        );
    }
    let resolution = lockmerge::resolve(&git, &cargo)?;
    resolution.resolved.iter().for_each(&mut report);
    if resolution.resolved.is_empty() && resolution.unresolved.is_empty() {
        println!("no conflicted Cargo.lock files");
    }
    if resolution.remaining.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        print_remaining(&resolution.remaining, &resolution.unresolved);
        Ok(ExitCode::FAILURE)
    }
}

fn describe(how: &How) -> String {
    match how {
        How::Merged => String::new(),
        How::TieBroken { conflicts } => format!(
            " (kept ours where both sides changed a package: {})",
            conflicts.join("; ")
        ),
        How::Ours { why } => format!(" (relocked ours: {why})"),
    }
}

fn print_remaining(files: &[PathBuf], unresolved: &[Unresolved]) {
    println!("still conflicted:");
    for f in files {
        match unresolved.iter().find(|u| u.path == *f) {
            Some(u) => println!("  {} ({})", f.display(), u.reason),
            None => println!("  {}", f.display()),
        }
    }
}

fn driver(base: &Path, ours: &Path, theirs: &Path, path: Option<&str>) -> Result<ExitCode> {
    let read = |p: &Path| std::fs::read_to_string(p).with_context(|| p.display().to_string());
    let name = path.unwrap_or("Cargo.lock");
    match lockmerge::driver(&read(base)?, &read(ours)?, &read(theirs)?) {
        Ok(Ok(merged)) => {
            std::fs::write(ours, merged).with_context(|| ours.display().to_string())?;
            return Ok(ExitCode::SUCCESS);
        }
        Ok(Err(conflicts)) => {
            eprintln!("cargo lockmerge: {name}: both sides changed the same packages:");
            for c in conflicts {
                eprintln!("  {c}");
            }
            eprintln!("run `cargo lockmerge fix` once the manifests are merged");
        }
        Err(e) => eprintln!("cargo lockmerge: {name}: {e}; leaving it to git"),
    }
    // Git takes whatever is in OURS as the result: leave real markers.
    let status = Command::new("git")
        .args(["merge-file", "-L", "ours", "-L", "base", "-L", "theirs"])
        .args([ours, base, theirs])
        .status()
        .context("git merge-file")?;
    if status.code().is_none_or(|c| c < 0) {
        bail!("git merge-file failed");
    }
    Ok(ExitCode::FAILURE)
}

fn git_output(args: &[&str]) -> Result<Option<String>> {
    let out = Command::new("git")
        .args(args)
        .output()
        .context("starting git")?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|s| !s.is_empty()))
}

fn git(args: &[&str]) -> Result<()> {
    let status = Command::new("git")
        .args(args)
        .status()
        .context("starting git")?;
    if !status.success() {
        bail!("`git {}` failed", args.join(" "));
    }
    Ok(())
}

fn install(local: bool) -> Result<ExitCode> {
    let exe = std::env::current_exe().context("finding this program")?;
    let exe = exe.to_str().context("this program's path isn't UTF-8")?;
    // Git runs the driver through the shell.
    let command = format!("'{}' driver %O %A %B %P", exe.replace('\'', r"'\''"));
    let scope = if local { "--local" } else { "--global" };
    git(&[
        "config",
        scope,
        &format!("merge.{DRIVER}.name"),
        "Cargo.lock merge (cargo lockmerge)",
    ])?;
    git(&["config", scope, &format!("merge.{DRIVER}.driver"), &command])?;

    let attributes = if local {
        let p = git_output(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/attributes",
        ])?
        .context("not in a git repository")?;
        PathBuf::from(p)
    } else {
        global_attributes()?
    };
    let line = format!("Cargo.lock merge={DRIVER}");
    let existing = match std::fs::read_to_string(&attributes) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| attributes.display().to_string()),
    };
    if existing.lines().any(|l| l.trim() == line) {
        println!(
            "{} already routes Cargo.lock to the driver",
            attributes.display()
        );
    } else {
        if let Some(dir) = attributes.parent() {
            std::fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&attributes)
            .with_context(|| attributes.display().to_string())?;
        let sep = if existing.is_empty() || existing.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        writeln!(file, "{sep}{line}").with_context(|| attributes.display().to_string())?;
        println!("added `{line}` to {}", attributes.display());
    }
    println!("git now runs `{command}` for Cargo.lock");

    // A repository's own .gitattributes can override this one.
    if let Some(found) = git_output(&["check-attr", "merge", "--", "Cargo.lock"])? {
        let value = found.rsplit(": ").next().unwrap_or_default();
        if value != DRIVER {
            println!(
                "note: in this repository Cargo.lock has `merge: {value}`, so the driver won't run here; \
                 `cargo lockmerge install --local` takes precedence"
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `core.attributesFile`, or git's default: `$XDG_CONFIG_HOME/git/attributes`.
fn global_attributes() -> Result<PathBuf> {
    if let Some(p) = git_output(&["config", "--global", "--type=path", "core.attributesFile"])? {
        return Ok(PathBuf::from(p));
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .context("neither XDG_CONFIG_HOME nor HOME is set")?;
    Ok(config.join("git").join("attributes"))
}
