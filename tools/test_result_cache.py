import json
import math
import tempfile
import unittest
from pathlib import Path

import numpy as np

import result_cache
from result_cache import MISS, ResultCache, digest


class DigestTests(unittest.TestCase):
    def test_arrays_hash_by_content_dtype_and_shape(self):
        a = np.array([[1.0, math.nan]], dtype=np.float32)
        self.assertEqual(digest(a), digest(a.copy()))  # NaN padding hashes stably
        self.assertNotEqual(digest(a), digest(a.astype(np.float64)))
        self.assertNotEqual(digest(a), digest(a.reshape(2, 1)))
        self.assertNotEqual(digest(a, 1), digest(a, 2))


class ResultCacheTests(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.db = Path(self.dir.name) / "oura.db"
        self.file = Path(self.dir.name) / "t_cache.json"

    def tearDown(self):
        self.dir.cleanup()

    def test_round_trip_and_version(self):
        c = ResultCache(self.db, "t", 1)
        self.assertIs(c.get("k"), MISS)
        c.put("k", {"v": [1, 2]})
        c.put("none", None)  # a cached "no result" is a hit, not a miss
        c.save()
        c = ResultCache(self.db, "t", 1)
        self.assertEqual(c.get("k"), {"v": [1, 2]})
        self.assertIsNone(c.get("none"))
        self.assertIs(ResultCache(self.db, "t", 2).get("k"), MISS)

    def test_unused_entries_expire_and_used_ones_stay(self):
        c = ResultCache(self.db, "t", 1)
        c.put("old", 1)
        c.put("used", 2)
        c.save()
        later = ResultCache(self.db, "t", 1)
        later.now += result_cache.RETAIN_S - 10
        self.assertEqual(later.get("used"), 2)  # refreshes its last use
        later.save()
        last = ResultCache(self.db, "t", 1)
        last.now += result_cache.RETAIN_S + 10
        # (an aged entry would still be a correct answer — keys are input digests —
        # expiry only bounds the file)
        self.assertEqual(last.get("used"), 2)
        last.save()
        self.assertEqual(set(json.loads(self.file.read_text())["entries"]), {"used"})

    def test_all_hit_run_does_not_rewrite(self):
        c = ResultCache(self.db, "t", 1)
        c.put("k", 1)
        c.save()
        before = self.file.stat().st_mtime_ns
        again = ResultCache(self.db, "t", 1)
        again.get("k")
        again.save()
        self.assertEqual(self.file.stat().st_mtime_ns, before)

    def test_corrupt_file_is_an_empty_cache(self):
        self.file.write_text("{not json")
        self.assertIs(ResultCache(self.db, "t", 1).get("k"), MISS)


if __name__ == "__main__":
    unittest.main()
