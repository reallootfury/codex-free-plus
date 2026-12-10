"""Pure planner regressions; model weights are not required."""
import unittest
from local_bge_embed import batch_plan, MAX_BATCH, MAX_PADDED_TOKENS, MAX_ATTENTION_PAIRS

class BatchPlanTests(unittest.TestCase):
    def test_mixed_lengths_preserve_each_index_and_respect_budgets(self):
        lengths=[512,17,256,512,100,8,128,300]*6
        groups=list(batch_plan(lengths))
        self.assertEqual(sorted(i for group in groups for i in group),list(range(len(lengths))))
        for group in groups:
            width=max(lengths[i] for i in group)
            self.assertLessEqual(len(group),MAX_BATCH)
            self.assertLessEqual(len(group)*width,MAX_PADDED_TOKENS)
            self.assertLessEqual(len(group)*width*width,MAX_ATTENTION_PAIRS)

    def test_max_length_batch_uses_one_item(self):
        self.assertEqual(list(batch_plan([512]*8)),[[i] for i in range(8)])
        self.assertEqual(list(batch_plan([])),[])

    def test_invalid_token_lengths_rejected(self):
        for length in (0,513):
            with self.assertRaises(ValueError):
                list(batch_plan([length]))

if __name__=="__main__":
    unittest.main()
