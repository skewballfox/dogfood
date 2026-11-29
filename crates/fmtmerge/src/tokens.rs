//! A parse as a stream of tokens, its layout left out.
//!
//! The tokens are the parse's leaves, in order. A leaf's text is kept
//! exactly (so whitespace inside a string literal counts), and the
//! whitespace between leaves is dropped. A comment is kept as a whole,
//! whatever the grammar nests inside it: its marker (`//`, `///`, `/*`),
//! then its words, paragraph by paragraph. Line comments with the same
//! marker on consecutive lines are one comment, so re-wrapping one (moving
//! words between its lines) leaves its token as it was, while a blank
//! comment line, which starts a new paragraph, doesn't.

use tree_sitter::{Node, Tree};

/// A token of a parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token {
    /// A leaf that isn't a comment, as written.
    Code(String),
    /// A comment, or a run of line comments.
    Comment {
        /// What starts each of its lines: `//`, `///`, `#`; `/*` for a
        /// block comment.
        marker: String,
        /// Its paragraphs, each its words joined by single spaces.
        paragraphs: Vec<String>,
    },
}

/// The characters a line comment's marker is made of, across languages.
const MARKER_CHARS: &[char] = &['/', '!', '#', ';', '-', '%'];

/// `tree`'s tokens (it parsed `text`); `None` if the parse has errors.
#[must_use]
pub fn of(tree: &Tree, text: &str) -> Option<Vec<Token>> {
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut builder = Builder::default();
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        let leaf = if is_comment(node) {
            builder.comment(node, &text[node.byte_range()]);
            true
        } else if node.child_count() == 0 {
            builder.code(&text[node.byte_range()]);
            true
        } else {
            false
        };
        if !leaf && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Some(builder.finish());
            }
        }
    }
}

fn is_comment(node: Node) -> bool {
    node.kind().contains("comment")
}

/// A run of line comments being gathered.
struct Run {
    marker: String,
    paragraphs: Vec<String>,
    /// Whether the last line had words (so the next line's words join its
    /// paragraph).
    open: bool,
    /// The row of the last line.
    row: usize,
}

impl Run {
    fn line(&mut self, words: &str) {
        let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
        if words.is_empty() {
            self.open = false;
        } else if self.open
            && let Some(last) = self.paragraphs.last_mut()
        {
            last.push(' ');
            last.push_str(&words);
        } else {
            self.paragraphs.push(words);
            self.open = true;
        }
    }

    fn into_token(self) -> Token {
        Token::Comment {
            marker: self.marker,
            paragraphs: self.paragraphs,
        }
    }
}

#[derive(Default)]
struct Builder {
    tokens: Vec<Token>,
    run: Option<Run>,
}

impl Builder {
    fn flush(&mut self) {
        if let Some(run) = self.run.take() {
            self.tokens.push(run.into_token());
        }
    }

    fn code(&mut self, text: &str) {
        self.flush();
        if !text.is_empty() {
            self.tokens.push(Token::Code(text.to_owned()));
        }
    }

    fn comment(&mut self, node: Node, text: &str) {
        let text = text.trim_end();
        let row = node.start_position().row;
        if let Some(body) = text.strip_prefix("/*") {
            // A block comment: `/*`, `/**` or `/*!`, then lines that may
            // start with `*`.
            self.flush();
            let kind = body.chars().take_while(|c| matches!(c, '*' | '!')).count();
            let marker = format!("/*{}", &body[..kind]);
            let body = body[kind..].strip_suffix("*/").unwrap_or(&body[kind..]);
            let mut run = Run {
                marker,
                paragraphs: Vec::new(),
                open: false,
                row,
            };
            for line in body.lines() {
                run.line(line.trim_start().trim_start_matches('*'));
            }
            self.tokens.push(run.into_token());
            return;
        }
        let words = text.trim_start_matches(MARKER_CHARS);
        let marker = &text[..text.len() - words.len()];
        match &mut self.run {
            Some(run) if run.marker == marker && run.row + 1 == row => {
                run.row = row;
                run.line(words);
            }
            _ => {
                self.flush();
                let mut run = Run {
                    marker: marker.to_owned(),
                    paragraphs: Vec::new(),
                    open: false,
                    row,
                };
                run.line(words);
                self.run = Some(run);
            }
        }
    }

    fn finish(mut self) -> Vec<Token> {
        self.flush();
        self.tokens
    }
}

#[cfg(all(test, feature = "lang-rust"))]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::Language;

    fn tokens(text: &str) -> Vec<Token> {
        Language::for_path(Path::new("x.rs"))
            .unwrap()
            .tokens(text)
            .unwrap()
            .unwrap()
    }

    fn same(a: &str, b: &str) -> bool {
        tokens(a) == tokens(b)
    }

    #[test]
    fn code_layout_is_ignored() {
        assert!(same(
            "fn f() -> u32 { 1 }\n",
            "fn f()\n    -> u32\n{\n    1\n}\n"
        ));
        assert!(!same("fn f() -> u32 { 1 }\n", "fn f() -> u32 { 2 }\n"));
    }

    #[test]
    fn string_contents_are_kept_exactly() {
        assert!(!same(
            "const S: &str = \"a b\";\n",
            "const S: &str = \"a  b\";\n"
        ));
        assert!(!same(
            "const S: &str = r\"a\nb\";\n",
            "const S: &str = r\"a b\";\n"
        ));
    }

    #[test]
    fn rewrapping_a_comment_is_ignored() {
        assert!(same(
            "//! one two\n//! three\nfn f() {}\n",
            "//! one\n//! two three\nfn f() {}\n"
        ));
        assert!(same(
            "/* one two\n * three */\nfn f() {}\n",
            "/*\n * one\n * two three\n */\nfn f() {}\n"
        ));
        assert!(same(
            "fn f() {} // trailing   words\n",
            "fn f() {}\n// trailing words\n"
        ));
    }

    #[test]
    fn what_a_comment_says_counts() {
        // Another word.
        assert!(!same(
            "/// one two\nfn f() {}\n",
            "/// one too\nfn f() {}\n"
        ));
        // A paragraph break.
        assert!(!same(
            "/// one\n///\n/// two\nfn f() {}\n",
            "/// one two\nfn f() {}\n"
        ));
        // Two comments, a line apart, aren't one.
        assert!(!same(
            "// one\n\n// two\nfn f() {}\n",
            "// one two\nfn f() {}\n"
        ));
        // A doc comment isn't a plain one.
        assert!(!same("/// one\nfn f() {}\n", "// one\nfn f() {}\n"));
        assert!(!same("//! one\nfn f() {}\n", "/// one\nfn f() {}\n"));
    }

    #[test]
    fn a_parse_with_errors_has_no_tokens() {
        let rust = Language::for_path(Path::new("x.rs")).unwrap();
        assert_eq!(rust.tokens("fn f( {").unwrap(), None);
    }
}
