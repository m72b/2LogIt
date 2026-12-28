//! Query times on a large history. Ignored by default; run it in release:
//! `cargo test --release -p twologit-storage --test load -- --ignored --nocapture`

use std::time::Instant;

use twologit_core::query::{SpanQuery, TotalsGroupBy, TotalsQuery};
use twologit_storage::{Database, queries};

const SPANS: i64 = 300_000;
const NOW: i64 = 1_790_000_000_000;

#[test]
#[ignore = "measurement, not a check"]
fn queries_on_a_large_history() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("t.db");
    let db = Database::open(&path).unwrap();
    let conn = db.connection();
    let device = db.device_id();
    conn.execute_batch(
        "INSERT INTO sources (id, kind, display_name)
         VALUES ('test.load', 'local_observer', 'Load');",
    )
    .unwrap();
    // 2,000 songs, 200 applications and games, five years of spans.
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2200)
         INSERT INTO subjects (uuid, kind, canonical_key, detected_name, created_utc_ms,
             updated_utc_ms)
         SELECT printf('%08x-0000-4000-8000-%012x', i, i), CASE WHEN i <= 2000 THEN 'music_track' WHEN i <= 2100 THEN 'game'
                ELSE 'application' END,
                'load-' || i, 'Item ' || i, ?1, ?1 FROM n",
        [NOW],
    )
    .unwrap();
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < ?1 - 1)
         INSERT INTO activity_spans (uuid, subject_id, kind, device_id, source_id, start_utc_ms,
             end_utc_ms, last_seen_utc_ms, start_tz_offset_min, end_tz_offset_min,
             tracking_method, confidence, status, end_reason, created_utc_ms, updated_utc_ms)
         SELECT printf('%08x-0000-4000-8000-%012x', n.i, n.i), s.id, CASE s.kind WHEN 'music_track' THEN 'media_playback'
                WHEN 'game' THEN 'game_session' ELSE 'app_foreground' END,
                ?2, 'test.load', ?3 - (n.i + 1) * 500000, ?3 - n.i * 500000 - 200000,
                ?3 - n.i * 500000 - 200000, 0, 0, 'observed', 'exact', 'closed', 'exited', ?3, ?3
         FROM n JOIN subjects s ON s.canonical_key = 'load-' || (n.i * 7 % 2200 + 1)",
        rusqlite::params![SPANS, device, NOW],
    )
    .unwrap();
    let size = std::fs::metadata(&path).unwrap().len() / (1 << 20);
    println!("{SPANS} spans, {size} MiB");

    let time = |name: &str, run: &dyn Fn()| {
        let t = Instant::now();
        run();
        println!("{name}: {} ms", t.elapsed().as_millis());
    };
    let list = |q: SpanQuery| move || drop(queries::list_spans(conn, &q).unwrap());
    let history = SpanQuery {
        shown_only: true,
        active_only: true,
        limit: 100,
        ..SpanQuery::default()
    };
    time("history, all time", &list(history.clone()));
    time(
        "history, 7 days",
        &list(SpanQuery {
            from_ms: Some(NOW - 7 * 86_400_000),
            ..history.clone()
        }),
    );
    time(
        "history, search",
        &list(SpanQuery {
            search: Some("item 19".into()),
            ..history
        }),
    );
    for (name, from) in [("30 days", NOW - 30 * 86_400_000), ("all time", 0)] {
        let q = TotalsQuery {
            from_ms: from,
            to_ms: NOW,
            group_by: TotalsGroupBy::Subject,
            limit: 200,
        };
        time(&format!("report totals, {name}"), &|| {
            drop(queries::report_totals(conn, &q, NOW).unwrap())
        });
    }
}
