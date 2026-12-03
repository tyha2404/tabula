use std::ops::Range;

use crate::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// Keyword, identifier or number.
    Word,
    /// String literal (including PostgreSQL dollar-quoted bodies).
    String,
    /// Quoted identifier: `"x"`, `` `x` ``, `[x]`.
    QuotedIdent,
    Comment,
    Whitespace,
    /// Any other single character (`;`, `(`, `,`, operators...).
    Punct,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub range: Range<usize>,
}

impl Token {
    pub fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.range.clone()]
    }

    pub fn is_trivia(&self) -> bool {
        matches!(self.kind, TokenKind::Whitespace | TokenKind::Comment)
    }

    /// Case-insensitive keyword comparison.
    pub fn is_word(&self, src: &str, word: &str) -> bool {
        self.kind == TokenKind::Word && self.text(src).eq_ignore_ascii_case(word)
    }
}

/// Tokenizer that never fails: unterminated strings and comments simply run
/// to the end of the input.
pub struct Lexer<'a> {
    src: &'a str,
    pos: usize,
    dialect: Dialect,
}

impl<'a> Lexer<'a> {
    pub fn new(src: &'a str, dialect: Dialect) -> Self {
        Self {
            src,
            pos: 0,
            dialect,
        }
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    /// Continue lexing from byte offset `pos` (must be a char boundary).
    pub fn set_position(&mut self, pos: usize) {
        self.pos = pos.min(self.src.len());
    }

    fn peek(&self, offset: usize) -> Option<u8> {
        self.src.as_bytes().get(self.pos + offset).copied()
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    /// Advance past one (possibly multi-byte) character.
    fn bump_char(&mut self) {
        if let Some(c) = self.rest().chars().next() {
            self.pos += c.len_utf8();
        }
    }

    fn token(&self, kind: TokenKind, start: usize) -> Token {
        Token {
            kind,
            range: start..self.pos,
        }
    }

    fn previous_is_word_char(&self) -> bool {
        self.src[..self.pos]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '$')
    }

    fn quoted(&mut self, quote: u8, backslash_escapes: bool) {
        self.pos += 1; // opening quote
        while let Some(b) = self.peek(0) {
            if backslash_escapes && b == b'\\' {
                self.pos += 1;
                self.bump_char();
            } else if b == quote {
                self.pos += 1;
                if self.peek(0) == Some(quote) {
                    self.pos += 1; // doubled quote = escaped
                } else {
                    return;
                }
            } else {
                self.bump_char();
            }
        }
    }

    /// PostgreSQL `$tag$ ... $tag$`. Returns false if this `$` does not open one.
    fn dollar_quoted(&mut self) -> bool {
        let rest = self.rest();
        let tag_len = rest[1..]
            .char_indices()
            .find(|&(_, c)| !(c.is_alphanumeric() || c == '_'))
            .map(|(i, _)| i)
            .unwrap_or(rest.len() - 1);
        let tag_body = &rest[1..1 + tag_len];
        let valid = rest[1 + tag_len..].starts_with('$')
            && !tag_body.starts_with(|c: char| c.is_ascii_digit())
            && !self.previous_is_word_char();
        if !valid {
            return false;
        }
        let delimiter = &rest[..tag_len + 2];
        let body_start = self.pos + delimiter.len();
        match self.src[body_start..].find(delimiter) {
            Some(i) => self.pos = body_start + i + delimiter.len(),
            None => self.pos = self.src.len(),
        }
        true
    }

    fn line_comment(&mut self) {
        match self.rest().find('\n') {
            Some(i) => self.pos += i,
            None => self.pos = self.src.len(),
        }
    }

    fn block_comment(&mut self) {
        let nested = self.dialect == Dialect::Postgres;
        self.pos += 2;
        let mut depth = 1;
        while self.pos < self.src.len() {
            if self.rest().starts_with("*/") {
                self.pos += 2;
                depth -= 1;
                if depth == 0 {
                    return;
                }
            } else if nested && self.rest().starts_with("/*") {
                self.pos += 2;
                depth += 1;
            } else {
                self.bump_char();
            }
        }
    }
}

impl Iterator for Lexer<'_> {
    type Item = Token;

    fn next(&mut self) -> Option<Token> {
        let start = self.pos;
        let c = self.rest().chars().next()?;
        let b = self.peek(0).unwrap_or(0);
        let mysql = self.dialect == Dialect::MySql;

        let kind = match c {
            c if c.is_whitespace() => {
                while self.rest().starts_with(char::is_whitespace) {
                    self.bump_char();
                }
                TokenKind::Whitespace
            }
            '-' if self.peek(1) == Some(b'-') => {
                self.line_comment();
                TokenKind::Comment
            }
            '#' if mysql => {
                self.line_comment();
                TokenKind::Comment
            }
            '/' if self.peek(1) == Some(b'*') => {
                self.block_comment();
                TokenKind::Comment
            }
            '\'' => {
                // E'..' strings in PostgreSQL and every string in MySQL accept backslash escapes.
                let e_string = self.dialect == Dialect::Postgres
                    && self.src[..start].ends_with(['e', 'E'])
                    && !self.src[..start.saturating_sub(1)]
                        .ends_with(|ch: char| ch.is_alphanumeric() || ch == '_');
                self.quoted(b, mysql || e_string);
                TokenKind::String
            }
            '"' => {
                self.quoted(b, mysql);
                if mysql {
                    TokenKind::String
                } else {
                    TokenKind::QuotedIdent
                }
            }
            '`' if self.dialect != Dialect::Postgres => {
                self.quoted(b, false);
                TokenKind::QuotedIdent
            }
            '[' if self.dialect == Dialect::Sqlite => {
                match self.rest().find(']') {
                    Some(i) => self.pos += i + 1,
                    None => self.pos = self.src.len(),
                }
                TokenKind::QuotedIdent
            }
            '$' if self.dialect == Dialect::Postgres && self.dollar_quoted() => TokenKind::String,
            c if c.is_alphanumeric() || c == '_' => {
                while self
                    .rest()
                    .starts_with(|ch: char| ch.is_alphanumeric() || ch == '_' || ch == '$')
                {
                    self.bump_char();
                }
                TokenKind::Word
            }
            _ => {
                self.bump_char();
                TokenKind::Punct
            }
        };
        Some(self.token(kind, start))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(src: &str, dialect: Dialect) -> Vec<(TokenKind, &str)> {
        Lexer::new(src, dialect)
            .filter(|t| t.kind != TokenKind::Whitespace)
            .map(|t| (t.kind, &src[t.range]))
            .collect()
    }

    #[test]
    fn basic_tokens() {
        use TokenKind::*;
        assert_eq!(
            kinds("SELECT a, 'it''s' -- c\nFROM \"T\"", Dialect::Generic),
            vec![
                (Word, "SELECT"),
                (Word, "a"),
                (Punct, ","),
                (String, "'it''s'"),
                (Comment, "-- c"),
                (Word, "FROM"),
                (QuotedIdent, "\"T\""),
            ]
        );
    }

    #[test]
    fn postgres_dollar_quotes_and_params() {
        use TokenKind::*;
        let src = "SELECT $1, $body$ a; 'b' $body$, $$x$$, a$b";
        assert_eq!(
            kinds(src, Dialect::Postgres),
            vec![
                (Word, "SELECT"),
                (Punct, "$"),
                (Word, "1"),
                (Punct, ","),
                (String, "$body$ a; 'b' $body$"),
                (Punct, ","),
                (String, "$$x$$"),
                (Punct, ","),
                (Word, "a$b"),
            ]
        );
    }

    #[test]
    fn postgres_nested_comments_and_e_strings() {
        use TokenKind::*;
        // In E'..' a backslash escapes the quote; in a plain string it does not.
        assert_eq!(
            kinds("/* a /* b */ c */ E'x\\'y' 'z\\'", Dialect::Postgres),
            vec![
                (Comment, "/* a /* b */ c */"),
                (Word, "E"),
                (String, "'x\\'y'"),
                (String, "'z\\'"),
            ]
        );
    }

    #[test]
    fn mysql_quotes_and_hash_comments() {
        use TokenKind::*;
        assert_eq!(
            kinds("SELECT \"a\\\"b\", `c``d` # x\n", Dialect::MySql),
            vec![
                (Word, "SELECT"),
                (String, "\"a\\\"b\""),
                (Punct, ","),
                (QuotedIdent, "`c``d`"),
                (Comment, "# x"),
            ]
        );
    }

    #[test]
    fn unterminated_input_never_panics() {
        for src in ["'abc", "/* x", "\"q", "$tag$ body", "`x", "[x", "é'"] {
            for d in [
                Dialect::Generic,
                Dialect::Postgres,
                Dialect::MySql,
                Dialect::Sqlite,
            ] {
                let total: usize = Lexer::new(src, d).map(|t| t.range.len()).sum();
                assert_eq!(total, src.len(), "{src:?} {d:?}");
            }
        }
    }
}
