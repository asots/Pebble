use crate::messages::{MessageBatchObserver, MessageWrite};
use crate::Store;
use pebble_core::*;

/// Files every message under the subject of the last one really stored.
#[derive(Default)]
struct FollowPrevious {
    stored: Vec<String>,
}

impl MessageBatchObserver for FollowPrevious {
    fn before_write(&mut self, message: &mut Message) {
        message.thread_id = self.stored.last().cloned();
    }

    fn after_write(&mut self, message: &Message) {
        self.stored.push(message.subject.clone());
    }
}

fn seed(store: &Store) {
    let now = now_timestamp();
    store
        .insert_account(&Account {
            account_label: None,
            provider_display_name: None,
            id: "acct".to_string(),
            email: "me@example.com".to_string(),
            display_name: "Me".to_string(),
            color: None,
            provider: ProviderType::Imap,
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    store
        .insert_folder(&Folder {
            id: "inbox".to_string(),
            account_id: "acct".to_string(),
            remote_id: "INBOX".to_string(),
            name: "Inbox".to_string(),
            folder_type: FolderType::Folder,
            role: Some(FolderRole::Inbox),
            parent_id: None,
            color: None,
            is_system: true,
            sort_order: 0,
        })
        .unwrap();
}

fn write(uid: usize, folder_id: &str) -> MessageWrite {
    let id = format!("m{uid}");
    MessageWrite {
        message: Message {
            id: id.clone(),
            account_id: "acct".to_string(),
            remote_id: uid.to_string(),
            message_id_header: Some(format!("<{id}@example.com>")),
            in_reply_to: None,
            references_header: None,
            thread_id: None,
            subject: id.clone(),
            snippet: "snippet".to_string(),
            from_address: format!("{id}@example.com"),
            from_name: "Sender".to_string(),
            to_list: vec![EmailAddress {
                name: None,
                address: "me@example.com".to_string(),
            }],
            cc_list: Vec::new(),
            bcc_list: Vec::new(),
            body_text: "lorem ipsum ".repeat(200),
            body_html_raw: String::new(),
            has_attachments: true,
            body_state: pebble_core::BodyState::Complete,
            is_read: false,
            is_starred: false,
            is_draft: false,
            date: 1_700_000_000 + uid as i64,
            remote_version: None,
            is_deleted: false,
            deleted_at: None,
            created_at: 1,
            updated_at: 1,
        },
        folder_ids: vec![folder_id.to_string()],
        attachments: vec![Attachment {
            id: format!("a{uid}"),
            message_id: id,
            filename: "report.pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            size: 1,
            local_path: Some(format!("/nowhere/{uid}")),
            content_id: None,
            is_inline: false,
        }],
        remote_size: 0,
    }
}

fn count(store: &Store, table: &str) -> i64 {
    store
        .with_read(|conn| {
            Ok(
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })?,
            )
        })
        .unwrap()
}

const TABLES: [&str; 4] = [
    "messages",
    "message_bodies",
    "message_folders",
    "attachments",
];

#[test]
fn a_failing_message_leaves_nothing_and_does_not_affect_its_neighbours() {
    let store = Store::open_in_memory().unwrap();
    seed(&store);
    // The second message fails after its row and body were written; the
    // fourth repeats a UID stored earlier in the same batch.
    let mut batch = vec![
        write(1, "inbox"),
        write(2, "missing-folder"),
        write(3, "inbox"),
        write(4, "inbox"),
        write(5, "inbox"),
    ];
    batch[3].message.remote_id = "1".to_string();
    let mut observer = FollowPrevious::default();

    let results = store
        .replace_messages_with_attachments(&mut batch, &mut observer)
        .unwrap();

    let stored: Vec<bool> = results.iter().map(Result::is_ok).collect();
    assert_eq!(stored, vec![true, false, true, false, true]);
    for table in TABLES {
        assert_eq!(count(&store, table), 3, "{table}");
    }
    assert_eq!(
        count(
            &store,
            "message_correspondents WHERE address = 'm2@example.com'"
        ),
        0
    );
    // Only messages that were stored are visible to later ones.
    assert_eq!(observer.stored, vec!["m1", "m3", "m5"]);
    let thread = |id: &str| store.get_message(id).unwrap().unwrap().thread_id;
    assert_eq!(thread("m1"), None);
    assert_eq!(thread("m3").as_deref(), Some("m1"));
    assert_eq!(thread("m5").as_deref(), Some("m3"));
}

#[test]
fn a_failed_commit_stores_nothing_and_the_store_stays_usable() {
    let store = Store::open_in_memory().unwrap();
    seed(&store);
    // A deferred foreign key is only checked by COMMIT.
    store
        .with_write(|conn| {
            conn.execute_batch(
                "CREATE TABLE commit_guard (
                     id TEXT REFERENCES accounts(id) DEFERRABLE INITIALLY DEFERRED);
                 CREATE TRIGGER fail_commit AFTER INSERT ON messages WHEN NEW.id = 'm2'
                 BEGIN INSERT INTO commit_guard VALUES ('no-such-account'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    let mut batch = vec![write(1, "inbox"), write(2, "inbox"), write(3, "inbox")];

    let result =
        store.replace_messages_with_attachments(&mut batch, &mut FollowPrevious::default());

    assert!(result.is_err());
    for table in TABLES {
        assert_eq!(count(&store, table), 0, "{table}");
    }

    store
        .with_write(|conn| Ok(conn.execute_batch("DROP TRIGGER fail_commit")?))
        .unwrap();
    let results = store
        .replace_messages_with_attachments(&mut batch, &mut FollowPrevious::default())
        .unwrap();
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(count(&store, "messages"), 3);
}

/// SQLite itself ends the transaction on errors such as a full disk. The
/// rest of the batch must not be written outside of it.
#[test]
fn an_error_that_ends_the_transaction_fails_the_whole_batch() {
    let store = Store::open_in_memory().unwrap();
    seed(&store);
    store
        .with_write(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER end_transaction AFTER INSERT ON messages WHEN NEW.id = 'm2'
                 BEGIN SELECT RAISE(ROLLBACK, 'disk full'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    let mut batch = vec![write(1, "inbox"), write(2, "inbox"), write(3, "inbox")];

    let error = store
        .replace_messages_with_attachments(&mut batch, &mut FollowPrevious::default())
        .unwrap_err();

    assert!(error.to_string().contains("disk full"), "{error}");
    assert_eq!(count(&store, "messages"), 0);
}

#[test]
fn writing_the_same_batch_again_changes_nothing() {
    let store = Store::open_in_memory().unwrap();
    seed(&store);
    let mut batch: Vec<MessageWrite> = (1..=3).map(|uid| write(uid, "inbox")).collect();
    for _ in 0..2 {
        let results = store
            .replace_messages_with_attachments(&mut batch, &mut FollowPrevious::default())
            .unwrap();
        assert!(results.iter().all(Result::is_ok));
        for table in TABLES {
            assert_eq!(count(&store, table), 3, "{table}");
        }
    }
    assert_eq!(
        store
            .get_message("m3")
            .unwrap()
            .unwrap()
            .thread_id
            .as_deref(),
        Some("m2")
    );
}

/// `cargo test --release -p pebble-store batch_write_timing -- --ignored --nocapture`
#[test]
#[ignore = "timing comparison, run by hand"]
fn batch_write_timing() {
    const MESSAGES: usize = 5_000;
    for round in 1..=3 {
        for batch_size in [1, 50] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("pebble.db")).unwrap();
            seed(&store);
            let mut writes: Vec<MessageWrite> = (1..=MESSAGES)
                .map(|uid| {
                    let mut write = write(uid, "inbox");
                    write.attachments.clear();
                    write
                })
                .collect();
            let started = std::time::Instant::now();
            if batch_size == 1 {
                for write in &writes {
                    store
                        .replace_message_with_attachments(&write.message, &write.folder_ids, &[])
                        .unwrap();
                }
            } else {
                for batch in writes.chunks_mut(batch_size) {
                    store
                        .replace_messages_with_attachments(batch, &mut FollowPrevious::default())
                        .unwrap();
                }
            }
            let elapsed = started.elapsed();
            println!(
                "round {round}, {batch_size:>2} per transaction: {elapsed:?} ({:.4} ms/message)",
                elapsed.as_secs_f64() * 1000.0 / MESSAGES as f64
            );
        }
    }
}
