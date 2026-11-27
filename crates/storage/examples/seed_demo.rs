//! Fill a database with demo activity so the dashboard has something to
//! show before real tracking exists (Feature 3).
//!
//!     set TWOLOGIT_HOME=C:\temp\2logit-demo
//!     cargo run -p twologit-storage --example seed_demo
//!
//! Stop the engine first: the engine must be the only writer. The demo data
//! goes through the same single writer the engine uses, so it obeys every
//! rule (privacy checks, one open span, idempotent imports). Running it
//! again adds another set of local spans; imports are not duplicated.

use std::sync::Arc;

use twologit_core::{
    ActivityKind, AppPaths, Confidence, DeviceHint, DeviceKind, EndReason, ImportedSpan, MetaKey,
    ProviderEvent, ProviderMetadata, SourceId, SourceKind, SpanKey, SpanStart, SubjectKind,
    SubjectRef, TrackingMethod,
};
use twologit_storage::edits::{self, SpanCorrection};
use twologit_storage::{Clock, Database, UtcClock, WriterConfig, WriterHandle};

const MIN: i64 = 60_000;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let paths = AppPaths::resolve()?;
    let db = Database::open_default(&paths)?;
    println!("seeding {}", paths.database_path().display());
    let clock = Arc::new(UtcClock);
    let now = clock.now_ms();
    let writer = WriterHandle::start(db, clock, WriterConfig::default())?;
    let sink = writer.sink();

    let observer = SourceId::new("demo.observer")?;
    let importer = SourceId::new("demo.import")?;
    sink.emit(ProviderEvent::RegisterSource {
        id: observer.clone(),
        kind: SourceKind::LocalObserver,
        display_name: "Demo observer".into(),
    });
    sink.emit(ProviderEvent::RegisterSource {
        id: importer.clone(),
        kind: SourceKind::ExternalImport,
        display_name: "Demo music import".into(),
    });

    let app = |exe: &str, name: &str, category: &str| {
        SubjectRef::new(SubjectKind::Application, exe, name).with_category_hint(category)
    };
    let code = app("code.exe", "Visual Studio Code", "productivity");
    let browser = app("msedge.exe", "Microsoft Edge", "browsing");
    let chat = app("teams.exe", "Microsoft Teams", "communication");
    let site =
        SubjectRef::new(SubjectKind::Website, "docs.rs", "docs.rs").with_category_hint("browsing");
    let game =
        SubjectRef::new(SubjectKind::Game, "steam:620", "Portal 2").with_category_hint("games");

    let base = now - 4 * 60 * MIN;
    let mut n = 0u64;
    let mut span = |subject: &SubjectRef,
                    kind: ActivityKind,
                    start: i64,
                    end: i64,
                    meta: Option<ProviderMetadata>| {
        n += 1;
        let key = SpanKey::new(observer.clone(), n);
        let mut s = SpanStart::observed(key.clone(), subject.clone(), kind, start, 0);
        s.metadata = meta;
        sink.emit(ProviderEvent::SpanStarted(s));
        sink.emit(ProviderEvent::SpanEnded {
            key,
            at_ms: end,
            tz_offset_min: 0,
            reason: EndReason::Exited,
        });
    };
    let exe_meta = |exe: &str| ProviderMetadata::new().with(MetaKey::ExeName, exe).ok();

    // Code runs all along; in the foreground twice.
    span(
        &code,
        ActivityKind::AppRunning,
        base,
        base + 180 * MIN,
        exe_meta("code.exe"),
    );
    span(
        &code,
        ActivityKind::AppForeground,
        base + 5 * MIN,
        base + 50 * MIN,
        None,
    );
    span(
        &code,
        ActivityKind::AppForeground,
        base + 70 * MIN,
        base + 120 * MIN,
        None,
    );
    // Browser with an active website.
    span(
        &browser,
        ActivityKind::AppRunning,
        base + 10 * MIN,
        base + 200 * MIN,
        exe_meta("msedge.exe"),
    );
    span(
        &browser,
        ActivityKind::AppForeground,
        base + 50 * MIN,
        base + 70 * MIN,
        None,
    );
    span(
        &site,
        ActivityKind::WebActive,
        base + 52 * MIN,
        base + 68 * MIN,
        None,
    );
    span(
        &site,
        ActivityKind::WebOpen,
        base + 40 * MIN,
        base + 190 * MIN,
        None,
    );
    // Chat in the background, briefly in front.
    span(
        &chat,
        ActivityKind::AppRunning,
        base,
        base + 240 * MIN,
        exe_meta("teams.exe"),
    );
    span(
        &chat,
        ActivityKind::AppForeground,
        base + 120 * MIN,
        base + 130 * MIN,
        None,
    );
    // A game session.
    span(
        &game,
        ActivityKind::GameSession,
        base + 140 * MIN,
        base + 200 * MIN,
        None,
    );

    // Media playback: a show (two episodes today, one yesterday), a movie, an
    // online video, music, and one estimated session still playing.
    let media_meta = |app: &str, counts: &[(MetaKey, u64)]| {
        let mut m = ProviderMetadata::new().with(MetaKey::MediaApp, app).ok();
        if let Some(meta) = m.as_mut() {
            for (k, v) in counts {
                let _ = meta.insert(*k, *v);
            }
        }
        m
    };
    let show = SubjectRef::new(SubjectKind::TvShow, "demo show", "The Demo Show");
    let episode = |season: u64, ep: u64| {
        SubjectRef::new(
            SubjectKind::TvEpisode,
            format!("demo show|s{season:02}e{ep:02}"),
            format!("The Demo Show S{season:02}E{ep:02}"),
        )
        .with_parent(show.clone())
    };
    let ep_counts = |s: u64, e: u64| [(MetaKey::SeasonNumber, s), (MetaKey::EpisodeNumber, e)];
    span(
        &episode(2, 5),
        ActivityKind::MediaPlayback,
        base,
        base + 44 * MIN,
        media_meta("vlc.exe", &ep_counts(2, 5)),
    );
    span(
        &episode(2, 6),
        ActivityKind::MediaPlayback,
        base + 46 * MIN,
        base + 90 * MIN,
        media_meta(
            "vlc.exe",
            &[
                (MetaKey::SeasonNumber, 2),
                (MetaKey::EpisodeNumber, 6),
                (MetaKey::EpisodeEndNumber, 7),
            ],
        ),
    );
    span(
        &episode(2, 4),
        ActivityKind::MediaPlayback,
        base - 26 * 60 * MIN,
        base - 26 * 60 * MIN + 42 * MIN,
        media_meta("vlc.exe", &ep_counts(2, 4)),
    );
    span(
        &SubjectRef::new(SubjectKind::Movie, "demo movie|1999", "The Demo Movie"),
        ActivityKind::MediaPlayback,
        base - 3 * 24 * 60 * MIN,
        base - 3 * 24 * 60 * MIN + 118 * MIN,
        media_meta("mpc-hc64.exe", &[(MetaKey::ReleaseYear, 1999)]),
    );
    span(
        &SubjectRef::new(SubjectKind::Video, "demo video", "How demos are made"),
        ActivityKind::MediaPlayback,
        base + 100 * MIN,
        base + 112 * MIN,
        media_meta("chrome.exe", &[]),
    );
    let artist = SubjectRef::new(SubjectKind::Artist, "demo band", "Demo Band");
    for (i, title) in ["First Light", "Second Wind"].iter().enumerate() {
        let start = base + (120 + 5 * i as i64) * MIN;
        span(
            &SubjectRef::new(
                SubjectKind::MusicTrack,
                format!("demo band|{}", title.to_lowercase()),
                format!("Demo Band - {title}"),
            )
            .with_parent(artist.clone()),
            ActivityKind::MediaPlayback,
            start,
            start + 4 * MIN,
            media_meta("Spotify.exe", &[(MetaKey::TrackNumber, i as u64 + 1)]),
        );
    }
    {
        let key = SpanKey::new(observer.clone(), 9_000);
        let open = SubjectRef::new(
            SubjectKind::Movie,
            "demo movie 2|2021",
            "Another Demo Movie",
        );
        let mut s = SpanStart::observed(key, open, ActivityKind::MediaPlayback, now - 20 * MIN, 0);
        s.confidence = Confidence::Estimated;
        s.metadata = media_meta("vlc.exe", &[(MetaKey::ReleaseYear, 2021)]);
        sink.emit(ProviderEvent::SpanStarted(s));
    }

    // Imported plays from "another device".
    let album = SubjectRef::new(SubjectKind::MusicAlbum, "demo:album:1", "Demo Album")
        .with_category_hint("music");
    for (i, title) in ["Opening", "Interlude", "Finale"].iter().enumerate() {
        let start = base + (30 + 4 * i as i64) * MIN;
        sink.emit(ProviderEvent::SpanImported(ImportedSpan {
            source: importer.clone(),
            external_id: format!("demo-play-{i}"),
            subject: SubjectRef::new(SubjectKind::MusicTrack, format!("demo:track:{i}"), *title)
                .with_parent(album.clone()),
            kind: ActivityKind::MediaPlayback,
            start_ms: start,
            end_ms: start + 4 * MIN,
            start_tz_offset_min: 0,
            end_tz_offset_min: 0,
            tracking: TrackingMethod::ImportedExact,
            confidence: Confidence::Exact,
            device: DeviceHint::Other {
                id: "7d6b8c1e-2f3a-4b5c-9d8e-0f1a2b3c4d5e".into(),
                name: "Demo phone".into(),
                kind: DeviceKind::Phone,
            },
            metadata: None,
        }));
    }
    // Playback reported by media servers (service = first part of the source id).
    for (id, kind, name) in [
        ("plex.1", SourceKind::LocalObserver, "Demo Plex (live)"),
        (
            "jellyfin.2.history",
            SourceKind::ExternalImport,
            "Demo Jellyfin (history)",
        ),
    ] {
        sink.emit(ProviderEvent::RegisterSource {
            id: SourceId::new(id)?,
            kind,
            display_name: name.into(),
        });
    }
    let server_meta = |device: &str| {
        ProviderMetadata::new()
            .with(MetaKey::MediaDevice, device)
            .ok()
    };
    {
        let key = SpanKey::new(SourceId::new("plex.1")?, 1);
        let mut s = SpanStart::observed(
            key.clone(),
            episode(2, 3),
            ActivityKind::MediaPlayback,
            base - 90 * MIN,
            0,
        );
        s.metadata = server_meta("Living room TV");
        sink.emit(ProviderEvent::SpanStarted(s));
        sink.emit(ProviderEvent::SpanEnded {
            key,
            at_ms: base - 48 * MIN,
            tz_offset_min: 0,
            reason: EndReason::Exited,
        });
    }
    sink.emit(ProviderEvent::SpanImported(ImportedSpan {
        source: SourceId::new("jellyfin.2.history")?,
        external_id: "jf-play-1".into(),
        subject: SubjectRef::new(SubjectKind::Movie, "demo movie|1999", "The Demo Movie"),
        kind: ActivityKind::MediaPlayback,
        start_ms: base - 2 * 24 * 60 * MIN,
        end_ms: base - 2 * 24 * 60 * MIN + 110 * MIN,
        start_tz_offset_min: 0,
        end_tz_offset_min: 0,
        tracking: TrackingMethod::ImportedExact,
        confidence: Confidence::Exact,
        device: DeviceHint::Local,
        metadata: server_meta("Bedroom projector"),
    }));
    writer.flush_blocking()?;

    // A user correction, a tag and an excluded subject.
    writer.exec_blocking(move |conn| {
        let span_id: i64 = conn.query_row(
            "SELECT s.id FROM activity_spans s JOIN subjects j ON j.id = s.subject_id
             WHERE j.canonical_key = 'msedge.exe' AND s.kind = 'app_foreground'
             ORDER BY s.id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        edits::set_span_correction(
            conn,
            span_id,
            &SpanCorrection {
                start_utc_ms: Some(base + 55 * MIN),
                note: Some("demo: started a bit later".into()),
                ..SpanCorrection::default()
            },
            now,
        )?;
        let tag = edits::ensure_tag(conn, "demo", now)?;
        edits::tag_span(conn, span_id, tag)?;
        let teams: i64 = conn.query_row(
            "SELECT id FROM subjects WHERE kind = 'application' AND canonical_key = 'teams.exe'",
            [],
            |r| r.get(0),
        )?;
        edits::set_subject_excluded(conn, teams, true, now)?;
        Ok(())
    })?;

    let stats = writer.shutdown();
    println!(
        "done: {} events applied, {} rejected, {} duplicate imports ignored",
        stats.events_applied, stats.events_rejected, stats.duplicates_ignored
    );
    Ok(())
}
