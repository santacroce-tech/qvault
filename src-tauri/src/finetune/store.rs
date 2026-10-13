//! Read the user's review history from SQLite for the dataset builder.
//! Text stays in memory; callers never log it.

use std::collections::BTreeMap;

use rusqlite::params;

use super::dataset::{Decision, ReviewedDocument, ReviewedPage, Status};
use crate::storage::database::Database;

/// Every document with its stored page text and review decisions.
pub fn load_reviewed(db: &Database) -> rusqlite::Result<Vec<ReviewedDocument>> {
    db.with_conn(|c| {
        let mut docs: BTreeMap<String, ReviewedDocument> = BTreeMap::new();
        let mut st = c.prepare("SELECT id, file_hash FROM documents ORDER BY created_at, id")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (id, hash) = r?;
            docs.insert(id.clone(), ReviewedDocument { id, file_hash: hash, pages: Vec::new() });
        }
        let mut st = c.prepare("SELECT document_id, page_number, raw_text FROM document_pages ORDER BY document_id, page_number")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))? {
            let (doc, page, text) = r?;
            if let Some(d) = docs.get_mut(&doc) {
                d.pages.push(ReviewedPage { page: page.max(0) as u32, text, decisions: Vec::new() });
            }
        }
        let mut st = c.prepare(
            "SELECT document_id, page, start_offset, end_offset, original_text, category, status FROM redactions",
        )?;
        let rows = st.query_map(params![], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;
        for r in rows {
            let (doc, page, s, e, text, category, status) = r?;
            let Some(d) = docs.get_mut(&doc) else { continue };
            let dec = Decision {
                start: s.max(0) as usize,
                end: e.max(0) as usize,
                text,
                category,
                status: Status::parse(&status),
            };
            match d.pages.iter_mut().find(|p| p.page as i64 == page) {
                Some(p) => p.decisions.push(dec),
                // A decision on a page whose text was never stored: the
                // document cannot be used (treated as not fully reviewed).
                None => d.pages.push(ReviewedPage {
                    page: page.max(0) as u32,
                    text: String::new(),
                    decisions: vec![Decision { status: Status::Pending, ..dec }],
                }),
            }
        }
        Ok(docs.into_values().collect())
    })
}
