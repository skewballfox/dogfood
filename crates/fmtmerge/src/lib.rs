//! fmtmerge: settle merge conflicts where one side only reformatted.
//!
//! When one side of a three-way merge changed a file only in its layout
//! (whitespace, line breaks, how comments are wrapped) and the other side
//! changed it for real, the real change can be taken whole: nothing the
//! reformatting side meant is lost. A formatter run on one branch, or with
//! a different formatter version, makes conflicts like this in every file
//! the other branch touched.
//!
//! Each side is compared with the base as a stream of [tokens] from a
//! [tree-sitter](https://tree-sitter.github.io) parse. Code tokens must
//! match exactly; comments match when their words do, paragraph by
//! paragraph. The comparison is of whole files, from the three sides git
//! keeps in the index, so it doesn't depend on conflict markers or
//! `merge.conflictStyle`; the result is one side's file as it stands.
//!
//! Whitespace between code tokens is ignored, so a language belongs here
//! only if its layout carries no meaning (not Python, say, unless its
//! grammar's indentation tokens are compared too). Languages are cargo
//! features; see [`Language`].
//!
//! Each grammar is a crate that ships its generated parser, so building one
//! needs a C compiler. This crate knows nothing of git.

mod error;
pub mod lang;
pub mod tokens;

use std::path::Path;

pub use error::{Error, Result};
pub use lang::Language;
pub use tokens::Token;

/// A side of a three-way merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// The checked-out side (git's stage 2). In a rebase, the branch being
    /// rebased onto.
    Ours,
    /// The side coming in (stage 3). In a rebase, the commit being
    /// replayed.
    Theirs,
}

/// The side the file at `path` can take whole, given its three versions:
/// the one that changed more than formatting, when the other changed only
/// formatting; `Ours` when neither changed more.
///
/// `None` when `path`'s language isn't one this build knows, when a
/// version doesn't parse cleanly (a parse with errors says nothing about
/// what its tokens mean), or when both sides changed it for real.
///
/// # Errors
/// The grammar can't be loaded (it was built for an incompatible
/// tree-sitter).
pub fn resolve(path: &Path, base: &str, ours: &str, theirs: &str) -> Result<Option<Side>> {
    let Some(language) = Language::for_path(path) else {
        return Ok(None);
    };
    let (Some(base), Some(ours), Some(theirs)) = (
        language.tokens(base)?,
        language.tokens(ours)?,
        language.tokens(theirs)?,
    ) else {
        return Ok(None);
    };
    Ok(if theirs == base {
        Some(Side::Ours)
    } else if ours == base {
        Some(Side::Theirs)
    } else {
        None
    })
}

#[cfg(all(test, feature = "lang-rust"))]
mod tests {
    use super::*;

    const BASE: &str = "\
/// [`forward_with_caches`](CausalDecoderBlock::forward_with_caches)'s condition):
/// Voxtral Realtime's delay conditioning. `None` scales nothing.
pub fn scale(x: f32) -> f32 { x }
";

    const REWRAPPED: &str = "\
/// [`forward_with_caches`](CausalDecoderBlock::forward_with_caches)'s
/// condition): Voxtral Realtime's delay conditioning. `None` scales
/// nothing.
pub fn scale(x: f32) -> f32 {
    x
}
";

    const CHANGED: &str = "\
/// [`forward_with_caches`](CausalDecoderBlock::forward_with_caches)'s condition):
/// Voxtral Realtime's delay conditioning. `None` scales nothing.
pub fn scale(x: f32) -> f32 { x * 2.0 }
";

    #[test]
    fn the_side_that_only_reformatted_gives_way() {
        let rs = Path::new("src/lib.rs");
        assert_eq!(
            resolve(rs, BASE, CHANGED, REWRAPPED).unwrap(),
            Some(Side::Ours)
        );
        assert_eq!(
            resolve(rs, BASE, REWRAPPED, CHANGED).unwrap(),
            Some(Side::Theirs)
        );
        assert_eq!(
            resolve(rs, BASE, REWRAPPED, REWRAPPED).unwrap(),
            Some(Side::Ours)
        );
    }

    #[test]
    fn real_changes_on_both_sides_are_left() {
        let other = CHANGED.replace("Voxtral", "Moshi");
        assert_eq!(
            resolve(Path::new("src/lib.rs"), BASE, CHANGED, &other).unwrap(),
            None
        );
    }

    #[test]
    fn unknown_languages_and_broken_parses_are_left() {
        assert_eq!(
            resolve(Path::new("notes.txt"), BASE, CHANGED, REWRAPPED).unwrap(),
            None
        );
        let broken = format!("{REWRAPPED}fn (");
        assert_eq!(
            resolve(Path::new("src/lib.rs"), BASE, CHANGED, &broken).unwrap(),
            None
        );
    }
}
