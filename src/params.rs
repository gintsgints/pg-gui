//! Parameterized statements: finding the `$n` placeholders in a statement,
//! reading their declarations from its comments (`@param` lines and the
//! server log's `Parameters:` lines), and substituting values as literals so
//! the statement can go through the ordinary `simple_query` run path.
//!
//! Everything here is pure; the decision record is `docs/params/DESIGN.md`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::ops::Range;

use crate::statement;

/// One `$n` in a statement: its number and the byte range of `$n` itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placeholder {
    pub n: u32,
    pub range: Range<usize>,
}

/// A parameter's value, in the three modes the dialog offers. Stored in
/// config.json as `{"mode": "text", "text": "…"}`, `{"mode": "null"}` or
/// `{"mode": "sql", "text": "…"}`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", content = "text", rename_all = "lowercase")]
pub enum Value {
    /// Raw text, substituted as a quoted literal.
    Text(String),
    /// SQL `NULL`.
    Null,
    /// An SQL expression, substituted verbatim inside parentheses.
    Sql(String),
}

/// An `@param $n name [type] [= default] [-- description]` comment line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Declaration {
    pub name: String,
    pub ty: Option<String>,
    pub default: Option<Value>,
    pub description: Option<String>,
}

/// A value read from a `Parameters:` line as Postgres logs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Logged {
    pub value: Value,
    /// The value ended in `...`: Postgres cut it at
    /// `log_parameter_max_length`, so it is not what the server ran.
    pub truncated: bool,
}

/// Everything a statement's comments say about its parameters. The first
/// mention of a number wins, in both maps.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Comments {
    pub declared: BTreeMap<u32, Declaration>,
    pub logged: BTreeMap<u32, Logged>,
}

/// Where a field's pre-filled value came from, in precedence order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Logged,
    Remembered,
    Default,
    Missing,
}

/// One parameter of one statement, as the dialog shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub n: u32,
    pub declaration: Option<Declaration>,
    pub value: Option<Value>,
    pub source: Source,
    pub truncated: bool,
    /// The key its value is remembered under ([`memory_key`]).
    pub key: String,
}

impl Field {
    /// The label the dialog shows: the declared name, else `$n`.
    pub fn label(&self) -> String {
        self.declaration
            .as_ref()
            .map_or_else(|| format!("${}", self.n), |d| d.name.clone())
    }

    /// The declared type, if any.
    pub fn ty(&self) -> Option<&str> {
        self.declaration.as_ref().and_then(|d| d.ty.as_deref())
    }
}

/// A comment inside a statement: `full` covers its markers, `body` only the
/// text between them.
struct Comment {
    full: Range<usize>,
    body: Range<usize>,
}

/// The parameters and comments of a statement, found in one pass that steps
/// over strings, quoted identifiers and dollar-quoted bodies.
struct Scan {
    placeholders: Vec<Placeholder>,
    comments: Vec<Comment>,
}

fn scan(text: &str) -> Scan {
    let bytes = text.as_bytes();
    let mut placeholders = Vec::new();
    let mut comments = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' if escape_string_prefix(bytes, i) => i = skip_escape_string(bytes, i),
            b'\'' | b'"' => i = statement::skip_quoted(bytes, i, bytes[i]),
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                let end = statement::skip_line_comment(bytes, i);
                comments.push(Comment {
                    full: i..end,
                    body: i + 2..end,
                });
                i = end;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let end = statement::skip_block_comment(bytes, i);
                let body_end = if text[..end].ends_with("*/") && end >= i + 4 {
                    end - 2
                } else {
                    end
                };
                comments.push(Comment {
                    full: i..end,
                    body: i + 2..body_end,
                });
                i = end;
            }
            b'$' if follows_identifier(bytes, i) => i += 1,
            b'$' if statement::dollar_quote_tag(text, i).is_some() => {
                i = statement::skip_dollar_quoted(text, i);
            }
            b'$' => {
                let digits = bytes[i + 1..]
                    .iter()
                    .take_while(|b| b.is_ascii_digit())
                    .count();
                let end = i + 1 + digits;
                if let Some(n) = text[i + 1..end].parse::<u32>().ok().filter(|&n| n > 0) {
                    placeholders.push(Placeholder { n, range: i..end });
                }
                i = end.max(i + 1);
            }
            _ => i += 1,
        }
    }
    Scan {
        placeholders,
        comments,
    }
}

/// Whether `bytes[i]` sits right after an identifier character, so a `$`
/// there is part of a name (`foo$1`) and an `E` before a quote is not a
/// prefix.
fn follows_identifier(bytes: &[u8], i: usize) -> bool {
    i > 0 && is_identifier_byte(bytes[i - 1])
}

fn is_identifier_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// Whether the quote at `i` opens an `E'…'` string, whose backslashes escape.
fn escape_string_prefix(bytes: &[u8], i: usize) -> bool {
    i > 0 && matches!(bytes[i - 1], b'E' | b'e') && !follows_identifier(bytes, i - 1)
}

/// Skip an `E'…'` string: `\x` and `''` both escape.
fn skip_escape_string(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'\'' if bytes.get(i + 1) == Some(&b'\'') => i += 2,
            b'\'' => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Whether the statement's `$n` belong to something other than this run:
/// a `PREPARE … AS …`, or a routine definition, whose SQL-standard body
/// (`RETURN $1 + 1`, `BEGIN ATOMIC`) refers to the routine's own arguments.
fn binds_own_parameters(text: &str) -> bool {
    let first = statement::strip_leading_comments(text)
        .split_whitespace()
        .next()
        .unwrap_or_default();
    first.eq_ignore_ascii_case("PREPARE") || statement::is_routine_definition(text)
}

/// The `$n` placeholders of a statement, in text order (a number may repeat).
pub fn placeholders(text: &str) -> Vec<Placeholder> {
    if binds_own_parameters(text) {
        return Vec::new();
    }
    scan(text).placeholders
}

/// The distinct parameter numbers a statement uses, ascending.
pub fn numbers(text: &str) -> Vec<u32> {
    let mut numbers: Vec<u32> = placeholders(text).into_iter().map(|p| p.n).collect();
    numbers.sort_unstable();
    numbers.dedup();
    numbers
}

/// Read the `@param` and `Parameters:` lines from a statement's comments.
pub fn read_comments(text: &str) -> Comments {
    let mut comments = Comments::default();
    for comment in scan(text).comments {
        for line in text[comment.body].lines() {
            let line = line.trim().trim_start_matches('*').trim_start();
            if let Some(rest) = line.strip_prefix("@param") {
                if let Some((n, declaration)) = parse_declaration(rest) {
                    comments.declared.entry(n).or_insert(declaration);
                }
            } else if let Some(logged) = parse_logged(line) {
                for (n, value) in logged {
                    comments.logged.entry(n).or_insert(value);
                }
            }
        }
    }
    comments
}

/// Parse what follows `@param`: `$n name [type] [= default] [-- description]`.
fn parse_declaration(rest: &str) -> Option<(u32, Declaration)> {
    let rest = rest.trim_start().strip_prefix('$')?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let n = rest[..digits].parse::<u32>().ok().filter(|&n| n > 0)?;
    let rest = &rest[digits..];
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..name_end];
    if name.is_empty() || name.starts_with('=') || name.starts_with("--") {
        return None;
    }
    let rest = &rest[name_end..];
    let (spec, description) = match find_unquoted(rest, "--") {
        Some(at) => (&rest[..at], Some(rest[at + 2..].trim())),
        None => (rest, None),
    };
    let (ty, default) = match find_unquoted(spec, "=") {
        Some(at) => (&spec[..at], parse_sql_value(&spec[at + 1..])),
        None => (spec, None),
    };
    let ty = ty.trim();
    Some((
        n,
        Declaration {
            name: name.to_string(),
            ty: (!ty.is_empty()).then(|| ty.to_string()),
            default,
            description: description.filter(|d| !d.is_empty()).map(str::to_string),
        },
    ))
}

/// The byte offset of `needle` in `text` outside single-quoted literals.
fn find_unquoted(text: &str, needle: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            i = statement::skip_quoted(bytes, i, b'\'');
        } else if bytes[i..].starts_with(needle.as_bytes()) {
            return Some(i);
        } else {
            i += 1;
        }
    }
    None
}

/// An `@param` default: a lone quoted literal is a value, `NULL` is NULL,
/// anything else an expression. Blank is no default.
fn parse_sql_value(text: &str) -> Option<Value> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.eq_ignore_ascii_case("null") {
        return Some(Value::Null);
    }
    if let Some((literal, rest)) = parse_literal(text)
        && rest.trim().is_empty()
    {
        return Some(Value::Text(literal));
    }
    Some(Value::Sql(text.to_string()))
}

/// A quoted literal at the start of `text` (`'…'` with `''` escapes, or
/// `E'…'` with backslash escapes): its value and the text after it.
fn parse_literal(text: &str) -> Option<(String, &str)> {
    let (escapes, body) = if let Some(body) = text.strip_prefix(['E', 'e']) {
        (true, body.strip_prefix('\'')?)
    } else {
        (false, text.strip_prefix('\'')?)
    };
    let mut value = String::new();
    let mut chars = body.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '\'' if body[at + 1..].starts_with('\'') => {
                value.push('\'');
                chars.next();
            }
            '\'' => return Some((value, &body[at + 1..])),
            '\\' if escapes => match chars.next() {
                Some((_, 'n')) => value.push('\n'),
                Some((_, 't')) => value.push('\t'),
                Some((_, 'r')) => value.push('\r'),
                Some((_, other)) => value.push(other),
                None => return None,
            },
            _ => value.push(c),
        }
    }
    None
}

/// Parse a `Parameters:` line as Postgres logs it
/// (`DETAIL:  Parameters: $1 = '2025-06-30', $2 = NULL`), with or without the
/// `DETAIL:` prefix. A parenthesised value is an expression, which is how
/// pg-gui's own log writes one ([`log_notation`]). Returns what parsed before
/// anything malformed; `None` when there is no such line or nothing parsed.
pub fn parse_logged(line: &str) -> Option<BTreeMap<u32, Logged>> {
    let at = line.find("Parameters:")?;
    let mut rest = &line[at + "Parameters:".len()..];
    let mut values = BTreeMap::new();
    while let Some(after_dollar) = rest.trim_start().strip_prefix('$') {
        let digits = after_dollar.bytes().take_while(u8::is_ascii_digit).count();
        let Some(n) = after_dollar[..digits]
            .parse::<u32>()
            .ok()
            .filter(|&n| n > 0)
        else {
            break;
        };
        let Some(value_text) = after_dollar[digits..].trim_start().strip_prefix('=') else {
            break;
        };
        let value_text = value_text.trim_start();
        let (logged, after) = if let Some((text, after)) = parse_literal(value_text) {
            // Postgres puts the ellipsis inside the quotes; accept it after
            // them as well.
            let (truncated, after) = match after.strip_prefix("...") {
                Some(after) => (true, after),
                None => (text.ends_with("..."), after),
            };
            (
                Logged {
                    value: Value::Text(text),
                    truncated,
                },
                after,
            )
        } else if value_text.starts_with('(') {
            let Some(close) = matching_paren(value_text) else {
                break;
            };
            (
                Logged {
                    value: Value::Sql(value_text[1..close].to_string()),
                    truncated: false,
                },
                &value_text[close + 1..],
            )
        } else {
            // A bare value, as drivers and application logs print numbers and
            // booleans: everything up to the next comma. It means what its
            // quoted form would, so `$2 = -1` is the text `-1`.
            let end = value_text.find(',').unwrap_or(value_text.len());
            let bare = value_text[..end].trim_end();
            if bare.is_empty() {
                break;
            }
            let value = if bare.eq_ignore_ascii_case("null") {
                Value::Null
            } else {
                Value::Text(bare.to_string())
            };
            (
                Logged {
                    truncated: bare.ends_with("..."),
                    value,
                },
                &value_text[end..],
            )
        };
        values.entry(n).or_insert(logged);
        match after.trim_start().strip_prefix(',') {
            Some(next) => rest = next,
            None => break,
        }
    }
    (!values.is_empty()).then_some(values)
}

/// The offset of the `)` closing the `(` at the start of `text`, stepping
/// over quoted literals.
fn matching_paren(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0_usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' => {
                i = statement::skip_quoted(bytes, i, bytes[i]);
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The SQL a value is substituted as, cast to `ty` when one is declared.
pub fn literal(value: &Value, ty: Option<&str>) -> String {
    let base = match value {
        Value::Text(text) => quote(text),
        Value::Null => "NULL".to_string(),
        Value::Sql(sql) => format!("({sql})"),
    };
    match ty {
        Some(ty) => format!("{base}::{ty}"),
        None => base,
    }
}

/// A quoted string literal. A backslash forces the `E'…'` form with
/// backslashes doubled, which reads the same under either setting of
/// `standard_conforming_strings`.
fn quote(text: &str) -> String {
    let doubled = text.replace('\'', "''");
    if text.contains('\\') {
        format!("E'{}'", doubled.replace('\\', "\\\\"))
    } else {
        format!("'{doubled}'")
    }
}

/// The values in the server log's notation (`$1 = '…', $2 = NULL,
/// $3 = (…)`), which [`parse_logged`] reads back.
pub fn log_notation(values: &BTreeMap<u32, Value>) -> String {
    let mut out = String::new();
    for (n, value) in values {
        if !out.is_empty() {
            out.push_str(", ");
        }
        let _ = write!(out, "${n} = ");
        match value {
            Value::Text(text) => {
                let _ = write!(out, "'{}'", text.replace('\'', "''"));
            }
            Value::Null => out.push_str("NULL"),
            Value::Sql(sql) => {
                let _ = write!(out, "({sql})");
            }
        }
    }
    out
}

/// One `$n` replaced: where it was and where its literal went.
#[derive(Clone, Debug)]
struct Splice {
    n: u32,
    original: Range<usize>,
    substituted: Range<usize>,
}

/// A statement with its parameters replaced by literals, keeping enough to
/// map an error position back to the text the user wrote.
#[derive(Clone, Debug)]
pub struct Substituted {
    pub sql: String,
    original: String,
    splices: Vec<Splice>,
}

/// Where an error position in the substituted text falls in the original.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Position {
    /// A 1-based character position in the original statement.
    At(usize),
    /// Inside the literal substituted for `$n`.
    InParam(u32),
}

/// Replace every placeholder with its rendered literal from `values`
/// ([`literal`]). `Err(n)` names the first number with no value.
pub fn substitute(text: &str, values: &BTreeMap<u32, String>) -> Result<Substituted, u32> {
    let mut sql = String::with_capacity(text.len());
    let mut splices = Vec::new();
    let mut copied = 0;
    for placeholder in placeholders(text) {
        let value = values.get(&placeholder.n).ok_or(placeholder.n)?;
        sql.push_str(&text[copied..placeholder.range.start]);
        let start = sql.len();
        sql.push_str(value);
        splices.push(Splice {
            n: placeholder.n,
            original: placeholder.range.clone(),
            substituted: start..sql.len(),
        });
        copied = placeholder.range.end;
    }
    sql.push_str(&text[copied..]);
    Ok(Substituted {
        sql,
        original: text.to_string(),
        splices,
    })
}

impl Substituted {
    /// Map a 1-based character position in [`Self::sql`] — what Postgres
    /// reports — back to the original statement.
    pub fn original_position(&self, position: usize) -> Position {
        let byte = self
            .sql
            .char_indices()
            .nth(position.saturating_sub(1))
            .map_or(self.sql.len(), |(at, _)| at);
        let mut original = byte;
        for splice in &self.splices {
            if splice.substituted.contains(&byte) {
                return Position::InParam(splice.n);
            }
            if splice.substituted.end <= byte {
                original = original - splice.substituted.len() + splice.original.len();
            }
        }
        let original = original.min(self.original.len());
        Position::At(self.original[..original].chars().count() + 1)
    }
}

/// A stable hash of a statement's text with comments removed and whitespace
/// collapsed, so reformatting or re-commenting it keeps the key while any
/// real edit changes it. FNV-1a, because `std`'s hasher may change between
/// Rust releases and the key is persisted.
pub fn fingerprint(text: &str) -> u64 {
    let mut stripped = String::with_capacity(text.len());
    let mut copied = 0;
    for comment in scan(text).comments {
        stripped.push_str(&text[copied..comment.full.start]);
        stripped.push(' ');
        copied = comment.full.end;
    }
    stripped.push_str(&text[copied..]);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut first = true;
    for word in stripped.split_whitespace() {
        let separator: &[u8] = if first { b"" } else { b" " };
        first = false;
        for &b in separator.iter().chain(word.as_bytes()) {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

/// The key a parameter's value is remembered under, within its file: a
/// declared parameter by name, so editing the query keeps the value; an
/// undeclared one by statement fingerprint and number, so any edit forgets it.
pub fn memory_key(name: Option<&str>, text: &str, n: u32) -> String {
    match name {
        Some(name) => format!("name:{name}"),
        None => format!("${n}@{:016x}", fingerprint(text)),
    }
}

/// The dialog fields for a statement, pre-filled in precedence order: a
/// logged value, a remembered one (looked up by [`memory_key`]), the
/// declared default.
pub fn fields(text: &str, remembered: impl Fn(&str) -> Option<Value>) -> Vec<Field> {
    let comments = read_comments(text);
    numbers(text)
        .into_iter()
        .map(|n| {
            let declaration = comments.declared.get(&n).cloned();
            let key = memory_key(declaration.as_ref().map(|d| d.name.as_str()), text, n);
            let logged = comments.logged.get(&n);
            let (value, source) = if let Some(logged) = logged {
                (Some(logged.value.clone()), Source::Logged)
            } else if let Some(value) = remembered(&key) {
                (Some(value), Source::Remembered)
            } else if let Some(value) = declaration.as_ref().and_then(|d| d.default.clone()) {
                (Some(value), Source::Default)
            } else {
                (None, Source::Missing)
            };
            Field {
                n,
                declaration,
                value,
                source,
                truncated: logged.is_some_and(|l| l.truncated),
                key,
            }
        })
        .collect()
}

/// Whether a run may go ahead without the dialog: every value is visible in
/// the statement's comments and none was truncated in the log. A remembered
/// value never qualifies, because it is not on screen.
pub fn can_skip_dialog(fields: &[Field]) -> bool {
    fields
        .iter()
        .all(|f| matches!(f.source, Source::Logged | Source::Default) && !f.truncated)
}

/// The values chosen for one statement's parameters: what the run
/// substitutes, logs, and reports errors against.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Binding {
    /// Each number's value, as chosen.
    pub values: BTreeMap<u32, Value>,
    /// Each number's rendered literal ([`literal`]), type cast included.
    literals: BTreeMap<u32, String>,
    /// Each declared number's name, for error messages.
    names: BTreeMap<u32, String>,
}

impl Binding {
    /// Bind `value` to the field's number, cast to its declared type.
    pub fn set(&mut self, field: &Field, value: Value) {
        self.literals.insert(field.n, literal(&value, field.ty()));
        if let Some(declaration) = &field.declaration {
            self.names.insert(field.n, declaration.name.clone());
        }
        self.values.insert(field.n, value);
    }

    /// The binding the pre-filled fields make, when every field has a value;
    /// `None` when one is missing.
    pub fn from_fields(fields: &[Field]) -> Option<Self> {
        let mut binding = Self::default();
        for field in fields {
            binding.set(field, field.value.clone()?);
        }
        Some(binding)
    }

    /// The statement with its parameters replaced. `Err` names a number left
    /// without a value.
    pub fn apply(&self, text: &str) -> Result<Substituted, String> {
        substitute(text, &self.literals).map_err(|n| format!("no value for parameter ${n}"))
    }

    /// The values in log notation ([`log_notation`]).
    pub fn notation(&self) -> String {
        log_notation(&self.values)
    }

    /// Rewrite the `At character N` line [`crate::db::describe`] ends an
    /// error with, which counts into the substituted text, so it points into
    /// the statement as written — or names the parameter whose literal the
    /// position falls in.
    pub fn remap_error(&self, substituted: &Substituted, error: &str) -> String {
        const MARK: &str = "At character ";
        let Some(line_start) = error
            .rfind(MARK)
            .filter(|&at| at == 0 || error[..at].ends_with('\n'))
        else {
            return error.to_string();
        };
        let digits_start = line_start + MARK.len();
        let digits_end = error[digits_start..]
            .find(|c: char| !c.is_ascii_digit())
            .map_or(error.len(), |len| digits_start + len);
        let Ok(position) = error[digits_start..digits_end].parse::<usize>() else {
            return error.to_string();
        };
        let replacement = match substituted.original_position(position) {
            Position::At(position) => format!("{MARK}{position}"),
            Position::InParam(n) => match self.names.get(&n) {
                Some(name) => format!("In parameter ${n} ({name})"),
                None => format!("In parameter ${n}"),
            },
        };
        format!(
            "{}{replacement}{}",
            &error[..line_start],
            &error[digits_end..]
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ns(text: &str) -> Vec<u32> {
        numbers(text)
    }

    #[test]
    fn finds_placeholders_outside_quotes_and_comments() {
        let sql = "SELECT $1, '$2', \"$3\", E'\\'$4', $$ $5 $$, $tag$ $6 $tag$ -- $7\n/* $8 */ FROM t WHERE a = $10";
        assert_eq!(ns(sql), vec![1, 10]);
    }

    #[test]
    fn identifier_dollars_and_casts_are_not_parameters() {
        assert_eq!(ns("SELECT foo$1, $2::int, x$y$ FROM t"), vec![2]);
        assert_eq!(ns("SELECT $0, $ FROM t"), Vec::<u32>::new());
    }

    #[test]
    fn repeated_and_gapped_numbers() {
        let sql = "SELECT $3 WHERE a = $1 OR b = $3";
        assert_eq!(ns(sql), vec![1, 3]);
        assert_eq!(placeholders(sql).len(), 3);
    }

    #[test]
    fn prepare_and_routines_keep_their_own_parameters() {
        assert_eq!(ns("PREPARE p(int) AS SELECT $1"), Vec::<u32>::new());
        assert_eq!(
            ns("-- doc\nCREATE OR REPLACE FUNCTION f(int) RETURNS int RETURN $1 + 1"),
            Vec::<u32>::new()
        );
        assert_eq!(
            ns("CREATE PROCEDURE p(int) BEGIN ATOMIC SELECT $1; END"),
            Vec::<u32>::new()
        );
        assert_eq!(ns("EXECUTE p($1)"), vec![1]);
    }

    #[test]
    fn reads_param_declarations() {
        let sql = "-- @param $1 status = 'shipped'\n\
                   -- @param $2 since timestamp with time zone -- lower bound\n\
                   /*\n * @param $3 lim int = current_date - 7 -- max rows\n */\n\
                   -- @param $4 nothing = NULL\n\
                   -- @param $1 dup\n\
                   SELECT $1, $2, $3, $4";
        let c = read_comments(sql);
        assert_eq!(
            c.declared[&1],
            Declaration {
                name: "status".into(),
                ty: None,
                default: Some(Value::Text("shipped".into())),
                description: None,
            }
        );
        assert_eq!(
            c.declared[&2],
            Declaration {
                name: "since".into(),
                ty: Some("timestamp with time zone".into()),
                default: None,
                description: Some("lower bound".into()),
            }
        );
        assert_eq!(c.declared[&3].ty.as_deref(), Some("int"));
        assert_eq!(
            c.declared[&3].default,
            Some(Value::Sql("current_date - 7".into()))
        );
        assert_eq!(c.declared[&3].description.as_deref(), Some("max rows"));
        assert_eq!(c.declared[&4].default, Some(Value::Null));
    }

    #[test]
    fn default_literal_may_hold_comment_marks_and_equals() {
        let (_, d) = parse_declaration(" $1 s = 'a--b=c' -- note").unwrap();
        assert_eq!(d.default, Some(Value::Text("a--b=c".into())));
        assert_eq!(d.description.as_deref(), Some("note"));
    }

    #[test]
    fn malformed_declarations_are_ignored() {
        assert!(parse_declaration(" status = 'x'").is_none());
        assert!(parse_declaration(" $1").is_none());
        assert!(parse_declaration(" $1x name").is_none());
        assert!(parse_declaration(" $1 = 'x'").is_none());
    }

    #[test]
    fn parses_the_server_log_line() {
        let line = "2025-07-01 10:00:00 UTC [123] DETAIL:  Parameters: $1 = '2025-06-30', \
                    $2 = NULL, $9 = '2025-06-30 00:00:00', $10 = 'it''s'";
        let v = parse_logged(line).unwrap();
        assert_eq!(v[&1].value, Value::Text("2025-06-30".into()));
        assert_eq!(v[&2].value, Value::Null);
        assert_eq!(v[&9].value, Value::Text("2025-06-30 00:00:00".into()));
        assert_eq!(v[&10].value, Value::Text("it's".into()));
        assert!(v.values().all(|l| !l.truncated));
    }

    #[test]
    fn parses_unquoted_log_values() {
        let line = "-- Parameters:  $1 = false, $2 = -1, $3 = 30, $4 = false, $5 = 1103, \
                    $6 = 24830384725, $7 = 10427435251, $8 = null, $9 = 'quoted', $10 = nullable";
        let v = parse_logged(line).unwrap();
        let text = |s: &str| Value::Text(s.into());
        assert_eq!(v[&1].value, text("false"));
        assert_eq!(v[&2].value, text("-1"));
        assert_eq!(v[&3].value, text("30"));
        assert_eq!(v[&4].value, text("false"));
        assert_eq!(v[&5].value, text("1103"));
        assert_eq!(v[&6].value, text("24830384725"));
        assert_eq!(v[&7].value, text("10427435251"));
        assert_eq!(v[&8].value, Value::Null);
        assert_eq!(v[&9].value, text("quoted"));
        assert_eq!(v[&10].value, text("nullable"));
        assert!(v.values().all(|l| !l.truncated));

        let sql = "-- Parameters:  $1 = false, $2 = -1\nSELECT $1, $2";
        let c = read_comments(sql);
        assert_eq!(c.logged[&1].value, text("false"));
        assert_eq!(c.logged[&2].value, text("-1"));
    }

    #[test]
    fn flags_truncated_log_values() {
        let v = parse_logged("Parameters: $1 = 'abcdef...', $2 = 'xy'...").unwrap();
        assert!(v[&1].truncated);
        assert_eq!(v[&1].value, Value::Text("abcdef...".into()));
        assert!(v[&2].truncated);
    }

    #[test]
    fn log_notation_round_trips() {
        let values = BTreeMap::from([
            (1, Value::Text("it's".into())),
            (2, Value::Null),
            (3, Value::Sql("current_date - (7)".into())),
        ]);
        let line = format!("Parameters: {}", log_notation(&values));
        let back: BTreeMap<u32, Value> = parse_logged(&line)
            .unwrap()
            .into_iter()
            .map(|(n, l)| (n, l.value))
            .collect();
        assert_eq!(back, values);
    }

    #[test]
    fn logged_values_in_comments() {
        let sql = "-- Parameters: $1 = 'a', $2 = 'b'\n-- Parameters: $1 = 'ignored'\nSELECT $1, $2";
        let c = read_comments(sql);
        assert_eq!(c.logged[&1].value, Value::Text("a".into()));
        assert_eq!(c.logged[&2].value, Value::Text("b".into()));
    }

    #[test]
    fn literals() {
        assert_eq!(literal(&Value::Text("it's".into()), None), "'it''s'");
        assert_eq!(literal(&Value::Text("a\\b'c".into()), None), "E'a\\\\b''c'");
        assert_eq!(literal(&Value::Text("5".into()), Some("int")), "'5'::int");
        assert_eq!(literal(&Value::Null, Some("date")), "NULL::date");
        assert_eq!(
            literal(&Value::Sql("current_date - 7".into()), None),
            "(current_date - 7)"
        );
    }

    #[test]
    fn substitutes_and_reports_missing() {
        let sql = "SELECT $1, $2, $1";
        let values = BTreeMap::from([(1, "'a'".to_string()), (2, "NULL".to_string())]);
        assert_eq!(
            substitute(sql, &values).unwrap().sql,
            "SELECT 'a', NULL, 'a'"
        );
        let partial = BTreeMap::from([(1, "'a'".to_string())]);
        assert_eq!(substitute(sql, &partial).unwrap_err(), 2);
    }

    #[test]
    fn maps_error_positions_back() {
        // Original: "SELECT $1 + x FROM ŧ WHERE $2 = y"
        let sql = "SELECT $1 + x FROM ŧ WHERE $2 = y";
        let values = BTreeMap::from([(1, "'long value'".to_string()), (2, "1".to_string())]);
        let s = substitute(sql, &values).unwrap();
        assert_eq!(s.sql, "SELECT 'long value' + x FROM ŧ WHERE 1 = y");
        let char_pos =
            |text: &str, needle: &str| text[..text.find(needle).unwrap()].chars().count() + 1;
        // Before any parameter: unchanged.
        assert_eq!(s.original_position(1), Position::At(1));
        // Inside a substituted literal.
        assert_eq!(
            s.original_position(char_pos(&s.sql, "long")),
            Position::InParam(1)
        );
        // After both, across a multi-byte character.
        assert_eq!(
            s.original_position(char_pos(&s.sql, "= y")),
            Position::At(char_pos(sql, "= y"))
        );
        assert_eq!(
            s.original_position(char_pos(&s.sql, "x FROM")),
            Position::At(char_pos(sql, "x FROM"))
        );
    }

    #[test]
    fn fingerprint_ignores_comments_and_whitespace() {
        let a = fingerprint("SELECT *\n  FROM t -- note\nWHERE a = $1");
        let b = fingerprint("/* x */ SELECT * FROM t WHERE a = $1");
        assert_eq!(a, b);
        assert_ne!(a, fingerprint("SELECT * FROM t WHERE b = $1"));
        assert_eq!(memory_key(Some("status"), "x", 1), "name:status");
        assert!(memory_key(None, "SELECT $1", 1).starts_with("$1@"));
    }

    #[test]
    fn field_precedence_and_skip() {
        let sql = "-- @param $1 status = 'shipped'\n\
                   -- @param $2 since\n\
                   -- Parameters: $3 = 'x'\n\
                   SELECT $1, $2, $3";
        let remembered = |key: &str| (key == "name:since").then(|| Value::Text("2025".into()));
        let f = fields(sql, remembered);
        assert_eq!(f.len(), 3);
        assert_eq!(f[0].source, Source::Default);
        assert_eq!(f[0].label(), "status");
        assert_eq!(f[1].source, Source::Remembered);
        assert_eq!(f[2].source, Source::Logged);
        assert_eq!(f[2].label(), "$3");
        // A remembered value is not on screen, so the dialog shows.
        assert!(!can_skip_dialog(&f));
        // A remembered value overrides a default, and still blocks the skip.
        let over = fields(sql, |key| {
            (key == "name:status" || key == "name:since").then_some(Value::Null)
        });
        assert_eq!(over[0].source, Source::Remembered);
        assert!(!can_skip_dialog(&over));
        // A logged value beats a remembered one.
        let logged = "-- Parameters: $1 = 'a'\nSELECT $1";
        let f = fields(logged, |_| Some(Value::Null));
        assert_eq!(f[0].source, Source::Logged);
        assert!(can_skip_dialog(&f));
    }

    #[test]
    fn truncated_or_missing_blocks_the_skip() {
        assert!(!can_skip_dialog(&fields(
            "-- Parameters: $1 = 'ab...'\nSELECT $1",
            |_| None
        )));
        assert!(!can_skip_dialog(&fields("SELECT $1", |_| None)));
        assert!(can_skip_dialog(&fields("SELECT 1", |_| None)));
    }

    #[test]
    fn binding_applies_logs_and_remaps_errors() {
        let sql = "-- @param $1 since date\nSELECT * FROM t WHERE d >= $1 AND x = $2";
        let fields = fields(sql, |_| None);
        let mut binding = Binding::default();
        binding.set(&fields[0], Value::Text("2025-13-01".into()));
        binding.set(&fields[1], Value::Null);
        let substituted = binding.apply(sql).unwrap();
        assert!(
            substituted
                .sql
                .ends_with("d >= '2025-13-01'::date AND x = NULL")
        );
        assert_eq!(binding.notation(), "$1 = '2025-13-01', $2 = NULL");

        let inside = substituted.sql.find("2025").unwrap() + 1;
        let error = format!("ERROR: bad date (SQLSTATE 22008)\nAt character {inside}");
        assert_eq!(
            binding.remap_error(&substituted, &error),
            "ERROR: bad date (SQLSTATE 22008)\nIn parameter $1 (since)"
        );
        let at_x = substituted.sql.find("x =").unwrap() + 1;
        let error = format!("ERROR: no x\nAt character {at_x}");
        assert_eq!(
            binding.remap_error(&substituted, &error),
            format!("ERROR: no x\nAt character {}", sql.find("x =").unwrap() + 1)
        );
        assert_eq!(
            binding.remap_error(&substituted, "ERROR: plain"),
            "ERROR: plain"
        );

        assert!(Binding::default().apply("SELECT $1").is_err());
        assert!(Binding::from_fields(&fields).is_none());
    }
}
