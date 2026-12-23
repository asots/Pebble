use crate::state::AppState;
use pebble_core::{Message, MessageSummary, PebbleError};
use pebble_store::messages::MessageCursor;
use tauri::State;

/// Run synchronous store work that borrows command state (and so cannot be
/// moved into `spawn_blocking`) without stalling a Tokio worker: on the
/// multi-threaded runtime the worker hands its other tasks off first via
/// `block_in_place`; elsewhere (unit tests on a current-thread runtime) it
/// simply runs inline.
pub(crate) fn run_blocking<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// The folders a list covers: `folder_ids` for a merged list, else `folder_id`.
fn listed_folders(folder_id: String, folder_ids: Option<Vec<String>>) -> Vec<String> {
    match folder_ids {
        Some(ids) if !ids.is_empty() => ids,
        _ => vec![folder_id],
    }
}

/// List a folder page newest-first. Pass `before` (the `(date, id)` of the
/// last message already shown) for keyset pagination; `offset` is kept for
/// older callers and applies after the cursor.
#[tauri::command]
pub async fn list_messages(
    state: State<'_, AppState>,
    folder_id: String,
    folder_ids: Option<Vec<String>>,
    limit: u32,
    offset: u32,
    before: Option<MessageCursor>,
    unread_only: Option<bool>,
) -> std::result::Result<Vec<MessageSummary>, PebbleError> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || {
        store.list_messages_page_filtered(
            &listed_folders(folder_id, folder_ids),
            before.as_ref(),
            limit,
            offset,
            unread_only.unwrap_or(false),
        )
    })
    .await
    .map_err(|e| PebbleError::Internal(format!("Task join error: {e}")))?
}

/// The current rows of `message_ids` in a folder list, newest first. Ids
/// missing from the answer are not in the list (any more). Lets an open list
/// merge a change instead of reloading every page.
#[tauri::command]
pub async fn list_changed_messages(
    state: State<'_, AppState>,
    folder_id: String,
    folder_ids: Option<Vec<String>>,
    message_ids: Vec<String>,
    unread_only: Option<bool>,
) -> std::result::Result<Vec<MessageSummary>, PebbleError> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || {
        store.list_changed_messages(
            &listed_folders(folder_id, folder_ids),
            &message_ids,
            unread_only.unwrap_or(false),
        )
    })
    .await
    .map_err(|e| PebbleError::Internal(format!("Task join error: {e}")))?
}

/// A list row as the frontend shows it: id, thread, `updated_at` and flag
/// bits (see [`row_state`]).
type RowState = (String, Option<String>, i64, u8);

fn row_state(message: MessageSummary) -> RowState {
    let flags = u8::from(message.is_read)
        | u8::from(message.is_starred) << 1
        | u8::from(message.is_draft) << 2
        | u8::from(message.has_attachments) << 3;
    (message.id, message.thread_id, message.updated_at, flags)
}

fn list_is_current(
    store: &pebble_store::Store,
    folders: &[String],
    unread_only: bool,
    rows: &[RowState],
    complete: bool,
) -> pebble_core::Result<bool> {
    // One row more than shown tells whether a complete list has grown.
    let limit = rows.len() as u32 + u32::from(complete);
    let stored = store.list_messages_page_filtered(folders, None, limit, 0, unread_only)?;
    Ok(stored.len() == rows.len() && stored.into_iter().map(row_state).eq(rows.iter().cloned()))
}

/// Whether `rows`, the loaded part of a folder list, is what the database
/// would return for it now. `complete` means the list has no further pages.
#[tauri::command]
pub async fn is_message_list_current(
    state: State<'_, AppState>,
    folder_id: String,
    folder_ids: Option<Vec<String>>,
    unread_only: bool,
    rows: Vec<RowState>,
    complete: bool,
) -> std::result::Result<bool, PebbleError> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || {
        let folders = listed_folders(folder_id, folder_ids);
        list_is_current(&store, &folders, unread_only, &rows, complete)
    })
    .await
    .map_err(|e| PebbleError::Internal(format!("Task join error: {e}")))?
}

/// List a starred page newest-first; `before` and `offset` work as in
/// [`list_messages`].
#[tauri::command]
pub async fn list_starred_messages(
    state: State<'_, AppState>,
    account_id: String,
    limit: u32,
    offset: u32,
    before: Option<MessageCursor>,
) -> std::result::Result<Vec<MessageSummary>, PebbleError> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || {
        store.list_starred_messages(&account_id, before.as_ref(), limit, offset)
    })
    .await
    .map_err(|e| PebbleError::Internal(format!("Task join error: {e}")))?
}

#[tauri::command]
pub async fn get_message(
    state: State<'_, AppState>,
    message_id: String,
) -> std::result::Result<Option<Message>, PebbleError> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || store.get_message(&message_id))
        .await
        .map_err(|e| PebbleError::Internal(format!("Task join error: {e}")))?
}

#[tauri::command]
pub async fn get_messages_batch(
    state: State<'_, AppState>,
    message_ids: Vec<String>,
) -> std::result::Result<Vec<Message>, PebbleError> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || store.get_messages_batch(&message_ids))
        .await
        .map_err(|e| PebbleError::Internal(format!("Task join error: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use pebble_store::Store;

    fn store_with_messages() -> Store {
        let store = Store::open_in_memory().unwrap();
        store
            .insert_account(&pebble_core::Account {
                account_label: None,
                provider_display_name: None,
                id: "acct".into(),
                email: "a@example.com".into(),
                display_name: "a".into(),
                color: None,
                provider: pebble_core::ProviderType::Imap,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .insert_folder(&pebble_core::Folder {
                id: "inbox".into(),
                account_id: "acct".into(),
                remote_id: "INBOX".into(),
                name: "Inbox".into(),
                folder_type: pebble_core::FolderType::Folder,
                role: None,
                parent_id: None,
                color: None,
                is_system: true,
                sort_order: 0,
            })
            .unwrap();
        for (id, date) in [("a", 1), ("b", 2), ("c", 3)] {
            store
                .insert_message(
                    &Message {
                        id: id.into(),
                        account_id: "acct".into(),
                        remote_id: id.into(),
                        message_id_header: None,
                        in_reply_to: None,
                        references_header: None,
                        thread_id: None,
                        subject: id.into(),
                        snippet: String::new(),
                        from_address: "s@example.com".into(),
                        from_name: String::new(),
                        to_list: vec![],
                        cc_list: vec![],
                        bcc_list: vec![],
                        body_text: String::new(),
                        body_html_raw: String::new(),
                        has_attachments: false,
                        body_state: pebble_core::BodyState::Complete,
                        is_read: false,
                        is_starred: false,
                        is_draft: false,
                        date,
                        remote_version: None,
                        is_deleted: false,
                        deleted_at: None,
                        created_at: 1,
                        updated_at: 1,
                    },
                    &["inbox".to_string()],
                )
                .unwrap();
        }
        store
    }

    #[test]
    fn a_loaded_list_is_current_until_a_row_it_shows_changes() {
        let store = store_with_messages();
        let folders = ["inbox".to_string()];
        let shown = |limit| -> Vec<RowState> {
            store
                .list_messages_page_filtered(&folders, None, limit, 0, false)
                .unwrap()
                .into_iter()
                .map(row_state)
                .collect()
        };
        let current = |rows: &[RowState], complete| {
            list_is_current(&store, &folders, false, rows, complete).unwrap()
        };
        let all = shown(10);
        let first_two = shown(2);
        assert!(current(&all, true));
        assert!(current(&first_two, false));
        assert!(!current(&first_two, true), "a complete list has grown");

        store.soft_delete_message("a").unwrap();
        assert!(current(&first_two, false), "a row below the loaded part");
        assert!(!current(&all, true));

        store
            .update_message_flags("c", Some(true), Some(true))
            .unwrap();
        assert!(!current(&first_two, false));
        let rows = shown(2);
        assert_eq!(rows[0].3, 3, "read and starred bits");
        assert!(current(&rows, false));
    }
}
