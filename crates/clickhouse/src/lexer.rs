//! Port of ClickHouse's SQL lexer (`src/Parsers/Lexer.cpp`, v26.8 LTS).
//!
//! The port is deliberately literal: the validator must split a query into
//! tokens exactly like the server does, otherwise a string, comment or heredoc
//! could hide part of the query from the checks (e.g. `#` comments, nested
//! `/* /* */ */` comments and `$tag$…$tag$` heredocs are all ClickHouse syntax).
//! Keep it in sync with upstream when ClickHouse changes its lexer.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenType {
    Whitespace,
    Comment,
    BareWord,
    Number,
    StringLiteral,
    QuotedIdentifier,
    OpeningRoundBracket,
    ClosingRoundBracket,
    OpeningSquareBracket,
    ClosingSquareBracket,
    OpeningCurlyBrace,
    ClosingCurlyBrace,
    Comma,
    Semicolon,
    VerticalDelimiter,
    Dot,
    Asterisk,
    HereDoc,
    DollarSign,
    Plus,
    Minus,
    Slash,
    Percent,
    Arrow,
    QuestionMark,
    Colon,
    Caret,
    DoubleColon,
    Equals,
    NotEquals,
    Less,
    Greater,
    LessOrEquals,
    GreaterOrEquals,
    Spaceship,
    PipeMark,
    PipeOperator,
    Concatenation,
    Tilde,
    TildeAsterisk,
    NotTilde,
    NotTildeAsterisk,
    At,
    DoubleAt,
    EndOfStream,
    Error,
    ErrorMultilineCommentIsNotClosed,
    ErrorSingleQuoteIsNotClosed,
    ErrorDoubleQuoteIsNotClosed,
    ErrorBackQuoteIsNotClosed,
    ErrorSingleExclamationMark,
    ErrorSinglePipeMark,
    ErrorWrongNumber,
}

impl TokenType {
    pub fn is_significant(self) -> bool {
        self != TokenType::Whitespace && self != TokenType::Comment
    }

    pub fn is_error(self) -> bool {
        matches!(
            self,
            TokenType::Error
                | TokenType::ErrorMultilineCommentIsNotClosed
                | TokenType::ErrorSingleQuoteIsNotClosed
                | TokenType::ErrorDoubleQuoteIsNotClosed
                | TokenType::ErrorBackQuoteIsNotClosed
                | TokenType::ErrorSingleExclamationMark
                | TokenType::ErrorSinglePipeMark
                | TokenType::ErrorWrongNumber
        )
    }

    /// Same texts as `getErrorTokenDescription`.
    pub fn error_description(self) -> &'static str {
        match self {
            TokenType::Error => "Unrecognized token",
            TokenType::ErrorMultilineCommentIsNotClosed => "Multiline comment is not closed",
            TokenType::ErrorSingleQuoteIsNotClosed => "Single quoted string is not closed",
            TokenType::ErrorDoubleQuoteIsNotClosed => "Double quoted string is not closed",
            TokenType::ErrorBackQuoteIsNotClosed => "Back quoted string is not closed",
            TokenType::ErrorSingleExclamationMark => "Exclamation mark can only occur in !=, !~ and !~* operators",
            TokenType::ErrorSinglePipeMark => "Pipe symbol could only occur in || operator",
            TokenType::ErrorWrongNumber => "Wrong number",
            _ => "Not an error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenType,
    pub begin: usize,
    pub end: usize,
}

pub struct Lexer<'a> {
    s: &'a [u8],
    pos: usize,
    prev_significant: TokenType,
}

fn is_numeric(c: u8) -> bool {
    c.is_ascii_digit()
}
fn is_hex_digit(c: u8) -> bool {
    c.is_ascii_hexdigit()
}
fn is_word_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}
fn is_whitespace_ascii(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0c | 0x0b)
}
fn is_continuation_octet(c: u8) -> bool {
    (c & 0b1100_0000) == 0b1000_0000
}

/// `isNumberSeparator` from `Common/StringUtils.h`.
fn is_number_separator(s: &[u8], is_start_of_block: bool, is_hex: bool, pos: usize) -> bool {
    let end = s.len();
    if s[pos] != b'_' {
        return false;
    }
    if is_start_of_block {
        return false;
    }
    if pos + 1 < end
        && !(if is_hex {
            is_hex_digit(s[pos + 1])
        } else {
            is_numeric(s[pos + 1])
        })
    {
        return false;
    }
    if pos + 1 == end {
        return false;
    }
    true
}

/// `skipWhitespacesUTF8` from `Common/StringUtils.h` (including its bounds checks).
fn skip_whitespaces_utf8(s: &[u8], mut pos: usize) -> usize {
    let end = s.len();
    while pos < end {
        if is_whitespace_ascii(s[pos]) {
            pos += 1;
        } else if pos + 1 < end && s[pos] == 0xC2 && (s[pos + 1] == 0x85 || s[pos + 1] == 0xA0) {
            pos += 2;
        } else if pos + 2 < end
            && ((s[pos] == 0xE1 && s[pos + 1] == 0xA0 && s[pos + 2] == 0x8E)
                || (s[pos] == 0xE2
                    && ((s[pos + 1] == 0x80
                        && ((0x80..=0x8A).contains(&s[pos + 2])
                            || (0xA8..=0xA9).contains(&s[pos + 2])
                            || (0x8B..=0x8D).contains(&s[pos + 2])
                            || s[pos + 2] == 0xAF))
                        || (s[pos + 1] == 0x81 && (s[pos + 2] == 0x9F || s[pos + 2] == 0xA0))))
                || (s[pos] == 0xE3 && s[pos + 1] == 0x80 && s[pos + 2] == 0x80)
                || (s[pos] == 0xEF && s[pos + 1] == 0xBB && s[pos + 2] == 0xBF))
        {
            pos += 3;
        } else {
            break;
        }
    }
    pos
}

impl<'a> Lexer<'a> {
    pub fn new(sql: &'a str) -> Self {
        Self {
            s: sql.as_bytes(),
            pos: 0,
            prev_significant: TokenType::Whitespace,
        }
    }

    pub fn next_token(&mut self) -> Token {
        let t = self.next_token_impl();
        if t.kind.is_significant() {
            self.prev_significant = t.kind;
        }
        t
    }

    fn tok(&self, kind: TokenType, begin: usize) -> Token {
        Token {
            kind,
            begin,
            end: self.pos,
        }
    }

    fn quoted_string(&mut self, quote: u8, begin: usize, ok: TokenType, err: TokenType) -> Token {
        let end = self.s.len();
        self.pos += 1;
        loop {
            while self.pos < end && self.s[self.pos] != quote && self.s[self.pos] != b'\\' {
                self.pos += 1;
            }
            if self.pos >= end {
                self.pos = end;
                return self.tok(err, begin);
            }
            if self.s[self.pos] == quote {
                self.pos += 1;
                if self.pos < end && self.s[self.pos] == quote {
                    self.pos += 1;
                    continue;
                }
                return self.tok(ok, begin);
            }
            // backslash
            self.pos += 1;
            if self.pos >= end {
                self.pos = end;
                return self.tok(err, begin);
            }
            self.pos += 1;
        }
    }

    fn quoted_string_unicode(&mut self, begin: usize, expected_end_byte: u8, ok: TokenType, err: TokenType) -> Token {
        let end = self.s.len();
        loop {
            while self.pos < end && self.s[self.pos] != 0xE2 {
                self.pos += 1;
            }
            if self.pos + 2 >= end {
                self.pos = end;
                return self.tok(err, begin);
            }
            if self.s[self.pos] == 0xE2 && self.s[self.pos + 1] == 0x80 && self.s[self.pos + 2] == expected_end_byte {
                self.pos += 3;
                return self.tok(ok, begin);
            }
            self.pos += 1;
        }
    }

    fn quoted_hex_or_bin_string(&mut self, begin: usize) -> Token {
        let end = self.s.len();
        let hex = self.s[self.pos] == b'x' || self.s[self.pos] == b'X';
        self.pos += 2;
        if hex {
            while self.pos < end && is_hex_digit(self.s[self.pos]) {
                self.pos += 1;
            }
        } else {
            while self.pos < end && (self.s[self.pos] == b'0' || self.s[self.pos] == b'1') {
                self.pos += 1;
            }
        }
        if self.pos >= end || self.s[self.pos] != b'\'' {
            self.pos = end;
            return self.tok(TokenType::ErrorSingleQuoteIsNotClosed, begin);
        }
        self.pos += 1;
        self.tok(TokenType::StringLiteral, begin)
    }

    fn comment_until_end_of_line(&mut self, begin: usize) -> Token {
        let end = self.s.len();
        while self.pos < end && self.s[self.pos] != b'\n' {
            self.pos += 1;
        }
        self.tok(TokenType::Comment, begin)
    }

    fn next_token_impl(&mut self) -> Token {
        let s = self.s;
        let end = s.len();
        if self.pos >= end {
            return Token {
                kind: TokenType::EndOfStream,
                begin: end,
                end,
            };
        }
        let begin = self.pos;
        let c = s[self.pos];
        match c {
            b' ' | b'\t' | b'\n' | b'\r' | 0x0c | 0x0b => {
                self.pos += 1;
                while self.pos < end && is_whitespace_ascii(s[self.pos]) {
                    self.pos += 1;
                }
                self.tok(TokenType::Whitespace, begin)
            }
            b'0'..=b'9' => {
                if self.prev_significant == TokenType::Dot {
                    self.pos += 1;
                    while self.pos < end && (is_numeric(s[self.pos]) || is_number_separator(s, false, false, self.pos))
                    {
                        self.pos += 1;
                    }
                } else {
                    let mut start_of_block = false;
                    let mut hex = false;
                    if self.pos + 2 < end && s[self.pos] == b'0' && matches!(s[self.pos + 1], b'x' | b'b' | b'X' | b'B')
                    {
                        let mut is_valid = false;
                        if s[self.pos + 1] == b'x' || s[self.pos + 1] == b'X' {
                            if is_hex_digit(s[self.pos + 2]) {
                                hex = true;
                                is_valid = true;
                            }
                        } else if s[self.pos + 2] == b'0' || s[self.pos + 2] == b'1' {
                            is_valid = true;
                        }
                        if is_valid {
                            self.pos += 2;
                            start_of_block = true;
                        } else {
                            self.pos += 1;
                        }
                    } else {
                        self.pos += 1;
                    }

                    let digit = |c: u8| if hex { is_hex_digit(c) } else { is_numeric(c) };
                    while self.pos < end
                        && (digit(s[self.pos]) || is_number_separator(s, start_of_block, hex, self.pos))
                    {
                        self.pos += 1;
                        start_of_block = false;
                    }

                    if self.pos < end && s[self.pos] == b'.' {
                        start_of_block = true;
                        self.pos += 1;
                        while self.pos < end
                            && (digit(s[self.pos]) || is_number_separator(s, start_of_block, hex, self.pos))
                        {
                            self.pos += 1;
                            start_of_block = false;
                        }
                    }

                    if self.pos + 1 < end
                        && (if hex {
                            s[self.pos] == b'p' || s[self.pos] == b'P'
                        } else {
                            s[self.pos] == b'e' || s[self.pos] == b'E'
                        })
                    {
                        start_of_block = true;
                        self.pos += 1;
                        if self.pos + 1 < end && (s[self.pos] == b'-' || s[self.pos] == b'+') {
                            self.pos += 1;
                        }
                        while self.pos < end
                            && (is_numeric(s[self.pos]) || is_number_separator(s, start_of_block, false, self.pos))
                        {
                            self.pos += 1;
                            start_of_block = false;
                        }
                    }
                }

                if self.pos < end && is_word_char(s[self.pos]) {
                    self.pos += 1;
                    while self.pos < end && is_word_char(s[self.pos]) {
                        self.pos += 1;
                    }
                    if s[begin..self.pos].iter().any(|&c| !is_word_char(c) && c != b'$') {
                        return self.tok(TokenType::ErrorWrongNumber, begin);
                    }
                    return self.tok(TokenType::BareWord, begin);
                }
                self.tok(TokenType::Number, begin)
            }
            b'\'' => self.quoted_string(
                b'\'',
                begin,
                TokenType::StringLiteral,
                TokenType::ErrorSingleQuoteIsNotClosed,
            ),
            b'"' => self.quoted_string(
                b'"',
                begin,
                TokenType::QuotedIdentifier,
                TokenType::ErrorDoubleQuoteIsNotClosed,
            ),
            b'`' => self.quoted_string(
                b'`',
                begin,
                TokenType::QuotedIdentifier,
                TokenType::ErrorBackQuoteIsNotClosed,
            ),
            b'(' => self.single(TokenType::OpeningRoundBracket, begin),
            b')' => self.single(TokenType::ClosingRoundBracket, begin),
            b'[' => self.single(TokenType::OpeningSquareBracket, begin),
            b']' => self.single(TokenType::ClosingSquareBracket, begin),
            b'{' => self.single(TokenType::OpeningCurlyBrace, begin),
            b'}' => self.single(TokenType::ClosingCurlyBrace, begin),
            b',' => self.single(TokenType::Comma, begin),
            b';' => self.single(TokenType::Semicolon, begin),
            b'.' => {
                if self.pos > 0
                    && (!(self.pos + 1 < end && is_numeric(s[self.pos + 1]))
                        || matches!(
                            self.prev_significant,
                            TokenType::ClosingRoundBracket
                                | TokenType::ClosingSquareBracket
                                | TokenType::BareWord
                                | TokenType::QuotedIdentifier
                                | TokenType::Number
                        ))
                {
                    return self.single(TokenType::Dot, begin);
                }
                let mut start_of_block = true;
                self.pos += 1;
                while self.pos < end
                    && (is_numeric(s[self.pos]) || is_number_separator(s, start_of_block, false, self.pos))
                {
                    self.pos += 1;
                    start_of_block = false;
                }
                if self.pos + 1 < end && (s[self.pos] == b'e' || s[self.pos] == b'E') {
                    start_of_block = true;
                    self.pos += 1;
                    if self.pos + 1 < end && (s[self.pos] == b'-' || s[self.pos] == b'+') {
                        self.pos += 1;
                    }
                    while self.pos < end
                        && (is_numeric(s[self.pos]) || is_number_separator(s, start_of_block, false, self.pos))
                    {
                        self.pos += 1;
                        start_of_block = false;
                    }
                }
                self.tok(TokenType::Number, begin)
            }
            b'+' => self.single(TokenType::Plus, begin),
            b'-' => {
                self.pos += 1;
                if self.pos < end && s[self.pos] == b'>' {
                    return self.single(TokenType::Arrow, begin);
                }
                if self.pos < end && s[self.pos] == b'-' {
                    self.pos += 1;
                    return self.comment_until_end_of_line(begin);
                }
                self.tok(TokenType::Minus, begin)
            }
            b'*' => self.single(TokenType::Asterisk, begin),
            b'/' => {
                self.pos += 1;
                if self.pos < end && (s[self.pos] == b'/' || s[self.pos] == b'*') {
                    if s[self.pos] == b'/' {
                        self.pos += 1;
                        return self.comment_until_end_of_line(begin);
                    }
                    self.pos += 1;
                    // Nested multiline comments are supported according to the SQL standard.
                    let mut nesting_level = 1usize;
                    while self.pos + 2 <= end {
                        if s[self.pos] == b'/' && s[self.pos + 1] == b'*' {
                            self.pos += 2;
                            nesting_level += 1;
                        } else if s[self.pos] == b'*' && s[self.pos + 1] == b'/' {
                            self.pos += 2;
                            nesting_level -= 1;
                            if nesting_level == 0 {
                                return self.tok(TokenType::Comment, begin);
                            }
                        } else {
                            self.pos += 1;
                        }
                    }
                    self.pos = end;
                    return self.tok(TokenType::ErrorMultilineCommentIsNotClosed, begin);
                }
                self.tok(TokenType::Slash, begin)
            }
            b'#' => {
                // `# ` and `#!` start a single line comment; `#x` is an error.
                self.pos += 1;
                if self.pos < end && (s[self.pos] == b' ' || s[self.pos] == b'!') {
                    return self.comment_until_end_of_line(begin);
                }
                self.tok(TokenType::Error, begin)
            }
            b'%' => self.single(TokenType::Percent, begin),
            b'=' => {
                self.pos += 1;
                if self.pos < end && s[self.pos] == b'=' {
                    self.pos += 1;
                }
                self.tok(TokenType::Equals, begin)
            }
            b'!' => {
                self.pos += 1;
                if self.pos < end && s[self.pos] == b'=' {
                    return self.single(TokenType::NotEquals, begin);
                }
                if self.pos < end && s[self.pos] == b'~' {
                    self.pos += 1;
                    if self.pos < end && s[self.pos] == b'*' {
                        return self.single(TokenType::NotTildeAsterisk, begin);
                    }
                    return self.tok(TokenType::NotTilde, begin);
                }
                self.tok(TokenType::ErrorSingleExclamationMark, begin)
            }
            b'~' => {
                self.pos += 1;
                if self.pos < end && s[self.pos] == b'*' {
                    return self.single(TokenType::TildeAsterisk, begin);
                }
                self.tok(TokenType::Tilde, begin)
            }
            b'<' => {
                self.pos += 1;
                if self.pos + 1 < end && s[self.pos] == b'=' && s[self.pos + 1] == b'>' {
                    self.pos += 2;
                    return self.tok(TokenType::Spaceship, begin);
                }
                if self.pos < end && s[self.pos] == b'=' {
                    return self.single(TokenType::LessOrEquals, begin);
                }
                if self.pos < end && s[self.pos] == b'>' {
                    return self.single(TokenType::NotEquals, begin);
                }
                self.tok(TokenType::Less, begin)
            }
            b'>' => {
                self.pos += 1;
                if self.pos < end && s[self.pos] == b'=' {
                    return self.single(TokenType::GreaterOrEquals, begin);
                }
                self.tok(TokenType::Greater, begin)
            }
            b'?' => self.single(TokenType::QuestionMark, begin),
            b'^' => self.single(TokenType::Caret, begin),
            b':' => {
                self.pos += 1;
                if self.pos < end && s[self.pos] == b':' {
                    return self.single(TokenType::DoubleColon, begin);
                }
                self.tok(TokenType::Colon, begin)
            }
            b'|' => {
                self.pos += 1;
                if self.pos < end && s[self.pos] == b'|' {
                    return self.single(TokenType::Concatenation, begin);
                }
                if self.pos < end && s[self.pos] == b'>' {
                    return self.single(TokenType::PipeOperator, begin);
                }
                self.tok(TokenType::PipeMark, begin)
            }
            b'@' => {
                self.pos += 1;
                if self.pos < end && s[self.pos] == b'@' {
                    return self.single(TokenType::DoubleAt, begin);
                }
                self.tok(TokenType::At, begin)
            }
            b'\\' => {
                self.pos += 1;
                if self.pos < end && s[self.pos] == b'G' {
                    return self.single(TokenType::VerticalDelimiter, begin);
                }
                self.tok(TokenType::Error, begin)
            }
            _ => {
                if c == 0xE2 {
                    // Mathematical minus symbol, UTF-8
                    if self.pos + 3 <= end && s[self.pos + 1] == 0x88 && s[self.pos + 2] == 0x92 {
                        self.pos += 3;
                        return self.tok(TokenType::Minus, begin);
                    }
                    // Unicode quoted string, ‘Hello’ or “World”.
                    if self.pos + 5 < end
                        && s[self.pos + 1] == 0x80
                        && (s[self.pos + 2] == 0x98 || s[self.pos + 2] == 0x9C)
                    {
                        let expected_end_byte = s[self.pos + 2] + 1;
                        let single = s[self.pos + 2] == 0x98;
                        let (ok, err) = if single {
                            (TokenType::StringLiteral, TokenType::ErrorSingleQuoteIsNotClosed)
                        } else {
                            (TokenType::QuotedIdentifier, TokenType::ErrorDoubleQuoteIsNotClosed)
                        };
                        self.pos += 3;
                        return self.quoted_string_unicode(begin, expected_end_byte, ok, err);
                    }
                    // fallthrough
                }
                if c == b'$' {
                    // Try to capture a dollar sign as a start of heredoc
                    if let Some(rel) = s[self.pos + 1..].iter().position(|&b| b == b'$') {
                        let tag_end = self.pos + 1 + rel;
                        let heredoc_size = tag_end + 1 - self.pos;
                        let is_valid_name = s[self.pos + 1..tag_end].iter().all(|&b| is_word_char(b));
                        if is_valid_name {
                            let tag = &s[self.pos..self.pos + heredoc_size];
                            if let Some(found) = find_subslice(&s[tag_end + 1..], tag) {
                                self.pos = tag_end + 1 + found + heredoc_size;
                                return self.tok(TokenType::HereDoc, begin);
                            }
                        }
                    }
                    if (self.pos + 1 < end && !is_word_char(s[self.pos + 1])) || self.pos + 1 == end {
                        return self.single(TokenType::DollarSign, begin);
                    }
                }

                if self.pos + 2 < end && s[self.pos + 1] == b'\'' && matches!(c, b'x' | b'b' | b'X' | b'B') {
                    return self.quoted_hex_or_bin_string(begin);
                }

                if is_word_char(c) || c == b'$' {
                    self.pos += 1;
                    while self.pos < end && (is_word_char(s[self.pos]) || s[self.pos] == b'$') {
                        self.pos += 1;
                    }
                    return self.tok(TokenType::BareWord, begin);
                }

                self.pos = skip_whitespaces_utf8(s, self.pos);
                if self.pos > begin {
                    return self.tok(TokenType::Whitespace, begin);
                }

                self.pos += 1;
                while self.pos < end && is_continuation_octet(s[self.pos]) {
                    self.pos += 1;
                }
                self.tok(TokenType::Error, begin)
            }
        }
    }

    fn single(&mut self, kind: TokenType, begin: usize) -> Token {
        self.pos += 1;
        self.tok(kind, begin)
    }
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// All tokens up to (not including) `EndOfStream`.
pub fn tokenize(sql: &str) -> Vec<Token> {
    let mut lexer = Lexer::new(sql);
    let mut out = Vec::new();
    loop {
        let t = lexer.next_token();
        if t.kind == TokenType::EndOfStream {
            return out;
        }
        out.push(t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(sql: &str) -> Vec<(TokenType, &str)> {
        tokenize(sql)
            .into_iter()
            .filter(|t| t.kind.is_significant())
            .map(|t| (t.kind, &sql[t.begin..t.end]))
            .collect()
    }

    #[test]
    fn strings_and_escapes() {
        use TokenType::*;
        assert_eq!(
            kinds(r"SELECT 'a''b', 'c\'d', `x``y`, ‘u’"),
            vec![
                (BareWord, "SELECT"),
                (StringLiteral, "'a''b'"),
                (Comma, ","),
                (StringLiteral, r"'c\'d'"),
                (Comma, ","),
                (QuotedIdentifier, "`x``y`"),
                (Comma, ","),
                (StringLiteral, "‘u’"),
            ]
        );
    }

    #[test]
    fn comments_like_clickhouse() {
        use TokenType::*;
        // `#` + space and `#!` are comments, nested /* */ are supported, `//` is a comment.
        assert_eq!(kinds("SELECT 1 # x ' y"), vec![(BareWord, "SELECT"), (Number, "1")]);
        assert_eq!(kinds("SELECT 1 #!x"), vec![(BareWord, "SELECT"), (Number, "1")]);
        assert_eq!(
            kinds("SELECT /* a /* b */ c */ 1"),
            vec![(BareWord, "SELECT"), (Number, "1")]
        );
        assert_eq!(kinds("SELECT 1 // x"), vec![(BareWord, "SELECT"), (Number, "1")]);
        assert_eq!(kinds("SELECT #x")[1].0, Error);
        assert_eq!(kinds("SELECT /* /* */")[1].0, ErrorMultilineCommentIsNotClosed);
    }

    #[test]
    fn heredoc_and_dollar() {
        use TokenType::*;
        assert_eq!(kinds("SELECT $$it's$$")[1], (HereDoc, "$$it's$$"));
        assert_eq!(kinds("SELECT $t$a$b$t$")[1], (HereDoc, "$t$a$b$t$"));
        assert_eq!(kinds("SELECT a$b")[1], (BareWord, "a$b"));
    }

    #[test]
    fn numbers_and_dots() {
        use TokenType::*;
        assert_eq!(
            kinds("x.1.1"),
            vec![(BareWord, "x"), (Dot, "."), (Number, "1"), (Dot, "."), (Number, "1")]
        );
        assert_eq!(
            kinds("0x1F 1_000 1e-5 (.5)"),
            vec![
                (Number, "0x1F"),
                (Number, "1_000"),
                (Number, "1e-5"),
                (OpeningRoundBracket, "("),
                (Number, ".5"),
                (ClosingRoundBracket, ")")
            ]
        );
        // After a number, `.5` is tuple access (Dot + Number), exactly as in ClickHouse.
        assert_eq!(kinds("1 .5")[1], (Dot, "."));
        assert_eq!(kinds("1abc")[0], (BareWord, "1abc"));
    }
}
