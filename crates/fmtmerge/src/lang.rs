//! The languages this build compares, each behind a cargo feature.
//!
//! Adding one: a `lang-<name>` feature on its grammar crate, and an entry
//! in [`LANGUAGES`]. Its comments must be nodes whose kind contains
//! `comment` (true of most grammars), and its layout must carry no meaning
//! (see the [crate docs](crate)).

use std::path::Path;

use crate::error::{Error, Result};
use crate::tokens::{self, Token};

/// A language fmtmerge can compare.
#[derive(Clone, Copy, Debug)]
pub struct Language {
    name: &'static str,
    extensions: &'static [&'static str],
    grammar: fn() -> tree_sitter::Language,
}

/// Every language this build knows.
const LANGUAGES: &[Language] = &[
    #[cfg(feature = "lang-rust")]
    Language {
        name: "rust",
        extensions: &["rs"],
        grammar: rust,
    },
];

#[cfg(feature = "lang-rust")]
fn rust() -> tree_sitter::Language {
    tree_sitter_rust::LANGUAGE.into()
}

impl Language {
    /// Every language this build knows.
    #[must_use]
    pub fn all() -> &'static [Language] {
        LANGUAGES
    }

    /// The language of the file at `path`, by its extension.
    #[must_use]
    pub fn for_path(path: &Path) -> Option<&'static Language> {
        let extension = path.extension()?.to_str()?;
        LANGUAGES.iter().find(|l| l.extensions.contains(&extension))
    }

    /// Its name, as its feature spells it.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// `text`'s tokens; `None` if it doesn't parse cleanly.
    ///
    /// # Errors
    /// The grammar can't be loaded.
    pub fn tokens(&self, text: &str) -> Result<Option<Vec<Token>>> {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&(self.grammar)())
            .map_err(|source| Error::Grammar {
                language: self.name,
                source,
            })?;
        Ok(parser
            .parse(text, None)
            .and_then(|tree| tokens::of(&tree, text)))
    }
}
