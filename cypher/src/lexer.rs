//! Tokenizer. Produces single-character `<`, `>` and `-` tokens; the parser glues them into
//! relationship arrows by checking adjacency, so `a<-1` in an expression is not misread.
//!
//! The lexer is total: it never panics on any input, and every failure carries a span and an
//! [`ErrorClass`].

use crate::error::{ErrorClass, ParseError, Span};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    /// Identifier or keyword; `quoted` identifiers (backquotes) are never keywords.
    Word {
        text: String,
        quoted: bool,
    },
    /// Non-negative integer literal (decimal, hex or octal). Range checks happen in the parser
    /// because `-9223372036854775808` is only representable as a negated literal.
    Int(u64),
    Float(f64),
    /// A number immediately followed by identifier characters (`12h4`); the parser decides
    /// whether that is `InvalidNumberLiteral` or a plain syntax error from context.
    BadNumber,
    Str(String),
    Param(String),
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Colon,
    Semi,
    Dot,
    DotDot,
    Pipe,
    Plus,
    PlusEq,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    Eq,
    RegexEq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    Eof,
}

#[derive(Debug, Clone)]
pub(crate) struct Token {
    pub tok: Tok,
    pub span: Span,
}

pub(crate) fn lex(src: &str) -> Result<Vec<Token>, ParseError> {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(src.len() / 3 + 1);
    let mut i = 0;
    let push = |out: &mut Vec<Token>, tok: Tok, s: usize, e: usize| {
        out.push(Token {
            tok,
            span: Span::new(s, e),
        })
    };
    while i < bytes.len() {
        let c = bytes[i];
        let start = i;
        match c {
            b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c => i += 1,
            b';' => {
                i += 1;
                push(&mut out, Tok::Semi, start, i);
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let end = src[i + 2..].find("*/").ok_or_else(|| {
                    ParseError::syntax("unterminated comment", Span::new(i, i + 2))
                        .with_help("close the comment with `*/`")
                })?;
                i += 2 + end + 2;
            }
            b'(' | b')' | b'[' | b']' | b'{' | b'}' | b',' | b':' | b'|' | b'-' | b'*' | b'/'
            | b'%' | b'^' => {
                let tok = match c {
                    b'(' => Tok::LParen,
                    b')' => Tok::RParen,
                    b'[' => Tok::LBracket,
                    b']' => Tok::RBracket,
                    b'{' => Tok::LBrace,
                    b'}' => Tok::RBrace,
                    b',' => Tok::Comma,
                    b':' => Tok::Colon,
                    b'|' => Tok::Pipe,
                    b'-' => Tok::Minus,
                    b'*' => Tok::Star,
                    b'/' => Tok::Slash,
                    b'%' => Tok::Percent,
                    _ => Tok::Caret,
                };
                i += 1;
                push(&mut out, tok, start, i);
            }
            b'+' => {
                i += 1;
                let tok = if bytes.get(i) == Some(&b'=') {
                    i += 1;
                    Tok::PlusEq
                } else {
                    Tok::Plus
                };
                push(&mut out, tok, start, i);
            }
            b'=' => {
                i += 1;
                let tok = if bytes.get(i) == Some(&b'~') {
                    i += 1;
                    Tok::RegexEq
                } else {
                    Tok::Eq
                };
                push(&mut out, tok, start, i);
            }
            b'.' => {
                if bytes.get(i + 1) == Some(&b'.') {
                    i += 2;
                    push(&mut out, Tok::DotDot, start, i);
                } else if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                    i = lex_number(src, i, &mut out)?;
                } else {
                    i += 1;
                    push(&mut out, Tok::Dot, start, i);
                }
            }
            b'<' => {
                i += 1;
                let tok = match bytes.get(i) {
                    Some(b'=') => {
                        i += 1;
                        Tok::Le
                    }
                    Some(b'>') => {
                        i += 1;
                        Tok::Ne
                    }
                    _ => Tok::Lt,
                };
                push(&mut out, tok, start, i);
            }
            b'>' => {
                i += 1;
                let tok = if bytes.get(i) == Some(&b'=') {
                    i += 1;
                    Tok::Ge
                } else {
                    Tok::Gt
                };
                push(&mut out, tok, start, i);
            }
            b'\'' | b'"' => {
                let (s, end) = lex_string(src, i)?;
                i = end;
                push(&mut out, Tok::Str(s), start, i);
            }
            b'`' => {
                let (name, end) = lex_backquoted(src, i)?;
                i = end;
                push(
                    &mut out,
                    Tok::Word {
                        text: name,
                        quoted: true,
                    },
                    start,
                    i,
                );
            }
            b'$' => {
                i += 1;
                if bytes.get(i) == Some(&b'`') {
                    let (name, end) = lex_backquoted(src, i)?;
                    i = end;
                    push(&mut out, Tok::Param(name), start, i);
                } else {
                    let s = i;
                    while let Some(ch) = src[i..].chars().next() {
                        if !is_ident_continue(ch) {
                            break;
                        }
                        i += ch.len_utf8();
                    }
                    if s == i {
                        return Err(ParseError::syntax(
                            "expected a parameter name after `$`",
                            Span::new(start, i),
                        ));
                    }
                    push(&mut out, Tok::Param(src[s..i].to_string()), start, i);
                }
            }
            b'0'..=b'9' => i = lex_number(src, i, &mut out)?,
            b'!' | b'&' => {
                let help = if c == b'!' && bytes.get(i + 1) == Some(&b'=') {
                    "inequality is written `<>`, not `!=`"
                } else if c == b'!' {
                    "negation is written `NOT`"
                } else {
                    "use `AND` / `OR` instead of `&&` / `||`"
                };
                return Err(ParseError::syntax(
                    format!("unexpected character `{}`", c as char),
                    Span::new(start, start + 1),
                )
                .with_help(help));
            }
            _ => {
                let ch = src[i..].chars().next().unwrap_or('\0');
                if ch.is_whitespace() {
                    i += ch.len_utf8();
                } else if is_ident_start(ch) {
                    while let Some(c) = src[i..].chars().next() {
                        if !is_ident_continue(c) {
                            break;
                        }
                        i += c.len_utf8();
                    }
                    push(
                        &mut out,
                        Tok::Word {
                            text: src[start..i].to_string(),
                            quoted: false,
                        },
                        start,
                        i,
                    );
                } else {
                    let class = if ch.is_ascii() {
                        ErrorClass::UnexpectedSyntax
                    } else {
                        ErrorClass::InvalidUnicodeCharacter
                    };
                    return Err(ParseError::syntax_class(
                        class,
                        format!("unexpected character `{ch}`"),
                        Span::new(start, start + ch.len_utf8().max(1)),
                    ));
                }
            }
        }
    }
    push(&mut out, Tok::Eof, src.len(), src.len());
    Ok(out)
}

pub(crate) fn is_ident_start(c: char) -> bool {
    c == '_' || c.is_alphabetic()
}

pub(crate) fn is_ident_continue(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

fn lex_backquoted(src: &str, start: usize) -> Result<(String, usize), ParseError> {
    let mut name = String::new();
    let mut i = start + 1;
    loop {
        match src[i..].chars().next() {
            None => {
                return Err(ParseError::syntax(
                    "unterminated quoted identifier",
                    Span::new(start, start + 1),
                )
                .with_help("close the identifier with a backquote"));
            }
            Some('`') if src[i + 1..].starts_with('`') => {
                name.push('`');
                i += 2;
            }
            Some('`') => return Ok((name, i + 1)),
            Some(ch) => {
                name.push(ch);
                i += ch.len_utf8();
            }
        }
    }
}

/// Lexes a number starting at `start` and pushes it. Returns the index after it.
fn lex_number(src: &str, start: usize, out: &mut Vec<Token>) -> Result<usize, ParseError> {
    let bytes = src.as_bytes();
    let mut i = start;
    let mut push = |tok: Tok, end: usize| {
        out.push(Token {
            tok,
            span: Span::new(start, end),
        })
    };
    let bad = |end: usize, what: &str| {
        ParseError::syntax_class(
            ErrorClass::InvalidNumberLiteral,
            format!("invalid {what} literal"),
            Span::new(start, end.max(start + 1)),
        )
    };
    let overflow = |end: usize| {
        ParseError::syntax_class(
            ErrorClass::IntegerOverflow,
            "integer literal is too large",
            Span::new(start, end),
        )
        .with_help("integers are 64-bit signed; use a float literal for larger values")
    };
    // Radix prefixes.
    if bytes[i] == b'0' && matches!(bytes.get(i + 1), Some(b'x' | b'X' | b'o' | b'O')) {
        let radix = if matches!(bytes[i + 1], b'x' | b'X') {
            16
        } else {
            8
        };
        let ds = i + 2;
        let mut j = ds;
        while j < bytes.len() && (bytes[j] as char).is_digit(radix) {
            j += 1;
        }
        if j == ds || trailing_ident(src, j) {
            let end = trailing_end(src, j);
            push(Tok::BadNumber, end);
            return Ok(end);
        }
        let v = u64::from_str_radix(&src[ds..j], radix).map_err(|_| overflow(j))?;
        push(Tok::Int(v), j);
        return Ok(j);
    }
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let int_end = i;
    let mut is_float = false;
    if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
        is_float = true;
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(bytes.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        if bytes.get(j).is_some_and(u8::is_ascii_digit) {
            is_float = true;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    if trailing_ident(src, i) {
        let end = trailing_end(src, i);
        push(Tok::BadNumber, end);
        return Ok(end);
    }
    let text = &src[start..i];
    if is_float {
        let x: f64 = text.parse().map_err(|_| bad(i, "float"))?;
        if !x.is_finite() {
            return Err(ParseError::syntax_class(
                ErrorClass::FloatingPointOverflow,
                "floating point literal is too large",
                Span::new(start, i),
            ));
        }
        push(Tok::Float(x), i);
    } else {
        // Legacy octal: a leading zero followed by more digits.
        let digits = &src[start..int_end];
        let v = if digits.len() > 1 && digits.starts_with('0') {
            if digits.bytes().any(|b| b > b'7') {
                return Err(bad(i, "octal"));
            }
            u64::from_str_radix(&digits[1..], 8).map_err(|_| overflow(i))?
        } else {
            digits.parse::<u64>().map_err(|_| overflow(i))?
        };
        push(Tok::Int(v), i);
    }
    Ok(i)
}

fn trailing_ident(src: &str, at: usize) -> bool {
    src[at..].chars().next().is_some_and(is_ident_continue)
}

fn trailing_end(src: &str, mut at: usize) -> usize {
    while let Some(c) = src[at..].chars().next() {
        if !is_ident_continue(c) {
            break;
        }
        at += c.len_utf8();
    }
    at
}

fn lex_string(src: &str, start: usize) -> Result<(String, usize), ParseError> {
    let quote = src.as_bytes()[start];
    let unterminated = || {
        ParseError::syntax("unterminated string literal", Span::new(start, start + 1))
            .with_help("close the string with a matching quote")
    };
    let mut i = start + 1;
    let mut s = String::new();
    loop {
        let Some(ch) = src[i..].chars().next() else {
            return Err(unterminated());
        };
        i += ch.len_utf8();
        if ch as u32 == u32::from(quote) {
            return Ok((s, i));
        }
        if ch != '\\' {
            s.push(ch);
            continue;
        }
        let esc_start = i - 1;
        let Some(e) = src[i..].chars().next() else {
            return Err(unterminated());
        };
        i += e.len_utf8();
        match e {
            'n' => s.push('\n'),
            't' => s.push('\t'),
            'r' => s.push('\r'),
            'b' => s.push('\u{8}'),
            'f' => s.push('\u{c}'),
            '\\' | '\'' | '"' => s.push(e),
            'u' | 'U' => {
                let n = if e == 'u' { 4 } else { 8 };
                let hex = src.get(i..i + n).unwrap_or("");
                let code = if hex.len() == n && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                } else {
                    None
                };
                match code {
                    Some(c) => {
                        s.push(c);
                        i += n;
                    }
                    None => {
                        return Err(ParseError::syntax_class(
                            ErrorClass::InvalidUnicodeLiteral,
                            "invalid unicode escape",
                            Span::new(esc_start, i),
                        )
                        .with_help(format!(
                            "`\\{e}` must be followed by {n} hexadecimal digits"
                        )));
                    }
                }
            }
            other => {
                return Err(ParseError::syntax(
                    format!("unknown escape sequence `\\{other}`"),
                    Span::new(esc_start, i),
                )
                .with_help(
                    "valid escapes are \\n \\t \\r \\b \\f \\\\ \\' \\\" \\uXXXX and \\UXXXXXXXX",
                ));
            }
        }
    }
}
