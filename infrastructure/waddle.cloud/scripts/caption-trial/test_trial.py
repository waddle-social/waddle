import unittest

from trial import word_errors, summarize


class TrialTests(unittest.TestCase):
    def test_word_error_counts_insertions_deletions_and_substitutions(self):
        self.assertEqual(word_errors("a b c d", "a x c"), 2)
        self.assertEqual(word_errors("A b", "a b extra"), 1)

    def test_missing_partial_or_excess_memory_fails_a_run(self):
        samples = [(0.5, 0.3, 0, 5)] * 20
        self.assertTrue(summarize(samples, 3999999999)["pass"])
        self.assertFalse(summarize(samples, 4000000001)["pass"])
        self.assertFalse(summarize([*samples, (None, 0.2, 0, 5)], 1000)["pass"])
