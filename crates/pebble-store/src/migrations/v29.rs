//! V29: indexes for the unread-only thread list and the starred list.
//!
//! - `idx_mf_folder_unread_thread`: "does this thread have an unread message
//!   in this folder?", asked once per thread while walking a folder
//!   newest-first.
//! - `idx_messages_starred_date`: starred pages in list order, so they need
//!   no sort. It replaces `idx_messages_account_starred`, which had the same
//!   leading column and condition but no order; only the starred list
//!   filters on `is_starred`.

use super::{column_exists, set_schema_version, table_exists};
use pebble_core::Result;
use rusqlite::Connection;

pub(super) fn apply_v29(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    // Partial test schemas may lack the tables or some columns; there is
    // nothing to index then.
    if table_exists(&tx, "message_folders")? {
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_mf_folder_unread_thread
             ON message_folders(folder_id, thread_key)
             WHERE is_read = 0 AND is_deleted = 0;",
        )?;
    }
    let mut can_index_starred = true;
    for column in ["id", "account_id", "date", "is_starred", "is_deleted"] {
        can_index_starred &= column_exists(&tx, "messages", column)?;
    }
    if can_index_starred {
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_messages_starred_date
             ON messages(account_id, date DESC, id DESC)
             WHERE is_starred = 1 AND is_deleted = 0;
             DROP INDEX IF EXISTS idx_messages_account_starred;",
        )?;
    }
    set_schema_version(&tx, 29)?;
    tx.commit()?;
    Ok(())
}
