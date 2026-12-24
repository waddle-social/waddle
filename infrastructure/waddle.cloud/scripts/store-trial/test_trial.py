import contextlib
import copy
import io
import json
from pathlib import Path
import shutil
import tempfile
import unittest
from unittest import mock

import trial

# The checks of a real run that passed.
GOOD = {
    "refused_without_password": True,
    "sfu_without_sentinel_password": "NOAUTH Authentication required.",
    "call_setup": {"participants": 3, "room_mapped_to_node_in_store": True},
    "failovers": [
        {"kind": "crash", "last_write_kept": True, "join the call": {"attempts": 68, "failed": 4}},
        {"kind": "freeze", "last_write_kept": True, "join the call": {"attempts": 111, "failed": 99}},
    ],
    "recording_through_failover": "EGRESS_ACTIVE",
    "recording": {"status": "EGRESS_COMPLETE", "error": "", "bytes": 12580411, "seconds": 34.0,
                  "codecs": ["aac", "h264"], "decode_errors": []},
    "restarts": [
        {"kind": "both data pods", "call_still_mapped": True},
        {"kind": "the whole store", "call_still_mapped": True},
    ],
    "without_a_replica": {"write": "OK", "write_with_min_replicas_1": "NOREPLICAS Not enough good replicas to write."},
    "call_at_end": {"publishers_still_in_call": 2, "reconnects": 0},
}

# What breaks, and the name of the one check that must fail.
BREAKS = [
    (("refused_without_password",), False, "the store and the sentinels refuse a client without a password"),
    (("sfu_without_sentinel_password",), "could not bind", "an SFU without the sentinel password stops with NOAUTH"),
    (("call_setup", "room_mapped_to_node_in_store"), False, "the room is mapped to its SFU in the store"),
    (("failovers", 1, "last_write_kept"), False, "failover 2 (freeze): the last write is kept"),
    (("recording_through_failover",), "EGRESS_FAILED", "the recording goes on through a failover"),
    (("recording", "status"), "EGRESS_ABORTED", "the recording completes without an error"),
    (("recording", "error"), "disk full", "the recording completes without an error"),
    (("recording", "bytes"), 0, "the recording can be played back"),
    (("recording", "decode_errors"), ["invalid data"], "the recording can be played back"),
    (("restarts", 1, "call_still_mapped"), False, "restart of the whole store: the call is still mapped"),
    (("without_a_replica", "write"), "NOREPLICAS", "the store takes writes without a replica"),
    (("call_at_end", "publishers_still_in_call"), 1, "the call goes on to the end without a reconnect"),
    (("call_at_end", "reconnects"), 1, "the call goes on to the end without a reconnect"),
]


def broken(path, value):
    report = copy.deepcopy(GOOD)
    *parents, last = path
    part = report
    for key in parents:
        part = part[key]
    part[last] = value
    return report


class FailedChecksTests(unittest.TestCase):
    def test_a_good_run_fails_no_check_whatever_the_joins_measured(self):
        self.assertEqual(trial.failed_checks(GOOD), [])

    def test_each_broken_result_fails_its_check(self):
        for path, value, name in BREAKS:
            with self.subTest(path=path):
                self.assertEqual(trial.failed_checks(broken(path, value)), [name])

    def test_a_recording_passes_on_a_machine_without_ffmpeg(self):
        report = copy.deepcopy(GOOD)
        report["recording"] = {"status": "EGRESS_COMPLETE", "error": "", "bytes": 12580411}
        self.assertEqual(trial.failed_checks(report), [])

    def test_a_missing_or_broken_recording_is_reported_and_does_not_stop_the_trial(self):
        with tempfile.TemporaryDirectory() as folder:
            self.assertEqual(trial.played_back(Path(folder) / "missing.mp4"), {"bytes": 0})
            path = Path(folder) / "call.mp4"
            path.write_bytes(b"not a recording")
            with mock.patch.object(trial, "run", side_effect=RuntimeError("ffprobe: invalid data")):
                self.assertEqual(trial.played_back(path), {"bytes": 15, "decode_errors": ["ffprobe: invalid data"]})


class MainTests(unittest.TestCase):
    def run_main(self, *options, result):
        """Run main without Docker. Returns its exit code, stdout, stderr, the work folder and whether it cleaned up."""
        work = []

        def trial_run(running):
            work.append(running.work)
            (running.work / "call.mp4").write_bytes(b"recording")
            if isinstance(result, Exception):
                raise result
            return result

        out, err, code = io.StringIO(), io.StringIO(), 0
        with mock.patch.object(trial, "trial_run", trial_run), mock.patch.object(trial.Trial, "cleanup") as cleanup, \
                mock.patch("sys.argv", ["trial.py", *options]), mock.patch.object(trial.signal, "signal"), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                trial.main()
            except SystemExit as stop:
                code = stop.code or 0
            except RuntimeError:
                code = 1  # What Python exits with.
        return code, out.getvalue(), err.getvalue(), work[0], cleanup.called

    def test_a_good_run_exits_0_and_removes_everything(self):
        code, out, _, work, cleaned = self.run_main(result=GOOD)
        self.assertEqual((code, json.loads(out), cleaned, work.exists()), (0, GOOD, True, False))

    def test_a_failed_check_exits_1_with_its_name_and_the_whole_report(self):
        report = broken(("failovers", 0, "last_write_kept"), False)
        code, out, err, work, cleaned = self.run_main(result=report)
        self.assertEqual((code, json.loads(out), cleaned, work.exists()), (1, report, True, False))
        self.assertIn("FAILED: failover 1 (crash): the last write is kept\n", err)

    def test_a_trial_that_stops_halfway_fails_and_removes_everything(self):
        code, _, _, work, cleaned = self.run_main(result=RuntimeError("timed out"))
        self.assertEqual((code, cleaned, work.exists()), (1, True, False))

    def test_keep_leaves_the_recording_and_names_its_folder(self):
        for result, want in ((GOOD, 0), (broken(("recording", "error"), "disk full"), 1), (RuntimeError("timed out"), 1)):
            with self.subTest(want=want):
                code, _, err, work, cleaned = self.run_main("--keep", result=result)
                self.addCleanup(shutil.rmtree, work, ignore_errors=True)
                self.assertEqual((code, cleaned, (work / "call.mp4").read_bytes()), (want, False, b"recording"))
                self.assertIn(str(work), err)


if __name__ == "__main__":
    unittest.main()
