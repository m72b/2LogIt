-- Merged entries (ADR 0011): the user says two subjects are the same item
-- (a game found twice, a renamed executable, a show from two services).
-- Nothing recorded changes: trackers and imports keep writing to the
-- original subject, and every read resolves it to the subject it is merged
-- into. One level only: a subject that is merged into another can never be
-- a target itself, and a target is not merged away while it has entries (the
-- storage code refuses both), so there are no chains and no cycles.
-- Separating is deleting the row.
CREATE TABLE subject_merges (
    subject_id      INTEGER PRIMARY KEY REFERENCES subjects (id) ON DELETE CASCADE,
    into_subject_id INTEGER NOT NULL REFERENCES subjects (id) ON DELETE CASCADE,
    merged_utc_ms   INTEGER NOT NULL CHECK (merged_utc_ms >= 0),
    CHECK (subject_id <> into_subject_id)
) STRICT;

CREATE INDEX subject_merges_into ON subject_merges (into_subject_id);

-- Every subject with the subject it counts under and whether it is hidden:
-- its own exclusion or the exclusion of the subject it is merged into (a
-- merge never shows what the user excluded). For lookups by id; queries
-- that read many spans join subject_merges themselves.
CREATE VIEW subject_effective AS
SELECT s.id,
       s.kind,
       coalesce(m.into_subject_id, s.id)                      AS resolved_id,
       (s.excluded = 1 OR coalesce(t.excluded, 0) = 1)        AS excluded
FROM subjects AS s
LEFT JOIN subject_merges AS m ON m.subject_id = s.id
LEFT JOIN subjects AS t ON t.id = m.into_subject_id;

-- As in 0007, with the merge applied after the span correction: subject_id
-- is the subject the span counts under, unmerged_subject_id the corrected
-- subject before the merge. A merged span is also hidden when the subject it
-- is merged into is excluded, or when the group (show, artist, ...) of its
-- own item is excluded. The estimate check below still compares the
-- unmerged subjects, so imports and their dedup work as before.
DROP VIEW activity_effective;
CREATE VIEW activity_effective AS
SELECT t.id,
       t.uuid,
       t.kind,
       t.device_id,
       t.source_id,
       t.original_subject_id,
       t.original_start_utc_ms,
       t.original_end_utc_ms,
       t.resolved_subject_id                                  AS subject_id,
       t.unmerged_subject_id,
       t.start_utc_ms,
       t.end_utc_ms,
       t.last_seen_utc_ms,
       t.start_tz_offset_min,
       t.end_tz_offset_min,
       t.tracking_method,
       t.confidence,
       t.status,
       t.end_reason,
       t.external_id,
       t.parent_span_id,
       t.created_utc_ms,
       t.updated_utc_ms,
       t.corrected,
       t.span_excluded,
       (t.unmerged_excluded = 1 OR t.merge_hidden = 1)        AS subject_excluded,
       CASE
           WHEN t.span_excluded OR t.unmerged_excluded OR t.merge_hidden THEN 1
           WHEN t.source_id = 'trakt.history' AND t.kind = 'media_playback' THEN EXISTS (
               WITH matching_subjects(id) AS (
                   SELECT t.unmerged_subject_id
                   UNION ALL
                   SELECT unversioned.id
                   FROM subjects AS titled
                   JOIN subjects AS unversioned
                     ON unversioned.kind = 'movie'
                    AND unversioned.canonical_key = substr(titled.canonical_key, 1, length(titled.canonical_key) - 5)
                   WHERE titled.id = t.unmerged_subject_id
                     AND titled.kind = 'movie'
                     AND titled.canonical_key GLOB '*|[0-9][0-9][0-9][0-9]'
               ),
               candidates(id) AS (
                   SELECT candidate.id
                   FROM activity_spans AS candidate
                   WHERE candidate.subject_id IN (SELECT id FROM matching_subjects)
                     AND candidate.start_utc_ms < t.end_utc_ms
                     AND coalesce(candidate.end_utc_ms, candidate.last_seen_utc_ms) > t.start_utc_ms
                   UNION ALL
                   SELECT c.span_id
                   FROM span_corrections AS c
                   WHERE c.corrected_subject_id IN (SELECT id FROM matching_subjects)
                   UNION ALL
                   SELECT candidate.id
                   FROM activity_spans AS candidate
                   JOIN span_corrections AS c ON c.span_id = candidate.id
                   WHERE candidate.subject_id IN (SELECT id FROM matching_subjects)
                     AND (c.corrected_start_utc_ms IS NOT NULL OR c.corrected_end_utc_ms IS NOT NULL)
               )
               SELECT 1
               FROM candidates
               CROSS JOIN activity_corrected AS p
               WHERE p.id = candidates.id
                 AND p.kind = 'media_playback' AND p.status <> 'merged'
                 AND p.source_id <> 'trakt.history'
                 AND (p.tracking_method = 'observed'
                      OR p.source_id GLOB 'plex.*.history'
                      OR p.source_id GLOB 'jellyfin.*.history')
                 AND p.subject_id IN (SELECT id FROM matching_subjects)
                 AND p.span_excluded = 0 AND p.subject_excluded = 0
                 AND p.start_utc_ms < t.end_utc_ms
                 AND coalesce(p.end_utc_ms, p.last_seen_utc_ms) > max(t.start_utc_ms, p.start_utc_ms)
                 AND 2 * (min(t.end_utc_ms, coalesce(p.end_utc_ms, p.last_seen_utc_ms))
                          - max(t.start_utc_ms, p.start_utc_ms))
                     >= min(t.end_utc_ms - t.start_utc_ms,
                            coalesce(p.end_utc_ms, p.last_seen_utc_ms) - p.start_utc_ms)
           )
           ELSE 0
       END AS excluded
FROM (
    SELECT c.*,
           coalesce(m.into_subject_id, c.subject_id)          AS resolved_subject_id,
           c.subject_id                                       AS unmerged_subject_id,
           c.subject_excluded                                 AS unmerged_excluded,
           -- Only merged spans pay for this (CASE stops at the first match).
           CASE
               WHEN m.subject_id IS NULL THEN 0
               WHEN EXISTS (SELECT 1 FROM subjects AS target
                            WHERE target.id = m.into_subject_id AND target.excluded = 1) THEN 1
               ELSE EXISTS (SELECT 1 FROM subjects AS item
                            JOIN subject_effective AS grp ON grp.id = item.parent_subject_id
                            WHERE item.id = c.subject_id AND grp.excluded = 1)
           END                                                AS merge_hidden
    FROM activity_corrected AS c
    LEFT JOIN subject_merges AS m ON m.subject_id = c.subject_id
) AS t;