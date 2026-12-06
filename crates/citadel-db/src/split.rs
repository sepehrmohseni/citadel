//! Splits a script into statements and classifies each one, without a server round trip.
//!
//! The lexer knows each dialect's quoting: PostgreSQL's `''` and `E'\''` strings, `"quoted"`
//! identifiers, `$tag$ … $tag$` bodies and nested `/* */` comments; MySQL's backslash escapes,
//! backtick identifiers, `#` comments, `-- ` comments (which need a space after the dashes) and the
//! client-side `DELIMITER` command that scripts use around stored routines. A `;` inside any of
//! those never ends a statement.
//!
//! Classification is deliberately conservative: when in doubt a statement counts as a write, so a
//! read-only connection refuses it and a production connection asks before running it.

use serde::Serialize;

use crate::Engine;

/// What a statement does, as far as its text tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Returns rows and changes nothing: SELECT, VALUES, TABLE, SHOW, EXPLAIN, DESCRIBE.
    Query,
    /// Changes data: INSERT, UPDATE, DELETE, MERGE, COPY, CALL, DO, a WITH that modifies.
    Write,
    /// Changes structure or permissions: CREATE, ALTER, DROP, TRUNCATE, GRANT, VACUUM.
    Schema,
    /// BEGIN, COMMIT, ROLLBACK, SAVEPOINT.
    Transaction,
    /// SET, RESET, USE, LISTEN, PREPARE, cursor commands.
    Session,
    /// Anything else; treated like a write.
    Other,
}

/// How a statement changes the session's transaction, as far as its text tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TxEffect {
    None,
    Begin,
    End,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Statement {
    /// Byte offset of the statement's first character in the script.
    pub start: usize,
    /// Byte offset just past its last character, before the delimiter.
    pub end: usize,
    /// The statement as sent to the server.
    pub text: String,
    pub kind: Kind,
    /// Why running it needs a second thought, when it does: it drops objects or touches every row.
    pub danger: Option<String>,
    pub tx: TxEffect,
}

impl Statement {
    /// Whether the statement can be stopped part-way through without losing anything: it only
    /// reads, so cutting it off after enough rows is safe.
    pub fn is_read(&self) -> bool {
        self.kind == Kind::Query
    }

    /// Whether a read-only connection may run it.
    pub fn read_only_ok(&self) -> bool {
        match self.kind {
            Kind::Query => true,
            // Starting or ending a transaction is harmless, unless it asks for write access.
            Kind::Transaction => !self.upper().contains("READ WRITE"),
            // Switching database; everything else (SET in particular) could lift read-only mode.
            Kind::Session => self.first_word() == "USE",
            _ => false,
        }
    }

    fn upper(&self) -> String {
        self.text.to_ascii_uppercase()
    }

    fn first_word(&self) -> String {
        self.text
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .find(|w| !w.is_empty())
            .unwrap_or_default()
            .to_ascii_uppercase()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    /// A bare word, upper-cased.
    Word(String),
    /// A single punctuation character outside any quote.
    Punct(char),
    /// A string, quoted identifier, dollar-quoted body or number: opaque to classification.
    Opaque,
}

#[derive(Clone, Debug)]
struct Token {
    tok: Tok,
    start: usize,
    end: usize,
    depth: u32,
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn is_ident_char(c: char, engine: Engine) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$' || (engine == Engine::Mysql && c == '@')
}

struct Lexer<'a> {
    src: &'a str,
    pos: usize,
    engine: Engine,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str, engine: Engine) -> Self {
        Self {
            src,
            pos: 0,
            engine,
        }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.rest().chars().nth(n)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    /// Skips whitespace and comments. MySQL executable comments (`/*! … */`) are not skipped:
    /// the server runs their contents, so the lexer reads into them instead.
    fn skip_trivia(&mut self) {
        loop {
            let Some(c) = self.peek() else { return };
            if c.is_whitespace() {
                self.bump();
            } else if (self.rest().starts_with("--") && self.dash_comment())
                || (c == '#' && self.engine == Engine::Mysql)
            {
                self.line_comment();
            } else if self.rest().starts_with("/*")
                && !(self.engine == Engine::Mysql && self.rest().starts_with("/*!"))
            {
                self.block_comment();
            } else if self.engine == Engine::Mysql && self.rest().starts_with("/*!") {
                // Enter the executable comment: drop the marker and its version number.
                self.pos += 3;
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.bump();
                }
            } else if self.engine == Engine::Mysql && self.rest().starts_with("*/") {
                // The end of an executable comment entered above.
                self.pos += 2;
            } else {
                return;
            }
        }
    }

    /// `--` starts a comment in PostgreSQL always, and in MySQL only when followed by whitespace,
    /// a control character or the end of the input (`1--1` is arithmetic there).
    fn dash_comment(&self) -> bool {
        match self.engine {
            Engine::Postgres => true,
            Engine::Mysql => self
                .peek_at(2)
                .is_none_or(|c| c.is_whitespace() || c.is_control()),
        }
    }

    fn line_comment(&mut self) {
        while let Some(c) = self.bump() {
            if c == '\n' {
                return;
            }
        }
    }

    fn block_comment(&mut self) {
        self.pos += 2;
        let mut depth = 1u32;
        while depth > 0 {
            if self.rest().starts_with("*/") {
                self.pos += 2;
                depth -= 1;
            } else if self.engine == Engine::Postgres && self.rest().starts_with("/*") {
                // PostgreSQL comments nest; MySQL's do not.
                self.pos += 2;
                depth += 1;
            } else if self.bump().is_none() {
                return;
            }
        }
    }

    /// Reads a quoted run that ends at `quote`. A doubled quote is an escaped quote; with
    /// `backslash`, a backslash escapes the next character.
    fn quoted(&mut self, quote: char, backslash: bool) {
        self.bump();
        while let Some(c) = self.bump() {
            if backslash && c == '\\' {
                self.bump();
            } else if c == quote {
                if self.peek() == Some(quote) {
                    self.bump();
                } else {
                    return;
                }
            }
        }
    }

    /// At a `$`: reads a PostgreSQL dollar-quoted body if one starts here.
    fn dollar(&mut self) -> bool {
        let rest = self.rest();
        let tag_len = rest[1..]
            .char_indices()
            .take_while(|&(i, c)| {
                if i == 0 {
                    is_ident_start(c)
                } else {
                    c.is_alphanumeric() || c == '_'
                }
            })
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        if !rest[1 + tag_len..].starts_with('$') {
            return false;
        }
        let tag = &rest[..tag_len + 2];
        let body = &rest[tag.len()..];
        match body.find(tag) {
            Some(at) => self.pos += tag.len() + at + tag.len(),
            None => self.pos = self.src.len(),
        }
        true
    }

    /// Reads the next token after trivia, or `None` at the end.
    fn next(&mut self, depth: &mut u32) -> Option<Token> {
        self.skip_trivia();
        let start = self.pos;
        let c = self.peek()?;
        let prev = self.src[..start].chars().next_back();
        let tok = match c {
            '\'' => {
                // E'…' (PostgreSQL) allows backslash escapes; MySQL strings always do.
                let escaped = self.engine == Engine::Mysql
                    || matches!(prev, Some('e' | 'E'))
                        && self.src[..start - 1]
                            .chars()
                            .next_back()
                            .is_none_or(|p| !is_ident_char(p, self.engine));
                self.quoted('\'', escaped);
                Tok::Opaque
            }
            '"' => {
                self.quoted('"', self.engine == Engine::Mysql);
                Tok::Opaque
            }
            '`' if self.engine == Engine::Mysql => {
                self.quoted('`', false);
                Tok::Opaque
            }
            '$' if self.engine == Engine::Postgres
                && prev.is_none_or(|p| !is_ident_char(p, self.engine))
                && self.dollar() =>
            {
                Tok::Opaque
            }
            c if is_ident_start(c) => {
                // Prefixed strings such as E'…', B'…', X'…' and N'…' end the word at the quote,
                // so the quote is read as its own token next time.
                while self.peek().is_some_and(|c| is_ident_char(c, self.engine)) {
                    self.bump();
                }
                Tok::Word(self.src[start..self.pos].to_ascii_uppercase())
            }
            c if c.is_ascii_digit() => {
                while self
                    .peek()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
                {
                    self.bump();
                }
                Tok::Opaque
            }
            _ => {
                self.bump();
                Tok::Punct(c)
            }
        };
        let token_depth = *depth;
        match tok {
            Tok::Punct('(') => *depth += 1,
            Tok::Punct(')') => *depth = depth.saturating_sub(1),
            _ => {}
        }
        Some(Token {
            tok,
            start,
            end: self.pos,
            depth: token_depth,
        })
    }
}

/// Splits `script` into statements, in order. Empty statements (only whitespace and comments)
/// are dropped, and so are MySQL `DELIMITER` lines, which only change how the script is split.
pub fn split(engine: Engine, script: &str) -> Vec<Statement> {
    let mut out = Vec::new();
    let mut lx = Lexer::new(script, engine);
    let mut delimiter = String::from(";");
    let mut tokens: Vec<Token> = Vec::new();
    let mut depth = 0u32;
    loop {
        lx.skip_trivia();
        if engine == Engine::Mysql
            && tokens.is_empty()
            && let Some(new) = delimiter_line(&mut lx)
        {
            delimiter = new;
            continue;
        }
        if delimiter != ";" && lx.rest().starts_with(delimiter.as_str()) {
            finish(engine, script, &mut tokens, &mut out);
            lx.pos += delimiter.len();
            depth = 0;
            continue;
        }
        let Some(tok) = lx.next(&mut depth) else {
            break;
        };
        if delimiter == ";" && tok.tok == Tok::Punct(';') {
            finish(engine, script, &mut tokens, &mut out);
            depth = 0;
            continue;
        }
        tokens.push(tok);
    }
    finish(engine, script, &mut tokens, &mut out);
    out
}

/// Reads a MySQL `DELIMITER x` line at the lexer's position, returning the new delimiter.
fn delimiter_line(lx: &mut Lexer<'_>) -> Option<String> {
    let rest = lx.rest();
    let word = rest.get(..9)?;
    if !word.eq_ignore_ascii_case("delimiter") || !rest[9..].starts_with([' ', '\t']) {
        return None;
    }
    // Only at the start of a line.
    if lx.src[..lx.pos]
        .chars()
        .rev()
        .take_while(|&c| c != '\n')
        .any(|c| !c.is_whitespace())
    {
        return None;
    }
    let line_end = rest.find('\n').unwrap_or(rest.len());
    let value = rest[9..line_end].trim();
    let value = value.split_whitespace().next().unwrap_or("");
    lx.pos += line_end;
    if value.is_empty() || value.contains('\\') {
        return None;
    }
    Some(value.to_owned())
}

fn finish(engine: Engine, script: &str, tokens: &mut Vec<Token>, out: &mut Vec<Statement>) {
    let toks = std::mem::take(tokens);
    let (Some(first), Some(last)) = (toks.first(), toks.last()) else {
        return;
    };
    let mut end = last.end;
    // A trailing `*/` closing a MySQL executable comment belongs to the statement.
    if engine == Engine::Mysql && script[end..].trim_start().starts_with("*/") {
        let skipped = script[end..].len() - script[end..].trim_start().len();
        end += skipped + 2;
    }
    let mut start = first.start;
    // Executable comments that open the statement are part of it too.
    if engine == Engine::Mysql
        && let Some(open) = script[..start].rfind("/*!")
        && script[open..start]
            .chars()
            .skip(3)
            .all(|c| c.is_ascii_digit() || c.is_whitespace())
    {
        start = open;
    }
    let text = script[start..end].to_owned();
    let (kind, tx) = classify(&toks);
    let danger = danger(kind, &toks);
    out.push(Statement {
        start,
        end,
        text,
        kind,
        danger,
        tx,
    });
}

fn words(toks: &[Token]) -> impl Iterator<Item = (usize, &str, u32)> {
    toks.iter().enumerate().filter_map(|(i, t)| match &t.tok {
        Tok::Word(w) => Some((i, w.as_str(), t.depth)),
        _ => None,
    })
}

fn word_at(toks: &[Token], i: usize) -> Option<&str> {
    match toks.get(i).map(|t| &t.tok) {
        Some(Tok::Word(w)) => Some(w),
        _ => None,
    }
}

/// The first word of the statement, past any opening parentheses: `(SELECT 1) UNION …`.
fn head(toks: &[Token]) -> Option<(usize, &str)> {
    let i = toks.iter().position(|t| t.tok != Tok::Punct('('))?;
    word_at(toks, i).map(|w| (i, w))
}

fn classify(toks: &[Token]) -> (Kind, TxEffect) {
    let Some((at, first)) = head(toks) else {
        return (Kind::Other, TxEffect::None);
    };
    let next = word_at(toks, at + 1).unwrap_or("");
    let kind = match first {
        "SELECT" => {
            // SELECT … INTO creates a table (PostgreSQL) or writes a file or variable (MySQL).
            if words(toks).any(|(_, w, d)| d == toks[at].depth && w == "INTO") {
                Kind::Write
            } else {
                Kind::Query
            }
        }
        "VALUES" | "TABLE" | "SHOW" | "DESCRIBE" | "DESC" | "HELP" => Kind::Query,
        "EXPLAIN" => explain(toks, at),
        "WITH" => {
            if modifies(toks) {
                Kind::Write
            } else {
                Kind::Query
            }
        }
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "REPLACE" | "UPSERT" | "COPY" | "CALL"
        | "DO" | "LOAD" | "HANDLER" | "IMPORT" | "EXECUTE" | "EXEC" => Kind::Write,
        "CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "RENAME" | "COMMENT" | "GRANT" | "REVOKE"
        | "REINDEX" | "CLUSTER" | "VACUUM" | "ANALYZE" | "ANALYSE" | "REFRESH" | "SECURITY"
        | "OPTIMIZE" | "REPAIR" | "FLUSH" | "PURGE" | "INSTALL" | "UNINSTALL" | "CHECKPOINT"
        | "REASSIGN" => Kind::Schema,
        "BEGIN" | "COMMIT" | "ROLLBACK" | "END" | "ABORT" | "SAVEPOINT" | "RELEASE" | "XA" => {
            Kind::Transaction
        }
        "START" if next == "TRANSACTION" => Kind::Transaction,
        "PREPARE" if next == "TRANSACTION" => Kind::Transaction,
        "SET" | "RESET" | "USE" | "DISCARD" | "LISTEN" | "UNLISTEN" | "NOTIFY" | "DECLARE"
        | "FETCH" | "MOVE" | "CLOSE" | "PREPARE" | "DEALLOCATE" | "LOCK" | "UNLOCK" => {
            Kind::Session
        }
        _ => Kind::Other,
    };
    (kind, tx_effect(first, next, toks, at))
}

/// EXPLAIN only reads, unless it is EXPLAIN ANALYZE, which runs the statement it explains.
fn explain(toks: &[Token], at: usize) -> Kind {
    let mut i = at + 1;
    let mut analyze = false;
    // EXPLAIN (ANALYZE, BUFFERS) … in PostgreSQL; EXPLAIN ANALYZE … in both.
    if toks.get(i).map(|t| &t.tok) == Some(&Tok::Punct('(')) {
        let open = toks[i].depth;
        while let Some(t) = toks.get(i) {
            if let Tok::Word(w) = &t.tok
                && (w == "ANALYZE" || w == "ANALYSE")
            {
                analyze = true;
            }
            if t.tok == Tok::Punct(')') && t.depth == open + 1 {
                i += 1;
                break;
            }
            i += 1;
        }
    }
    while let Some(w) = word_at(toks, i) {
        match w {
            "ANALYZE" | "ANALYSE" => analyze = true,
            "VERBOSE" | "EXTENDED" | "PARTITIONS" | "FORMAT" | "QUERY" | "PLAN" | "FOR" => {}
            _ => break,
        }
        i += 1;
    }
    // EXPLAIN FORMAT=JSON …: skip the `=` and the format name.
    while toks.get(i).map(|t| &t.tok) == Some(&Tok::Punct('=')) {
        i += 2;
    }
    if !analyze {
        return Kind::Query;
    }
    let (inner, _) = classify(&toks[i.min(toks.len())..]);
    match inner {
        Kind::Query => Kind::Query,
        _ => Kind::Write,
    }
}

/// Whether a WITH statement modifies data, in its CTEs or its main statement.
fn modifies(toks: &[Token]) -> bool {
    words(toks).any(|(i, w, _)| {
        matches!(w, "INSERT" | "UPDATE" | "DELETE" | "MERGE")
            && !matches!(
                i.checked_sub(1).and_then(|p| word_at(toks, p)),
                Some("FOR" | "ON" | "NO" | "KEY")
            )
    })
}

fn tx_effect(first: &str, next: &str, toks: &[Token], at: usize) -> TxEffect {
    match first {
        "BEGIN" => TxEffect::Begin,
        "START" if next == "TRANSACTION" => TxEffect::Begin,
        "COMMIT" | "END" => {
            // COMMIT AND CHAIN starts the next transaction straight away.
            if words(toks).any(|(_, w, _)| w == "CHAIN") && !words(toks).any(|(_, w, _)| w == "NO")
            {
                TxEffect::None
            } else {
                TxEffect::End
            }
        }
        "ABORT" => TxEffect::End,
        // ROLLBACK TO [SAVEPOINT] x stays in the transaction.
        "ROLLBACK" => {
            if word_at(toks, at + 1) == Some("TO")
                || word_at(toks, at + 2) == Some("TO")
                || words(toks).any(|(_, w, _)| w == "CHAIN")
                    && !words(toks).any(|(_, w, _)| w == "NO")
            {
                TxEffect::None
            } else {
                TxEffect::End
            }
        }
        "PREPARE" if next == "TRANSACTION" => TxEffect::End,
        _ => TxEffect::None,
    }
}

fn danger(kind: Kind, toks: &[Token]) -> Option<String> {
    let (at, first) = head(toks)?;
    let depth = toks[at].depth;
    let top_where = || words(toks).any(|(i, w, d)| d == depth && i > at && w == "WHERE");
    match (kind, first) {
        (Kind::Schema, "DROP") => {
            let what = word_at(toks, at + 1)
                .unwrap_or("OBJECT")
                .to_ascii_lowercase();
            let article = if what.starts_with(['a', 'e', 'i', 'o', 'u']) {
                "an"
            } else {
                "a"
            };
            Some(format!("drops {article} {what}"))
        }
        (Kind::Schema, "TRUNCATE") => Some("removes every row".to_owned()),
        (Kind::Write, "DELETE") if !top_where() => Some("deletes every row".to_owned()),
        (Kind::Write, "UPDATE") if !top_where() => Some("changes every row".to_owned()),
        (Kind::Schema, "ALTER")
            if words(toks).any(|(i, w, d)| d == depth && i > at && w == "DROP") =>
        {
            Some("drops part of an object".to_owned())
        }
        _ => None,
    }
}

/// The statement containing byte offset `at` of `script`, or the one just before it when `at` sits
/// between statements: what "run statement at cursor" runs.
pub fn at_cursor(statements: &[Statement], at: usize) -> Option<&Statement> {
    statements
        .iter()
        .find(|s| s.start <= at && at <= s.end)
        .or_else(|| statements.iter().rev().find(|s| s.end <= at))
        .or_else(|| statements.first())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(engine: Engine, script: &str) -> Vec<String> {
        split(engine, script).into_iter().map(|s| s.text).collect()
    }

    fn kind(engine: Engine, sql: &str) -> Kind {
        split(engine, sql).first().map_or(Kind::Other, |s| s.kind)
    }

    #[test]
    fn splits_on_semicolons_outside_quotes() {
        assert_eq!(
            texts(
                Engine::Postgres,
                "select 1; select 'a;b';\nselect \"x;y\" from t ;  "
            ),
            ["select 1", "select 'a;b'", "select \"x;y\" from t"]
        );
    }

    #[test]
    fn keeps_offsets_into_the_script() {
        let script = "  select 1;\n\n  insert into t values (2);";
        let st = split(Engine::Postgres, script);
        assert_eq!(st.len(), 2);
        assert_eq!(&script[st[0].start..st[0].end], "select 1");
        assert_eq!(&script[st[1].start..st[1].end], "insert into t values (2)");
    }

    #[test]
    fn postgres_quoting() {
        let script = "select 'it''s; fine'; select E'a\\';b'; select $$ ; $$; \
                      select $fn$ begin; return 1; end $fn$; select \"a\"\"; b\"";
        assert_eq!(
            texts(Engine::Postgres, script),
            [
                "select 'it''s; fine'",
                "select E'a\\';b'",
                "select $$ ; $$",
                "select $fn$ begin; return 1; end $fn$",
                "select \"a\"\"; b\""
            ]
        );
    }

    #[test]
    fn postgres_backslash_is_literal_in_standard_strings() {
        // 'a\' is a complete string with standard_conforming_strings on (the default).
        assert_eq!(
            texts(Engine::Postgres, "select 'a\\'; select 2"),
            ["select 'a\\'", "select 2"]
        );
    }

    #[test]
    fn postgres_positional_parameters_are_not_dollar_quotes() {
        assert_eq!(
            texts(
                Engine::Postgres,
                "prepare p as select $1; execute p(1); select a$b$ from t"
            ),
            [
                "prepare p as select $1",
                "execute p(1)",
                "select a$b$ from t"
            ]
        );
    }

    #[test]
    fn postgres_comments_nest() {
        assert_eq!(
            texts(
                Engine::Postgres,
                "/* a /* b; */ c; */ select 1; -- x; y\nselect 2"
            ),
            ["select 1", "select 2"]
        );
    }

    #[test]
    fn comment_only_statements_are_dropped() {
        assert!(texts(Engine::Postgres, "-- nothing\n/* here */ ;;").is_empty());
        assert!(split(Engine::Postgres, "").is_empty());
    }

    #[test]
    fn unterminated_quotes_swallow_the_rest() {
        assert_eq!(
            texts(Engine::Postgres, "select 'oops; select 2"),
            ["select 'oops; select 2"]
        );
        assert_eq!(
            texts(Engine::Postgres, "select $x$ open; select 2"),
            ["select $x$ open; select 2"]
        );
    }

    #[test]
    fn mysql_quoting_and_comments() {
        let script =
            "select 'a\\';b'; select \"c;d\"; select `e;f`; # x;\nselect 1--1; select 2 -- c;\n;";
        assert_eq!(
            texts(Engine::Mysql, script),
            [
                "select 'a\\';b'",
                "select \"c;d\"",
                "select `e;f`",
                "select 1--1",
                "select 2"
            ]
        );
    }

    #[test]
    fn mysql_comments_do_not_nest() {
        assert_eq!(
            texts(Engine::Mysql, "/* a /* b */ select 1; select 2"),
            ["select 1", "select 2"]
        );
    }

    #[test]
    fn mysql_delimiter_wraps_routines() {
        let script = "DELIMITER //\nCREATE PROCEDURE p()\nBEGIN\n  SELECT 1;\n  SELECT 2;\nEND//\nDELIMITER ;\nCALL p();";
        let st = split(Engine::Mysql, script);
        assert_eq!(st.len(), 2);
        assert_eq!(
            st[0].text,
            "CREATE PROCEDURE p()\nBEGIN\n  SELECT 1;\n  SELECT 2;\nEND"
        );
        assert_eq!(st[0].kind, Kind::Schema);
        assert_eq!(st[1].text, "CALL p()");
    }

    #[test]
    fn delimiter_is_only_a_command_at_line_start_in_mysql() {
        assert_eq!(
            texts(
                Engine::Mysql,
                "select 'DELIMITER //'; select delimiter from t"
            ),
            ["select 'DELIMITER //'", "select delimiter from t"]
        );
        assert_eq!(
            texts(Engine::Postgres, "DELIMITER //\nselect 1"),
            ["DELIMITER //\nselect 1"]
        );
    }

    #[test]
    fn mysql_executable_comments_are_statements() {
        let st = split(
            Engine::Mysql,
            "/*!40101 SET NAMES utf8mb4 */;\n/*!40014 SET FOREIGN_KEY_CHECKS=0 */;",
        );
        assert_eq!(st.len(), 2);
        assert_eq!(st[0].text, "/*!40101 SET NAMES utf8mb4 */");
        assert_eq!(st[0].kind, Kind::Session);
    }

    #[test]
    fn classifies_reads() {
        for sql in [
            "select * from t",
            "  (select 1) union (select 2)",
            "values (1)",
            "table t",
            "show tables",
            "explain select 1",
            "explain (costs off) select 1",
            "explain analyze select 1",
            "with a as (select 1) select * from a",
            "select * from t for update",
            "describe t",
        ] {
            assert_eq!(kind(Engine::Postgres, sql), Kind::Query, "{sql}");
        }
    }

    #[test]
    fn classifies_writes_conservatively() {
        for sql in [
            "insert into t values (1)",
            "update t set a = 1 where id = 2",
            "delete from t where id = 1",
            "with d as (delete from t returning *) select * from d",
            "with a as (select 1) insert into t select * from a",
            "explain analyze delete from t",
            "explain (analyze, buffers) update t set a = 1",
            "select * into new_t from t",
            "copy t from stdin",
            "call p()",
            "do $$ begin perform 1; end $$",
        ] {
            assert_eq!(kind(Engine::Postgres, sql), Kind::Write, "{sql}");
        }
        assert_eq!(kind(Engine::Postgres, "frobnicate"), Kind::Other);
        assert_eq!(
            kind(Engine::Mysql, "replace into t values (1)"),
            Kind::Write
        );
        assert_eq!(kind(Engine::Mysql, "select a into @x from t"), Kind::Write);
    }

    #[test]
    fn classifies_schema_and_transactions() {
        assert_eq!(
            kind(Engine::Postgres, "create table t (a int)"),
            Kind::Schema
        );
        assert_eq!(kind(Engine::Postgres, "vacuum analyze t"), Kind::Schema);
        assert_eq!(kind(Engine::Postgres, "begin"), Kind::Transaction);
        assert_eq!(kind(Engine::Mysql, "start transaction"), Kind::Transaction);
        assert_eq!(kind(Engine::Mysql, "start replica"), Kind::Other);
        assert_eq!(kind(Engine::Postgres, "set search_path = a"), Kind::Session);
        assert_eq!(kind(Engine::Mysql, "use shop"), Kind::Session);
    }

    #[test]
    fn transaction_effects() {
        let tx = |sql: &str| split(Engine::Postgres, sql)[0].tx;
        assert_eq!(tx("begin"), TxEffect::Begin);
        assert_eq!(tx("start transaction read only"), TxEffect::Begin);
        assert_eq!(tx("commit"), TxEffect::End);
        assert_eq!(tx("end"), TxEffect::End);
        assert_eq!(tx("rollback"), TxEffect::End);
        assert_eq!(tx("rollback to savepoint a"), TxEffect::None);
        assert_eq!(tx("rollback to a"), TxEffect::None);
        assert_eq!(tx("commit and chain"), TxEffect::None);
        assert_eq!(tx("commit and no chain"), TxEffect::End);
        assert_eq!(tx("prepare transaction 'x'"), TxEffect::End);
        assert_eq!(tx("select 1"), TxEffect::None);
    }

    #[test]
    fn flags_destructive_statements() {
        let danger = |sql: &str| split(Engine::Postgres, sql)[0].danger.clone();
        assert_eq!(danger("drop table users").as_deref(), Some("drops a table"));
        assert_eq!(danger("drop index i").as_deref(), Some("drops an index"));
        assert_eq!(danger("truncate t").as_deref(), Some("removes every row"));
        assert_eq!(
            danger("delete from t").as_deref(),
            Some("deletes every row")
        );
        assert_eq!(
            danger("update t set a = 1").as_deref(),
            Some("changes every row")
        );
        assert_eq!(
            danger("alter table t drop column a").as_deref(),
            Some("drops part of an object")
        );
        assert_eq!(danger("delete from t where id = 1"), None);
        assert_eq!(
            danger("update t set a = (select 1 where true)"),
            Some("changes every row".into())
        );
        assert_eq!(danger("update t set a = 1 where current of c"), None);
        assert_eq!(danger("alter table t add column a int"), None);
        assert_eq!(danger("select 'drop table x'"), None);
    }

    #[test]
    fn read_only_allows_only_reads() {
        let ok = |sql: &str| split(Engine::Postgres, sql)[0].read_only_ok();
        assert!(ok("select 1"));
        assert!(ok("begin"));
        assert!(ok("commit"));
        assert!(ok("use shop"));
        assert!(!ok("begin read write"));
        assert!(!ok("set transaction read write"));
        assert!(!ok("set default_transaction_read_only = off"));
        assert!(!ok("insert into t values (1)"));
        assert!(!ok("create table t (a int)"));
        assert!(!ok("frobnicate"));
    }

    #[test]
    fn cursor_picks_the_statement_under_it() {
        let script = "select 1;\nselect 2;\n\nselect 3";
        let st = split(Engine::Postgres, script);
        let at = |pos: usize| at_cursor(&st, pos).map(|s| s.text.clone());
        assert_eq!(at(0).as_deref(), Some("select 1"));
        assert_eq!(at(script.find("2").unwrap()).as_deref(), Some("select 2"));
        // Between statements: the one just before.
        assert_eq!(
            at(script.find("\n\n").unwrap() + 1).as_deref(),
            Some("select 2")
        );
        assert_eq!(at(script.len()).as_deref(), Some("select 3"));
        assert_eq!(at_cursor(&[], 0), None);
    }

    #[test]
    fn handles_non_ascii_text() {
        let script = "select 'سلام; دنیا' as \"نام\"; select 2";
        let st = split(Engine::Postgres, script);
        assert_eq!(st.len(), 2);
        assert_eq!(
            &script[st[0].start..st[0].end],
            "select 'سلام; دنیا' as \"نام\""
        );
    }
}
