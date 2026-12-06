#!/usr/bin/env python3
"""Regression coverage for the Rust import policy's permitted scopes."""
import importlib.util
import sys
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "check_rust_structure", Path(__file__).with_name("check-rust-structure.py")
)
structure = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = structure
spec.loader.exec_module(structure)


class ImportPolicyTests(unittest.TestCase):
    def test_allowed_imports(self):
        source = '''
        pub use child::*;
        pub(crate) use child::*;
        use std::collections::{HashMap, HashSet};
        use std::io::{self, Read};
        mod tests { use super::*; }
        mod imp { use super::*; }
        fn render() { use ErrorKind::*; }
        '''
        self.assertEqual(structure.violations(source), [])

    def test_external_file_parent_glob_is_rejected(self):
        self.assertEqual(len(structure.violations("use super::*;")), 1)

    def test_preludes_are_explicit_even_in_inline_modules(self):
        self.assertEqual(len(structure.violations(
            "mod tests { use gtk::prelude::*; }"
        )), 1)

    def test_module_level_enum_glob_is_rejected(self):
        self.assertEqual(len(structure.violations("use ErrorKind::*;")), 1)

    def test_mixed_imports_are_rejected(self):
        failures = structure.violations(
            "use std::{collections::HashMap, sync::{Arc, atomic::AtomicBool}};"
        )
        self.assertEqual(len(failures), 1)
        self.assertIn("multiple modules", failures[0][1])

    def test_comments_literals_and_nested_groups_do_not_change_scope(self):
        source = r'''
        // mod fake { use super::*;
        /* nested /* } */ mod fake { */
        const TEXT: &str = r##"mod fake { use super::*;"##;
        const OTHER: &str = "mod fake { \\";
        const BRACE: char = '{';
        use super::*;
        '''
        self.assertEqual(len(structure.violations(source)), 1)

    def test_use_tree_braces_do_not_count_as_inline_modules(self):
        source = "use std::collections::{HashMap, HashSet}; use super::*;"
        self.assertEqual(len(structure.violations(source)), 1)


class DoctestGuardTests(unittest.TestCase):
    def test_non_runnable_fences_are_allowed(self):
        source = "\n".join([
            "//! ```text",
            "//! hello",
            "//! ```",
            "/// ```ignore",
            "/// let x = 1;",
            "/// ```",
            "/// ```no_run",
            "/// let y = 2;",
            "/// ```",
            "/// ```compile_fail",
            "/// broken();",
            "/// ```",
            "/// ```sql",
            "/// SELECT 1;",
            "/// ```",
            "//! ```json",
            '//! {"ok": true}',
            "//! ```",
        ])
        self.assertEqual(structure.doctest_violations(source), [])

    def test_runnable_doctest_fences_are_rejected_and_closers_ignored(self):
        source = "\n".join([
            "/// ```",
            "/// let a = 1;",
            "/// ```",
            "/// ```rust",
            "/// let b = 2;",
            "/// ```",
            "/// ```rust,should_panic",
            "/// panic!();",
            "/// ```",
        ])
        failures = structure.doctest_violations(source)
        self.assertEqual([line for line, _ in failures], [1, 4, 7])

    def test_block_doc_comments_tilde_fences_and_indented_blocks_are_caught(self):
        source = "\n".join([
            "/**",
            " * ```rust",
            " * assert_eq!(1, 1);",
            " * ```",
            " */",
            "/*!",
            " * ~~~",
            " * assert_eq!(2, 2);",
            " * ~~~",
            " */",
            "/// Summary.",
            "///",
            "///     assert_eq!(3, 3);",
            "///     assert_eq!(4, 4);",
            "/// ~~~rust",
            "/// ```",
            "/// ~~~",
        ])
        failures = structure.doctest_violations(source)
        self.assertEqual([line for line, _ in failures], [2, 7, 13, 15])

    def test_strings_non_doc_comments_and_list_continuations_are_ignored(self):
        source = "\n".join([
            'const FIXTURE: &str = r##"',
            "/// ```rust",
            '/// assert!(true);',
            "/// ```",
            '"##;',
            "//// ```rust",
            "//// ```",
            "/* /** ```rust",
            " * ```",
            " */",
            "/*** ```rust",
            " * panic!();",
            " */",
            "/// 1. List item",
            "///     wrapped list continuation",
            "///     ```rust",
            "///     panic!();",
            "///     ```",
        ])
        self.assertEqual(structure.doctest_violations(source), [])

    def test_indented_fence_and_mixed_tab_after_blank_line_are_rejected(self):
        source = "\n".join([
            "/// Intro paragraph.",
            "///",
            "///     ```text",
            "///     not a fence",
            "///     ```",
            "///",
            "///  \tpanic!();",
        ])
        self.assertEqual(
            [line_no for line_no, _ in structure.doctest_violations(source)],
            [3, 7],
        )


if __name__ == "__main__":
    unittest.main()
