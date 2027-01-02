//! Protocol 2 data requests: every request roundtrips through a real pipe to
//! a fake engine and back; errors and oversize responses are reported.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::json;
use twologit_ipc::Command;
use twologit_ipc::model::{ActivityDailyQuery, ActivityDailyView, ReportTotalRow, ReportTotals};
use twologit_ipc::model::{
    ActivityKind, CategoryRecord, Confidence, DbInfo, DeviceKind, DeviceRecord, Page, SourceKind,
    SourceRecord, SpanDetail, SpanQuery, SpanRecord, SpanStatus, SubjectKind, SubjectQuery,
    SubjectRecord, TableCount, TotalMetric, TotalRow, Totals, TotalsGroupBy, TotalsQuery,
    TrackingMethod,
};
use twologit_ipc::{
    Client, DataQuery, EngineApi, EngineStatus, ErrorCode, IpcError, IpcServer, QueryFuture,
    Response,
};

struct FakeData;

fn subject() -> SubjectRecord {
    SubjectRecord {
        id: 3,
        uuid: "00000000-0000-4000-8000-000000000003".into(),
        kind: SubjectKind::Application,
        canonical_key: "code.exe".into(),
        detected_name: "Visual Studio Code".into(),
        user_name: None,
        display_name: "Visual Studio Code".into(),
        category_id: Some(1),
        parent_subject_id: None,
        excluded: false,
        user_metadata: None,
        created_utc_ms: 1,
        updated_utc_ms: 2,
        merged_into_subject_id: None,
        merged_count: 0,
    }
}

fn span(id: i64) -> SpanRecord {
    SpanRecord {
        track_artist: None,
        track_album: None,
        track_album_artist: None,
        id,
        uuid: format!("00000000-0000-4000-8000-{id:012}"),
        kind: ActivityKind::AppForeground,
        device_id: "dev".into(),
        source_id: "windows.apps".into(),
        subject_id: 3,
        start_utc_ms: 1_000,
        end_utc_ms: Some(2_000),
        start_tz_offset_min: 60,
        end_tz_offset_min: Some(60),
        last_seen_utc_ms: 2_000,
        effective_subject_id: 3,
        effective_subject_name: "Visual Studio Code".into(),
        effective_subject_kind: SubjectKind::Application,
        effective_start_utc_ms: 1_500,
        effective_end_utc_ms: Some(2_000),
        tracking_method: TrackingMethod::Observed,
        confidence: Confidence::Exact,
        status: SpanStatus::Closed,
        end_reason: Some(twologit_ipc::model::EndReason::Exited),
        external_id: None,
        parent_span_id: None,
        corrected: true,
        span_excluded: false,
        subject_excluded: false,
        parent_subject_excluded: Some(false),
        show_name: None,
        show_subject_id: None,
        episode_length_ms: None,
        episode_count: None,
        excluded: false,
        created_utc_ms: 1,
        updated_utc_ms: 2,
    }
}

impl EngineApi for FakeData {
    fn status(&self) -> EngineStatus {
        EngineStatus {
            engine_version: "t".into(),
            uptime_secs: 0,
            pid: 0,
            db_schema_version: 2,
            provider_count: 0,
            paused_until_ms: None,
        }
    }
    fn version(&self) -> String {
        "t".into()
    }
    fn query(&self, query: DataQuery) -> QueryFuture {
        let response = match query {
            DataQuery::DbInfo => Response::DbInfo(DbInfo {
                schema_version: 2,
                device_id: "dev".into(),
                db_file_bytes: 4096,
                wal_file_bytes: 0,
                tables: vec![TableCount {
                    table: "activity_spans".into(),
                    rows: 1,
                }],
            }),
            DataQuery::Devices => Response::Devices {
                items: vec![DeviceRecord {
                    id: "dev".into(),
                    name: "This PC".into(),
                    kind: DeviceKind::Pc,
                    is_local: true,
                    first_seen_utc_ms: 5,
                }],
            },
            DataQuery::Sources => Response::Sources {
                items: vec![SourceRecord {
                    id: "manual".into(),
                    kind: SourceKind::Manual,
                    display_name: "Manual entry".into(),
                }],
            },
            DataQuery::Categories => Response::Categories {
                items: vec![CategoryRecord {
                    id: 1,
                    key: Some("productivity".into()),
                    name: "Productivity".into(),
                    parent_id: None,
                    builtin: true,
                }],
            },
            DataQuery::Subjects(q) => Response::Subjects(Page {
                items: vec![subject()],
                total: 1,
                limit: q.limit,
                offset: q.offset,
            }),
            DataQuery::Spans(q) if q.limit == 499 => {
                // Far beyond the frame limit.
                Response::Spans(Page {
                    items: (0..8_000).map(span).collect(),
                    total: 8_000,
                    limit: q.limit,
                    offset: q.offset,
                })
            }
            DataQuery::Spans(q) => Response::Spans(Page {
                items: vec![span(1), span(2)],
                total: 2,
                limit: q.limit,
                offset: q.offset,
            }),
            DataQuery::Span { id: 1 } => Response::Span(Box::new(SpanDetail {
                span: span(1),
                subject: subject(),
                provider_metadata: Some(json!({"exe_name": "code.exe"})),
                user_metadata: None,
                correction: None,
                history: vec![],
                history_total: 0,
                tags: vec![],
            })),
            DataQuery::Span { id } => {
                Response::error(ErrorCode::NotFound, format!("span {id} does not exist"))
            }
            DataQuery::Totals(q) => Response::Totals(Totals {
                from_ms: q.from_ms,
                to_ms: q.to_ms,
                group_by: q.group_by,
                rows: vec![TotalRow {
                    metric: TotalMetric::BackgroundRuntime,
                    subject_id: None,
                    subject_name: None,
                    total_ms: 42,
                    span_count: 1,
                }],
                truncated: false,
            }),
            DataQuery::ReportTotals(_) => Response::ReportTotals(ReportTotals {
                rows: vec![ReportTotalRow {
                    metric: TotalMetric::AppForeground,
                    subject_id: Some(3),
                    subject_name: Some(subject().display_name),
                    subject_kind: Some(SubjectKind::Application),
                    category_id: Some(1),
                    total_ms: 42,
                    span_count: 1,
                    last_active_ms: Some(42),
                }],
                truncated: false,
            }),
            DataQuery::ActivityDaily(q) => {
                assert_eq!(q.view, ActivityDailyView::Calendar);
                assert_eq!(q.day_boundaries_ms, [0, 86_400_000]);
                Response::ActivityDaily {
                    durations_ms: vec![42],
                }
            }
            DataQuery::GameCandidates => Response::GameCandidates { items: vec![] },
            DataQuery::MediaDaily(q) => Response::MediaDaily(twologit_ipc::model::MediaDaily {
                from_ms: q.from_ms,
                to_ms: q.to_ms,
                rows: vec![],
                truncated: false,
            }),
            DataQuery::MediaViewsDaily(q) => {
                Response::MediaViewsDaily(twologit_ipc::model::MediaViewsDaily {
                    from_ms: q.from_ms,
                    to_ms: q.to_ms,
                    rows: vec![],
                    truncated: false,
                })
            }
            DataQuery::MediaLibrary(q) => Response::MediaLibrary(twologit_ipc::model::Page {
                items: vec![],
                total: 0,
                limit: q.limit,
                offset: q.offset,
            }),
            DataQuery::MediaSessions(q) => Response::MediaSessions(twologit_ipc::model::Page {
                items: vec![],
                total: 0,
                limit: q.limit,
                offset: q.offset,
            }),
            DataQuery::Games(q) => Response::Games(twologit_ipc::model::Page {
                items: vec![],
                total: 0,
                limit: q.limit,
                offset: q.offset,
            }),
            DataQuery::GamesDaily(q) => Response::GamesDaily(twologit_ipc::model::GamesDaily {
                from_ms: q.from_ms,
                to_ms: q.to_ms,
                rows: vec![],
                truncated: false,
            }),
            DataQuery::SongCovers(q) => song_covers_at_the_budget(&q.subject_ids),
            DataQuery::CleanupPreview => {
                Response::CleanupPreview(twologit_ipc::model::CleanupPreview {
                    entries: cleanup_counts(),
                    db_file_bytes: 4096,
                })
            }
            DataQuery::Books(q) => Response::Books(Page {
                items: vec![book(4)],
                total: 1,
                limit: q.limit,
                offset: q.offset,
            }),
            DataQuery::Book { id } => Response::Book(book(id)),
            DataQuery::NextEpisodes(q) => {
                Response::NextEpisodes(twologit_ipc::model::NextEpisodes {
                    items: vec![twologit_ipc::model::NextEpisode {
                        imdb_id: "tt0944947".into(),
                        show_name: "Show".into(),
                        show_subject_id: None,
                        season: 1,
                        episode: 2,
                        title: None,
                        released_utc_ms: q.from_ms,
                    }],
                    show_count: 1,
                    received_utc_ms: Some(5),
                    fetched_utc_ms: None,
                })
            }
            DataQuery::ImportedTitle { subject_id } => {
                Response::ImportedTitle(twologit_ipc::model::ImportedTitle {
                    progress: vec![],
                    episodes: vec![twologit_ipc::model::ImportedEpisode {
                        season: 1,
                        episode: subject_id as u32,
                        watched_utc_ms: None,
                    }],
                })
            }
            DataQuery::Letterboxd(q) => Response::Letterboxd(Page {
                items: vec![twologit_ipc::model::LetterboxdMovie {
                    subject_id: 8,
                    duplicate_ids: vec![9],
                    title: "Film".into(),
                    year: Some(2019),
                    imdb_id: None,
                    rating: Some(9),
                    last_watched_utc_ms: Some(5),
                    watched_utc_ms: vec![5],
                    sent_utc_ms: q.sent.then_some(6),
                }],
                total: 1,
                limit: q.limit,
                offset: q.offset,
            }),
        };
        Box::pin(async move { response })
    }

    fn command(&self, command: Command) -> QueryFuture {
        match command {
            Command::SetMark {
                subject_id,
                status,
                rating,
            } => {
                return Box::pin(async move {
                    Response::Mark(twologit_ipc::model::Mark {
                        subject_id: subject_id + 1,
                        status,
                        rating,
                        updated_utc_ms: 7,
                    })
                });
            }
            Command::SaveBook { id, book: input } => {
                return Box::pin(async move {
                    Response::Book(twologit_ipc::model::Book {
                        title: input.title,
                        ..book(id.unwrap_or(9))
                    })
                });
            }
            Command::SetLetterboxdSent { subject_ids, .. } => {
                return Box::pin(async move {
                    Response::LetterboxdSent {
                        count: subject_ids.len() as u64,
                    }
                });
            }
            Command::ReadLetterboxdFile { offset, .. } => {
                return Box::pin(async move {
                    Response::LetterboxdFile(Page {
                        items: vec![],
                        total: 9,
                        limit: 200,
                        offset,
                    })
                });
            }
            Command::ImportLetterboxd { movies } => {
                return Box::pin(async move {
                    Response::LetterboxdImported(twologit_ipc::model::LetterboxdImported {
                        added: movies.len() as u64,
                        ..Default::default()
                    })
                });
            }
            Command::DeleteBook { id } => {
                return Box::pin(async move { Response::BookDeleted { id } });
            }
            _ => {}
        }
        if command == Command::CleanupRun {
            return Box::pin(async {
                Response::CleanupDone(twologit_ipc::model::CleanupResult {
                    deleted: cleanup_counts(),
                    backup_path: Some(r"C:\data\2logit.db.before-cleanup-20261228-153045".into()),
                })
            });
        }
        assert_eq!(
            command,
            Command::GamelobbyCoverFiles {
                key: "steam:620".into()
            }
        );
        Box::pin(async {
            Response::GameLobbyCoverFiles {
                files: vec!["cover.png".into()],
            }
        })
    }
}

fn book(id: i64) -> twologit_ipc::model::Book {
    twologit_ipc::model::Book {
        id,
        title: "Dune".into(),
        author: "Frank Herbert".into(),
        status: Some(twologit_ipc::model::MarkStatus::InProgress),
        rating: Some(9),
        pages: Some(412),
        page: Some(100),
        started_date: Some("2026-12-01".into()),
        finished_date: None,
        open_library_key: Some("/works/OL893415W".into()),
        cover_id: Some(11),
        created_utc_ms: 1,
        updated_utc_ms: 2,
    }
}

fn cleanup_counts() -> twologit_ipc::model::CleanupCounts {
    twologit_ipc::model::CleanupCounts {
        app_foreground: 10,
        web_active: 2,
        app_running: 3,
        total: 15,
    }
}

/// The largest answer the engine may give: data URIs filling the whole
/// response budget, spread over the maximum number of subjects.
fn song_covers_at_the_budget(ids: &[i64]) -> Response {
    use twologit_ipc::model::{
        MAX_SONG_COVER_IDS, SONG_COVERS_RESPONSE_BUDGET, SongCover, SongCoverEntry,
        SongCoverSource, SongCovers,
    };
    assert_eq!(ids.len(), MAX_SONG_COVER_IDS);
    let each = SONG_COVERS_RESPONSE_BUDGET / ids.len();
    let prefix = "data:image/jpeg;base64,";
    let items = ids
        .iter()
        .map(|&subject_id| SongCoverEntry {
            subject_id,
            cover: Some(SongCover {
                mime: "image/jpeg".into(),
                data_uri: format!("{prefix}{}", "A".repeat(each - prefix.len())),
                source: if subject_id % 2 == 0 {
                    SongCoverSource::Spotify
                } else {
                    SongCoverSource::Windows
                },
                exportable: subject_id % 2 != 0,
                album: Some("Album".into()),
            }),
        })
        .collect();
    Response::SongCovers(SongCovers {
        items,
        deferred: vec![],
    })
}

fn unique_pipe() -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    format!(
        r"\\.\pipe\2LogIt.test.data.{}.{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    )
}

#[tokio::test]
async fn every_data_request_roundtrips() {
    let name = unique_pipe();
    let server = IpcServer::start(&name, Arc::new(FakeData)).unwrap();
    let mut c = Client::connect(&name).await.unwrap();

    let info = c.db_info().await.unwrap();
    assert_eq!(info.schema_version, 2);
    assert_eq!(info.tables[0].rows, 1);
    assert_eq!(c.devices().await.unwrap()[0].kind, DeviceKind::Pc);
    assert_eq!(c.sources().await.unwrap()[0].id, "manual");
    assert_eq!(
        c.categories().await.unwrap()[0].key.as_deref(),
        Some("productivity")
    );
    let subjects = c
        .subjects(&SubjectQuery {
            limit: 7,
            offset: 3,
            ..SubjectQuery::default()
        })
        .await
        .unwrap();
    assert_eq!((subjects.limit, subjects.offset), (7, 3));
    assert_eq!(subjects.items[0], subject());
    let spans = c.spans(&SpanQuery::default()).await.unwrap();
    assert_eq!(spans.items, vec![span(1), span(2)]);
    let detail = c.span(1).await.unwrap();
    assert_eq!(detail.span, span(1));
    assert_eq!(detail.provider_metadata.unwrap()["exe_name"], "code.exe");
    match c.span(9).await {
        Err(IpcError::Remote {
            code: ErrorCode::NotFound,
            ..
        }) => {}
        other => panic!("expected not_found, got {other:?}"),
    }
    let totals = c
        .totals(&TotalsQuery {
            from_ms: 0,
            to_ms: 10,
            group_by: TotalsGroupBy::Kind,
            limit: 10,
        })
        .await
        .unwrap();
    assert_eq!(totals.rows[0].metric, TotalMetric::BackgroundRuntime);
    let report = c
        .report_totals(TotalsQuery {
            from_ms: 0,
            to_ms: 50,
            group_by: TotalsGroupBy::Subject,
            limit: 1,
        })
        .await
        .unwrap();
    assert_eq!(report.rows[0].subject_kind, Some(SubjectKind::Application));
    assert_eq!(
        c.activity_daily(ActivityDailyQuery {
            day_boundaries_ms: vec![0, 86_400_000],
            view: ActivityDailyView::Calendar,
        })
        .await
        .unwrap(),
        [42]
    );
    assert_eq!(
        c.gamelobby_cover_files("steam:620".into()).await.unwrap(),
        ["cover.png"]
    );
    // Song covers (protocol 10): an answer filling the whole budget still
    // fits into one frame.
    let covers = c.song_covers((1..=8).collect()).await.unwrap();
    assert_eq!(covers.items.len(), 8);
    let total: usize = covers
        .items
        .iter()
        .map(|e| e.cover.as_ref().unwrap().data_uri.len())
        .sum();
    assert!(total <= twologit_ipc::model::SONG_COVERS_RESPONSE_BUDGET);
    assert!(
        serde_json::to_vec(&Response::SongCovers(covers.clone()))
            .unwrap()
            .len()
            < twologit_ipc::MAX_FRAME_LEN
    );
    let spotify = &covers.items[1].cover.as_ref().unwrap();
    assert!(!spotify.exportable);
    // Clean-up (protocol 15).
    let preview = c.cleanup_preview().await.unwrap();
    assert_eq!(preview.entries, cleanup_counts());
    assert_eq!(preview.db_file_bytes, 4096);
    let done = c.cleanup_run().await.unwrap();
    assert_eq!(done.deleted.total, 15);
    assert!(done.backup_path.unwrap().ends_with("20261228-153045"));
    // Statuses, books, next episodes (protocol 16).
    use twologit_ipc::model::{BookInput, BookQuery, MarkStatus, NextEpisodesQuery};
    let mark = c
        .set_mark(12, Some(MarkStatus::Finished), Some(9))
        .await
        .unwrap();
    assert_eq!(
        (mark.subject_id, mark.status, mark.rating),
        (13, Some(MarkStatus::Finished), Some(9))
    );
    let mark = c.set_mark(12, None, None).await.unwrap();
    assert_eq!((mark.status, mark.rating), (None, None));
    let books = c.list_books(BookQuery::default()).await.unwrap();
    assert_eq!(books.items, vec![book(4)]);
    assert_eq!(c.get_book(5).await.unwrap(), book(5));
    let input = BookInput {
        title: "Emma".into(),
        ..BookInput::default()
    };
    assert_eq!(c.save_book(None, input.clone()).await.unwrap().id, 9);
    assert_eq!(c.save_book(Some(3), input).await.unwrap().title, "Emma");
    assert_eq!(c.delete_book(3).await.unwrap(), 3);
    let next = c
        .list_next_episodes(NextEpisodesQuery {
            from_ms: 100,
            to_ms: 200,
            first_per_show: false,
            limit: 50,
        })
        .await
        .unwrap();
    assert_eq!(next.items[0].released_utc_ms, 100);
    let query = twologit_ipc::model::LetterboxdQuery {
        sent: true,
        ..Default::default()
    };
    let said = c.imported_title(4).await.unwrap();
    assert_eq!(said.episodes[0].episode, 4);
    let movies = c.list_letterboxd(query).await.unwrap();
    assert_eq!(movies.items[0].sent_utc_ms, Some(6));
    assert_eq!(c.set_letterboxd_sent(vec![1, 2], true).await.unwrap(), 2);
    let path = twologit_ipc::model::SecretString::new("x".into());
    let file = c.read_letterboxd_file(path, 200).await.unwrap();
    assert_eq!((file.total, file.offset), (9, 200));
    let film = twologit_ipc::model::LetterboxdFileMovie {
        title: "Film".into(),
        year: None,
        rating: None,
        dates: vec![],
        watched: true,
    };
    assert_eq!(c.import_letterboxd(vec![film]).await.unwrap().added, 1);

    // The connection stays usable after an error.
    c.ping().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn oversize_response_becomes_an_error_and_the_connection_survives() {
    let name = unique_pipe();
    let server = IpcServer::start(&name, Arc::new(FakeData)).unwrap();
    let mut c = Client::connect(&name).await.unwrap();
    let err = c
        .spans(&SpanQuery {
            limit: 499,
            ..SpanQuery::default()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            IpcError::Remote {
                code: ErrorCode::ResponseTooLarge,
                ..
            }
        ),
        "{err}"
    );
    c.ping().await.unwrap();
    server.stop().await;
}

/// An engine without data support answers `unavailable` (default method).
struct NoData;

impl EngineApi for NoData {
    fn status(&self) -> EngineStatus {
        FakeData.status()
    }
    fn version(&self) -> String {
        "t".into()
    }
}

#[tokio::test]
async fn engine_without_data_answers_unavailable() {
    let name = unique_pipe();
    let server = IpcServer::start(&name, Arc::new(NoData)).unwrap();
    let mut c = Client::connect(&name).await.unwrap();
    assert!(matches!(
        c.db_info().await,
        Err(IpcError::Remote {
            code: ErrorCode::Unavailable,
            ..
        })
    ));
    server.stop().await;
}
