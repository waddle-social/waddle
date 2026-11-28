package social.waddle.android.feature.conversation

import social.waddle.android.client.MentionCandidate
import java.text.Normalizer

/**
 * The `@token` being completed at the cursor: char (UTF-16) indices over
 * the composer text; [start] points at the `@`, [end] is the cursor.
 */
data class MentionToken(
    val start: Int,
    val end: Int,
    val query: String,
)

/**
 * The active `@` autocomplete token under a collapsed cursor, or `null`.
 * Web parity: the text before the cursor must end in `@word` preceded by
 * start-of-text or whitespace (`(?:^|\s)@(\S*)$`), so `a@b` never arms
 * the popover.
 */
fun activeMentionToken(text: String, cursor: Int): MentionToken? {
    if (cursor < 0 || cursor > text.length) return null
    val match = ACTIVE_MENTION_TOKEN.find(text.substring(0, cursor)) ?: return null
    val query = match.groupValues[1]
    return MentionToken(start = cursor - query.length - 1, end = cursor, query = query)
}

/**
 * Candidate filter for the popover (web `mentionResults` parity):
 * case-insensitive contains over the display name OR the handle (room
 * nick / username, the localpart on Waddle), with a diacritics-folded
 * fallback, capped at [MENTION_RESULT_LIMIT] rows.
 */
fun filterMentionCandidates(
    candidates: List<MentionCandidate>,
    query: String,
): List<MentionCandidate> {
    if (query.isEmpty()) return candidates.take(MENTION_RESULT_LIMIT)
    val lower = query.lowercase()
    val folded = foldDiacritics(query)
    return candidates
        .filter { candidate ->
            listOfNotNull(candidate.display, candidate.handle).any { label ->
                label.lowercase().contains(lower) || foldDiacritics(label).contains(folded)
            }
        }
        .take(MENTION_RESULT_LIMIT)
}

/**
 * The popover rows for [query]: [filterMentionCandidates] over the room
 * candidates (broadcasts first, then matching occupants), followed by
 * the XEP-0055 directory hits for this query that are not already
 * listed (deduped by bare JID, case-insensitively), all within the same
 * row limit. Directory hits are the server's matches, so they are not
 * re-filtered by label.
 */
fun mentionPopoverResults(
    candidates: List<MentionCandidate>,
    query: String,
    directoryHits: List<MentionCandidate>,
): List<MentionCandidate> {
    val local = filterMentionCandidates(candidates, query)
    if (query.isEmpty() || directoryHits.isEmpty()) return local
    val listed = local.mapNotNullTo(mutableSetOf()) { it.jid?.lowercase() }
    val extra = directoryHits.filter { hit ->
        val jid = hit.jid?.lowercase()
        !hit.isBroadcast && jid != null && listed.add(jid)
    }
    return (local + extra).take(MENTION_RESULT_LIMIT)
}

private fun foldDiacritics(value: String): String =
    Normalizer.normalize(value, Normalizer.Form.NFD)
        .replace(COMBINING_MARKS, "")
        .lowercase()

private val ACTIVE_MENTION_TOKEN = Regex("""(?:^|\s)@(\S*)$""")
private val COMBINING_MARKS = Regex("[\\u0300-\\u036f]")
private const val MENTION_RESULT_LIMIT = 8
