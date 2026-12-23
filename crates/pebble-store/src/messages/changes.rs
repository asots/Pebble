use super::*;

/// Rows among `?ids` that a list over `?folders` shows. The unary `+` keeps
/// the planner on the `(message_id, folder_id)` primary key: a few ids are
/// looked up, never a whole folder.
fn members_sql(ids: usize, folders: usize, unread_only: bool) -> String {
    format!(
        "SELECT DISTINCT message_id FROM message_folders
         WHERE message_id IN ({}) AND +folder_id IN ({}) AND is_deleted = 0{}",
        placeholders(1, ids),
        placeholders(ids + 1, folders),
        if unread_only { " AND is_read = 0" } else { "" },
    )
}

impl Store {
    /// The current state of `ids` in a list over `folder_ids`, newest first.
    /// An id that is absent from the result is not (or no longer) listed.
    pub fn list_changed_messages(
        &self,
        folder_ids: &[String],
        ids: &[String],
        unread_only: bool,
    ) -> Result<Vec<MessageSummary>> {
        if folder_ids.is_empty() || ids.is_empty() {
            return Ok(Vec::new());
        }
        self.with_read(|conn| {
            let mut members = Vec::new();
            for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
                let mut stmt =
                    conn.prepare(&members_sql(chunk.len(), folder_ids.len(), unread_only))?;
                let rows = stmt.query_map(
                    rusqlite::params_from_iter(chunk.iter().chain(folder_ids)),
                    |row| row.get::<_, String>(0),
                )?;
                for row in rows {
                    members.push(row?);
                }
            }
            let mut summaries = fetch_summaries_ordered(conn, &members)?;
            summaries.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| b.id.cmp(&a.id)));
            Ok(summaries)
        })
    }

    /// Every live message id, and whether it is in any folder. For comparing
    /// the search index with the database.
    pub fn list_live_message_ids(&self) -> Result<Vec<(String, bool)>> {
        self.with_read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT m.id, EXISTS(SELECT 1 FROM message_folders mf WHERE mf.message_id = m.id)
                 FROM messages m WHERE m.is_deleted = 0",
            )?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pebble_core::{Account, Folder, FolderType, ProviderType};

    fn store() -> Store {
        let store = Store::open_in_memory().unwrap();
        store
            .insert_account(&Account {
                account_label: None,
                provider_display_name: None,
                id: "acct".into(),
                email: "a@example.com".into(),
                display_name: "a".into(),
                color: None,
                provider: ProviderType::Gmail,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        for id in ["inbox", "label", "other"] {
            store
                .insert_folder(&Folder {
                    id: id.into(),
                    account_id: "acct".into(),
                    remote_id: id.into(),
                    name: id.into(),
                    folder_type: FolderType::Label,
                    role: None,
                    parent_id: None,
                    color: None,
                    is_system: false,
                    sort_order: 0,
                })
                .unwrap();
        }
        store
    }

    fn insert(store: &Store, id: &str, date: i64, is_read: bool, folders: &[&str]) {
        let message = Message {
            id: id.into(),
            account_id: "acct".into(),
            remote_id: format!("remote-{id}"),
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
            is_read,
            is_starred: false,
            is_draft: false,
            date,
            remote_version: None,
            is_deleted: false,
            deleted_at: None,
            created_at: 1,
            updated_at: 1,
        };
        let folders: Vec<String> = folders.iter().map(|f| f.to_string()).collect();
        store.insert_message(&message, &folders).unwrap();
    }

    fn strings(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn changed_messages_report_only_what_the_list_shows() {
        let store = store();
        insert(&store, "a", 10, false, &["inbox", "label"]);
        insert(&store, "b", 10, true, &["inbox"]);
        insert(&store, "c", 20, false, &["other"]);
        insert(&store, "d", 5, false, &["label"]);
        insert(&store, "gone", 30, false, &["inbox"]);
        store.soft_delete_message("gone").unwrap();
        let ids = strings(&["a", "b", "c", "d", "gone", "unknown"]);
        let list = |folders: &[&str], unread_only| {
            store
                .list_changed_messages(&strings(folders), &ids, unread_only)
                .unwrap()
                .into_iter()
                .map(|m| m.id)
                .collect::<Vec<_>>()
        };

        assert_eq!(list(&["inbox"], false), ["b", "a"], "date ties go by id");
        assert_eq!(list(&["inbox"], true), ["a"]);
        assert_eq!(
            list(&["inbox", "label"], false),
            ["b", "a", "d"],
            "a message in two folders is listed once"
        );
    }

    #[test]
    fn changed_messages_are_looked_up_by_primary_key() {
        let store = store();
        let plan: String = store
            .with_read(|conn| {
                let sql = format!("EXPLAIN QUERY PLAN {}", members_sql(2, 2, true));
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params!["a", "b", "inbox", "label"], |row| {
                    row.get::<_, String>(3)
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?.join(" | "))
            })
            .unwrap();
        assert!(
            plan.contains("SEARCH message_folders") && plan.contains("(message_id=?"),
            "{plan}"
        );
    }

    #[test]
    fn live_ids_tell_filed_messages_from_unfiled_ones() {
        let store = store();
        insert(&store, "filed", 1, false, &["inbox"]);
        insert(&store, "unfiled", 1, false, &[]);
        insert(&store, "gone", 1, false, &["inbox"]);
        store.soft_delete_message("gone").unwrap();
        let mut live = store.list_live_message_ids().unwrap();
        live.sort();
        assert_eq!(live, [("filed".into(), true), ("unfiled".into(), false)]);
    }
}
