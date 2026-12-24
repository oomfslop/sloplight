import sys
from pathlib import Path
import unittest
sys.path.insert(0, str(Path(__file__).parents[1]))
from nightly_linux_qualification import final_ctest_result

class QualificationTests(unittest.TestCase):
    def test_modern_and_legacy_summary_are_accepted(self):
        for summary in ('100% tests passed out of 155', '100% tests passed, 0 tests failed out of 155'):
            result = final_ctest_result(summary)
            self.assertEqual((result['total'],result['passed'],result['failed'],len(result['skipped'])), (155,155,0,0))

    def test_failed_partial_and_skipped_are_rejected(self):
        for log in ('99% tests passed, 1 tests failed out of 155',
                    '100% tests passed out of 12',
                    '100% tests passed out of 155\n156 - hardware_other (Skipped)',
                    '155/155 Test #1: failed ***Failed\n100% tests passed out of 155',
                    'cache saved'):
            with self.subTest(log=log), self.assertRaises(ValueError): final_ctest_result(log)

    def test_last_suite_must_pass_even_after_an_earlier_success(self):
        with self.assertRaises(ValueError):
            final_ctest_result('100% tests passed out of 155\n99% tests passed, 1 tests failed out of 168')

if __name__ == '__main__': unittest.main()
