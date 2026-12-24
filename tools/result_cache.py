"""Result caches for the dashboard's model runners, keyed by their exact inputs.

A runner recomputes its whole history on every dashboard rebuild, but a past day's
model inputs rarely change between two syncs. Each entry is keyed by a digest of
everything the model sees for one unit of work (a day, a set of PPG segments) plus
the model file's fingerprint, so a hit is the same answer the model would give: a
day whose data changed, was re-dated by a later clock anchor, or met a new model
simply has a new key. Nothing needs invalidating.

The file sits next to the DB (`<name>_cache.json`, like the sleep runner's
`nssa_cache.json`). An entry no run has used for RETAIN_S is dropped (a day whose
data changed leaves its old key behind), so the file stays about the size of one
history whichever runs — dashboard rebuild or a one-off CLI call — touch it. A
read-only data directory just means no cache.
"""
import hashlib
import json
import os
import time
from pathlib import Path

MISS = object()
RETAIN_S = 7 * 86400
# a hit refreshes its entry's last-use time on disk at most this often, so an
# all-hit run doesn't rewrite the file
TOUCH_S = 86400


def digest(*parts):
    """sha256 over `parts`: tensors / numpy arrays by dtype, shape and raw bytes (so
    NaN padding hashes stably), anything else as canonical JSON."""
    h = hashlib.sha256()
    for part in parts:
        array = part.detach().cpu().numpy() if hasattr(part, "detach") else part
        if hasattr(array, "tobytes") and hasattr(array, "dtype"):
            h.update(f"{array.dtype}{array.shape}".encode())
            h.update(array.tobytes())
        else:
            h.update(json.dumps(part, sort_keys=True).encode())
        h.update(b"\0")
    return h.hexdigest()


class ResultCache:
    """`{key: [last_used_unix, value]}` on disk."""

    def __init__(self, db, name, version):
        self.path = Path(db).resolve().parent / f"{name}_cache.json"
        self.version = version
        self.now = int(time.time())
        try:
            data = json.loads(self.path.read_text())
            entries = data["entries"] if data.get("version") == version else {}
            self._entries = {k: v for k, v in entries.items()
                             if isinstance(v, list) and len(v) == 2}
        except (OSError, ValueError, KeyError, TypeError, AttributeError):
            self._entries = {}
        self._changed = False
        self.hits = self.misses = 0

    def get(self, key):
        entry = self._entries.get(key)
        if entry is None:
            self.misses += 1
            return MISS
        self.hits += 1
        if self.now - entry[0] > TOUCH_S:
            entry[0] = self.now
            self._changed = True
        return entry[1]

    def put(self, key, value):
        self._entries[key] = [self.now, value]
        self._changed = True

    def save(self):
        """Write the cache back if anything was added, refreshed or expired."""
        live = {k: v for k, v in self._entries.items() if self.now - v[0] <= RETAIN_S}
        if not self._changed and len(live) == len(self._entries):
            return
        tmp = self.path.with_name(f".{self.path.name}.{os.getpid()}.tmp")
        try:
            tmp.write_text(json.dumps({"version": self.version, "entries": live}))
            os.replace(tmp, self.path)  # atomic: a concurrent run never reads half a file
        except OSError:
            try:
                tmp.unlink()
            except OSError:
                pass
