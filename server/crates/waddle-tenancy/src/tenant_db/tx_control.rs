//! Recognising statements that end the connection's transaction.
//!
//! A closure runs inside a transaction it does not own: with group commit the
//! transaction is shared with other callers' closures. These checks refuse a
//! closure's `COMMIT`, `END` and `ROLLBACK` before they reach the database.

use crate::tenant_db::stmt_cache::head_is;

/// `ROLLBACK TO [SAVEPOINT] name`, which keeps the transaction open.
pub(crate) fn rolls_back_to_savepoint(sql: &str) -> bool {
    head_is(sql, "ROLLBACK")
        && sql
            .split_whitespace()
            .nth(1)
            .is_some_and(|w| w.eq_ignore_ascii_case("TO"))
}

/// `COMMIT`, `END` or a plain `ROLLBACK` (not `ROLLBACK TO`).
pub(crate) fn ends_transaction(sql: &str) -> bool {
    ["COMMIT", "END", "ROLLBACK"]
        .iter()
        .any(|kw| head_is(sql, kw))
        && !rolls_back_to_savepoint(sql)
}

/// Whether any statement of a `;`-separated script ends the transaction.
///
/// The script is split outside quotes and comments. A `CREATE TRIGGER`
/// statement contains `;` and closes with a bare `END`, which is not a
/// transaction statement: everything up to that `END` is skipped. This is a
/// guard against a closure's mistake, not a SQL parser; the worker also
/// checks that the transaction is still open after every closure.
pub(crate) fn script_ends_transaction(sql: &str) -> bool {
    let mut in_trigger = false;
    for statement in split_statements(sql) {
        if in_trigger {
            in_trigger = !head_is(&statement, "END");
        } else if starts_trigger(&statement) {
            in_trigger = true;
        } else if ends_transaction(&statement) {
            return true;
        }
    }
    false
}

fn starts_trigger(statement: &str) -> bool {
    let mut words = statement.split_whitespace();
    if !words
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("CREATE"))
    {
        return false;
    }
    let next = words.next();
    let kind = match next {
        Some(w) if w.eq_ignore_ascii_case("TEMP") || w.eq_ignore_ascii_case("TEMPORARY") => {
            words.next()
        }
        other => other,
    };
    kind.is_some_and(|w| w.eq_ignore_ascii_case("TRIGGER"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lex {
    Code,
    Quoted(char),
    LineComment,
    BlockComment,
}

/// Statements of `sql` with comments replaced by a space and quoted text kept.
fn split_statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut state = Lex::Code;
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match state {
            Lex::Code => match c {
                ';' => out.push(std::mem::take(&mut current)),
                '\'' | '"' | '`' => {
                    state = Lex::Quoted(c);
                    current.push(c);
                }
                '[' => {
                    state = Lex::Quoted(']');
                    current.push(c);
                }
                '-' if chars.peek() == Some(&'-') => {
                    state = Lex::LineComment;
                    current.push(' ');
                }
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    state = Lex::BlockComment;
                    current.push(' ');
                }
                _ => current.push(c),
            },
            Lex::Quoted(close) => {
                current.push(c);
                if c == close {
                    state = Lex::Code;
                }
            }
            Lex::LineComment => {
                if c == '\n' {
                    state = Lex::Code;
                }
            }
            Lex::BlockComment => {
                if c == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    state = Lex::Code;
                }
            }
        }
    }
    out.push(current);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_statements() {
        assert!(ends_transaction("COMMIT"));
        assert!(ends_transaction("  end transaction"));
        assert!(ends_transaction("ROLLBACK"));
        assert!(!ends_transaction("ROLLBACK TO SAVEPOINT s"));
        assert!(!ends_transaction("SAVEPOINT s"));
        assert!(!ends_transaction("INSERT INTO commit_log VALUES (1)"));
    }

    #[test]
    fn scripts_are_split_outside_quotes_and_comments() {
        assert!(script_ends_transaction("INSERT INTO t VALUES (1); COMMIT"));
        assert!(script_ends_transaction("SELECT 1;\n-- note\nROLLBACK;"));
        assert!(script_ends_transaction("/* c */ COMMIT"));
        assert!(!script_ends_transaction(
            "INSERT INTO t VALUES ('a; COMMIT')"
        ));
        assert!(!script_ends_transaction("-- COMMIT\nSELECT 1"));
        assert!(!script_ends_transaction("/* ; COMMIT */ SELECT 1"));
        assert!(!script_ends_transaction(
            "SAVEPOINT a; ROLLBACK TO a; RELEASE a"
        ));
    }

    #[test]
    fn a_trigger_body_end_is_not_a_transaction_end() {
        let ddl = "CREATE TABLE t (a); \
                   CREATE TRIGGER trg AFTER INSERT ON t BEGIN \
                   UPDATE t SET a = 1; DELETE FROM t WHERE a = 2; END; \
                   CREATE TEMP TRIGGER trg2 AFTER DELETE ON t BEGIN SELECT 1; END;";
        assert!(!script_ends_transaction(ddl));
        assert!(script_ends_transaction(&format!("{ddl} COMMIT;")));
        assert!(script_ends_transaction(&format!("{ddl} END;")));
    }
}
