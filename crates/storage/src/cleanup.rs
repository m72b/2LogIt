//! "Clean up old entries": delete what 2LogIt 0.7.0 and later no longer
//! store (the engine's `apps::gate`), written by older versions.
//!
//! Only finished spans of the application and website tracker
//! (`windows.apps`, observed, on this PC) are ever deleted:
//! * `app_foreground` and `web_active` shorter than [`SHORT_SPAN_MS`];
//! * `app_running` of an application with no `app_foreground` that stays
//!   (one that is not deleted itself) overlapping it, unless the same run
//!   of the application was used before a pause or sleep; and every
//!   `app_running` of the host programs the caller names.
//!
//! A span is never deleted when the user touched it (a correction, its
//! history, a tag, user metadata), an import or a mirror refers to it
//! (`import_hidden`, `file_import_spans`, `file_import_hides`,
//! `music_replaced`), it belongs to a game executable or a game candidate,
//! or a span that stays has it as its parent. The one exception to the last
//! rule are host programs: their foreground spans stay and lose their
//! parent (`parent_span_id ON DELETE SET NULL`), as 0.7.0 stores them
//! without one. That update touches only `parent_span_id`, which neither
//! `activity_spans_immutable_origin` nor `activity_spans_end_written_once`
//! watches. Subjects, categories and settings are never touched.
//!
//! The spans to delete are listed once, before the copy is made. Batches
//! delete only from that list, and each checks its spans again: whatever
//! changed since (an edit, a tag) can only keep more. A span that was still
//! open is not on the list, so the copy holds everything that is deleted.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, TransactionBehavior, named_params};
use twologit_core::query::{CleanupCounts, SHORT_SPAN_MS};
use twologit_core::{ActivityKind, UtcMillis};

use crate::error::Result;

/// Source of the application and website tracker.
const SOURCE: &str = "windows.apps";
/// Spans deleted per transaction.
pub const DEFAULT_BATCH: usize = 2_000;
/// Longest `app_foreground` span the (subject, start) index search allows
/// for; the few longer ones are looked at one by one. One very long span
/// would otherwise slow the search down for every application.
const LONG_MS: i64 = 6 * 3_600_000;

/// Conditions shared by every candidate `a`: a finished observed span of
/// the tracker on this PC that nothing refers to.
fn untouched(a: &str) -> String {
    format!(
        "{a}.source_id = '{SOURCE}' AND {a}.tracking_method = 'observed'
         AND {a}.status IN ('closed', 'recovered') AND {a}.end_utc_ms IS NOT NULL
         AND {a}.external_id IS NULL AND {a}.user_metadata IS NULL
         AND {a}.device_id = :device
         AND NOT EXISTS (SELECT 1 FROM span_corrections WHERE span_id = {a}.id)
         AND NOT EXISTS (SELECT 1 FROM correction_history WHERE span_id = {a}.id)
         AND NOT EXISTS (SELECT 1 FROM span_tags WHERE span_id = {a}.id)
         AND NOT EXISTS (SELECT 1 FROM import_hidden WHERE span_id = {a}.id)
         AND NOT EXISTS (SELECT 1 FROM file_import_spans WHERE span_id = {a}.id)
         AND NOT EXISTS (SELECT 1 FROM file_import_hides WHERE span_id = {a}.id)
         AND NOT EXISTS (SELECT 1 FROM music_replaced WHERE span_id = {a}.id)"
    )
}

/// `a` is an application that is not (or may become) a game.
fn plain_application(a: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM subjects AS {a}_s WHERE {a}_s.id = {a}.subject_id
                 AND {a}_s.kind = 'application'
                 AND NOT EXISTS (SELECT 1 FROM game_executables WHERE exe_key = {a}_s.canonical_key)
                 AND NOT EXISTS (SELECT 1 FROM game_candidates WHERE exe_key = {a}_s.canonical_key))"
    )
}

/// After a crash the recorded end is only the last sign of life: such a span
/// may have been longer, so it is not short.
fn short(a: &str) -> String {
    format!("({a}.status = 'closed' AND {a}.end_utc_ms - {a}.start_utc_ms < :short)")
}

/// `a` is a deletable `web_active` span.
fn deletable_web(a: &str) -> String {
    format!(
        "({a}.kind = 'web_active' AND {untouched} AND {short}
          AND EXISTS (SELECT 1 FROM subjects WHERE id = {a}.subject_id AND kind = 'website')
          AND NOT EXISTS (SELECT 1 FROM activity_spans WHERE parent_span_id = {a}.id))",
        untouched = untouched(a),
        short = short(a),
    )
}

/// `a` is a deletable `app_foreground` span: short, and every span below it
/// goes too.
fn deletable_foreground(a: &str) -> String {
    let c = format!("{a}_c");
    format!(
        "({a}.kind = 'app_foreground' AND {untouched} AND {short} AND {app}
          AND NOT EXISTS (SELECT 1 FROM activity_spans AS {c} WHERE {c}.parent_span_id = {a}.id
                          AND NOT coalesce({child}, 0)))",
        untouched = untouched(a),
        short = short(a),
        app = plain_application(a),
        child = deletable_web(&c),
    )
}

/// `a` is one of the host programs (`:hosts`, a JSON array of keys).
fn host(a: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM subjects WHERE id = {a}.subject_id
                 AND canonical_key IN (SELECT value FROM json_each(:hosts)))"
    )
}

/// `a` continues a run that was used before: since the last time the
/// application (or 2LogIt) ended, and not only paused or slept, it had an
/// `app_foreground` span that stays. Only spans of the same tracker on the
/// same PC count, and only ends before `a` started.
fn continues_use(a: &str) -> String {
    let (e, h) = (format!("{a}_e"), format!("{a}_h"));
    format!(
        "EXISTS (
            SELECT 1 FROM activity_spans AS {h}
            WHERE {h}.subject_id = {a}.subject_id AND +{h}.kind = 'app_foreground'
              AND {h}.device_id = {a}.device_id AND {h}.source_id = {a}.source_id
              AND {h}.start_utc_ms < {a}.start_utc_ms
              AND {h}.start_utc_ms >= coalesce((
                  SELECT {e}.end_utc_ms FROM activity_spans AS {e}
                  WHERE {e}.subject_id = {a}.subject_id AND +{e}.kind = 'app_running'
                    AND {e}.device_id = {a}.device_id AND {e}.source_id = {a}.source_id
                    AND {e}.start_utc_ms < {a}.start_utc_ms
                    AND {e}.end_utc_ms <= {a}.start_utc_ms
                    AND {e}.end_reason NOT IN ('sleep', 'paused', 'user_edit')
                  ORDER BY {e}.start_utc_ms DESC LIMIT 1), {min})
              AND NOT coalesce({fg}, 0))",
        min = i64::MIN + 1,
        fg = deletable_foreground(&h),
    )
}

/// `a` is a deletable `app_running` span.
fn deletable_running(a: &str) -> String {
    let (f, c, g) = (format!("{a}_f"), format!("{a}_c"), format!("{a}_g"));
    // The subjects counted as the same application: merged ones too.
    let target = format!(
        "coalesce((SELECT into_subject_id FROM subject_merges WHERE subject_id = {a}.subject_id),
                  {a}.subject_id)"
    );
    let group = format!(
        "(SELECT {a}.subject_id UNION SELECT {target}
          UNION SELECT subject_id FROM subject_merges WHERE into_subject_id = {target})"
    );
    // `f` stays and overlaps `a`, by its recorded or its corrected times.
    let overlaps = format!(
        "(({f}.start_utc_ms < {a}.end_utc_ms
           AND coalesce({f}.end_utc_ms, max({f}.last_seen_utc_ms, :now)) > {a}.start_utc_ms)
          OR ({f}_k.span_id IS NOT NULL
              AND coalesce({f}_k.corrected_start_utc_ms, {f}.start_utc_ms) < {a}.end_utc_ms
              AND coalesce({f}_k.corrected_end_utc_ms, {f}.end_utc_ms,
                           max({f}.last_seen_utc_ms, :now)) > {a}.start_utc_ms))
         AND NOT coalesce({fg}, 0)",
        fg = deletable_foreground(&f),
    );
    format!(
        "({a}.kind = 'app_running' AND {untouched} AND {app}
          AND ({host} OR (
              NOT EXISTS (
                  SELECT 1 FROM activity_spans AS {f}
                  LEFT JOIN span_corrections AS {f}_k ON {f}_k.span_id = {f}.id
                  WHERE {f}.subject_id IN {group} AND +{f}.kind = 'app_foreground'
                    AND {f}.start_utc_ms BETWEEN {a}.start_utc_ms - :window
                                             AND {a}.end_utc_ms + :window
                    AND {overlaps})
              AND NOT EXISTS (
                  SELECT 1 FROM json_each(:long) AS {f}_j
                  CROSS JOIN activity_spans AS {f} ON {f}.id = {f}_j.value
                  LEFT JOIN span_corrections AS {f}_k ON {f}_k.span_id = {f}.id
                  WHERE {f}.subject_id IN {group} AND {overlaps})
              AND NOT EXISTS (
                  SELECT 1 FROM span_corrections AS {g}_k
                  CROSS JOIN activity_spans AS {g} ON {g}.id = {g}_k.span_id
                  WHERE {g}_k.corrected_subject_id IN {group} AND +{g}.kind = 'app_foreground'
                    AND coalesce({g}_k.corrected_start_utc_ms, {g}.start_utc_ms) < {a}.end_utc_ms
                    AND coalesce({g}_k.corrected_end_utc_ms, {g}.end_utc_ms,
                                 max({g}.last_seen_utc_ms, :now)) > {a}.start_utc_ms)
              AND NOT {continued}))
          AND NOT EXISTS (
              SELECT 1 FROM activity_spans AS {c} WHERE {c}.parent_span_id = {a}.id
                AND NOT coalesce({child}, 0)
                AND NOT ({c}.kind = 'app_foreground' AND {host})))",
        untouched = untouched(a),
        app = plain_application(a),
        host = host(a),
        continued = continues_use(a),
        child = deletable_foreground(&c),
    )
}

/// Every candidate `a` (alias `a`) of kind `kind`.
fn candidates_sql(select: &str, only: &str, tail: &str) -> String {
    format!(
        "SELECT {select} FROM activity_spans AS a
         WHERE +a.kind IN ('app_foreground', 'web_active', 'app_running')
           AND a.source_id = '{SOURCE}' {only}
           AND CASE a.kind
                   WHEN 'web_active' THEN coalesce({web}, 0)
                   WHEN 'app_foreground' THEN coalesce({fg}, 0)
                   ELSE coalesce({run}, 0)
               END
         {tail}",
        web = deletable_web("a"),
        fg = deletable_foreground("a"),
        run = deletable_running("a"),
    )
}

/// What a run needs besides the candidates' own rows.
struct Context {
    device: String,
    hosts: String,
    /// Upper bound of how far an `app_foreground` span (with its
    /// correction) reaches from its recorded start, so the overlap check
    /// can use the (subject, start) index; at most [`LONG_MS`].
    window: i64,
    /// Ids of the spans that reach further, as a JSON array.
    long: String,
    now: UtcMillis,
}

fn context(conn: &Connection, hosts: &[&str], now: UtcMillis) -> Result<Context> {
    let device: String = conn.query_row("SELECT id FROM devices WHERE is_local = 1", [], |r| {
        r.get(0)
    })?;
    let reach = "max(coalesce(f.end_utc_ms, max(f.last_seen_utc_ms, ?1)),
                     coalesce(c.corrected_end_utc_ms, f.start_utc_ms))
                 - min(f.start_utc_ms, coalesce(c.corrected_start_utc_ms, f.start_utc_ms))";
    let (window, long): (i64, String) = conn.query_row(
        &format!(
            "SELECT coalesce(max(reach) FILTER (WHERE reach <= ?2), 0),
                    json_group_array(id) FILTER (WHERE reach > ?2)
             FROM (SELECT f.id AS id, {reach} AS reach
                   FROM activity_spans AS f LEFT JOIN span_corrections AS c ON c.span_id = f.id
                   WHERE f.kind = 'app_foreground')"
        ),
        [now, LONG_MS],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    // Cannot fail for strings; no hosts is the safe side (fewer deletions).
    let hosts = serde_json::to_string(hosts).unwrap_or_else(|_| "[]".to_owned());
    Ok(Context {
        device,
        hosts,
        window: window.max(0),
        long,
        now,
    })
}

fn kind_of(value: &str) -> Option<ActivityKind> {
    value.parse().ok()
}

/// Count what a clean-up would delete now. Read-only (works on the reader's
/// connection). `hosts`: canonical keys of the host programs.
pub fn preview(conn: &Connection, hosts: &[&str], now: UtcMillis) -> Result<CleanupCounts> {
    crate::queries::snapshot(conn, |c| count_in(c, hosts, now))
}

fn count_in(conn: &Connection, hosts: &[&str], now: UtcMillis) -> Result<CleanupCounts> {
    let ctx = context(conn, hosts, now)?;
    let sql = candidates_sql("a.kind, count(*)", "", "GROUP BY a.kind");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(named_params! {
        ":device": ctx.device, ":hosts": ctx.hosts, ":short": SHORT_SPAN_MS,
        ":window": ctx.window, ":long": ctx.long, ":now": ctx.now,
    })?;
    let mut counts = CleanupCounts::default();
    while let Some(row) = rows.next()? {
        let kind: String = row.get(0)?;
        let n: i64 = row.get(1)?;
        if let Some(kind) = kind_of(&kind) {
            counts.add(kind, n as u64);
        }
    }
    Ok(counts)
}

/// The spans a clean-up would delete, all of them or only among `ids`.
fn list_in(
    conn: &Connection,
    hosts: &[&str],
    ids: Option<&[i64]>,
    now: UtcMillis,
) -> Result<(Vec<i64>, CleanupCounts)> {
    let ctx = context(conn, hosts, now)?;
    // With a list, start from it instead of reading every span.
    let only = match ids {
        Some(_) => "AND a.id IN (SELECT value FROM json_each(:ids))",
        None => "AND :ids IS NULL",
    };
    let sql = candidates_sql("a.id, a.kind", only, "ORDER BY a.id");
    let ids = ids.map(|v| serde_json::Value::from(v.to_vec()).to_string());
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(named_params! {
        ":device": ctx.device, ":hosts": ctx.hosts, ":short": SHORT_SPAN_MS,
        ":window": ctx.window, ":long": ctx.long, ":now": ctx.now, ":ids": ids,
    })?;
    let mut counts = CleanupCounts::default();
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        found.push(row.get(0)?);
        let kind: String = row.get(1)?;
        if let Some(kind) = kind_of(&kind) {
            counts.add(kind, 1);
        }
    }
    Ok((found, counts))
}

/// The first step of a run, on the writer's connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    pub counts: CleanupCounts,
    /// The copy of the database; `None` when there is nothing to delete.
    pub backup: Option<PathBuf>,
    /// The spans to delete: finished ones that the copy holds. Pass them to
    /// [`delete_batch`] in parts; nothing else may be deleted.
    pub ids: Vec<i64>,
}

/// List what to delete, and when there is anything copy the database next to
/// `db_path` first ([`crate::back_up_before_cleanup`]). An error (the
/// copy failed) means nothing may be deleted.
pub fn prepare(
    conn: &Connection,
    db_path: &Path,
    hosts: &[&str],
    now: UtcMillis,
) -> Result<Prepared> {
    let (ids, counts) = list_in(conn, hosts, None, now)?;
    let backup = if ids.is_empty() {
        None
    } else {
        Some(crate::db::back_up_before_cleanup(conn, db_path, now)?)
    };
    Ok(Prepared {
        counts,
        backup,
        ids,
    })
}

/// Delete those of `ids` (a part of [`Prepared::ids`]) that are still
/// candidates, in one transaction. Returns what was deleted.
pub fn delete_batch(
    conn: &mut Connection,
    hosts: &[&str],
    ids: &[i64],
    now: UtcMillis,
) -> Result<CleanupCounts> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (found, counts) = list_in(&tx, hosts, Some(ids), now)?;
    {
        let mut delete = tx.prepare("DELETE FROM activity_spans WHERE id = ?1")?;
        for id in &found {
            delete.execute([id])?;
        }
    }
    tx.commit()?;
    Ok(counts)
}

/// The whole clean-up at once (prepare, then every batch). The engine runs
/// the same steps as separate writer jobs so tracking goes on in between.
pub fn run(
    conn: &mut Connection,
    db_path: &Path,
    hosts: &[&str],
    now: UtcMillis,
    limit: usize,
) -> Result<(Prepared, CleanupCounts)> {
    let prepared = prepare(conn, db_path, hosts, now)?;
    let mut deleted = CleanupCounts::default();
    for ids in prepared.ids.chunks(limit.max(1)) {
        deleted.merge(&delete_batch(conn, hosts, ids, now)?);
    }
    Ok((prepared, deleted))
}
