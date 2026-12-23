//! V30: messages listed from their headers before the body is downloaded.
//!
//! - `messages.body_state`: `complete` (every message stored so far),
//!   `header_only` or `failed`.
//! - `pending_bodies`: where the body of such a message was seen on the
//!   server, its size, and earlier failed attempts.
//! - `idx_messages_pending_body`: the next bodies to download, newest first.

use super::{column_exists, set_schema_version, table_exists};
use pebble_core::Result;
use rusqlite::Connection;

pub(super) fn apply_v30(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    // Partial test schemas may lack the table or some columns.
    if table_exists(&tx, "messages")? {
        if !column_exists(&tx, "messages", "body_state")? {
            tx.execute_batch(
                "ALTER TABLE messages
                 ADD COLUMN body_state TEXT NOT NULL DEFAULT 'complete';",
            )?;
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS pending_bodies (
                 message_id TEXT PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
                 folder_id TEXT NOT NULL,
                 uid INTEGER NOT NULL,
                 size INTEGER NOT NULL DEFAULT 0,
                 attempts INTEGER NOT NULL DEFAULT 0,
                 next_attempt_at INTEGER NOT NULL DEFAULT 0,
                 last_error TEXT
             );",
        )?;
        if column_exists(&tx, "messages", "account_id")? && column_exists(&tx, "messages", "date")?
        {
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_messages_pending_body
                 ON messages(account_id, date DESC, id DESC)
                 WHERE body_state <> 'complete';",
            )?;
        }
    }
    set_schema_version(&tx, 30)?;
    tx.commit()?;
    Ok(())
}
