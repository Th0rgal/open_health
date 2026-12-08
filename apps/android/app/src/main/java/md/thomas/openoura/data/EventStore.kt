package md.thomas.openoura.data

import android.database.sqlite.SQLiteDatabase
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.doubleOrNull
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.longOrNull
import kotlin.math.abs
import kotlin.math.max
import kotlin.math.min

/**
 * Shared DB reader for the on-device models. Sleep staging and activity detection both
 * need the same decoded-JSON event stream and time anchor; this is that read in one
 * place (the CVA model reads raw PPG blobs instead, so it opens the DB itself).
 *
 * Port of apps/ios/OuraApp/EventStore.swift.
 */
object EventStore {

    /**
     * A failed read must never masquerade as "no data": a truncated event list would wipe
     * every model-derived panel and get persisted by the summary cache.
     */
    class ReadException(message: String, cause: Throwable? = null) : Exception(message, cause)

    /** A decoded event row: ring timestamp (ds), tag, decoded JSON, capture unix time. */
    class Ev(
        val ds: Long,
        val tag: Int,
        val json: JsonObject?,
        val cu: Long,
        val body: ByteArray?,
    ) {
        /** A numeric field of the decoded JSON, or null when absent/not a number. */
        fun num(key: String): Double? = json?.get(key)?.jsonPrimitive?.doubleOrNull

        fun long(key: String): Long? = json?.get(key)?.jsonPrimitive?.longOrNull

        fun string(key: String): String? = json?.get(key)?.jsonPrimitive?.contentOrNull
    }

    private fun clockRelation(db: SQLiteDatabase): String {
        return try {
            db.rawQuery(
                "SELECT 1 FROM sqlite_master WHERE type='view' AND name='events_with_anchors'",
                null,
            ).use { c ->
                if (c.moveToFirst()) "events_with_anchors" else "events"
            }
        } catch (_: Exception) {
            "events"
        }
    }

    /**
     * All events with decoded JSON, ordered by sync order. Throws on any failure —
     * callers must distinguish "no data" (empty list) from "couldn't read".
     */
    fun decodedEvents(dbPath: String): List<Ev> {
        val db = try {
            // Read-only: the sync writer may hold the file. Rust owns the schema, so we
            // never let the framework try to create or upgrade it.
            SQLiteDatabase.openDatabase(dbPath, null, SQLiteDatabase.OPEN_READONLY)
        } catch (e: Exception) {
            throw ReadException("couldn't open the ring database: ${e.message}", e)
        }
        try {
            val relation = clockRelation(db)
            val sql = "SELECT ring_timestamp, tag, decoded_json, captured_unix, body FROM $relation " +
                "WHERE decoded_json IS NOT NULL OR (tag = 65 AND LENGTH(body) >= 14) ORDER BY captured_unix, id"
            val events = ArrayList<Ev>()
            db.rawQuery(sql, null).use { c ->
                while (c.moveToNext()) {
                    val tag = c.getInt(1)
                    val body = if (c.isNull(4)) null else c.getBlob(4)
                    // real_step packets (0x7E/0x7F) are 14-byte bodies. Parsing their JSON
                    // on hiking-heavy histories is a large share of the analysis RAM spike
                    // and the models never read that JSON.
                    val json = if (tag == 0x7E || tag == 0x7F) {
                        null
                    } else {
                        val text = c.getString(2) ?: continue
                        try {
                            SummaryJson.parseToJsonElement(text) as? JsonObject ?: continue
                        } catch (_: Exception) {
                            continue
                        }
                    }
                    events.add(Ev(c.getLong(0), tag, json, c.getLong(3), body))
                }
            }
            return events
        } catch (e: ReadException) {
            throw e
        } catch (e: Exception) {
            throw ReadException("ring database read was interrupted: ${e.message}", e)
        } finally {
            db.close()
        }
    }

    class Epoch(
        var minDs: Long,
        var maxDs: Long,
        var captureMin: Long,
        var captureMax: Long,
        var fallbackAnchorUnix: Long,
        val anchors: MutableList<Anchor>,
        val ringAnchors: MutableList<Anchor> = ArrayList(),
        val boots: MutableList<Long> = ArrayList(),
    )

    data class Anchor(val ds: Long, val unix: Long)

    /**
     * `ds` (ring_timestamp) is a per-boot relative deciseconds counter — it resets to ~0
     * every time the ring reboots. A single global anchor therefore mis-dates older boots
     * (data scattered months off). Recover each boot "epoch" by walking events in real
     * sync order (captured_unix, then insertion id) and splitting on backward jumps in
     * ds, then anchor each epoch independently.
     *
     * This is one of THREE implementations that must agree — see docs/clients.md:
     * `crates/oura-summary/src/ring_time.rs`, `tools/epoch_time.py`, and this file
     * (plus its iOS twin in EventStore.swift).
     *
     * Epoch construction and replay recovery are paid once per model run rather than
     * once per sample.
     */
    class RingClock(events: List<Ev>) {

        private val epochs: List<Epoch>
        private val anchorOffsetsDs: LongArray

        init {
            require(events.isNotEmpty()) { "RingClock needs at least one event" }
            val built = ArrayList<Epoch>()
            for (event in events) {
                val last = built.lastOrNull()
                if (last != null && event.ds >= last.maxDs - EPOCH_RESET_SLACK_DS) {
                    if (event.ds >= last.maxDs) {
                        last.maxDs = event.ds
                        last.fallbackAnchorUnix = event.cu
                    }
                    last.minDs = min(last.minDs, event.ds)
                    last.captureMin = min(last.captureMin, event.cu)
                    last.captureMax = maxOf(last.captureMax, event.cu)
                    if (event.tag == 0x42 || event.tag == 0x85) {
                        event.long("unix_time")?.let { unix ->
                            val a = Anchor(event.ds, unix)
                            last.anchors.add(a)
                            if (event.string("source") != "phone") {
                                last.ringAnchors.add(a)
                            }
                        }
                    }
                    if (event.tag == 0x41) {
                        last.boots.add(event.ds)
                    }
                } else {
                    val anchors = ArrayList<Anchor>()
                    val ringAnchors = ArrayList<Anchor>()
                    val boots = ArrayList<Long>()
                    if (event.tag == 0x42 || event.tag == 0x85) {
                        event.long("unix_time")?.let { unix ->
                            val a = Anchor(event.ds, unix)
                            anchors.add(a)
                            if (event.string("source") != "phone") {
                                ringAnchors.add(a)
                            }
                        }
                    }
                    if (event.tag == 0x41) {
                        boots.add(event.ds)
                    }
                    built.add(
                        Epoch(
                            minDs = event.ds,
                            maxDs = event.ds,
                            captureMin = event.cu,
                            captureMax = event.cu,
                            fallbackAnchorUnix = event.cu,
                            anchors = anchors,
                            ringAnchors = ringAnchors,
                            boots = boots,
                        )
                    )
                }
            }
            for (ep in built) {
                ep.anchors.sortBy { it.ds }
                ep.ringAnchors.sortBy { it.ds }
            }
            epochs = built
            anchorOffsetsDs = built
                .flatMap { it.anchors }
                .map { it.unix * 10 - it.ds }
                .sorted()
                .toLongArray()
        }

        private fun activeAnchors(epoch: Epoch, ds: Long): List<Anchor> {
            if (epoch.ringAnchors.isEmpty()) return epoch.anchors
            val bootBefore = epoch.boots.filter { it <= ds }.maxOrNull()
            val bootAfter = epoch.boots.filter { it > ds }.minOrNull()
            val ringInSameSegment = epoch.ringAnchors.any { a ->
                (bootBefore == null || a.ds >= bootBefore) && (bootAfter == null || a.ds < bootAfter)
            }
            return if (ringInSameSegment) epoch.ringAnchors else epoch.anchors
        }

        private fun interpolateIfConsistent(anchors: List<Anchor>, ds: Long, fallback: Double): Double {
            var low = 0
            var high = anchors.size
            while (low < high) {
                val mid = (low + high) / 2
                if (anchors[mid].ds < ds) low = mid + 1 else high = mid
            }
            if (low == 0 || low >= anchors.size) return fallback
            val next = anchors[low]
            val prev = anchors[low - 1]
            if (next.ds == ds) return next.unix.toDouble()
            if (next.ds <= prev.ds) return fallback
            val wall = (next.unix - prev.unix).toDouble()
            val counter = (next.ds - prev.ds) / 10.0
            val tolerance = max(ANCHOR_AGREEMENT_SECONDS, counter * ANCHOR_AGREEMENT_FRACTION)
            if (wall < counter - tolerance || wall > counter + tolerance) return fallback
            val frac = (ds - prev.ds).toDouble() / (next.ds - prev.ds).toDouble()
            return prev.unix.toDouble() + frac * (next.unix - prev.unix).toDouble()
        }

        /**
         * Map a raw ds to wall-clock seconds via the ring's authoritative time-sync.
         * [capturedUnix] selects the right boot when ds ranges overlap.
         */
        fun unixSeconds(ds: Long, capturedUnix: Long? = null): Double {
            val candidates = epochs.filter {
                ds >= it.minDs - EPOCH_RESET_SLACK_DS && ds <= it.maxDs + EPOCH_RESET_SLACK_DS
            }
            val epoch: Epoch = if (capturedUnix != null && candidates.isNotEmpty()) {
                candidates.minByOrNull { captureDistance(capturedUnix, it) }!!
            } else {
                candidates.minByOrNull { it.maxDs - it.minDs } ?: epochs.last()
            }

            val active = activeAnchors(epoch, ds)
            active.minByOrNull { abs(it.ds - ds) }?.let { anchor ->
                val nearest = anchor.unix.toDouble() + (ds - anchor.ds) / 10.0
                val predicted = interpolateIfConsistent(active, ds, nearest)
                if (capturedUnix == null ||
                    predicted <= (capturedUnix + FUTURE_SLACK_SECONDS).toDouble()
                ) {
                    return predicted
                }
            }

            // A from-zero recovery drain may replay an older boot after a newer one is
            // already stored. If the selected epoch projects an event more than six hours
            // beyond its phone capture time, fall back to the newest globally plausible
            // time_sync projection — otherwise replay fragments fabricate future days.
            if (capturedUnix != null) {
                latestPlausibleProjection(ds, capturedUnix)?.let { return it }
            }

            val fallback = epoch.fallbackAnchorUnix.toDouble() - (epoch.maxDs - ds) / 10.0
            return if (capturedUnix != null) {
                min(fallback, (capturedUnix + FUTURE_SLACK_SECONDS).toDouble())
            } else {
                fallback
            }
        }

        val latestUnix: Long
            get() = epochs.flatMap { it.anchors }.maxOfOrNull { it.unix }
                ?: epochs.maxOf { it.fallbackAnchorUnix }

        private fun captureDistance(capturedUnix: Long, epoch: Epoch): Long = when {
            capturedUnix < epoch.captureMin -> epoch.captureMin - capturedUnix
            capturedUnix > epoch.captureMax -> capturedUnix - epoch.captureMax
            else -> 0
        }

        private fun latestPlausibleProjection(ds: Long, capturedUnix: Long): Double? {
            val maxOffset = (capturedUnix + FUTURE_SLACK_SECONDS) * 10 - ds
            var low = 0
            var high = anchorOffsetsDs.size
            while (low < high) {
                val middle = low + (high - low) / 2
                if (anchorOffsetsDs[middle] <= maxOffset) low = middle + 1 else high = middle
            }
            if (low == 0) return null
            return (ds + anchorOffsetsDs[low - 1]) / 10.0
        }

        companion object {
            private const val EPOCH_RESET_SLACK_DS = 6L * 3600 * 10
            private const val FUTURE_SLACK_SECONDS = 6L * 3600
            private const val ANCHOR_AGREEMENT_SECONDS = 30.0 * 60.0
            private const val ANCHOR_AGREEMENT_FRACTION = 0.02
        }
    }
}
