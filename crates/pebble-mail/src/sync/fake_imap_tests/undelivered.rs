//! A FETCH that is refused or cut off must never pass for "these messages
//! are gone": nothing may be skipped without a retry or an error.

use super::*;

async fn fresh_harness(mailbox: FakeMailbox) -> (Shared, Arc<Store>, SyncWorker, PathBuf) {
    let mailbox: Shared = Arc::new(StdMutex::new(mailbox));
    let port = start_fake_imap(Arc::clone(&mailbox)).await;
    let store = harness_store();
    let dir = tempfile_dir();
    let worker = harness_worker(port, Arc::clone(&store), &dir);
    worker.provider.connect().await.unwrap();
    (mailbox, store, worker, dir)
}

async fn cursor_of(worker: &SyncWorker, folder: &pebble_core::Folder) -> ImapFolderCursor {
    worker
        .stored_imap_folder_cursor_async(folder)
        .await
        .unwrap()
}

/// Let failures that wait for their hourly retry be due.
async fn age_failures(store: &Arc<Store>) {
    execute_batch(
        store,
        "UPDATE sync_failures SET updated_at = updated_at - 7200",
    )
    .await;
}

async fn finish(worker: SyncWorker, dir: PathBuf) {
    let _ = worker.provider.disconnect().await;
    let _ = std::fs::remove_dir_all(dir);
}

/// The connection drops during the body FETCH of new mail, before anything
/// or in the middle of the second message.
#[tokio::test]
async fn new_mail_survives_a_connection_dropped_during_its_body_fetch() {
    for cut_after in [0, 500] {
        let (mailbox, store, worker, dir, inbox) = synced_harness(2).await;
        {
            let mut mailbox = mailbox.lock().unwrap();
            mailbox.messages.extend(messages(3..=5));
            mailbox.cut_bodies_after = Some(cut_after);
        }

        let error = worker
            .sync_imap_folder_with_cursor(&inbox, None)
            .await
            .unwrap_err();

        assert!(is_retryable_imap_connection_error(&error), "{error}");
        assert_eq!(cursor_of(&worker, &inbox).await.last_uid, Some(2));

        mailbox.lock().unwrap().cut_bodies_after = None;
        worker.poll_new_messages().await.unwrap();
        assert_eq!(inbox_subjects(&store).len(), 5);
        finish(worker, dir).await;
    }
}

/// The same during the first download of a mailbox: the backfill resumes
/// from its last checkpoint.
#[tokio::test]
async fn backfill_resumes_after_a_connection_dropped_during_a_body_fetch() {
    let (mailbox, store, worker, dir) = fresh_harness(FakeMailbox {
        uid_validity: 7,
        messages: messages(1..=3),
        cut_bodies_after: Some(500),
        ..Default::default()
    })
    .await;

    assert!(worker.initial_sync().await.is_err());
    let inbox = inbox_folder(&store);
    let cursor = cursor_of(&worker, &inbox).await;
    assert_eq!(imap_incremental_cursor_uid(&cursor), None);

    mailbox.lock().unwrap().cut_bodies_after = None;
    worker.poll_new_messages().await.unwrap();
    assert_eq!(inbox_subjects(&store).len(), 3);
    finish(worker, dir).await;
}

/// One message the server cannot read: the rest of its batch is stored, and
/// it stays on the retry list until the server delivers it.
#[tokio::test]
async fn a_message_the_server_refuses_is_retried_and_costs_no_other_mail() {
    let (mailbox, store, worker, dir, inbox) = synced_harness(2).await;
    {
        let mut mailbox = mailbox.lock().unwrap();
        mailbox.messages.extend(messages(3..=6));
        mailbox.broken = HashSet::from([4]);
    }

    worker.poll_new_messages().await.unwrap();

    assert_eq!(
        inbox_subjects(&store),
        vec![
            "Message 1",
            "Message 2",
            "Message 3",
            "Message 5",
            "Message 6"
        ]
    );
    let cursor = cursor_of(&worker, &inbox).await;
    assert_eq!((cursor.last_uid, cursor.retry_uids), (Some(6), vec![4]));
    assert!(store
        .get_sync_failure("acct", &inbox.id, "4")
        .unwrap()
        .is_some());

    // After many failures it is asked for less often, but not forgotten.
    for _ in 0..8 {
        worker.poll_new_messages().await.unwrap();
    }
    assert_eq!(cursor_of(&worker, &inbox).await.retry_uids, vec![4]);
    let failure = store.get_sync_failure("acct", &inbox.id, "4").unwrap();
    assert_eq!(failure.unwrap().attempts, MAX_IMAP_UID_RETRY_ATTEMPTS);

    mailbox.lock().unwrap().broken.clear();
    age_failures(&store).await;
    worker.poll_new_messages().await.unwrap();
    assert_eq!(inbox_subjects(&store).len(), 6);
    assert!(cursor_of(&worker, &inbox).await.retry_uids.is_empty());
    assert!(!store
        .has_sync_failures_for_folder("acct", &inbox.id)
        .unwrap());
    finish(worker, dir).await;
}

/// The server refuses every body (a download quota, say): the cursor stays,
/// so the mailbox is not walked with nothing to show for it.
#[tokio::test]
async fn a_server_that_refuses_all_bodies_holds_the_cursor() {
    let (mailbox, store, worker, dir, inbox) = synced_harness(2).await;
    {
        let mut mailbox = mailbox.lock().unwrap();
        mailbox.messages.extend(messages(3..=10));
        mailbox.refuse = Some("UID FETCH 3:10 (UID BODY");
        mailbox.broken = (3..=10).collect();
    }

    assert!(worker
        .sync_imap_folder_with_cursor(&inbox, None)
        .await
        .is_err());
    assert_eq!(cursor_of(&worker, &inbox).await.last_uid, Some(2));

    {
        let mut mailbox = mailbox.lock().unwrap();
        mailbox.refuse = None;
        mailbox.broken.clear();
    }
    worker.poll_new_messages().await.unwrap();
    assert_eq!(inbox_subjects(&store).len(), 10);
    assert!(!store
        .has_sync_failures_for_folder("acct", &inbox.id)
        .unwrap());
    finish(worker, dir).await;
}

/// If that never ends, later mail is not held up for good.
#[tokio::test]
async fn messages_that_are_always_refused_do_not_block_later_mail() {
    let (mailbox, store, worker, dir, inbox) = synced_harness(2).await;
    {
        let mut mailbox = mailbox.lock().unwrap();
        mailbox.messages.extend(messages(3..=5));
        mailbox.broken = (3..=5).collect();
    }
    let mut passes = 0;
    while worker
        .sync_imap_folder_with_cursor(&inbox, None)
        .await
        .is_err()
    {
        passes += 1;
        assert!(passes < 10, "the folder is stuck");
    }
    assert_eq!(cursor_of(&worker, &inbox).await.retry_uids, vec![3, 4, 5]);

    mailbox.lock().unwrap().messages.extend(messages(6..=6));
    worker.poll_new_messages().await.unwrap();
    assert_eq!(
        inbox_subjects(&store),
        vec!["Message 1", "Message 2", "Message 6"]
    );
    finish(worker, dir).await;
}

/// A message expunged between sizing and download is simply gone.
#[tokio::test]
async fn a_message_expunged_before_its_body_fetch_is_skipped() {
    let (mailbox, store, worker, dir, inbox) = synced_harness(2).await;
    {
        let mut mailbox = mailbox.lock().unwrap();
        mailbox.messages.extend(messages(3..=5));
        mailbox.expunge_after_sizing = Some(4);
    }

    worker.poll_new_messages().await.unwrap();

    assert_eq!(
        inbox_subjects(&store),
        vec!["Message 1", "Message 2", "Message 3", "Message 5"]
    );
    let cursor = cursor_of(&worker, &inbox).await;
    assert_eq!((cursor.last_uid, cursor.retry_uids), (Some(5), vec![]));
    assert!(!store
        .has_sync_failures_for_folder("acct", &inbox.id)
        .unwrap());
    finish(worker, dir).await;
}

/// Both the size and the flag FETCH are refused.
#[tokio::test]
async fn mail_whose_size_is_refused_is_not_skipped() {
    let (mailbox, store, worker, dir, inbox) = synced_harness(2).await;
    {
        let mut mailbox = mailbox.lock().unwrap();
        mailbox.messages.extend(messages(3..=3));
        mailbox.refuse = Some("UID FETCH 3 ");
    }
    worker.poll_new_messages().await.unwrap();
    assert_eq!(cursor_of(&worker, &inbox).await.retry_uids, vec![3]);

    mailbox.lock().unwrap().refuse = None;
    worker.poll_new_messages().await.unwrap();
    assert_eq!(inbox_subjects(&store).len(), 3);
    finish(worker, dir).await;
}

/// After a UIDVALIDITY change the folder is replaced by what was downloaded:
/// a short download must leave the old mail alone.
#[tokio::test]
async fn a_short_uidvalidity_snapshot_replaces_nothing() {
    for refused in [true, false] {
        let (mailbox, store, worker, dir, inbox) = synced_harness(3).await;
        {
            let mut mailbox = mailbox.lock().unwrap();
            mailbox.uid_validity = 8;
            if refused {
                mailbox.broken = HashSet::from([2]);
            } else {
                mailbox.cut_bodies_after = Some(500);
            }
        }

        assert!(worker
            .sync_imap_folder_with_cursor(&inbox, None)
            .await
            .is_err());
        assert_eq!(inbox_subjects(&store).len(), 3);

        {
            let mut mailbox = mailbox.lock().unwrap();
            mailbox.broken.clear();
            mailbox.cut_bodies_after = None;
        }
        worker.poll_new_messages().await.unwrap();
        assert_eq!(inbox_subjects(&store).len(), 3);
        assert_eq!(cursor_of(&worker, &inbox).await.uidvalidity, Some(8));
        finish(worker, dir).await;
    }
}

/// CONDSTORE only asks for changes since the recorded MODSEQ, so it may not
/// move past flags the server refused to send.
#[tokio::test]
async fn refused_flags_are_asked_for_again() {
    let (mailbox, store, worker, dir) = fresh_harness(FakeMailbox {
        uid_validity: 7,
        messages: messages(1..=2),
        condstore: true,
        ..Default::default()
    })
    .await;
    worker.initial_sync().await.unwrap();
    let inbox = inbox_folder(&store);
    worker.reconcile_folder(&inbox).await.unwrap();
    age_stored_messages(&store).await;
    {
        let mut mailbox = mailbox.lock().unwrap();
        mailbox.mark_seen_elsewhere(1);
        mailbox.refuse = Some("UID FETCH");
    }

    worker.reconcile_folder(&inbox).await.unwrap();
    assert!(!inbox_message(&store, "Message 1").is_read);

    mailbox.lock().unwrap().refuse = None;
    worker.reconcile_folder(&inbox).await.unwrap();
    assert!(inbox_message(&store, "Message 1").is_read);
    finish(worker, dir).await;
}
