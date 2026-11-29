/// Why fmtmerge failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A grammar was built for a tree-sitter this crate can't load.
    #[error("the {language} grammar can't be loaded: {source}")]
    Grammar {
        /// The language.
        language: &'static str,
        /// What tree-sitter said.
        source: tree_sitter::LanguageError,
    },
}

/// A fmtmerge result.
pub type Result<T, E = Error> = std::result::Result<T, E>;
