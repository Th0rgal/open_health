"""Epoch-aware ring deciseconds -> wall clock, anchored by time-sync and RTC events.

Every runner maps each of its ~1M events through `make_unix_s` / `undated_reason`, so
the per-event lookups below go through a sorted index of each anchor list (built once,
see `_index`) and bisect, instead of re-sorting and scanning every anchor per event —
that scan made a dashboard rebuild quadratic in the length of the history. The answers
are identical to the plain definitions, ties included (pinned by test_epoch_time).
"""

from bisect import bisect_left, bisect_right
import json

EPOCH_RESET_SLACK_DS = 6 * 3600 * 10
FUTURE_SLACK_S = 6 * 3600
# Two anchors of one boot must agree on the counter rate (10 ds/s plus drift). A fresh
# ring's first days ran the counter erratically (weeks of ds in an hour), so nothing
# between two disagreeing anchors has a calendar day. Mirrors ANCHOR_AGREEMENT_* in
# crates/oura-summary/src/ring_time.rs and EventStore.RingClock on iOS.
ANCHOR_AGREEMENT_S = 30 * 60
ANCHOR_AGREEMENT_FRACTION = 0.02


class _Index:
    """One anchor (or ring-start) list, sorted once for bisecting."""

    __slots__ = ("items", "size", "sorted", "keys", "ukeys", "first")

    def __init__(self, items):
        self.items, self.size = items, len(items)
        self.sorted = sorted(items)
        self.keys = [_key(a) for a in self.sorted]
        # distinct ds values, and for each the first anchor at it in *list* order —
        # what `min(items, key=distance)` returns on a tie
        self.ukeys = sorted(set(self.keys))
        self.first = {}
        for pos, a in enumerate(items):
            self.first.setdefault(_key(a), (pos, a))


def _key(item):
    """An anchor's ds (anchors are `(ds, unix)`; ring starts are bare ds)."""
    return item if isinstance(item, (int, float)) else item[0]


_INDEXES = {}


def _index(items):
    """The sorted index of `items`, built on first use. Keyed by identity and holding a
    reference, so a freed list's id can't be reused for another; rebuilt if the list
    has grown since (build_epochs appends while it scans)."""
    hit = _INDEXES.get(id(items))
    if hit is None or hit.items is not items or hit.size != len(items):
        hit = _INDEXES[id(items)] = _Index(items)
    return hit


def _nearest(anchors, ds):
    """`min(anchors, key=lambda a: abs(a[0] - ds))`, by bisection."""
    ix = _index(anchors)
    i = bisect_left(ix.ukeys, ds)
    best = None
    for k in ix.ukeys[max(i - 1, 0):i + 1]:
        if best is None or abs(k - ds) < abs(best - ds):
            best = k
        elif abs(k - ds) == abs(best - ds):
            # equidistant on both sides: min() keeps whichever comes first in the list
            if ix.first[k][0] < ix.first[best][0]:
                best = k
    return ix.first[best][1]


def bracket(anchors, ds):
    """How the anchors on either side of `ds` relate: `("consistent", None)`, `("stalled",
    (before, after))` when the counter lost time between them (ring off; the later
    anchor's offset applies from the stall on), or `("erratic", None)` when the counter
    ran faster than wall time (nothing between them is datable). Outside the anchored
    range the nearest anchor extrapolates as usual."""
    ix = _index(anchors)
    anchors = ix.sorted
    idx = bisect_left(ix.keys, ds)
    if idx == 0 or idx >= len(anchors):
        return "consistent", None
    prev, nxt = anchors[idx - 1], anchors[idx]
    if nxt[0] == ds:
        return "consistent", None
    wall_s = nxt[1] - prev[1]
    counter_s = (nxt[0] - prev[0]) / 10.0
    tolerance = max(ANCHOR_AGREEMENT_S, counter_s * ANCHOR_AGREEMENT_FRACTION)
    if wall_s < counter_s - tolerance:
        return "erratic", None
    if wall_s > counter_s + tolerance:
        return "stalled", (prev, nxt)
    return "consistent", None


def clock_events_relation(con):
    """Return `events_with_anchors` when the phone-anchor view exists, else `events`."""
    row = con.execute(
        "SELECT 1 FROM sqlite_master WHERE type='view' AND name='events_with_anchors'"
    ).fetchone()
    return "events_with_anchors" if row else "events"


ANCHOR_TAGS = (0x42, 0x85)


def clock_rows(con, json_tags=(), json_when=None, relation=None):
    """Every decoded event as `(ds, tag, decoded_json, captured_unix)` in the order
    `build_epochs` needs, with the JSON fetched only for the clock anchors and
    `json_tags` (plus rows matching the SQL condition `json_when`), else None.

    `build_epochs` needs every row's ds and capture time but only the anchors' JSON;
    a runner needs JSON just for the events it reads. Fetching all of it was most of
    a runner's I/O, for rows it then ignored. `relation` overrides the table read
    (default: the phone-anchor view when it exists)."""
    tags = ",".join(str(int(t)) for t in (*ANCHOR_TAGS, *json_tags))
    cond = f"tag IN ({tags})" + (f" OR ({json_when})" if json_when else "")
    rel = relation or clock_events_relation(con)
    return con.execute(
        f"SELECT ring_timestamp, tag, CASE WHEN {cond} THEN decoded_json END, captured_unix "
        f"FROM {rel} WHERE decoded_json IS NOT NULL ORDER BY captured_unix, id"
    ).fetchall()


def _active_anchors(e, ds):
    ring_anchors = e[7] if len(e) > 7 else []
    if not ring_anchors:
        return e[5]
    # the ring's own anchors apply when one sits in the same boot as `ds`: between the
    # last ring_start at or before it and the first one after it
    boots = _index(e[6]).keys
    i = bisect_right(boots, ds)
    boot_before = boots[i - 1] if i > 0 else None
    boot_after = boots[i] if i < len(boots) else None
    keys = _index(ring_anchors).keys
    j = 0 if boot_before is None else bisect_left(keys, boot_before)
    if j < len(keys) and (boot_after is None or keys[j] < boot_after):
        return ring_anchors
    return e[5]


def _interpolate_consistent(anchors, ds, fallback):
    ix = _index(anchors)
    s = ix.sorted
    idx = bisect_left(ix.keys, ds)
    if idx == 0 or idx >= len(s):
        return fallback
    nxt, prev = s[idx], s[idx - 1]
    if nxt[0] == ds:
        return float(nxt[1])
    if nxt[0] <= prev[0]:
        return fallback
    frac = (ds - prev[0]) / (nxt[0] - prev[0])
    return prev[1] + frac * (nxt[1] - prev[1])


def build_epochs(rows):
    """Build boot epochs from `(ds, captured)` pairs or DB `(ds, tag, json, captured)` rows.

    Epoch layout stays list-based for existing callers:
    `[min_ds, max_ds, fallback_unix, capture_min, capture_max, [(ds, unix), ...],
    [ring_start ds, ...], [(ring_anchor_ds, unix), ...]]`.
    """
    normalized = []
    for row in rows:
        if len(row) >= 4:
            ds, tag, js, cu = row[0], row[1], row[2], row[3]
        else:
            ds, cu = row
            tag = js = None
        normalized.append((cu, ds, tag, js))
    epochs = []
    # Callers query by `(captured_unix, id)`. Do not sort by ds here: thousands of
    # rows share one capture second, and sorting those rows would erase reboot jumps.
    for cu, ds, tag, js in normalized:
        if epochs and ds >= epochs[-1][1] - EPOCH_RESET_SLACK_DS:
            e = epochs[-1]
            if ds >= e[1]:
                e[1], e[2] = ds, cu
            e[0], e[3], e[4] = min(e[0], ds), min(e[3], cu), max(e[4], cu)
        else:
            epochs.append([ds, ds, cu, cu, cu, [], [], []])
        if tag == 0x41:
            epochs[-1][6].append(ds)
        if tag in (0x42, 0x85) and js:
            try:
                parsed = json.loads(js)
                unix = parsed.get("unix_time")
                if unix is not None:
                    epochs[-1][5].append((ds, int(unix)))
                    if parsed.get("source") != "phone":
                        epochs[-1][7].append((ds, int(unix)))
            except (ValueError, TypeError):
                pass
    return epochs


def make_unix_s(epochs):
    """Return `f(ds, captured_unix=None)` using time-sync, with capture fallback."""
    def unix_s(ds, captured_unix=None):
        candidates = [e for e in epochs
                      if e[0] - EPOCH_RESET_SLACK_DS <= ds <= e[1] + EPOCH_RESET_SLACK_DS]
        if captured_unix is not None and candidates:
            def capture_distance(e):
                if captured_unix < e[3]:
                    return e[3] - captured_unix
                if captured_unix > e[4]:
                    return captured_unix - e[4]
                return 0
            e = min(candidates, key=capture_distance)
        elif candidates:
            e = min(candidates, key=lambda x: x[1] - x[0])
        else:
            e = epochs[-1]
        active = _active_anchors(e, ds)
        if active:
            anchor_ds, anchor_unix = _nearest(active, ds)
            nearest_predicted = anchor_unix + (ds - anchor_ds) / 10.0
            kind, pair = bracket(active, ds)
            if kind == "stalled":
                before, after = pair
                late = after[1] - (after[0] - ds) / 10.0
                early = before[1] + (ds - before[0]) / 10.0
                # A ring_start between the anchors marks the stall exactly.
                boots = [b for b in e[6] if before[0] < b <= after[0]]
                if boots:
                    if min(boots) <= ds < max(boots):
                        return None  # lost time cannot be assigned to one of several reboots
                    return late if ds >= max(boots) else early
                if captured_unix is None or late <= captured_unix + FUTURE_SLACK_S:
                    return late
                return early
            if kind == "consistent":
                predicted = _interpolate_consistent(active, ds, nearest_predicted)
                if captured_unix is None or predicted <= captured_unix + FUTURE_SLACK_S:
                    return predicted
            if kind == "erratic":
                return nearest_predicted  # undated; callers check is_dated()
            if captured_unix is not None:
                # Only borrow a boot's clock when this ds continues that boot's counter;
                # a rebooted ring restarts near zero and must not be projected through an
                # older boot that only ran at higher counts.
                plausible = [unix + (ds - anchor_ds) / 10.0
                             for epoch in epochs for anchor_ds, unix in epoch[5]
                             if unix + (ds - anchor_ds) / 10.0 <= captured_unix + FUTURE_SLACK_S
                             and epoch[0] - EPOCH_RESET_SLACK_DS <= ds <= epoch[1] + EPOCH_RESET_SLACK_DS]
                if plausible:
                    return max(plausible)
        fallback = e[2] - (e[1] - ds) / 10.0
        return min(fallback, captured_unix + FUTURE_SLACK_S) if captured_unix is not None else fallback
    return unix_s


def undated_reason(epochs, ds, captured_unix):
    """Return `None` when `(ds, captured_unix)` is dated, or one of
    `'missing_anchor'`, `'accelerated_counter'`, `'ambiguous_reboot_stall'`."""
    candidates = [e for e in epochs
                  if e[0] - EPOCH_RESET_SLACK_DS <= ds <= e[1] + EPOCH_RESET_SLACK_DS]
    if not candidates:
        return "missing_anchor"
    def capture_distance(e):
        if captured_unix < e[3]:
            return e[3] - captured_unix
        if captured_unix > e[4]:
            return captured_unix - e[4]
        return 0
    e = min(candidates, key=capture_distance)
    active = _active_anchors(e, ds)
    if active:
        kind, pair = bracket(active, ds)
        if kind == "erratic":
            return "accelerated_counter"
        if kind == "stalled":
            before, after = pair
            boots = [b for b in e[6] if before[0] < b <= after[0]]
            if boots and min(boots) <= ds < max(boots):
                return "ambiguous_reboot_stall"
            return None
        anchor_ds, anchor_unix = _nearest(active, ds)
        nearest_predicted = anchor_unix + (ds - anchor_ds) / 10.0
        predicted = _interpolate_consistent(active, ds, nearest_predicted)
        if predicted <= captured_unix + FUTURE_SLACK_S:
            return None
        if any(unix + (ds - anchor_ds) / 10.0 <= captured_unix + FUTURE_SLACK_S
               and epoch[0] - EPOCH_RESET_SLACK_DS <= ds <= epoch[1] + EPOCH_RESET_SLACK_DS
               for epoch in epochs for anchor_ds, unix in epoch[5]):
            return None
        return "accelerated_counter"
    return "missing_anchor"


def is_dated(epochs, ds, captured_unix):
    """False when the boot holding `ds` has no anchor and was downloaded in one go
    (so the only available time is the download time). Mirrors `ClockSource::is_dated`."""
    return undated_reason(epochs, ds, captured_unix) is None


def latest_unix(epochs):
    anchors = [unix for e in epochs for _, unix in e[5]]
    return max(anchors) if anchors else max(e[2] for e in epochs)
