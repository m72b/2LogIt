-- One optional Trakt account. Only the public client ID and the encrypted
-- credential blob are saved here.
CREATE TABLE trakt_account (
    id               INTEGER PRIMARY KEY CHECK (id = 1),
    client_id        TEXT NOT NULL CHECK (length(client_id) BETWEEN 1 AND 256),
    protected        BLOB NOT NULL CHECK (length(protected) BETWEEN 16 AND 32768),
    last_sync_utc_ms INTEGER CHECK (last_sync_utc_ms IS NULL OR last_sync_utc_ms >= 0)
) STRICT;

CREATE INDEX span_corrections_subject ON span_corrections (corrected_subject_id)
    WHERE corrected_subject_id IS NOT NULL;

DROP VIEW activity_effective;
CREATE VIEW activity_corrected AS
SELECT
    s.id,
    s.uuid,
    s.kind,
    s.device_id,
    s.source_id,
    s.subject_id                                          AS original_subject_id,
    s.start_utc_ms                                        AS original_start_utc_ms,
    s.end_utc_ms                                          AS original_end_utc_ms,
    coalesce(c.corrected_subject_id, s.subject_id)        AS subject_id,
    coalesce(c.corrected_start_utc_ms, s.start_utc_ms)    AS start_utc_ms,
    coalesce(c.corrected_end_utc_ms, s.end_utc_ms)        AS end_utc_ms,
    s.last_seen_utc_ms,
    s.start_tz_offset_min,
    s.end_tz_offset_min,
    s.tracking_method,
    s.confidence,
    s.status,
    s.end_reason,
    s.external_id,
    s.parent_span_id,
    s.created_utc_ms,
    s.updated_utc_ms,
    (c.span_id IS NOT NULL)                               AS corrected,
    coalesce(c.excluded, 0)                               AS span_excluded,
    subj.excluded                                         AS subject_excluded
FROM activity_spans AS s
LEFT JOIN span_corrections AS c ON c.span_id = s.id
JOIN subjects AS subj ON subj.id = coalesce(c.corrected_subject_id, s.subject_id);

-- An estimate loses to a watch already recorded by 2LogIt for the same
-- subject when at least half the shorter session overlaps. Evaluate this at
-- read time so the result is independent of import order or later edits.
CREATE VIEW activity_effective AS
SELECT t.*,
       CASE
           WHEN t.span_excluded OR t.subject_excluded THEN 1
           WHEN t.source_id = 'trakt.history' AND t.kind = 'media_playback' THEN EXISTS (
               WITH matching_subjects(id) AS (
                   SELECT t.subject_id
                   UNION ALL
                   SELECT unversioned.id
                   FROM subjects AS titled
                   JOIN subjects AS unversioned
                     ON unversioned.kind = 'movie'
                    AND unversioned.canonical_key = substr(titled.canonical_key, 1, length(titled.canonical_key) - 5)
                   WHERE titled.id = t.subject_id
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
FROM activity_corrected AS t;
