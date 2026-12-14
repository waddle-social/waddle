import unittest

from trial import summarize, summarize_passes, word_errors


class TrialTests(unittest.TestCase):
    def test_word_error_counts_insertions_deletions_and_substitutions(self):
        self.assertEqual(word_errors("a b c d", "a x c"), 2)
        self.assertEqual(word_errors("A b", "a b extra"), 1)

    def test_missing_partial_or_excess_memory_fails_a_run(self):
        samples = [(0.5, 0.3, 0, 5)] * 20
        self.assertTrue(summarize(samples, 3999999999)["pass"])
        self.assertFalse(summarize(samples, 4000000001)["pass"])
        self.assertFalse(summarize([*samples, (None, 0.2, 0, 5)], 1000)["pass"])

    def test_missing_final_cannot_hide_behind_good_overall_accuracy(self):
        good = (0.5, 0.3, 0, 5)
        no_final = (0.5, None, 5, 5)
        result = summarize([good] * 19 + [no_final], 1000)
        self.assertEqual(result["missing_finals"], 1)
        self.assertFalse(result["pass"])

    def test_one_slow_pass_fails_even_when_pooled_p95_would_pass(self):
        fast = (0.5, 0.3, 0, 5)
        slow = (0.5, 1.1, 0, 5)
        result = summarize_passes([[fast] * 20, [fast] * 18 + [slow] * 2], 123)
        self.assertEqual(result["passes"], 2)
        self.assertEqual(result["segments"], 40)
        self.assertEqual(result["final_s"], 1.1)
        self.assertFalse(result["pass"])

    def test_failed_delivery_is_reported_separately_from_measured_delay(self):
        result = summarize_passes(
            [[(1.1, 0.6, 1, 5), (None, 0.7, 0, 5)], [(0.4, None, 5, 5), (0.8, 0.6, 0, 5)]],
            1000,
        )
        self.assertEqual(result["missing_partials"], 1)
        self.assertEqual(result["missing_finals"], 1)
        self.assertEqual(result["partial_s"], 1.1)
        self.assertEqual(result["final_s"], 0.7)
        self.assertFalse(result["pass"])

    def test_all_passes_must_meet_the_latency_accuracy_and_memory_limits(self):
        at_limit = [(1.5, 1.0, 1, 5)]
        self.assertTrue(summarize_passes([at_limit, at_limit], 4_000_000_000)["pass"])
        for failure in [(1.51, 1.0, 0, 5), (1.5, 1.0, 2, 5), (None, None, 5, 5)]:
            with self.subTest(failure=failure):
                self.assertFalse(summarize_passes([at_limit, [failure]], 1000)["pass"])
