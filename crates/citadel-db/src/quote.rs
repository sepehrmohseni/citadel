//! Quoting for the statements Citadel writes itself: catalog lookups and generated queries.

use crate::Engine;

/// Quotes an identifier (a table, column or schema name) so it is read exactly as given.
pub fn ident(engine: Engine, name: &str) -> String {
    match engine {
        Engine::Postgres => format!("\"{}\"", name.replace('"', "\"\"")),
        Engine::Mysql => format!("`{}`", name.replace('`', "``")),
    }
}

/// `schema.table`, each part quoted; an empty schema leaves the table unqualified.
pub fn table(engine: Engine, schema: &str, name: &str) -> String {
    if schema.is_empty() {
        ident(engine, name)
    } else {
        format!("{}.{}", ident(engine, schema), ident(engine, name))
    }
}

/// A PostgreSQL string literal that means the same whatever `standard_conforming_strings` is set
/// to: an escape string with backslashes and quotes escaped. NUL cannot be stored in PostgreSQL
/// text, so it is dropped.
pub(crate) fn pg_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 3);
    out.push_str("E'");
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("''"),
            '\0' => {}
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_are_quoted_and_escaped() {
        assert_eq!(ident(Engine::Postgres, "Users"), "\"Users\"");
        assert_eq!(ident(Engine::Postgres, "a\"b"), "\"a\"\"b\"");
        assert_eq!(ident(Engine::Mysql, "order"), "`order`");
        assert_eq!(ident(Engine::Mysql, "a`b"), "`a``b`");
        assert_eq!(table(Engine::Postgres, "public", "t"), "\"public\".\"t\"");
        assert_eq!(table(Engine::Mysql, "", "t"), "`t`");
    }

    #[test]
    fn literals_cannot_break_out() {
        assert_eq!(pg_literal("plain"), "E'plain'");
        assert_eq!(pg_literal("it's"), "E'it''s'");
        assert_eq!(
            pg_literal("a\\'; drop table x; --"),
            "E'a\\\\''; drop table x; --'"
        );
        assert_eq!(pg_literal("nul\0here"), "E'nulhere'");
    }
}
