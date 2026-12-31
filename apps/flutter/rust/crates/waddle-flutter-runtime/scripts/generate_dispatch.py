#!/usr/bin/env python3
"""Generate or verify rpc-schema.json from waddle-flutter-runtime's dispatch.rs."""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
DISPATCH_RS = HERE / "src" / "dispatch.rs"
RPC_SCHEMA_JSON = HERE / "rpc-schema.json"


def snake_case(name: str) -> str:
    return re.sub(r"(?<!^)(?=[A-Z])", "_", name).lower()


def strip_comments(source: str) -> str:
    return re.sub(r"//[^\n]*", "", source)


def extract_enum_body(source: str, enum_name: str) -> str:
    pattern = re.compile(rf"pub\(crate\)\s+enum\s+{re.escape(enum_name)}\s*\{{")
    match = pattern.search(source)
    if not match:
        raise RuntimeError(f"Could not find enum {enum_name} in {DISPATCH_RS}")
    start = match.end()
    depth = 1
    idx = start
    while idx < len(source) and depth > 0:
        ch = source[idx]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
        idx += 1
    if depth != 0:
        raise RuntimeError(f"Unclosed braces for enum {enum_name}")
    return source[start : idx - 1]


def split_top_level(text: str, sep: str = ",") -> list[str]:
    parts: list[str] = []
    cur: list[str] = []
    paren = brace = bracket = angle = 0
    for ch in text:
        if ch == "(":
            paren += 1
        elif ch == ")":
            paren = max(0, paren - 1)
        elif ch == "{":
            brace += 1
        elif ch == "}":
            brace = max(0, brace - 1)
        elif ch == "[":
            bracket += 1
        elif ch == "]":
            bracket = max(0, bracket - 1)
        elif ch == "<":
            angle += 1
        elif ch == ">":
            angle = max(0, angle - 1)
        if ch == sep and paren == brace == bracket == angle == 0:
            item = "".join(cur).strip()
            if item:
                parts.append(item)
            cur = []
        else:
            cur.append(ch)
    tail = "".join(cur).strip()
    if tail:
        parts.append(tail)
    return parts


def unwrap_box(rust_type: str) -> str:
    compact = re.sub(r"\s+", " ", rust_type.strip())
    if compact.startswith("Box<") and compact.endswith(">"):
        return compact[4:-1].strip()
    return compact


def parse_fields(body: str) -> dict[str, dict[str, object]]:
    fields: dict[str, dict[str, object]] = {}
    for raw_field in split_top_level(body):
        lines = [line.strip() for line in raw_field.splitlines() if line.strip()]
        attrs = [line for line in lines if line.startswith("#[")]
        decl = " ".join(line for line in lines if not line.startswith("#["))
        if ":" not in decl:
            continue
        name, raw_type = decl.split(":", 1)
        field_name = name.strip()
        field_type = unwrap_box(raw_type)
        has_default = any("serde" in attr and "default" in attr for attr in attrs)
        fields[field_name] = {
            "type": field_type,
            "optional": has_default or field_type.startswith("Option<"),
        }
    return fields


def parse_operations(source: str) -> dict[str, object]:
    body = extract_enum_body(source, "Operation")
    methods: dict[str, object] = {}
    for variant in split_top_level(body):
        lines = [line.strip() for line in variant.splitlines() if line.strip()]
        decl = " ".join(line for line in lines if not line.startswith("#["))
        if not decl:
            continue
        if "{" in decl:
            name, rest = decl.split("{", 1)
            struct_body = rest.rsplit("}", 1)[0]
            methods[snake_case(name.strip())] = {
                "kind": "struct",
                "fields": parse_fields(struct_body),
            }
        elif "(" in decl:
            name, rest = decl.split("(", 1)
            tuple_type = unwrap_box(rest.rsplit(")", 1)[0])
            methods[snake_case(name.strip())] = {
                "kind": "tuple",
                "type": tuple_type,
            }
        else:
            methods[snake_case(decl.strip())] = {"kind": "unit"}
    return dict(sorted(methods.items()))


def parse_outputs(source: str) -> dict[str, str | None]:
    body = extract_enum_body(source, "Output")
    outputs: dict[str, str | None] = {}
    for variant in split_top_level(body):
        lines = [line.strip() for line in variant.splitlines() if line.strip()]
        decl = " ".join(line for line in lines if not line.startswith("#["))
        if not decl:
            continue
        if "(" in decl:
            name, rest = decl.split("(", 1)
            outputs[name.strip()] = unwrap_box(rest.rsplit(")", 1)[0])
        else:
            outputs[decl.strip()] = None
    return dict(sorted(outputs.items()))


def render_schema() -> str:
    source = strip_comments(DISPATCH_RS.read_text(encoding="utf-8"))
    payload = {
        "envelope": {"tag": "method", "content": "args"},
        "methods": parse_operations(source),
        "outputs": parse_outputs(source),
    }
    return json.dumps(payload, indent=2, sort_keys=True) + "\n"


def main(argv: list[str]) -> int:
    check = argv == ["--check"]
    if argv and not check:
        print("Usage: generate_dispatch.py [--check]", file=sys.stderr)
        return 2
    rendered = render_schema()
    if check:
        if not RPC_SCHEMA_JSON.is_file():
            print(f"Missing {RPC_SCHEMA_JSON}; run generate_dispatch.py", file=sys.stderr)
            return 1
        current = RPC_SCHEMA_JSON.read_text(encoding="utf-8")
        if current != rendered:
            print(
                f"{RPC_SCHEMA_JSON} is out of date with {DISPATCH_RS}; run generate_dispatch.py",
                file=sys.stderr,
            )
            return 1
        return 0
    RPC_SCHEMA_JSON.write_text(rendered, encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
