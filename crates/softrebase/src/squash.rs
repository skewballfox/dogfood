//! Making a branch one commit.

use crate::error::{Error, Result};
use crate::git::{Git, Meta, text};
use crate::{Commit, Rebuilt};

/// Replace the checked-out branch's commits with one, on the newest commit
/// of `main` the branch contains; [merge](Git::merge) `main` first to bring
/// it up to date. The tree at HEAD, the index and the work tree stay as
/// they are.
///
/// The commit is by the author of the first one, crediting any others with
/// `Co-authored-by`. Without a `message`, it has every commit's, oldest
/// first. A branch that is one commit already only changes if it is given a
/// `message`.
///
/// # Errors
/// The branch and `main` share no history, or git fails. The branch is
/// then as it was.
pub fn squash(git: &Git, main: &str, message: Option<&str>) -> Result<Rebuilt> {
    let was = git.resolve("HEAD")?;
    let main = git.resolve(main)?;
    let base = git.output(&["merge-base", &was, &main])?;
    if !base.status.success() {
        return Err(Error::Unsupported(
            "the branch and main share no history".into(),
        ));
    }
    let onto = text(&base.stdout);
    let list = git.line(&[
        "rev-list",
        "--reverse",
        "--topo-order",
        "--no-merges",
        &was,
        &format!("^{onto}"),
    ])?;
    let ids: Vec<&str> = list.lines().collect();
    let metas = ids
        .iter()
        .map(|id| git.meta(id))
        .collect::<Result<Vec<_>>>()?;
    let mut rebuilt = Rebuilt {
        was: was.clone(),
        head: was.clone(),
        onto: onto.clone(),
        commits: Vec::new(),
        dropped: Vec::new(),
    };

    let tree = git.tree_of(&was)?;
    if tree == git.tree_of(&onto)? {
        // Nothing is left to commit.
        if was != onto {
            git.move_head(&onto, &was, "softrebase: squash")?;
        }
        rebuilt.head = onto;
        rebuilt.dropped = metas.iter().map(Meta::subject).collect();
        return Ok(rebuilt);
    }

    let mut meta = match metas.first() {
        Some(first) => first.clone(),
        // Only merges, which changed something themselves.
        None => git.meta(&was)?,
    };
    if message.is_some() || ids != [was.as_str()] {
        meta.message = squashed_message(&meta, &metas, message)?.into_bytes();
        meta.encoding = None;
        rebuilt.head = git.commit(&tree, &onto, &meta)?;
        git.move_head(&rebuilt.head, &was, "softrebase: squash")?;
    }
    rebuilt.commits.push(Commit {
        id: rebuilt.head.clone(),
        subject: meta.subject(),
        interim: Vec::new(),
    });
    Ok(rebuilt)
}

/// `message`, or else every commit's, and credit for authors other than
/// `by`'s.
fn squashed_message(by: &Meta, metas: &[Meta], message: Option<&str>) -> Result<String> {
    let mut body = if let Some(message) = message {
        message.trim().to_owned()
    } else {
        let all = if metas.is_empty() {
            std::slice::from_ref(by)
        } else {
            metas
        };
        all.iter()
            .map(|m| match std::str::from_utf8(&m.message) {
                Ok(text) if m.encoding.is_none() => Ok(text.trim()),
                _ => Err(Error::Unsupported(format!(
                    "the message of \"{}\" isn't in UTF-8; give the squashed commit a message",
                    m.subject()
                ))),
            })
            .filter(|m| !matches!(m, Ok("")))
            .collect::<Result<Vec<_>>>()?
            .join("\n\n")
    };
    let mut credited = vec![by.email.to_lowercase()];
    let mut trailers = Vec::new();
    for m in metas {
        let email = m.email.to_lowercase();
        if !credited.contains(&email) {
            trailers.push(format!("Co-authored-by: {} <{}>", m.name, m.email));
            credited.push(email);
        }
    }
    if !trailers.is_empty() {
        body = format!("{body}\n\n{}", trailers.join("\n"));
    }
    body.push('\n');
    Ok(body)
}
