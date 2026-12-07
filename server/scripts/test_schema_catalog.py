#!/usr/bin/env python3
"""Contract tests for the canonical catalog dump and its comparison."""
import importlib.util
from pathlib import Path
import sqlite3
import sys
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS))


def _load(name):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


catalog = _load("schema_catalog")

SQLITE_DIRECT = """
CREATE TABLE _migrations (version INTEGER PRIMARY KEY, description TEXT NOT NULL);
CREATE TABLE rooms (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL DEFAULT 'a  ''quoted''  name',
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    topic TEXT
);
CREATE TABLE members (
    room_id TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
    jid TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('owner', 'member')),
    PRIMARY KEY (room_id, jid)
) WITHOUT ROWID;
CREATE INDEX idx_members_jid ON members (jid) WHERE role = 'owner';
CREATE TRIGGER rooms_touch AFTER UPDATE ON rooms BEGIN
    UPDATE rooms SET created_at = datetime('now') WHERE id = NEW.id;
END;
CREATE VIEW owners AS SELECT room_id, jid FROM members WHERE role = 'owner';
"""

# The same schema reached another way: other creation order, other layout,
# a comment, and a column added by ALTER TABLE.
SQLITE_MIGRATED = """
CREATE TABLE members (room_id TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
  jid TEXT NOT NULL, -- the bare JID
  role TEXT NOT NULL CHECK (role IN ('owner', 'member')),
  PRIMARY KEY (room_id, jid)) WITHOUT ROWID;
CREATE VIEW owners AS SELECT room_id, jid FROM members WHERE role = 'owner';
CREATE TABLE rooms (id TEXT PRIMARY KEY,
    name TEXT NOT NULL DEFAULT 'a  ''quoted''  name',
    created_at TEXT NOT NULL DEFAULT (datetime('now')));
ALTER TABLE rooms ADD COLUMN topic TEXT;
CREATE TRIGGER rooms_touch AFTER UPDATE ON rooms BEGIN
    UPDATE rooms SET created_at = datetime('now') WHERE id = NEW.id;
END;
CREATE INDEX idx_members_jid ON members (jid) WHERE role = 'owner';
CREATE TABLE _migrations (version INTEGER PRIMARY KEY, description TEXT NOT NULL);
"""


def sqlite_document(directory, name, script, rows=None):
    path = Path(directory) / name
    connection = sqlite3.connect(path)
    connection.executescript(script)
    connection.commit()
    connection.close()
    return catalog.dump_sqlite(str(path), row_counts=True, rows=rows)


class SqliteCatalogTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)

    def document(self, name, script):
        return sqlite_document(self.directory.name, name, script)

    def test_the_same_schema_reached_two_ways_compares_identical(self):
        direct = self.document("direct.db", SQLITE_DIRECT)
        migrated = self.document("migrated.db", SQLITE_MIGRATED)
        self.assertEqual(catalog.compare(direct, migrated), [])
        self.assertEqual(
            catalog.render({**direct, "sources": {}}),
            catalog.render({**migrated, "sources": {}}),
        )

    def test_dump_describes_columns_indexes_and_foreign_keys(self):
        objects = self.document("direct.db", SQLITE_DIRECT)["objects"]
        self.assertTrue(objects["table members"]["without_rowid"])
        self.assertEqual(
            objects["table members"]["foreign_keys"],
            [{"columns": ["room_id"], "match": "NONE", "on_delete": "CASCADE",
              "on_update": "NO ACTION", "references": "rooms",
              "referenced_columns": ["id"]}],
        )
        self.assertEqual(objects["column rooms.topic"]["position"], 4)
        self.assertEqual(objects["column rooms.name"]["default"], "'a  ''quoted''  name'")
        self.assertTrue(objects["index idx_members_jid"]["partial"])
        self.assertEqual(objects["index sqlite_autoindex_rooms_1"]["origin"], "pk")

    def test_every_kind_of_change_is_reported(self):
        direct = self.document("direct.db", SQLITE_DIRECT)
        changed = self.document(
            "changed.db",
            SQLITE_DIRECT.replace("topic TEXT", "topic TEXT DEFAULT ''")
            .replace("WHERE role = 'owner';\nCREATE TRIGGER", "WHERE role = 'member';\nCREATE TRIGGER")
            .replace("CREATE VIEW owners AS SELECT room_id, jid FROM members WHERE role = 'owner';", "")
            + "CREATE INDEX idx_rooms_name ON rooms (name);",
        )
        lines = catalog.compare(direct, changed)
        text = "\n".join(lines)
        self.assertIn("~ column rooms.topic", text)
        self.assertIn("~ index idx_members_jid", text)
        self.assertIn("- view owners   (only in A)", text)
        self.assertIn("+ index idx_rooms_name   (only in B)", text)
        self.assertEqual(catalog.summarise(lines), "3 only in A, 1 only in B, 3 differ")

    def test_column_order_is_schema(self):
        first = self.document("first.db", "CREATE TABLE t (a TEXT, b TEXT);")
        second = self.document("second.db", "CREATE TABLE t (b TEXT, a TEXT);")
        self.assertIn("~ column t.a", catalog.compare(first, second))

    def test_normalisation_keeps_quoted_text_and_drops_layout(self):
        self.assertEqual(
            catalog.normalise_sqlite_sql(
                "CREATE TABLE t (\n  a TEXT DEFAULT 'x  --  y' , -- note\n  \"b  c\" INT /* gone */\n)"
            ),
            "CREATE TABLE t (a TEXT DEFAULT 'x  --  y', \"b  c\" INT)",
        )

    def test_normalisation_matches_the_server(self):
        # The same vector as the server's `normalise_sqlite_sql` test.
        self.assertEqual(
            catalog.normalise_sqlite_sql("CREATE INDEX i ON t ( a ,b )  WHERE a = '('"),
            "CREATE INDEX i ON t (a,b) WHERE a = '('",
        )

    def test_fingerprint_ignores_layout_and_sees_structure(self):
        paths = {}
        for name, script in (("direct", SQLITE_DIRECT), ("migrated", SQLITE_MIGRATED),
                             ("changed", SQLITE_DIRECT.replace("topic TEXT", "topic BLOB"))):
            self.document(f"{name}.db", script)
            paths[name] = str(Path(self.directory.name) / f"{name}.db")
        direct = catalog.fingerprint_sqlite(paths["direct"])
        self.assertEqual(direct, catalog.fingerprint_sqlite(paths["migrated"]))
        self.assertEqual(
            catalog.fingerprint_differences(direct, catalog.fingerprint_sqlite(paths["changed"])),
            ["~ table rooms"],
        )

    def test_table_contents_are_recorded_and_compared_on_request(self):
        script = "CREATE TABLE t (a TEXT, b BLOB); INSERT INTO t VALUES ('it''s', x'00ff');"
        first = sqlite_document(self.directory.name, "rows.db", script, rows=["t", "absent"])
        self.assertEqual(first["rows"], {"t": [{"a": "'it''s'", "b": "X'00FF'"}]})
        second = sqlite_document(
            self.directory.name, "other.db", script + "INSERT INTO t VALUES ('x', NULL);",
            rows=["t"])
        self.assertEqual(catalog.compare(first, second), [])
        self.assertEqual(
            catalog.compare(first, second, include_rows=True)[0], "~ contents t")

    def test_names_with_quotes_reach_sqlite_as_values(self):
        script = (
            'CREATE TABLE "it\'s ""odd""" (a TEXT REFERENCES "it\'s ""odd"""(a));'
            'CREATE INDEX "ix\'" ON "it\'s ""odd""" (a);'
            "INSERT INTO \"it's \"\"odd\"\"\" VALUES ('v');"
        )
        document = sqlite_document(
            self.directory.name, "quotes.db", script,
            rows=['it\'s "odd"', "x'); DROP TABLE t; --"])
        self.assertIn('column it\'s "odd".a', document["objects"])
        self.assertIn("index ix'", document["objects"])
        self.assertEqual(document["rows"], {'it\'s "odd"': [{"a": "'v'"}]})

    def test_uri_characters_in_the_path_stay_part_of_the_file_name(self):
        document = sqlite_document(
            self.directory.name, "a?mode=rwc#b%41.db", "CREATE TABLE t (a TEXT);")
        self.assertIn("table t", document["objects"])

    def test_row_counts_are_compared_only_on_request(self):
        empty = self.document("empty.db", "CREATE TABLE t (a TEXT);")
        filled = self.document("filled.db", "CREATE TABLE t (a TEXT); INSERT INTO t VALUES ('x');")
        self.assertEqual(catalog.compare(empty, filled), [])
        self.assertEqual(
            catalog.compare(empty, filled, include_row_counts=True),
            ["~ rows t: A has 0, B has 1"],
        )


class DocumentTests(unittest.TestCase):
    def document(self):
        return {
            "format": catalog.FORMAT,
            "engine": "sqlite",
            "environment": {},
            "row_counts": {"t": 1},
            "objects": {
                "table t": {"name": "t", "without_rowid": False, "foreign_keys": []},
                "index t_a": {"name": "t_a", "columns": ["a", "b"]},
            },
        }

    def test_list_properties_are_reported_by_element(self):
        left, right = self.document(), self.document()
        right["objects"]["index t_a"]["columns"] = ["a", "c"]
        self.assertEqual(
            catalog.compare(left, right),
            ["~ index t_a", "    columns:",
             '      A only: "b"',
             '      B only: "c"'],
        )

    def test_engines_are_not_compared_with_each_other(self):
        other = {**self.document(), "engine": "other"}
        self.assertEqual(
            catalog.compare(self.document(), other),
            ["! engine: A is sqlite, B is other"],
        )


if __name__ == "__main__":
    unittest.main()
