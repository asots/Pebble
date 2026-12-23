use pebble_core::{now_timestamp, PebbleError, Result};

use crate::{Store, SQL_IN_CHUNK_SIZE};

/// One `search_pending` row as it was read. Writing a marker again always
/// gives it a new rowid, so clearing by this value cannot take away a marker
/// that another change wrote in the meantime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPendingMarker {
    pub message_id: String,
    pub operation: String,
    created_at: i64,
    rowid: i64,
}

const MARKER_SELECT: &str = "SELECT message_id, operation, created_at, rowid FROM search_pending";

fn row_to_marker(row: &rusqlite::Row) -> rusqlite::Result<SearchPendingMarker> {
    Ok(SearchPendingMarker {
        message_id: row.get(0)?,
        operation: row.get(1)?,
        created_at: row.get(2)?,
        rowid: row.get(3)?,
    })
}

impl Store {
    pub fn add_search_pending(&self, message_ids: &[String], operation: &str) -> Result<()> {
        if message_ids.is_empty() {
            return Ok(());
        }
        // One transaction for the whole batch: without it every row is its
        // own autocommit (and WAL fsync) on the single writer connection.
        self.with_write(|conn| {
            let now = now_timestamp();
            let tx = conn.unchecked_transaction()?;
            {
                let mut stmt = tx
                    .prepare_cached("INSERT OR REPLACE INTO search_pending (message_id, operation, created_at) VALUES (?1, ?2, ?3)")
                    .map_err(|e| PebbleError::Storage(format!("Failed to prepare search_pending insert: {e}")))?;
                for id in message_ids {
                    stmt.execute(rusqlite::params![id, operation, now])
                        .map_err(|e| PebbleError::Storage(format!("Failed to insert search_pending: {e}")))?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn list_search_pending(&self) -> Result<Vec<(String, String)>> {
        self.with_read(|conn| {
            let mut stmt = conn
                .prepare("SELECT message_id, operation FROM search_pending ORDER BY created_at")
                .map_err(|e| {
                    PebbleError::Storage(format!("Failed to query search_pending: {e}"))
                })?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| PebbleError::Storage(format!("Failed to read search_pending: {e}")))?;
            let mut result = Vec::new();
            for row in rows {
                result.push(row.map_err(|e| PebbleError::Storage(e.to_string()))?);
            }
            Ok(result)
        })
    }

    /// Record that `message_ids` are about to be indexed, in one transaction.
    /// A queued `remove` is newer knowledge than "this message arrived" and is
    /// kept; an older `index` row is replaced, so whoever is clearing that one
    /// (see [`SearchPendingMarker`]) leaves this one alone.
    pub fn mark_search_index_pending(&self, message_ids: &[String]) -> Result<()> {
        if message_ids.is_empty() {
            return Ok(());
        }
        self.with_write(|conn| {
            let now = now_timestamp();
            let tx = conn.unchecked_transaction()?;
            {
                let mut stmt = tx.prepare_cached(
                    "INSERT OR REPLACE INTO search_pending (message_id, operation, created_at)
                     SELECT ?1, 'index', ?2
                     WHERE NOT EXISTS (
                         SELECT 1 FROM search_pending
                         WHERE message_id = ?1 AND operation = 'remove'
                     )",
                )?;
                for id in message_ids {
                    stmt.execute(rusqlite::params![id, now])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Every marker as it is now.
    pub fn list_search_pending_markers(&self) -> Result<Vec<SearchPendingMarker>> {
        self.with_read(|conn| {
            let mut stmt = conn.prepare(&format!("{MARKER_SELECT} ORDER BY created_at"))?;
            let rows = stmt.query_map([], row_to_marker)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The markers of `message_ids` as they are now. Take them before reading
    /// the messages, so a change made after that read keeps its marker.
    pub fn get_search_pending_markers(
        &self,
        message_ids: &[String],
    ) -> Result<Vec<SearchPendingMarker>> {
        self.with_read(|conn| {
            let mut markers = Vec::new();
            for chunk in message_ids.chunks(SQL_IN_CHUNK_SIZE) {
                let placeholders = (1..=chunk.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut stmt = conn.prepare(&format!(
                    "{MARKER_SELECT} WHERE message_id IN ({placeholders})"
                ))?;
                let rows =
                    stmt.query_map(rusqlite::params_from_iter(chunk.iter()), row_to_marker)?;
                for row in rows {
                    markers.push(row?);
                }
            }
            Ok(markers)
        })
    }

    /// Clear exactly these markers. One that was written again since it was
    /// read belongs to a newer change and stays.
    pub fn clear_search_pending_markers(&self, markers: &[SearchPendingMarker]) -> Result<()> {
        if markers.is_empty() {
            return Ok(());
        }
        self.with_write(|conn| {
            let tx = conn.unchecked_transaction()?;
            {
                let mut stmt = tx.prepare_cached(
                    "DELETE FROM search_pending
                     WHERE message_id = ?1 AND operation = ?2 AND created_at = ?3 AND rowid = ?4",
                )?;
                for marker in markers {
                    stmt.execute(rusqlite::params![
                        marker.message_id,
                        marker.operation,
                        marker.created_at,
                        marker.rowid
                    ])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn clearing_leaves_markers_written_again_since_they_were_read() {
        let store = Store::open_in_memory().unwrap();
        store.mark_search_index_pending(&ids(&["a", "b"])).unwrap();
        let read = store.get_search_pending_markers(&ids(&["a", "b"])).unwrap();
        assert_eq!(read.len(), 2);
        // Same second, same operation: still a different marker.
        store.mark_search_index_pending(&ids(&["a"])).unwrap();

        store.clear_search_pending_markers(&read).unwrap();
        assert_eq!(
            store.list_search_pending().unwrap(),
            vec![("a".to_string(), "index".to_string())]
        );

        // Also when it is the only row left.
        let read = store.list_search_pending_markers().unwrap();
        store.mark_search_index_pending(&ids(&["a"])).unwrap();
        store.clear_search_pending_markers(&read).unwrap();
        assert_eq!(store.list_search_pending().unwrap().len(), 1);
    }

    #[test]
    fn an_arrival_never_overwrites_a_queued_removal() {
        let store = Store::open_in_memory().unwrap();
        store.mark_search_index_pending(&ids(&["a"])).unwrap();
        let read = store.list_search_pending_markers().unwrap();
        store.add_search_pending(&ids(&["a"]), "remove").unwrap();
        store.mark_search_index_pending(&ids(&["a"])).unwrap();
        store.clear_search_pending_markers(&read).unwrap();
        assert_eq!(
            store.list_search_pending().unwrap(),
            vec![("a".to_string(), "remove".to_string())]
        );
    }
}
