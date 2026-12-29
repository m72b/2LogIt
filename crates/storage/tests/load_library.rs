//! Query times on a large media and games history (200,000 spans). Ignored
//! by default; run it in release:
//! `cargo test --release -p twologit-storage --test load_library -- --ignored --nocapture`

use std::time::Instant;

use twologit_core::query::{
    ActivityDailyQuery, ActivityDailyView, GameQuery, GamesDailyQuery, MediaDailyQuery, MediaLevel,
    MediaLibraryQuery, MediaViewsDailyQuery, SpanQuery, TotalsGroupBy, TotalsQuery,
};
use twologit_storage::{Database, game_queries, media_queries, queries};

const SPANS: i64 = 200_000;
const VIEWS: i64 = 20_000;
const NOW: i64 = 1_790_000_000_000;
const DAY: i64 = 86_400_000;

/// Subjects `load-<i>`: 1-50 shows, 51-150 artists, 151-1150 episodes,
/// 1151-3150 tracks, 3151-3350 movies, 3351-3550 videos, 3551-3650 games,
/// 3651-3850 applications. Spans every 5 minutes for about two years.
fn fill(db: &Database) {
    let conn = db.connection();
    let device = db.device_id();
    conn.execute_batch(
        "INSERT INTO sources (id, kind, display_name) VALUES
             ('test.load', 'local_observer', 'Load'),
             ('youtube.import', 'external_import', 'YouTube');",
    )
    .unwrap();
    let subjects = |from: i64, to: i64| {
        conn.execute(
            "WITH RECURSIVE n(i) AS (SELECT ?1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
             INSERT INTO subjects (uuid, kind, canonical_key, detected_name, parent_subject_id,
                 created_utc_ms, updated_utc_ms)
             SELECT printf('%08x-0000-4000-8000-%012x', i, i),
                    CASE WHEN i <= 50 THEN 'tv_show' WHEN i <= 150 THEN 'artist'
                         WHEN i <= 1150 THEN 'tv_episode' WHEN i <= 3150 THEN 'music_track'
                         WHEN i <= 3350 THEN 'movie' WHEN i <= 3550 THEN 'video'
                         WHEN i <= 3650 THEN 'game' ELSE 'application' END,
                    'load-' || i, 'Item ' || i,
                    (SELECT p.id FROM subjects AS p WHERE p.canonical_key = 'load-' ||
                        CASE WHEN i BETWEEN 151 AND 1150 THEN (i - 151) / 20 + 1
                             WHEN i BETWEEN 1151 AND 3150 THEN 51 + (i - 1151) / 20 END),
                    ?3, ?3 FROM n",
            rusqlite::params![from, to, NOW],
        )
        .unwrap();
    };
    subjects(1, 150);
    subjects(151, 3850);
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < ?1 - 1)
         INSERT INTO activity_spans (uuid, subject_id, kind, device_id, source_id, start_utc_ms,
             end_utc_ms, last_seen_utc_ms, start_tz_offset_min, end_tz_offset_min,
             tracking_method, confidence, status, end_reason, created_utc_ms, updated_utc_ms)
         SELECT printf('%08x-0000-4000-8000-%012x', n.i, n.i), s.id,
                CASE WHEN s.kind = 'game' THEN 'game_session'
                     WHEN s.kind = 'application' THEN 'app_foreground'
                     ELSE 'media_playback' END,
                ?2, 'test.load', ?3 - (n.i + 1) * 300000, ?3 - n.i * 300000 - 100000,
                ?3 - n.i * 300000 - 100000, 0, 0, 'observed', 'exact', 'closed', 'exited', ?3, ?3
         FROM n JOIN subjects s ON s.canonical_key = 'load-' || (n.i * 7 % 3700 + 151)",
        rusqlite::params![SPANS, device, NOW],
    )
    .unwrap();
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < ?1 - 1)
         INSERT INTO media_views (subject_id, source_id, external_id, viewed_utc_ms,
             tz_offset_min, created_utc_ms)
         SELECT s.id, 'youtube.import', 'v' || n.i, ?2 - n.i * 3000000, 0, ?2
         FROM n JOIN subjects s ON s.canonical_key = 'load-' || (n.i % 200 + 3351)",
        rusqlite::params![VIEWS, NOW],
    )
    .unwrap();
    conn.execute_batch("ANALYZE").unwrap();
}

fn time(name: &str, run: &dyn Fn()) {
    // Best of three, so a cold cache does not decide.
    let mut best = u128::MAX;
    for _ in 0..3 {
        let t = Instant::now();
        run();
        best = best.min(t.elapsed().as_millis());
    }
    println!("{name}: {best} ms");
}

fn measure(db: &Database) {
    let conn = db.connection();
    let list = |q: SpanQuery| move || drop(queries::list_spans(conn, &q).unwrap());
    let history = SpanQuery {
        shown_only: true,
        active_only: true,
        limit: 100,
        ..SpanQuery::default()
    };
    time("history, all time", &list(history.clone()));
    time(
        "history, search",
        &list(SpanQuery {
            search: Some("item 19".into()),
            ..history.clone()
        }),
    );
    time(
        "history, one item",
        &list(SpanQuery {
            subject_id: Some(200),
            ..history
        }),
    );
    let all = TotalsQuery {
        from_ms: 0,
        to_ms: NOW,
        group_by: TotalsGroupBy::Subject,
        limit: 200,
    };
    time("report totals, all time", &|| {
        drop(queries::report_totals(conn, &all, NOW).unwrap())
    });
    time("totals by subject, all time", &|| {
        drop(queries::totals(conn, &all, NOW).unwrap())
    });
    let days: Vec<i64> = (0..=400).map(|d| NOW - (400 - d) * DAY).collect();
    time("activity daily, 400 days", &|| {
        drop(
            queries::activity_daily(
                conn,
                &ActivityDailyQuery {
                    day_boundaries_ms: days.clone(),
                    view: ActivityDailyView::Report,
                },
                NOW,
            )
            .unwrap(),
        )
    });
    let range = (NOW - 400 * DAY, NOW);
    time("media daily, 400 days", &|| {
        drop(
            media_queries::media_daily(
                conn,
                &MediaDailyQuery {
                    from_ms: range.0,
                    to_ms: range.1,
                    service: None,
                    subject_id: None,
                    media_types: vec![],
                },
                NOW,
            )
            .unwrap(),
        )
    });
    time("media views daily, 400 days", &|| {
        drop(
            media_queries::media_views_daily(
                conn,
                &MediaViewsDailyQuery {
                    from_ms: range.0,
                    to_ms: range.1,
                    subject_id: None,
                    media_types: vec![],
                },
            )
            .unwrap(),
        )
    });
    // The year in review reads a year in pages of 500, month by month.
    let pages = |from: i64, to: i64| {
        let mut offset = 0;
        loop {
            let query = SpanQuery {
                kind: Some(twologit_core::ActivityKind::MediaPlayback),
                from_ms: Some(from),
                to_ms: Some(to),
                limit: 500,
                offset,
                ..SpanQuery::default()
            };
            let page = queries::list_spans(conn, &query).unwrap();
            offset += page.items.len() as u64;
            if page.items.is_empty() || offset >= page.total {
                break;
            }
        }
    };
    let year = NOW - 365 * DAY;
    time("a year of media, by month", &|| {
        (0..12).for_each(|m| pages(year + m * 365 * DAY / 12, year + (m + 1) * 365 * DAY / 12));
    });
    time("a year of media, by week", &|| {
        (0..52).for_each(|w| pages(year + w * 365 * DAY / 52, year + (w + 1) * 365 * DAY / 52));
    });
    time("a year of media, at once", &|| pages(year, NOW));
    time("list games", &|| {
        drop(game_queries::list_games(conn, &GameQuery::default(), NOW).unwrap())
    });
    time("games daily, 400 days", &|| {
        drop(
            game_queries::games_daily(
                conn,
                &GamesDailyQuery {
                    from_ms: range.0,
                    to_ms: range.1,
                    subject_id: None,
                },
                NOW,
            )
            .unwrap(),
        )
    });
}

#[test]
#[ignore = "measurement, not a check"]
fn queries_on_a_large_media_history() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("t.db");
    let db = Database::open(&path).unwrap();
    let t = Instant::now();
    fill(&db);
    let size = std::fs::metadata(&path).unwrap().len() / (1 << 20);
    println!(
        "{SPANS} spans, {VIEWS} views, {size} MiB, filled in {} ms",
        t.elapsed().as_millis()
    );
    measure(&db);
    library(&db);
    // A tenth of the items merged into another (episodes, tracks, movies,
    // videos, games, applications), then the same again.
    db.connection()
        .execute(
            "INSERT INTO subject_merges (subject_id, into_subject_id, merged_utc_ms)
             SELECT s.id, s.id + 1, ?1 FROM subjects AS s
             WHERE s.id > 150 AND s.id % 10 = 0 AND s.id + 1 <= 3850
               AND (SELECT kind FROM subjects WHERE id = s.id + 1) = s.kind",
            [NOW],
        )
        .unwrap();
    let merged: i64 = db
        .connection()
        .query_row("SELECT count(*) FROM subject_merges", [], |r| r.get(0))
        .unwrap();
    println!("-- with {merged} merged entries");
    measure(&db);
    library(&db);
    let plan: Vec<String> = db
        .connection()
        .prepare(
            "EXPLAIN QUERY PLAN SELECT e.subject_id, e.excluded FROM activity_effective AS e
             WHERE e.kind = 'media_playback' AND e.start_utc_ms > 0",
        )
        .unwrap()
        .query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    println!("plan of activity_effective:\n  {}", plan.join("\n  "));
}

fn library(db: &Database) {
    let conn = db.connection();
    for (name, level) in [("groups", MediaLevel::Group), ("items", MediaLevel::Item)] {
        time(&format!("list media, {name}, all time"), &|| {
            drop(
                twologit_storage::media_queries::list_media(
                    conn,
                    &MediaLibraryQuery {
                        level,
                        ..MediaLibraryQuery::default()
                    },
                    NOW,
                )
                .unwrap(),
            )
        });
    }
}
