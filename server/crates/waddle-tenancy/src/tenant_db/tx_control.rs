//! Recognising statements a closure may not run.
//!
//! A closure runs inside a transaction it does not own: with group commit the
//! transaction is shared with other callers' closures. These checks refuse a
//! closure's `BEGIN`, `COMMIT`, `END` and `ROLLBACK` (but not `ROLLBACK TO`),
//! and any statement that names the batch's own savepoint, before they reach
//! the database. Comments before and inside a statement do not hide it.

/// The savepoint every batch member after the first runs under.
pub(crate) const BATCH_SAVEPOINT: &str = "waddle_batch_member";

use crate::tenant_db::stmt_cache::head_is;

/// `ROLLBACK TO [SAVEPOINT] name`, which keeps the transaction open.
pub(crate) fn rolls_back_to_savepoint(sql: &str) -> bool {
    head_is(sql, "ROLLBACK") && rollback_target(&words(sql)[1..]).is_some()
}

fn words(statement: &str) -> Vec<&str> {
    statement.split_whitespace().collect()
}

/// The savepoint name of `[TRANSACTION] TO [SAVEPOINT] name`, the words after
/// `ROLLBACK`; `None` for a rollback of the whole transaction.
fn rollback_target<'a>(rest: &[&'a str]) -> Option<&'a str> {
    let mut rest = rest.iter().copied().peekable();
    if rest
        .peek()
        .is_some_and(|w| w.eq_ignore_ascii_case("TRANSACTION"))
    {
        rest.next();
    }
    if !rest.next().is_some_and(|w| w.eq_ignore_ascii_case("TO")) {
        return None;
    }
    if rest
        .peek()
        .is_some_and(|w| w.eq_ignore_ascii_case("SAVEPOINT"))
    {
        rest.next();
    }
    Some(rest.next().unwrap_or(""))
}

/// The name after an optional `SAVEPOINT` keyword (`RELEASE [SAVEPOINT] name`).
fn after_savepoint<'a>(rest: &[&'a str]) -> &'a str {
    match rest {
        [kw, name, ..] if kw.eq_ignore_ascii_case("SAVEPOINT") => name,
        [name, ..] => name,
        [] => "",
    }
}

fn is_batch_savepoint(name: &str) -> bool {
    name.trim_matches(|c| matches!(c, '"' | '\'' | '`' | '[' | ']'))
        .eq_ignore_ascii_case(BATCH_SAVEPOINT)
}

/// A statement (comments already removed) a closure may not run.
fn refused_statement(statement: &str) -> bool {
    let words = words(statement);
    let Some((head, rest)) = words.split_first() else {
        return false;
    };
    match head.to_ascii_uppercase().as_str() {
        "BEGIN" | "COMMIT" | "END" => true,
        "ROLLBACK" => rollback_target(rest).is_none_or(is_batch_savepoint),
        "SAVEPOINT" => rest.first().is_some_and(|name| is_batch_savepoint(name)),
        "RELEASE" => is_batch_savepoint(after_savepoint(rest)),
        _ => false,
    }
}

/// `COMMIT`, `END` or a plain `ROLLBACK` (not `ROLLBACK TO`).
pub(crate) fn ends_transaction(sql: &str) -> bool {
    ["COMMIT", "END", "ROLLBACK"]
        .iter()
        .any(|kw| head_is(sql, kw))
        && !rolls_back_to_savepoint(sql)
}

/// Whether any statement of a `;`-separated script (or a single statement)
/// is one a closure may not run: it begins or ends the transaction, or names
/// the batch's own savepoint.
///
/// The script is split outside quotes and comments. A `CREATE TRIGGER`
/// statement contains `;` and closes with a bare `END`, which is not a
/// transaction statement: everything up to that `END` is skipped. This is a
/// guard against a closure's mistake, not a SQL parser; the worker also
/// checks that the transaction is still open after every closure.
pub(crate) fn refused_in_closure(sql: &str) -> bool {
    let mut in_trigger = false;
    for statement in split_statements(sql) {
        if in_trigger {
            in_trigger = !head_is(&statement, "END");
        } else if starts_trigger(&statement) {
            in_trigger = true;
        } else if refused_statement(&statement) {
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
    fn refused_forms_behind_comments_and_begin() {
        for sql in [
            "/* x */ COMMIT",
            "-- c\nROLLBACK",
            "BEGIN",
            "begin immediate",
            "ROLLBACK TO waddle_batch_member",
            "ROLLBACK TRANSACTION TO SAVEPOINT \"Waddle_Batch_Member\"",
            "SAVEPOINT [waddle_batch_member]",
            "RELEASE waddle_batch_member",
            "RELEASE SAVEPOINT 'waddle_batch_member'",
        ] {
            assert!(refused_in_closure(sql), "{sql}");
        }
        for sql in [
            "ROLLBACK TO a",
            "ROLLBACK TRANSACTION TO SAVEPOINT a",
            "SAVEPOINT a",
            "RELEASE SAVEPOINT a",
            "RELEASE waddle_batch_member_2",
            "SELECT 'BEGIN'",
        ] {
            assert!(!refused_in_closure(sql), "{sql}");
        }
    }

    #[test]
    fn scripts_are_split_outside_quotes_and_comments() {
        assert!(refused_in_closure("INSERT INTO t VALUES (1); COMMIT"));
        assert!(refused_in_closure("SELECT 1;\n-- note\nROLLBACK;"));
        assert!(refused_in_closure("/* c */ COMMIT"));
        assert!(!refused_in_closure("INSERT INTO t VALUES ('a; COMMIT')"));
        assert!(!refused_in_closure("-- COMMIT\nSELECT 1"));
        assert!(!refused_in_closure("/* ; COMMIT */ SELECT 1"));
        assert!(!refused_in_closure("SAVEPOINT a; ROLLBACK TO a; RELEASE a"));
    }

    #[test]
    fn a_trigger_body_end_is_not_a_transaction_end() {
        let ddl = "CREATE TABLE t (a); \
                   CREATE TRIGGER trg AFTER INSERT ON t BEGIN \
                   UPDATE t SET a = 1; DELETE FROM t WHERE a = 2; END; \
                   CREATE TEMP TRIGGER trg2 AFTER DELETE ON t BEGIN SELECT 1; END;";
        assert!(!refused_in_closure(ddl));
        assert!(refused_in_closure(&format!("{ddl} COMMIT;")));
        assert!(refused_in_closure(&format!("{ddl} END;")));
    }
}
