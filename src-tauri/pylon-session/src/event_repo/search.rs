//! Cross-session event search. The primary key orders rows within one owner.
//! Result order is the decoded owner tuple and then sequence.
use std::sync::LazyLock;

use rusqlite::{params, Connection, Row, Rows};

use super::provenance::owner_triple;
use super::{EventError, EventRepo, EventSearchHit};

const SELECT_HITS: &str = "SELECT owner_key, remote_session_id, sequence, event_type, occurred_at
                           FROM canonical_events";
const MATCH: &str = r"event_type LIKE ?1 ESCAPE '\' COLLATE NOCASE
                   OR raw_payload LIKE ?1 ESCAPE '\' COLLATE NOCASE
                   OR COALESCE(typed_payload, '') LIKE ?1 ESCAPE '\' COLLATE NOCASE";
static PRIMARY_KEY_HITS: LazyLock<String> =
    LazyLock::new(|| format!("{SELECT_HITS} WHERE {MATCH} ORDER BY owner_key, sequence LIMIT ?2"));
static OWNER_HITS: LazyLock<String> = LazyLock::new(|| {
    format!("{SELECT_HITS} WHERE owner_key = ?3 AND ({MATCH}) ORDER BY sequence LIMIT ?2")
});
static SORTED_HITS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{SELECT_HITS} WHERE {MATCH}
             ORDER BY COALESCE(json_extract(owner_key, '$[0]'), ''),
                      COALESCE(json_extract(owner_key, '$[1]'), ''),
                      COALESCE(json_extract(owner_key, '$[2]'), ''), sequence
             LIMIT ?2"
    )
});

// Each recursive step seeks past a whole owner range using the existing primary key.
// Cap seeks and subsequent owner queries independently of the size of the archive.
const MAX_SEARCH_OWNERS: i64 = 256;
const OWNER_KEYS: &str = "WITH RECURSIVE owners(k) AS (
         SELECT min(owner_key) FROM canonical_events
         UNION ALL
         SELECT (SELECT min(owner_key) FROM canonical_events WHERE owner_key > owners.k)
         FROM owners WHERE k IS NOT NULL LIMIT ?1
     ) SELECT k FROM owners WHERE k IS NOT NULL
         AND (SELECT count(k) FROM owners) <= ?2";

fn ordered_keys(conn: &Connection) -> rusqlite::Result<Option<Vec<String>>> {
    let mut stmt = conn.prepare_cached(OWNER_KEYS)?;
    let mut rows = stmt.query([MAX_SEARCH_OWNERS + 1, MAX_SEARCH_OWNERS])?;
    let mut keys = Vec::new();
    while let Some(row) = rows.next()? {
        // A legacy spelling can alias another key and interleave its sequences.
        // Let SQLite evaluate noncanonical and broken keys only on matching rows,
        // exactly as in the global ORDER BY. BLOB keys follow that same path.
        let Ok(key) = row.get_ref(0)?.as_str() else {
            return Ok(None);
        };
        let Ok(parts) = serde_json::from_str::<[String; 3]>(key) else {
            return Ok(None);
        };
        if parts.iter().any(|s| s.contains('\0'))
            || serde_json::to_string(&parts).ok().as_deref() != Some(key)
        {
            return Ok(None);
        }
        keys.push((parts, key.to_owned()));
    }
    // Above the cap SQL returns no keys, avoiding decoding on the fallback path.
    // The same fallback over an empty table also returns immediately.
    if keys.is_empty() {
        return Ok(None);
    }
    keys.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    Ok(Some(keys.into_iter().map(|(_, key)| key).collect()))
}

type LocatedHit = (String, EventSearchHit);

fn read_hit(row: &Row<'_>) -> rusqlite::Result<LocatedHit> {
    let key: String = row.get(0)?;
    let (profile_id, agent_id, local_session_id) = owner_triple(&key);
    Ok((
        key,
        EventSearchHit {
            profile_id,
            agent_id,
            local_session_id,
            remote_session_id: row.get(1)?,
            sequence: row.get(2)?,
            event_type: row.get(3)?,
            occurred_at: row.get(4)?,
            match_offset: None,
        },
    ))
}

fn append_hits(mut rows: Rows<'_>, into: &mut Vec<LocatedHit>) -> rusqlite::Result<()> {
    while let Some(row) = rows.next()? {
        into.push(read_hit(row)?);
    }
    Ok(())
}

fn locate(conn: &Connection, pattern: &str, limit: u32) -> rusqlite::Result<Vec<LocatedHit>> {
    let mut located = Vec::new();
    match ordered_keys(conn)? {
        // When the *entire* decoded key order agrees with the primary key, one
        // sequential scan also avoids repeated range checks on rare or absent terms.
        Some(keys) if keys.is_sorted() => {
            let mut stmt = conn.prepare_cached(&PRIMARY_KEY_HITS)?;
            append_hits(stmt.query(params![pattern, limit])?, &mut located)?;
        }
        Some(keys) => {
            let mut stmt = conn.prepare_cached(&OWNER_HITS)?;
            for key in keys {
                let remaining = i64::from(limit) - located.len() as i64;
                if remaining == 0 {
                    break;
                }
                append_hits(stmt.query(params![pattern, remaining, key])?, &mut located)?;
            }
        }
        None => {
            let mut stmt = conn.prepare_cached(&SORTED_HITS)?;
            append_hits(stmt.query(params![pattern, limit])?, &mut located)?;
            // Preserve the original stable Rust tuple sort for legacy non-string components.
            located.sort_by(|(_, a), (_, b)| {
                (&a.profile_id, &a.agent_id, &a.local_session_id).cmp(&(
                    &b.profile_id,
                    &b.agent_id,
                    &b.local_session_id,
                ))
            });
        }
    }
    Ok(located)
}

impl EventRepo {
    /// Search literal substrings in event type, raw payload and typed payload. Offsets
    /// are SQLite's 1-based character positions in raw (preferred) or typed payload.
    pub fn search_hits(&self, query: &str, limit: u32) -> Result<Vec<EventSearchHit>, EventError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| EventError::Unavailable("event repo lock poisoned".into()))?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let tx = conn.transaction()?;
        let escaped = query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let located = locate(&tx, &format!("%{escaped}%"), limit)?;
        let mut hits = Vec::with_capacity(located.len());
        {
            // The same read snapshot covers discovery, hits and payload offsets.
            let mut offsets = tx.prepare_cached(
                "SELECT COALESCE(NULLIF(instr(lower(raw_payload), lower(?2)), 0),
                                 NULLIF(instr(lower(COALESCE(typed_payload, '')), lower(?2)), 0))
                 FROM canonical_events WHERE owner_key = ?1 AND sequence = ?3",
            )?;
            for (key, mut hit) in located {
                hit.match_offset =
                    offsets.query_row(params![key, query, hit.sequence], |row| row.get(0))?;
                hits.push(hit);
            }
        }
        tx.commit()?;
        Ok(hits)
    }
}

#[cfg(test)]
mod tests;
