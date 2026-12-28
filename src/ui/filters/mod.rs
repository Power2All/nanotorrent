//! The subset of PicoTorrent Query Language (PQL) the built-in filters need.
//!
//! Port of src/picotorrent/ui/filters/{torrentfilter,pqltorrentfilter}.{hpp,cpp}.
//!
//! ```text
//! status = "downloading" and dl > 1kbps
//! name contains "linux" or size >= 1gb
//! (status = "paused" or progress < 100) and label = "iso"
//! ```
//!
//! The grammar, loosest binding first - a recursive-descent parser with one
//! function per precedence level:
//!
//! ```text
//! or   := and ("or" and)*
//! and  := cmp ("and" cmp)*
//! cmp  := "(" or ")" | IDENT OP VALUE
//! OP   := "=" | "!=" | ">" | "<" | ">=" | "<=" | "contains"
//! ```
//!
//! Fields are fixed (see [`eval`]); an unknown one makes the comparison false
//! rather than an error, so a filter typed against a newer version still runs.
//!
//! No precedence climbing, no operator table, no AST visitor: the grammar has
//! three levels and seven operators, and it is not going to grow.

use crate::bittorrent::torrentstatus::{State, TorrentStatus};

#[derive(Debug, Clone)]
pub enum Expr {
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Cmp {
        field: String,
        op: Op,
        value: Value,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Eq,
    Ne,
    Gt,
    Lt,
    Gte,
    Lte,
    Contains,
}

#[derive(Debug, Clone)]
pub enum Value {
    Str(String),
    Num(f64),
}

/// Clone so a UI can keep the last valid filter while a newer expression is
/// still being typed. Expr is already Clone; this is just the wrapper.
#[derive(Debug, Clone)]
pub struct TorrentFilter {
    expr: Expr,
}

impl TorrentFilter {
    /// Parse an expression, or say what is wrong with it.
    ///
    /// The error is shown verbatim in the filter console, so it names the
    /// token that failed rather than just reporting failure.
    pub fn parse(input: &str) -> Result<TorrentFilter, String> {
        let tokens = tokenize(input)?;
        let mut pos = 0usize;
        let expr = parse_or(&tokens, &mut pos)?;
        if pos != tokens.len() {
            return Err(format!("unexpected token at position {pos}"));
        }
        Ok(TorrentFilter { expr })
    }

    /// Whether one torrent passes this filter. Called for every row on every
    /// refresh tick, so it walks the parsed tree rather than re-parsing.
    pub fn includes(&self, status: &TorrentStatus) -> bool {
        eval(&self.expr, status)
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Str(String),
    Num(f64),
    Op(Op),
    And,
    Or,
    LParen,
    RParen,
}

/// Split the input into tokens.
///
/// Sizes and rates carry their unit (`1gb`, `500kbps`) and are converted to
/// plain bytes / bytes-per-second here, so the parser and evaluator below only
/// ever see numbers.
fn tokenize(input: &str) -> Result<Vec<Token>, String> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        let c = chars[i];
        match c {
            ' ' | '\t' | '\r' | '\n' => i += 1,
            '(' | ')' | '=' | '!' | '>' | '<' => {
                // `!`, `>` and `<` may take a following `=`; nothing else does.
                let eq = matches!(c, '!' | '>' | '<') && chars.get(i + 1) == Some(&'=');
                tokens.push(match (c, eq) {
                    ('(', _) => Token::LParen,
                    (')', _) => Token::RParen,
                    ('=', _) => Token::Op(Op::Eq),
                    ('!', true) => Token::Op(Op::Ne),
                    ('>', true) => Token::Op(Op::Gte),
                    ('>', false) => Token::Op(Op::Gt),
                    ('<', true) => Token::Op(Op::Lte),
                    ('<', false) => Token::Op(Op::Lt),
                    (other, _) => return Err(format!("unexpected character: {other}")),
                });
                i += if eq { 2 } else { 1 };
            }
            '"' => {
                let mut s = String::new();
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    s.push(chars[i]);
                    i += 1;
                }
                if i >= chars.len() {
                    return Err(String::from("unterminated string"));
                }
                i += 1;
                tokens.push(Token::Str(s));
            }
            c if c.is_ascii_digit() => {
                let mut num = String::new();
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                    num.push(chars[i]);
                    i += 1;
                }
                // optional unit suffix
                let mut unit = String::new();
                while i < chars.len() && chars[i].is_ascii_alphabetic() {
                    unit.push(chars[i].to_ascii_lowercase());
                    i += 1;
                }
                let base: f64 = num.parse().map_err(|_| format!("bad number: {num}"))?;
                let mult = match unit.as_str() {
                    "" | "b" | "bps" => 1.0,
                    "kb" | "kbps" => 1024.0,
                    "mb" | "mbps" => 1024.0 * 1024.0,
                    "gb" | "gbps" => 1024.0 * 1024.0 * 1024.0,
                    "tb" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
                    _ => return Err(format!("unknown unit: {unit}")),
                };
                tokens.push(Token::Num(base * mult));
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let mut ident = String::new();
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '.')
                {
                    ident.push(chars[i]);
                    i += 1;
                }
                match ident.to_ascii_lowercase().as_str() {
                    "and" => tokens.push(Token::And),
                    "or" => tokens.push(Token::Or),
                    "contains" => tokens.push(Token::Op(Op::Contains)),
                    _ => tokens.push(Token::Ident(ident.to_ascii_lowercase())),
                }
            }
            other => return Err(format!("unexpected character: {other}")),
        }
    }

    Ok(tokens)
}

/// `or` - the loosest binding, so it is the entry point and the level
/// parentheses recurse back into.
fn parse_or(tokens: &[Token], pos: &mut usize) -> Result<Expr, String> {
    let mut left = parse_and(tokens, pos)?;
    while *pos < tokens.len() && tokens[*pos] == Token::Or {
        *pos += 1;
        let right = parse_and(tokens, pos)?;
        left = Expr::Or(Box::new(left), Box::new(right));
    }
    Ok(left)
}

/// `and`, which binds tighter than `or`: `a or b and c` is `a or (b and c)`.
fn parse_and(tokens: &[Token], pos: &mut usize) -> Result<Expr, String> {
    let mut left = parse_cmp(tokens, pos)?;
    while *pos < tokens.len() && tokens[*pos] == Token::And {
        *pos += 1;
        let right = parse_cmp(tokens, pos)?;
        left = Expr::And(Box::new(left), Box::new(right));
    }
    Ok(left)
}

/// A single `field op value`, or a parenthesised expression - the tightest
/// binding level, and the only one that consumes anything itself.
fn parse_cmp(tokens: &[Token], pos: &mut usize) -> Result<Expr, String> {
    if *pos < tokens.len() && tokens[*pos] == Token::LParen {
        *pos += 1;
        let inner = parse_or(tokens, pos)?;
        if *pos >= tokens.len() || tokens[*pos] != Token::RParen {
            return Err(String::from("expected )"));
        }
        *pos += 1;
        return Ok(inner);
    }

    let Some(Token::Ident(field)) = tokens.get(*pos) else {
        return Err(String::from("expected field name"));
    };
    *pos += 1;

    let Some(Token::Op(op)) = tokens.get(*pos) else {
        return Err(String::from("expected operator"));
    };
    *pos += 1;

    let value = match tokens.get(*pos) {
        Some(Token::Str(s)) => Value::Str(s.clone()),
        Some(Token::Num(n)) => Value::Num(*n),
        Some(Token::Ident(s)) => Value::Str(s.clone()),
        _ => return Err(String::from("expected value")),
    };
    *pos += 1;

    Ok(Expr::Cmp {
        field: field.clone(),
        op: *op,
        value,
    })
}

/// The name `status = "..."` matches against.
///
/// Deliberately coarser than [`State`]: the ten internal states collapse to
/// the seven a person would think to type. Fetching metadata reads as
/// downloading, which is what it is for; waiting for a queue slot is
/// "queued", not "paused" - the queue starts it again by itself.
fn status_name(state: State) -> &'static str {
    match state {
        State::Downloading | State::DownloadingMetadata => "downloading",
        State::Uploading => "uploading",
        State::DownloadingPaused | State::UploadingPaused => "paused",
        State::DownloadingQueued | State::UploadingQueued => "queued",
        State::CheckingFiles => "checking",
        State::Error => "error",
        State::Unknown => "unknown",
    }
}

/// Test one torrent against a parsed expression.
///
/// This is also the list of fields a filter can name. A field that is not here
/// evaluates to false rather than erroring - parsing already succeeded, and a
/// row is not worth a panic.
fn eval(expr: &Expr, s: &TorrentStatus) -> bool {
    match expr {
        Expr::And(a, b) => eval(a, s) && eval(b, s),
        Expr::Or(a, b) => eval(a, s) || eval(b, s),
        Expr::Cmp { field, op, value } => {
            let actual = match field.as_str() {
                "name" => return cmp_str(&s.name, *op, value),
                "status" => return cmp_str(status_name(s.state), *op, value),
                "label" => return cmp_str(&s.label_name, *op, value),
                "dl" => s.download_payload_rate as f64,
                "ul" => s.upload_payload_rate as f64,
                "size" => s.total_wanted as f64,
                "progress" => s.progress as f64 * 100.0,
                "ratio" => s.ratio as f64,
                _ => return false,
            };
            matches!(value, Value::Num(n) if cmp_num(actual, *op, *n))
        }
    }
}

/// String comparison, case-insensitive on both sides: filters are typed by
/// hand and `name contains "Linux"` should match `linux`.
///
/// Ordering operators are meaningless here and return false.
fn cmp_str(actual: &str, op: Op, value: &Value) -> bool {
    let Value::Str(expected) = value else {
        return false;
    };
    let actual_lc = actual.to_lowercase();
    let expected_lc = expected.to_lowercase();
    match op {
        Op::Eq => actual_lc == expected_lc,
        Op::Ne => actual_lc != expected_lc,
        Op::Contains => actual_lc.contains(&expected_lc),
        _ => false,
    }
}

/// Numeric comparison. `contains` has no meaning on a number and returns
/// false rather than being rejected at parse time.
fn cmp_num(actual: f64, op: Op, expected: f64) -> bool {
    match op {
        Op::Eq => actual == expected,
        Op::Ne => actual != expected,
        Op::Gt => actual > expected,
        Op::Lt => actual < expected,
        Op::Gte => actual >= expected,
        Op::Lte => actual <= expected,
        Op::Contains => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Local;

    fn status(name: &str, state: State) -> TorrentStatus {
        TorrentStatus {
            added_on: Local::now(),
            name: name.into(),
            state,
            ..Default::default()
        }
    }

    fn matches(query: &str, s: &TorrentStatus) -> bool {
        TorrentFilter::parse(query).unwrap().includes(s)
    }

    #[test]
    fn name_contains_and_status_eq() {
        let mut s = status("Ubuntu 24.04 ISO", State::Downloading);
        assert!(matches(r#"name contains "ubuntu""#, &s)); // case-insensitive
        assert!(!matches(r#"name contains "debian""#, &s));
        assert!(matches(r#"status = "downloading""#, &s));
        s.state = State::UploadingPaused;
        assert!(matches(r#"status = "paused""#, &s));
        assert!(matches(r#"status != "downloading""#, &s));
        s.state = State::UploadingQueued;
        assert!(matches(r#"status = "queued""#, &s));
        assert!(!matches(r#"status = "paused""#, &s));
    }

    #[test]
    fn numeric_units_and_comparisons() {
        let mut s = status("x", State::Downloading);
        s.download_payload_rate = 2 * 1024 * 1024; // 2 MB/s
        s.total_wanted = 3 * 1024i64.pow(3); // 3 GB
        assert!(matches("dl > 1mbps", &s));
        assert!(!matches("dl > 5mbps", &s));
        assert!(matches("size >= 3gb", &s));
        assert!(matches("size < 4gb", &s));
        // bare number = bytes
        s.download_payload_rate = 500;
        assert!(matches("dl < 1024", &s));
    }

    #[test]
    fn and_or_precedence_and_parens() {
        let s = status("linux", State::Downloading);
        // OR binds looser than AND: this is (status=downloading AND name contains linux) OR name contains bsd
        assert!(matches(
            r#"status = "downloading" and name contains "linux" or name contains "bsd""#,
            &s
        ));
        assert!(matches(r#"(status = "seeding" or status = "downloading")"#, &s));
        assert!(!matches(r#"status = "downloading" and name contains "bsd""#, &s));
    }

    #[test]
    fn progress_is_percent_and_ratio() {
        let mut s = status("x", State::Downloading);
        s.progress = 0.5;
        s.ratio = 1.5;
        assert!(matches("progress >= 50", &s));
        assert!(!matches("progress > 50", &s));
        assert!(matches("ratio > 1", &s));
    }

    #[test]
    fn parse_errors() {
        assert!(TorrentFilter::parse(r#"name contains"#).is_err()); // missing value
        assert!(TorrentFilter::parse(r#"name "linux""#).is_err()); // missing operator
        assert!(TorrentFilter::parse(r#""unterminated"#).is_err());
        assert!(TorrentFilter::parse(r#"dl > 5xb"#).is_err()); // unknown unit
        assert!(TorrentFilter::parse(r#"(status = "downloading""#).is_err()); // unbalanced paren
    }

    /// Only `!`, `>` and `<` take a following `=`; `(=` is two tokens.
    #[test]
    fn operators_lex_with_one_character_of_lookahead() {
        use Op::*;
        let ops: Vec<Token> = tokenize("= != > >= < <= (=)").unwrap();
        assert_eq!(
            ops,
            [Eq, Ne, Gt, Gte, Lt, Lte]
                .map(Token::Op)
                .into_iter()
                .chain([Token::LParen, Token::Op(Eq), Token::RParen])
                .collect::<Vec<_>>()
        );
        assert!(tokenize("a ! b").is_err(), "a lone ! is not an operator");
    }
}
