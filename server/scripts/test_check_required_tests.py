#!/usr/bin/env python3
"""Contract tests for the required-test executed-name check."""
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


SCRIPT = Path(__file__).with_name("check_required_tests.py")
REQUIRED_LIST = Path(__file__).parent.parent / ".config/required-cluster-tests.txt"

# The JUnit shape cargo-nextest writes (one testsuite per binary id).
REPORT = """<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="3" failures="{failures}" errors="0">
    <testsuite name="waddle-server::it" tests="2">
        <testcase name="clustering_cluster_e2e::lone_survivor_and_isolation_fencing" classname="waddle-server::it" time="12.5"/>
        <testcase name="clustering_cluster_e2e::muc_join_routes_to_foreign_room_owner" classname="waddle-server::it" time="9.1">{failure}</testcase>
    </testsuite>
    <testsuite name="waddle-server" tests="1">
        <testcase name="ingress::tests::postgres_case" classname="waddle-server" time="0.4"/>
    </testsuite>
</testsuites>
"""


def junit_cases(test_names, *, failures=frozenset(), skipped=frozenset()):
    cases = []
    for test in test_names:
        binary, name = test.split(" ", 1)
        if test in failures:
            result = '<failure type="test failure">fixture failure</failure>'
        elif test in skipped:
            result = "<skipped/>"
        else:
            result = ""
        cases.append(f'<testcase name="{name}" classname="{binary}">{result}</testcase>')
    return "<testsuites><testsuite>" + "".join(cases) + "</testsuite></testsuites>"


class RequiredTestTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.required = self.root / "required.txt"
        self.report = self.root / "junit.xml"
        self.report.write_text(REPORT.format(failures=0, failure=""))
        self.executed = self.root / "executed.txt"

    def run_check(self, *reports):
        return subprocess.run(
            [sys.executable, str(SCRIPT), "--required", str(self.required),
             "--executed-out", str(self.executed), *map(str, reports or (self.report,))],
            text=True, capture_output=True, check=False)

    def test_all_required_tests_executed_passes_and_emits_names(self):
        self.required.write_text(
            "# two-process harness\n"
            "waddle-server::it clustering_cluster_e2e::lone_survivor_and_isolation_fencing\n"
            "\n"
            "waddle-server ingress::tests::postgres_case  # lib unit test\n")
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.executed.read_text().splitlines(), [
            "waddle-server ingress::tests::postgres_case",
            "waddle-server::it clustering_cluster_e2e::lone_survivor_and_isolation_fencing",
            "waddle-server::it clustering_cluster_e2e::muc_join_routes_to_foreign_room_owner",
        ])

    def test_required_test_that_did_not_run_fails_with_its_name(self):
        self.required.write_text(
            "waddle-server::it clustering_cluster_e2e::lone_survivor_and_isolation_fencing\n"
            "waddle-server::it xep0198_cross_node_resume::pure_two_node_detached_steal_race_exactly_one_winner\n")
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("did not run: waddle-server::it "
                      "xep0198_cross_node_resume::pure_two_node_detached_steal_race_exactly_one_winner", result.stderr)
        self.assertTrue(self.executed.is_file(), "executed names are emitted even on failure")

    def test_failure_log_lists_executed_names_of_the_affected_binary(self):
        self.required.write_text(
            "waddle-server::it clustering_cluster_e2e::lone_survivor_renamed\n")
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("executed in waddle-server::it: 2 tests", result.stderr)
        self.assertIn("  waddle-server::it clustering_cluster_e2e::lone_survivor_and_isolation_fencing",
                      result.stderr)
        self.assertNotIn("ingress::tests::postgres_case", result.stderr,
                         "binaries without a missing test are not dumped")

    def test_same_name_in_another_binary_does_not_count(self):
        self.required.write_text("waddle-server::other_binary clustering_cluster_e2e::lone_survivor_and_isolation_fencing\n")
        self.assertEqual(self.run_check().returncode, 1)

    def test_skipped_testcase_does_not_count_as_executed(self):
        self.report.write_text(REPORT.format(failures=0, failure="<skipped/>"))
        self.required.write_text(
            "waddle-server::it clustering_cluster_e2e::muc_join_routes_to_foreign_room_owner\n")
        self.assertEqual(self.run_check().returncode, 1)

    def test_failed_required_test_fails(self):
        self.report.write_text(REPORT.format(
            failures=1, failure='<failure type="test failure">panicked</failure>'))
        self.required.write_text(
            "waddle-server::it clustering_cluster_e2e::muc_join_routes_to_foreign_room_owner\n")
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("required test failed", result.stderr)

    def test_required_test_that_passed_on_a_retry_passes_and_is_reported(self):
        self.report.write_text(REPORT.format(
            failures=0, failure='<flakyFailure type="test failure">panicked</flakyFailure>'))
        self.required.write_text(
            "waddle-server::it clustering_cluster_e2e::muc_join_routes_to_foreign_room_owner\n")
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(
            "::warning title=Flaky test::waddle-server::it "
            "clustering_cluster_e2e::muc_join_routes_to_foreign_room_owner failed and then passed on a retry",
            result.stdout)

    def test_required_test_that_failed_every_try_fails_and_is_not_flaky(self):
        self.report.write_text(REPORT.format(
            failures=1,
            failure='<failure type="test failure">panicked</failure>'
                    '<rerunFailure type="test failure">panicked</rerunFailure>'))
        self.required.write_text(
            "waddle-server::it clustering_cluster_e2e::muc_join_routes_to_foreign_room_owner\n")
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("required test failed", result.stderr)
        self.assertNotIn("Flaky test", result.stdout)

    def test_names_from_several_shard_reports_are_combined(self):
        other = self.root / "shard-2.xml"
        other.write_text(
            '<testsuites><testsuite name="waddle-server::it">'
            '<testcase name="db_lineage_multiprocess::split_deployment_rejected" classname="waddle-server::it"/>'
            "</testsuite></testsuites>")
        self.required.write_text(
            "waddle-server::it db_lineage_multiprocess::split_deployment_rejected\n"
            "waddle-server::it clustering_cluster_e2e::lone_survivor_and_isolation_fencing\n")
        self.assertEqual(self.run_check(self.report, other).returncode, 0)

    def test_malformed_inputs_are_rejected(self):
        for content in ("only-one-field\n", "a b c\n", "# nothing required\n",
                        "bin test\nbin test\n"):
            self.required.write_text(content)
            self.assertEqual(self.run_check().returncode, 2, content)
        self.required.write_text("bin test\n")
        self.report.write_text("<testsuites><testsuite>")
        self.assertEqual(self.run_check().returncode, 2)
        self.report.write_text("<not-junit/>")
        self.assertEqual(self.run_check().returncode, 2)

    def test_committed_list_parses(self):
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "--required", str(REQUIRED_LIST), str(self.report)],
            text=True, capture_output=True, check=False)
        # The fixture report lacks most required tests; only parsing must succeed.
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("required test did not run", result.stderr)

    def test_standalone_checker_cannot_write_evidence(self):
        self.required.write_text("waddle-server ingress::tests::postgres_case\n")
        sidecar = self.root / "qualification-evidence.json"
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "--required", str(self.required),
             "--evidence-out", str(sidecar), "--candidate-sha", "0" * 40, str(self.report)],
            text=True, capture_output=True, check=False,
        )
        self.assertEqual(result.returncode, 2)
        self.assertFalse(sidecar.exists())

    def test_nested_failure_and_invalid_hierarchy_are_rejected(self):
        self.required.write_text("waddle-server ingress::tests::postgres_case\n")
        for report in (
            '<testsuites><testcase classname="waddle-server" name="x"/></testsuites>',
            '<testsuites><extra><testsuites/></extra></testsuites>',
            '<testsuite><testcase classname="waddle-server" name="x"><extra><failure/></extra></testcase></testsuite>',
        ):
            self.report.write_text(report)
            self.assertEqual(self.run_check().returncode, 2)


if __name__ == "__main__":
    unittest.main()
