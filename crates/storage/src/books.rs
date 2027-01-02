//! Books the user entered (migration 0011, ADR 0012). Books are not
//! subjects and have no spans, so they never add time to a total. Every
//! write is checked by [`BookInput::validated`] first; the table's CHECKs
//! repeat the rules.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use twologit_core::query::{
    Book, BookInput, BookQuery, BookSort, MAX_BOOKS, MAX_SEARCH_LEN, MarkStatus, Page, check_limit,
};
use twologit_core::{UtcMillis, ValidationError};

use crate::error::{Error, Result};
use crate::queries::{like_pattern, offset_param, snapshot};

const COLUMNS: &str = "id, title, author, status, rating, pages, page, started_date, \
     finished_date, open_library_key, cover_id, created_utc_ms, updated_utc_ms";

type RawBook = (
    (i64, String, String, Option<String>, Option<i64>),
    (Option<i64>, Option<i64>, Option<String>, Option<String>),
    (Option<String>, Option<i64>, i64, i64),
);

fn raw(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawBook> {
    Ok((
        (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?),
        (r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?),
        (r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?),
    ))
}

fn book(raw: RawBook) -> Result<Book> {
    let (
        (id, title, author, status, rating),
        (pages, page, started_date, finished_date),
        (open_library_key, cover_id, created_utc_ms, updated_utc_ms),
    ) = raw;
    let status = status
        .map(|s| {
            MarkStatus::parse(&s).ok_or(Error::BadStoredValue {
                column: "books.status",
                value: s,
            })
        })
        .transpose()?;
    let small = |n: Option<i64>| n.and_then(|n| u32::try_from(n).ok());
    Ok(Book {
        id,
        title,
        author,
        status,
        rating: rating.and_then(|r| u8::try_from(r).ok()),
        pages: small(pages),
        page: small(page),
        started_date,
        finished_date,
        open_library_key,
        cover_id,
        created_utc_ms,
        updated_utc_ms,
    })
}

/// One book.
pub fn get_book(conn: &Connection, id: i64) -> Result<Option<Book>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM books WHERE id = ?1"),
        [id],
        raw,
    )
    .optional()?
    .map(book)
    .transpose()
}

/// A page of books, filtered by status and a part of the title or author.
pub fn list_books(conn: &Connection, q: &BookQuery) -> Result<Page<Book>> {
    snapshot(conn, |c| list_books_in(c, q))
}

fn list_books_in(conn: &Connection, q: &BookQuery) -> Result<Page<Book>> {
    check_limit(q.limit)?;
    let offset = offset_param(q.offset)?;
    let search = match q.search.as_deref().map(str::trim) {
        Some(s) if s.chars().count() > MAX_SEARCH_LEN => {
            return Err(ValidationError::new(
                "search",
                format!("longer than {MAX_SEARCH_LEN} characters"),
            )
            .into());
        }
        Some("") | None => None,
        Some(s) => Some(like_pattern(s)),
    };
    let status = q.status.map(MarkStatus::as_str);
    let filter = "(?1 IS NULL OR status = ?1)
         AND (?2 IS NULL OR title LIKE ?2 ESCAPE '\\' OR author LIKE ?2 ESCAPE '\\')";
    let order = match q.sort {
        BookSort::Updated => "updated_utc_ms DESC, title COLLATE NOCASE, id",
        BookSort::Title => "title COLLATE NOCASE, id",
        BookSort::Author => "author COLLATE NOCASE, title COLLATE NOCASE, id",
        BookSort::Rating => "rating IS NULL, rating DESC, title COLLATE NOCASE, id",
    };
    let total: i64 = conn.query_row(
        &format!("SELECT count(*) FROM books WHERE {filter}"),
        params![status, search],
        |r| r.get(0),
    )?;
    let raws: Vec<RawBook> = conn
        .prepare(&format!(
            "SELECT {COLUMNS} FROM books WHERE {filter} ORDER BY {order} LIMIT ?3 OFFSET ?4"
        ))?
        .query_map(params![status, search, q.limit, offset], raw)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Page {
        items: raws.into_iter().map(book).collect::<Result<_>>()?,
        total: total as u64,
        limit: q.limit,
        offset: q.offset,
    })
}

/// Add (`id: None`) or replace a book. `bad_request` for invalid input or
/// a new book past [`MAX_BOOKS`], `not_found` for a missing id.
pub fn save_book(
    conn: &mut Connection,
    id: Option<i64>,
    input: &BookInput,
    now: UtcMillis,
) -> Result<Book> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let id = save_in(&tx, id, input, now)?;
    let saved = get_book(&tx, id)?.ok_or_else(|| Error::NotFound(format!("book {id}")))?;
    tx.commit()?;
    Ok(saved)
}

/// [`save_book`] inside the caller's transaction. Returns the id.
pub(crate) fn save_in(
    tx: &Connection,
    id: Option<i64>,
    input: &BookInput,
    now: UtcMillis,
) -> Result<i64> {
    let b = input.validated()?;
    let status = b.status.map(MarkStatus::as_str);
    Ok(match id {
        None => {
            let count: i64 = tx.query_row("SELECT count(*) FROM books", [], |r| r.get(0))?;
            if count as u64 >= MAX_BOOKS {
                return Err(ValidationError::new(
                    "book",
                    format!("at most {MAX_BOOKS} books can be kept"),
                )
                .into());
            }
            let uuid = uuid::Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO books (title, author, status, rating, pages, page, started_date,
                                    finished_date, open_library_key, cover_id, created_utc_ms,
                                    updated_utc_ms, uuid)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11, ?12)",
                params![
                    b.title,
                    b.author,
                    status,
                    b.rating,
                    b.pages,
                    b.page,
                    b.started_date,
                    b.finished_date,
                    b.open_library_key,
                    b.cover_id,
                    now,
                    uuid
                ],
            )?;
            tx.last_insert_rowid()
        }
        Some(id) => {
            let n = tx.execute(
                "UPDATE books SET title = ?1, author = ?2, status = ?3, rating = ?4, pages = ?5,
                                  page = ?6, started_date = ?7, finished_date = ?8,
                                  open_library_key = ?9, cover_id = ?10, updated_utc_ms = ?11
                 WHERE id = ?12",
                params![
                    b.title,
                    b.author,
                    status,
                    b.rating,
                    b.pages,
                    b.page,
                    b.started_date,
                    b.finished_date,
                    b.open_library_key,
                    b.cover_id,
                    now,
                    id
                ],
            )?;
            if n == 0 {
                return Err(Error::NotFound(format!("book {id} does not exist")));
            }
            id
        }
    })
}

/// Delete a book. `not_found` if it does not exist.
pub fn delete_book(conn: &Connection, id: i64) -> Result<()> {
    if conn.execute("DELETE FROM books WHERE id = ?1", [id])? == 0 {
        return Err(Error::NotFound(format!("book {id} does not exist")));
    }
    Ok(())
}
