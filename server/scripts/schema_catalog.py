#!/usr/bin/env python3
"""Canonical catalog dump and comparison for a server database.

`dump` reads the catalog of one SQLite file and writes a JSON document that
describes every schema object the server can create: one entry per object,
keyed by kind and name, holding the properties that make two schemas behave
differently. The document does not depend on object creation order or the
layout of the stored DDL, so two databases with the same schema produce the
same bytes.

`diff` compares two such documents and prints every object that exists on one
side only and every property that differs. It exits 0 when they are equal and
1 when they are not.

`fingerprint` writes one digest per structural object of the application
schema. The server computes the same digests before it records the schema
baseline on an existing database, and refuses on any difference.

SQLite is read through Python's `sqlite3`.

What the dump holds, and what it leaves out, is listed in
`docs/planning/2046-schema-baseline.md`.
"""

from __future__ import annotations

import argparse
import difflib
import json
import hashlib
import sqlite3
import sys
from pathlib import Path
from typing import Any

FORMAT = 1


class CatalogError(Exception):
    """The catalog could not be read or a document could not be used."""


# ---------------------------------------------------------------------------
# SQLite
# ---------------------------------------------------------------------------


def quote_identifier(name: str) -> str:
    return '"' + name.replace('"', '""') + '"'


def _sorted_list(value: Any) -> Any:
    """Sort a list of JSON values by their canonical encoding."""
    if value is None:
        return None
    return sorted(value, key=lambda item: json.dumps(item, sort_keys=True))


def normalise_sqlite_sql(sql: str | None) -> str | None:
    """Reduce stored SQLite DDL to a form that ignores layout and comments.

    SQLite keeps the text of each `CREATE` statement, and `ALTER TABLE ... ADD
    COLUMN` splices new text into it, so the same table reached two ways can
    differ in whitespace. Runs of whitespace outside quoted text collapse to
    one space, whitespace next to parentheses and commas is dropped, and
    comments are removed. Quoted strings and identifiers are kept verbatim.
    """
    if sql is None:
        return None
    out: list[str] = []
    index = 0
    length = len(sql)
    while index < length:
        char = sql[index]
        if char in "'\"`":
            end = index + 1
            while end < length:
                if sql[end] == char:
                    if end + 1 < length and sql[end + 1] == char:
                        end += 2
                        continue
                    break
                end += 1
            out.append(sql[index : end + 1])
            index = end + 1
        elif char == "[":
            end = sql.find("]", index)
            end = length - 1 if end < 0 else end
            out.append(sql[index : end + 1])
            index = end + 1
        elif sql.startswith("--", index):
            end = sql.find("\n", index)
            index = length if end < 0 else end
            out.append(" ")
        elif sql.startswith("/*", index):
            end = sql.find("*/", index + 2)
            index = length if end < 0 else end + 2
            out.append(" ")
        elif char.isspace():
            out.append(" ")
            index += 1
        else:
            out.append(char)
            index += 1
    # Collapse spaces between the tokens gathered above. Quoted text was
    # appended whole, so its inner whitespace is not touched.
    tokens: list[str] = []
    for piece in out:
        if piece == " ":
            if tokens and tokens[-1] not in (" ", "("):
                tokens.append(" ")
            continue
        if piece in "),":
            while tokens and tokens[-1] == " ":
                tokens.pop()
        tokens.append(piece)
    return "".join(tokens).strip()


def _sqlite_rows(
    connection: sqlite3.Connection, sql: str, parameters: tuple[Any, ...] = ()
) -> list[dict[str, Any]]:
    """Run a constant statement; names reach it only as bound parameters.

    Rows are returned as plain dicts so callers index them by column name.
    """
    return [dict(row) for row in connection.execute(sql, parameters).fetchall()]


def fingerprint_sqlite(path: str) -> dict[str, str]:
    """The structural fingerprint of the SQLite database file at `path`.

    One entry per stored `CREATE` statement: the SHA-256 of its text with
    layout and comments removed. The server computes the same digests.
    """
    document = dump_sqlite(path)
    return {
        key: hashlib.sha256(normalise_sqlite_sql(sql).encode("utf-8")).hexdigest()
        for key, sql in sorted(document["sources"].items())
    }


def dump_sqlite(
    path: str, row_counts: bool = False, rows: list[str] | None = None
) -> dict[str, Any]:
    """Read the schema of the SQLite database file at `path` into a document.

    `rows` names tables whose contents are recorded too, each value as the
    SQL literal `quote()` gives; a named table the database lacks is skipped.
    """
    database = Path(path)
    if not database.is_file():
        raise CatalogError(f"{path} is not a SQLite database file")
    # as_uri() percent-encodes the path, so a `?` or `#` in a file name
    # cannot add or replace URI parameters such as the read-only mode.
    connection = sqlite3.connect(f"{database.resolve().as_uri()}?mode=ro", uri=True)
    connection.row_factory = sqlite3.Row
    try:
        document = _dump_sqlite(connection, row_counts)
        if rows is not None:
            # Only tables the catalog read from this database are queried,
            # under the name the database stores, never the caller's text.
            requested = set(rows)
            document["rows"] = {
                entry["name"]: _sqlite_table_rows(connection, entry["name"])
                for key, entry in document["objects"].items()
                if key.startswith("table ") and entry["name"] in requested
            }
        return document
    except sqlite3.DatabaseError as error:
        raise CatalogError(f"could not read {path}: {error}") from error
    finally:
        connection.close()


def _dump_sqlite(connection: sqlite3.Connection, row_counts: bool) -> dict[str, Any]:
    objects: dict[str, dict[str, Any]] = {}
    sources: dict[str, str] = {}
    counts: dict[str, int] = {}
    master = _sqlite_rows(
        connection,
        "SELECT type, name, tbl_name, sql FROM sqlite_master "
        "WHERE name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
    )
    table_flags = {
        row["name"]: row
        for row in _sqlite_rows(
            connection, "SELECT name, type, wr, strict FROM pragma_table_list"
        )
    }
    for entry in master:
        kind, name, sql = entry["type"], entry["name"], entry["sql"]
        if kind in ("table", "view"):
            flags = table_flags.get(name)
            key = f"{kind} {name}"
            row: dict[str, Any] = {"name": name, "sql": normalise_sqlite_sql(sql)}
            if kind == "table":
                row["without_rowid"] = bool(flags["wr"]) if flags else None
                row["strict"] = bool(flags["strict"]) if flags else None
                row["virtual"] = bool(flags and flags["type"] == "virtual")
                row["foreign_keys"] = _sqlite_foreign_keys(connection, name)
                if row_counts and not row["virtual"]:
                    counts[name] = connection.execute(
                        f"SELECT count(*) FROM {quote_identifier(name)}"
                    ).fetchone()[0]
            objects[key] = row
            sources[key] = sql
            for column in _sqlite_rows(
                connection, "SELECT * FROM pragma_table_xinfo(?)", (name,)
            ):
                objects[f"column {name}.{column['name']}"] = {
                    "relation": name,
                    "name": column["name"],
                    "position": column["cid"] + 1,
                    "type": column["type"],
                    "not_null": bool(column["notnull"]),
                    "default": column["dflt_value"],
                    "primary_key_position": column["pk"],
                    # 0 ordinary, 1 hidden in a virtual table, 2 virtual
                    # generated, 3 stored generated.
                    "hidden": column["hidden"],
                }
            if kind == "table":
                for index in _sqlite_rows(
                    connection, "SELECT * FROM pragma_index_list(?)", (name,)
                ):
                    # Indexes that back a PRIMARY KEY or UNIQUE constraint
                    # have no row of their own in `sqlite_master`.
                    if index["origin"] == "c":
                        continue
                    objects[f"index {index['name']}"] = _sqlite_index(
                        connection, name, index, None
                    )
        elif kind == "index":
            listed = _sqlite_rows(
                connection,
                "SELECT entry.* FROM sqlite_master AS master"
                " JOIN pragma_index_list(master.tbl_name) AS entry"
                " ON entry.name = master.name"
                " WHERE master.type = 'index' AND master.name = ?",
                (name,),
            )
            if not listed:
                raise CatalogError(f"index {name} is not listed for its table")
            key = f"index {name}"
            objects[key] = _sqlite_index(
                connection, entry["tbl_name"], listed[0], normalise_sqlite_sql(sql)
            )
            sources[key] = sql
        elif kind == "trigger":
            key = f"trigger {name}"
            objects[key] = {
                "name": name,
                "relation": entry["tbl_name"],
                "sql": normalise_sqlite_sql(sql),
            }
            sources[key] = sql
        else:
            raise CatalogError(f"unknown sqlite_master type {kind!r} for {name}")
    objects["pragma schema"] = {
        "user_version": connection.execute("PRAGMA user_version").fetchone()[0],
        "application_id": connection.execute("PRAGMA application_id").fetchone()[0],
    }
    document: dict[str, Any] = {
        "format": FORMAT,
        "engine": "sqlite",
        "environment": {
            "sqlite_version": sqlite3.sqlite_version,
            "encoding": connection.execute("PRAGMA encoding").fetchone()[0],
            "page_size": connection.execute("PRAGMA page_size").fetchone()[0],
            "auto_vacuum": connection.execute("PRAGMA auto_vacuum").fetchone()[0],
            "journal_mode": connection.execute("PRAGMA journal_mode").fetchone()[0],
        },
        "objects": objects,
        "sources": sources,
    }
    if row_counts:
        document["row_counts"] = counts
    return document


def _sqlite_table_rows(connection: sqlite3.Connection, table: str) -> list[Any]:
    columns = [
        row["name"]
        for row in _sqlite_rows(
            connection, "SELECT name FROM pragma_table_info(?)", (table,)
        )
    ]
    quoted = ", ".join(f"quote({quote_identifier(name)})" for name in columns)
    return _sorted_list(
        [
            dict(zip(columns, row))
            for row in connection.execute(f"SELECT {quoted} FROM {quote_identifier(table)}")
        ]
    )


def _sqlite_foreign_keys(
    connection: sqlite3.Connection, table: str
) -> list[dict[str, Any]]:
    grouped: dict[int, dict[str, Any]] = {}
    for row in _sqlite_rows(
        connection,
        "SELECT * FROM pragma_foreign_key_list(?) ORDER BY id, seq",
        (table,),
    ):
        key = grouped.setdefault(
            row["id"],
            {
                "references": row["table"],
                "columns": [],
                "referenced_columns": [],
                "on_update": row["on_update"],
                "on_delete": row["on_delete"],
                "match": row["match"],
            },
        )
        key["columns"].append(row["from"])
        key["referenced_columns"].append(row["to"])
    # The id is the reverse declaration order, which is not schema.
    return _sorted_list(list(grouped.values()))


def _sqlite_index(
    connection: sqlite3.Connection,
    table: str,
    index: dict[str, Any],
    sql: str | None,
) -> dict[str, Any]:
    index_name: str = index["name"]
    columns = [
        {
            "name": column["name"],
            "descending": bool(column["desc"]),
            "collation": column["coll"],
            "key": bool(column["key"]),
        }
        for column in _sqlite_rows(
            connection,
            "SELECT * FROM pragma_index_xinfo(?) ORDER BY seqno",
            (index_name,),
        )
    ]
    return {
        "name": index["name"],
        "relation": table,
        "unique": bool(index["unique"]),
        # `c` CREATE INDEX, `u` UNIQUE constraint, `pk` PRIMARY KEY.
        "origin": index["origin"],
        "partial": bool(index["partial"]),
        "columns": columns,
        "sql": sql,
    }


# ---------------------------------------------------------------------------
# Documents
# ---------------------------------------------------------------------------


def render(document: dict[str, Any]) -> str:
    """The canonical bytes of a document: sorted keys, one property per line."""
    return json.dumps(document, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def load(path: str) -> dict[str, Any]:
    try:
        # Sonar false positive (path traversal): a local developer tool; the
        # operator names the catalog documents and output files it reads and
        # writes.
        document = json.loads(Path(path).read_text(encoding="utf-8"))  # NOSONAR
    except (OSError, ValueError) as error:
        raise CatalogError(f"could not read the catalog document {path}: {error}") from error
    if not isinstance(document, dict) or document.get("format") != FORMAT:
        raise CatalogError(f"{path} is not a format {FORMAT} catalog document")
    return document


def _show(value: Any) -> str:
    if isinstance(value, str):
        return value
    return json.dumps(value, sort_keys=True, ensure_ascii=False)


def _property_difference(field: str, left: Any, right: Any) -> list[str]:
    left_text, right_text = _show(left), _show(right)
    if "\n" in left_text or "\n" in right_text:
        lines = [f"    {field}:"]
        lines += [
            f"      {line}"
            for line in difflib.unified_diff(
                left_text.splitlines(), right_text.splitlines(), "A", "B", lineterm=""
            )
        ]
        return lines
    if isinstance(left, list) and isinstance(right, list):
        encode = lambda item: json.dumps(item, sort_keys=True, ensure_ascii=False)
        left_items = {encode(item) for item in left}
        right_items = {encode(item) for item in right}
        if left_items != right_items:
            lines = [f"    {field}:"]
            lines += [f"      A only: {item}" for item in sorted(left_items - right_items)]
            lines += [f"      B only: {item}" for item in sorted(right_items - left_items)]
            return lines
    return [f"    {field}:", f"      A: {left_text}", f"      B: {right_text}"]


def compare(
    left: dict[str, Any],
    right: dict[str, Any],
    include_environment: bool = False,
    include_row_counts: bool = False,
    include_rows: bool = False,
) -> list[str]:
    """Every difference between two documents, as printable lines.

    An empty list means the two schemas are identical. The order of the
    lines depends only on the documents.
    """
    lines: list[str] = []
    if left.get("engine") != right.get("engine"):
        return [f"! engine: A is {left.get('engine')}, B is {right.get('engine')}"]
    left_objects, right_objects = left["objects"], right["objects"]
    for key in sorted(set(left_objects) | set(right_objects)):
        if key not in right_objects:
            lines.append(f"- {key}   (only in A)")
            continue
        if key not in left_objects:
            lines.append(f"+ {key}   (only in B)")
            continue
        left_row, right_row = left_objects[key], right_objects[key]
        if left_row == right_row:
            continue
        lines.append(f"~ {key}")
        for field in sorted(set(left_row) | set(right_row)):
            left_value, right_value = left_row.get(field), right_row.get(field)
            if left_value != right_value:
                lines += _property_difference(field, left_value, right_value)
    if include_environment and left.get("environment") != right.get("environment"):
        lines.append("~ environment")
        for field in sorted(set(left["environment"]) | set(right["environment"])):
            left_value = left["environment"].get(field)
            right_value = right["environment"].get(field)
            if left_value != right_value:
                lines += _property_difference(field, left_value, right_value)
    if include_row_counts:
        left_counts = left.get("row_counts")
        right_counts = right.get("row_counts")
        if left_counts is None or right_counts is None:
            lines.append("! row counts: a document was dumped without --row-counts")
        else:
            for name in sorted(set(left_counts) | set(right_counts)):
                if left_counts.get(name) != right_counts.get(name):
                    lines.append(
                        f"~ rows {name}: A has {left_counts.get(name)}, "
                        f"B has {right_counts.get(name)}"
                    )
    if include_rows:
        left_rows, right_rows = left.get("rows") or {}, right.get("rows") or {}
        for name in sorted(set(left_rows) | set(right_rows)):
            if left_rows.get(name) != right_rows.get(name):
                lines.append(f"~ contents {name}")
                lines += _property_difference(
                    "rows", left_rows.get(name, []), right_rows.get(name, []))
    return lines


def summarise(lines: list[str]) -> str:
    only_a = sum(1 for line in lines if line.startswith("- "))
    only_b = sum(1 for line in lines if line.startswith("+ "))
    changed = sum(1 for line in lines if line.startswith("~ "))
    if not lines:
        return "identical"
    return f"{only_a} only in A, {only_b} only in B, {changed} differ"


# ---------------------------------------------------------------------------
# Command line
# ---------------------------------------------------------------------------


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    commands = parser.add_subparsers(dest="command", required=True)

    dump = commands.add_parser("dump", help="write the catalog document of one database")
    dump.add_argument("--sqlite", metavar="FILE", required=True, help="SQLite database file")
    dump.add_argument(
        "--row-counts",
        action="store_true",
        help="also record how many rows each table holds",
    )
    dump.add_argument(
        "--rows",
        action="append",
        metavar="TABLE",
        help="also record the contents of TABLE (repeatable)",
    )
    dump.add_argument("--output", "-o", help="file to write (default: standard output)")

    fingerprint = commands.add_parser(
        "fingerprint", help="write the structural fingerprint the server's stamp checks")
    fingerprint.add_argument("--sqlite", metavar="FILE", required=True, help="SQLite database file")
    fingerprint.add_argument(
        "--expected", metavar="FILE",
        help="compare with this fingerprint and exit 1 on any difference")
    fingerprint.add_argument("--output", "-o", help="file to write (default: standard output)")

    diff = commands.add_parser("diff", help="compare two catalog documents")
    diff.add_argument("a", metavar="A")
    diff.add_argument("b", metavar="B")
    diff.add_argument(
        "--environment",
        action="store_true",
        help="also compare server version, encoding and locale",
    )
    diff.add_argument(
        "--row-counts", action="store_true", help="also compare the recorded row counts"
    )
    diff.add_argument(
        "--rows", action="store_true", help="also compare the recorded table contents"
    )
    return parser


def fingerprint_differences(expected: dict[str, str], found: dict[str, str]) -> list[str]:
    lines = []
    for key in sorted(set(expected) | set(found)):
        if key not in found:
            lines.append(f"- {key}   (missing)")
        elif key not in expected:
            lines.append(f"+ {key}   (not expected)")
        elif expected[key] != found[key]:
            lines.append(f"~ {key}")
    return lines


def render_fingerprint(fingerprint: dict[str, str]) -> str:
    return json.dumps(fingerprint, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def _fingerprint_command(arguments: argparse.Namespace) -> int:
    found = fingerprint_sqlite(arguments.sqlite)
    if arguments.output:
        Path(arguments.output).write_text(render_fingerprint(found), encoding="utf-8")  # NOSONAR
    elif not arguments.expected:
        sys.stdout.write(render_fingerprint(found))
    if not arguments.expected:
        return 0
    try:
        expected = json.loads(Path(arguments.expected).read_text(encoding="utf-8"))  # NOSONAR
    except (OSError, ValueError) as error:
        raise CatalogError(f"could not read {arguments.expected}: {error}") from error
    lines = fingerprint_differences(expected, found)
    for line in lines:
        print(line)
    print(f"fingerprint: {len(lines)} difference(s)", file=sys.stderr)
    return 1 if lines else 0


def main(argv: list[str] | None = None) -> int:
    arguments = _parser().parse_args(argv)
    try:
        if arguments.command == "dump":
            document = dump_sqlite(arguments.sqlite, arguments.row_counts, arguments.rows)
            text = render(document)
            if arguments.output:
                Path(arguments.output).write_text(text, encoding="utf-8")  # NOSONAR
            else:
                sys.stdout.write(text)
            return 0
        if arguments.command == "fingerprint":
            return _fingerprint_command(arguments)
        left, right = load(arguments.a), load(arguments.b)
        lines = compare(
            left, right, arguments.environment, arguments.row_counts, arguments.rows)
        for line in lines:
            print(line)
        print(f"result: {summarise(lines)}", file=sys.stderr)
        return 1 if lines else 0
    except CatalogError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
