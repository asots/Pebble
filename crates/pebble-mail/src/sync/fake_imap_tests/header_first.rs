//! Header-first history sync: the list is there before any body, every body
//! follows exactly once, and with the setting off nothing changes.

use super::*;
use pebble_core::BodyState;
use pebble_store::messages::PendingBody;
use tokio::sync::Semaphore;

struct Running {
    mailbox: Shared,
    store: Arc<Store>,
    dir: PathBuf,
    setting: Arc<AtomicBool>,
    port: u16,
    stop_tx: watch::Sender<bool>,
    message_rx: mpsc::UnboundedReceiver<StoredMessage>,
    refresh_rx: mpsc::UnboundedReceiver<ThreadRefresh>,
    requests: BodyRequests,
    run: tokio::task::JoinHandle<()>,
}

fn quiet_config() -> SyncConfig {
    SyncConfig {
        poll_interval_secs: 3600,
        reconcile_interval_secs: 3600,
        idle_check_interval_secs: 3600,
        ..Default::default()
    }
}

fn start_worker(
    mailbox: Shared,
    port: u16,
    store: Arc<Store>,
    dir: PathBuf,
    config: SyncConfig,
) -> Running {
    let (worker, stop_tx, message_rx) = running_harness_worker(port, Arc::clone(&store), &dir);
    let (refresh_tx, refresh_rx) = mpsc::unbounded_channel();
    let setting = Arc::new(AtomicBool::new(true));
    let worker = worker
        .with_header_first(Arc::clone(&setting))
        .with_thread_refresh_tx(refresh_tx);
    let requests = worker.body_requests();
    let run = tokio::spawn(async move { worker.run(config, None).await });
    Running {
        mailbox,
        store,
        dir,
        setting,
        port,
        stop_tx,
        message_rx,
        refresh_rx,
        requests,
        run,
    }
}

async fn start(mailbox: FakeMailbox) -> Running {
    let mailbox: Shared = Arc::new(StdMutex::new(mailbox));
    let port = start_fake_imap(Arc::clone(&mailbox)).await;
    let dir = tempfile_dir();
    start_worker(mailbox, port, file_store(&dir), dir, quiet_config())
}

/// A mailbox whose bodies are held back until the gate gets permits.
fn gated(messages: Vec<FakeMessage>) -> (FakeMailbox, Arc<Semaphore>) {
    let gate = Arc::new(Semaphore::new(0));
    let mailbox = FakeMailbox {
        uid_validity: 7,
        messages,
        body_gate: Some(Arc::clone(&gate)),
        ..Default::default()
    };
    (mailbox, gate)
}

/// On disk, so that tests can read while the worker writes.
fn file_store(dir: &Path) -> Arc<Store> {
    std::fs::create_dir_all(dir).unwrap();
    with_account(Store::open(&dir.join("mail.db")).unwrap())
}

const OPEN: usize = 100_000;

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

impl Running {
    fn all(&self) -> Vec<Message> {
        let ids = self.store.list_message_ids_by_account("acct").unwrap();
        self.store.get_messages_batch(&ids).unwrap()
    }

    fn count(&self, condition: impl Fn(&Message) -> bool) -> usize {
        self.all()
            .iter()
            .filter(|message| condition(message))
            .count()
    }

    fn total(&self) -> usize {
        self.store
            .list_message_ids_by_account("acct")
            .unwrap()
            .len()
    }

    fn complete(&self) -> usize {
        self.count(|message| message.body_state.is_complete())
    }

    fn body_fetches(&self) -> Vec<String> {
        self.mailbox
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter(|command| command.starts_with("UID FETCH") && command.contains("BODY.PEEK[]"))
            .cloned()
            .collect()
    }

    fn waiting(&self) -> usize {
        self.mailbox
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter(|command| command.starts_with("waiting: "))
            .count()
    }

    fn message(&self, uid: u32) -> Message {
        let header = format!("<m{uid}@fake.test>");
        self.all()
            .into_iter()
            .find(|message| message.message_id_header.as_deref() == Some(header.as_str()))
            .expect("the message is stored")
    }

    fn pending(&self, uid: u32) -> Option<PendingBody> {
        self.store.get_pending_body(&self.message(uid).id).unwrap()
    }

    async fn all_complete(&self, count: usize) {
        until("all bodies are stored", || self.complete() == count).await;
        assert_eq!(self.total(), count);
        assert_eq!(self.store.next_pending_body_at("acct").unwrap(), None);
    }

    /// Stop as abruptly as closing the app.
    async fn kill(self) -> (Shared, u16, Arc<Store>, PathBuf) {
        self.run.abort();
        let _ = self.run.await;
        until("the connections are closed", || {
            self.mailbox.lock().unwrap().connections == 0
        })
        .await;
        (self.mailbox, self.port, self.store, self.dir)
    }

    async fn finish(self) {
        // A one-shot worker is gone already.
        let _ = self.stop_tx.send(true);
        tokio::time::timeout(Duration::from_secs(10), self.run)
            .await
            .expect("worker stops")
            .unwrap();
        assert!(self.mailbox.lock().unwrap().most_connections <= 2);
        let _ = std::fs::remove_dir_all(self.dir);
    }
}

#[tokio::test]
async fn the_whole_mailbox_is_listed_before_any_body_arrives() {
    let mut all = messages(1..=260);
    // 260 answers 259; both only have headers when they are threaded.
    all[259].raw = String::from_utf8(raw_message(260, "Re: Message 259"))
        .unwrap()
        .replacen("From:", "In-Reply-To: <m259@fake.test>\r\nFrom:", 1)
        .into_bytes();
    all[258].seen = true;
    let (mailbox, gate) = gated(all);
    let mut running = start(mailbox).await;

    // The first page, and what the open list is told about it.
    let refresh = tokio::time::timeout(Duration::from_secs(10), running.refresh_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(refresh.message_ids.len(), FIRST_HEADER_PAGE_SIZE);
    assert_eq!(refresh.message_ids[0], running.message(260).id);

    until("all headers are stored", || running.total() == 260).await;
    assert_eq!(
        running.count(|m| m.body_state == BodyState::HeaderOnly),
        260
    );
    let (reply, parent) = (running.message(260), running.message(259));
    assert_eq!(reply.thread_id, parent.thread_id);
    assert_eq!(reply.subject, "Re: Message 259");
    assert!(parent.is_read && !reply.is_read);
    assert!(reply.body_text.is_empty() && reply.snippet.is_empty());
    let inbox = inbox_folder(&running.store);
    assert_eq!(
        running.store.get_folder_unread_counts("acct").unwrap()[&inbox.id],
        259
    );
    let listed = running
        .store
        .list_messages_by_folder(&inbox.id, 300, 0)
        .unwrap();
    assert_eq!(listed.len(), 260);

    gate.add_permits(OPEN);
    running.all_complete(260).await;
    let reply = running.message(260);
    assert!(reply.body_text.contains("Body of Re: Message 259"));
    assert_eq!(reply.thread_id, parent.thread_id);

    // Search hears of the headers and of the body; rules and the UI hear of
    // each message once, with its body.
    let (mut headers, mut full) = (Vec::new(), Vec::new());
    until("every message is reported", || {
        while let Ok(stored) = running.message_rx.try_recv() {
            assert!(!stored.notify);
            if stored.reconciliation {
                headers.push(stored.message.id);
            } else {
                assert!(stored.message.body_text.contains("Body of"));
                full.push(stored.message.id);
            }
        }
        full.len() >= 260
    })
    .await;
    for reported in [&mut headers, &mut full] {
        assert_eq!(reported.len(), 260);
        reported.sort();
        reported.dedup();
        assert_eq!(reported.len(), 260);
    }
    running.finish().await;
}

#[tokio::test]
async fn an_opened_message_is_downloaded_after_at_most_the_current_batch() {
    let (mailbox, gate) = gated(messages(1..=200));
    let running = start(mailbox).await;
    until("a batch is on its way", || running.waiting() == 1).await;
    until("all headers are stored", || running.total() == 200).await;

    let oldest = running.message(1).id;
    let requests = running.requests.clone();
    let opened = tokio::spawn(async move { requests.fetch(&oldest).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    gate.add_permits(2);

    tokio::time::timeout(Duration::from_secs(10), opened)
        .await
        .unwrap()
        .unwrap()
        .expect("the worker is running")
        .unwrap();
    assert_eq!(running.message(1).body_state, BodyState::Complete);
    assert!(running.message(1).body_text.contains("Body of Message 1"));
    let fetches = running.body_fetches();
    assert_eq!(fetches.len(), 2, "{fetches:?}");
    assert!(fetches[1].starts_with("UID FETCH 1 "), "{fetches:?}");

    gate.add_permits(OPEN);
    running.all_complete(200).await;
    running.finish().await;
}

/// The batch before an opened message is still being stored while that
/// message downloads; what goes wrong there is not the opened one's failure.
#[tokio::test]
async fn an_opened_message_does_not_fail_for_another_one() {
    let mut mailbox_messages = messages(1..=200);
    mailbox_messages[199].raw = b"Message-ID: <m200@fake.test>\r\n\
        From: Sender <sender@fake.test>\r\nTo: me@fake.test\r\nSubject: Message 200\r\n\
        Date: Mon, 1 Jan 2035 10:00:00 +0000\r\n\
        Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
        --b\r\nContent-Type: text/plain\r\n\r\nText\r\n\
        --b\r\nContent-Type: application/pdf; name=\"a.pdf\"\r\n\
        Content-Disposition: attachment; filename=\"a.pdf\"\r\n\r\nPDF\r\n--b--\r\n"
        .to_vec();
    let (mailbox, gate) = gated(mailbox_messages);
    let running = start(mailbox).await;
    until("a batch is on its way", || running.waiting() == 1).await;
    until("all headers are stored", || running.total() == 200).await;

    // A file where the directory for its attachments should be.
    let newest = running.message(200).id;
    let blocker = running.dir.join(&newest);
    std::fs::write(&blocker, b"").unwrap();

    let oldest = running.message(1).id;
    let requests = running.requests.clone();
    let opened = tokio::spawn(async move { requests.fetch(&oldest).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    gate.add_permits(2);
    tokio::time::timeout(Duration::from_secs(10), opened)
        .await
        .unwrap()
        .unwrap()
        .expect("the worker is running")
        .unwrap();
    assert_eq!(running.message(1).body_state, BodyState::Complete);
    assert_eq!(running.pending(200).unwrap().attempts, 1);

    std::fs::remove_file(&blocker).unwrap();
    gate.add_permits(OPEN);
    running.requests.fetch(&newest).await.unwrap().unwrap();
    assert!(running.message(200).has_attachments);
    running.all_complete(200).await;
    running.finish().await;
}

/// Killed at any point, a new worker finishes the work: after the first
/// page of headers, with all headers but no body, and between two batches.
#[tokio::test]
async fn an_interrupted_sync_resumes_without_loss_or_duplicates() {
    for stage in ["first page", "headers", "bodies"] {
        let (mut mailbox, gate) = gated(messages(1..=300));
        if stage == "first page" {
            // Slow enough to be caught between two pages.
            mailbox.round_trip = Duration::from_millis(100);
        }
        let running = start(mailbox).await;
        match stage {
            "first page" => {
                until(stage, || running.total() >= 50).await;
                assert!(running.total() < 300);
            }
            "headers" => until(stage, || running.total() == 300).await,
            _ => {
                until(stage, || running.total() == 300).await;
                gate.add_permits(2);
                until(stage, || running.complete() >= 50).await;
                assert!(running.complete() < 300);
            }
        }
        let (mailbox, port, store, dir) = running.kill().await;

        mailbox.lock().unwrap().round_trip = Duration::ZERO;
        gate.add_permits(OPEN);
        let running = start_worker(mailbox, port, store, dir, quiet_config());
        running.all_complete(300).await;
        assert_eq!(
            running.count(|m| !running
                .store
                .get_message_folder_ids(&m.id)
                .unwrap()
                .is_empty()),
            300
        );
        running.finish().await;
    }
}

#[tokio::test]
async fn one_connection_is_enough_when_the_server_refuses_a_second() {
    let running = start(FakeMailbox {
        uid_validity: 7,
        messages: messages(1..=120),
        max_connections: Some(1),
        ..Default::default()
    })
    .await;
    running.all_complete(120).await;
    let logins = {
        let mailbox = running.mailbox.lock().unwrap();
        let logins = mailbox.commands.iter().filter(|c| c.starts_with("LOGIN"));
        logins.count()
    };
    assert_eq!(logins, 2, "the refused login is not repeated");
    running.finish().await;
}

/// IDLE needs the second connection too, so it starts when the bodies are in.
#[tokio::test]
async fn idle_takes_over_the_second_connection_after_the_bodies() {
    let (mut mailbox, gate) = gated(messages(1..=80));
    mailbox.idle = true;
    let running = start(mailbox).await;
    until("all headers are stored", || running.total() == 80).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let idling = || {
        let mailbox = running.mailbox.lock().unwrap();
        mailbox.commands.iter().any(|command| command == "IDLE")
    };
    assert!(!idling());
    gate.add_permits(OPEN);
    running.all_complete(80).await;
    until("IDLE starts", idling).await;
    running.finish().await;
}

#[tokio::test]
async fn a_message_expunged_before_its_body_arrives_costs_no_other() {
    let (mailbox, gate) = gated(messages(1..=20));
    let running = start(mailbox).await;
    until("all headers are stored", || running.total() == 20).await;
    let gone = running.message(5).id;
    running
        .mailbox
        .lock()
        .unwrap()
        .messages
        .retain(|message| message.uid != 5);
    gate.add_permits(OPEN);
    until("the others are complete", || running.complete() == 19).await;
    let error = running.requests.fetch(&gone).await.unwrap().unwrap_err();
    assert!(error.to_string().contains("not on the server"), "{error}");
    // Not shown as an empty message, and not asked for in a loop.
    assert_eq!(running.message(5).body_state, BodyState::HeaderOnly);
    assert!(running.store.next_pending_body_at("acct").unwrap() > Some(now_timestamp() + 60));

    // The next full sync notices the deletion.
    let (_mailbox, port, store, dir) = running.kill().await;
    let worker = harness_worker(port, Arc::clone(&store), &dir);
    worker.provider.connect().await.unwrap();
    let inbox = inbox_folder(&store);
    for _ in 0..3 {
        worker.reconcile_folder(&inbox).await.unwrap();
    }
    assert_eq!(inbox_subjects(&store).len(), 19);
    let _ = worker.provider.disconnect().await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_refused_body_is_reported_and_retried() {
    let running = start(FakeMailbox {
        uid_validity: 7,
        messages: messages(1..=20),
        broken: HashSet::from([7]),
        ..Default::default()
    })
    .await;
    until("the others are complete", || running.complete() == 19).await;
    until("the failure is recorded", || {
        running.pending(7).unwrap().attempts == 1
    })
    .await;
    let id = running.message(7).id;
    for _ in 0..4 {
        assert!(running.requests.fetch(&id).await.unwrap().is_err());
    }
    assert_eq!(running.message(7).body_state, BodyState::Failed);

    running.mailbox.lock().unwrap().broken.clear();
    running.requests.fetch(&id).await.unwrap().unwrap();
    running.all_complete(20).await;
    running.finish().await;
}

/// A connection that breaks on one message must not keep the filler on it.
#[tokio::test]
async fn a_dropped_connection_only_delays_the_bodies() {
    let running = start(FakeMailbox {
        uid_validity: 7,
        messages: messages(1..=20),
        cut_bodies_after: Some(300),
        ..Default::default()
    })
    .await;
    until("two attempts were made", || {
        running.body_fetches().len() >= 2
    })
    .await;
    let id = running.message(3).id;
    let error = running.requests.fetch(&id).await.unwrap().unwrap_err();
    assert!(is_retryable_imap_connection_error(&error), "{error}");
    assert_eq!(running.complete(), 0);
    assert_eq!(running.pending(3).unwrap().attempts, 1);

    running.mailbox.lock().unwrap().cut_bodies_after = None;
    running.requests.fetch(&id).await.unwrap().unwrap();
    assert_eq!(running.message(3).body_state, BodyState::Complete);
    // After a restart the rest follows at once.
    let (mailbox, port, store, dir) = running.kill().await;
    let running = start_worker(mailbox, port, store, dir, quiet_config());
    running.all_complete(20).await;
    running.finish().await;
}

#[tokio::test]
async fn changes_made_before_the_body_lands_are_kept() {
    let (mut mailbox, gate) = gated(messages(1..=10));
    // 4 was moved on the server already, under a new UID that belongs to
    // another message in the Inbox.
    let mut moved = messages(4..=4);
    moved[0].uid = 9;
    mailbox.others.insert("Archive".to_string(), moved);
    let running = start(mailbox).await;
    until("all headers are stored", || running.total() == 10).await;

    let inbox = inbox_folder(&running.store);
    let archive = pebble_core::Folder {
        id: "archive".to_string(),
        remote_id: "Archive".to_string(),
        name: "Archive".to_string(),
        role: Some(pebble_core::FolderRole::Archive),
        ..inbox.clone()
    };
    running.store.insert_folder(&archive).unwrap();
    let store = &running.store;
    let id = |uid| running.message(uid).id;
    store
        .update_message_flags(&id(2), Some(true), Some(true))
        .unwrap();
    // 3: moved here, not yet on the server. 4: moved on both sides.
    store.move_message_to_folder(&id(3), "archive").unwrap();
    store
        .move_message_to_folder_with_remote_id(&id(4), "archive", "9")
        .unwrap();
    store.soft_delete_message(&id(5)).unwrap();
    let hard_deleted = id(6);
    store
        .hard_delete_messages(std::slice::from_ref(&hard_deleted))
        .unwrap();

    gate.add_permits(OPEN);
    until("every live body is stored", || {
        running.count(|m| !m.body_state.is_complete() && !m.is_deleted) == 0
    })
    .await;
    for uid in [2, 3, 4, 9] {
        let message = running.message(uid);
        assert_eq!(
            message.body_text.trim(),
            format!("Body of Message {uid}"),
            "message {uid}"
        );
    }
    let flagged = running.message(2);
    assert!(flagged.is_read && flagged.is_starred);
    assert_eq!(
        store.get_message_folder_ids(&id(3)).unwrap(),
        vec!["archive".to_string()]
    );
    assert!(running.message(5).is_deleted);
    assert!(store.get_message(&hard_deleted).unwrap().is_none());
    assert_eq!(running.total(), 9);
    running.finish().await;
}

#[tokio::test]
async fn turning_the_setting_off_midway_still_finishes_pending_bodies() {
    let (mut mailbox, gate) = gated(messages(1..=300));
    mailbox.round_trip = Duration::from_millis(60);
    let running = start(mailbox).await;
    until("the first page is listed", || running.total() >= 50).await;
    running.setting.store(false, Ordering::Relaxed);
    gate.add_permits(OPEN);
    running.all_complete(300).await;
    let listings = {
        let mailbox = running.mailbox.lock().unwrap();
        let listings = mailbox.commands.iter().filter(|c| c.contains("FIELDS"));
        listings.count()
    };
    assert!(listings < 3, "later pages are whole messages");
    running.finish().await;
}

#[tokio::test]
async fn a_one_shot_sync_ends_with_all_bodies() {
    let mailbox: Shared = Arc::new(StdMutex::new(FakeMailbox {
        uid_validity: 7,
        messages: messages(1..=120),
        ..Default::default()
    }));
    let port = start_fake_imap(Arc::clone(&mailbox)).await;
    let config = SyncConfig {
        poll_interval_secs: 0,
        ..Default::default()
    };
    let dir = tempfile_dir();
    let running = start_worker(mailbox, port, file_store(&dir), dir, config);
    until("the worker ends", || running.run.is_finished()).await;
    running.all_complete(120).await;
    assert!(running.requests.fetch("any").await.is_none());
    running.finish().await;
}

/// Mail that arrives after the first sync is downloaded whole, so rules and
/// notifications see all of it at once.
#[tokio::test]
async fn new_mail_is_never_stored_from_headers() {
    let (mailbox, store, worker, dir, inbox) = synced_harness(2).await;
    let worker = worker.with_header_first(Arc::new(AtomicBool::new(true)));
    {
        let mut mailbox = mailbox.lock().unwrap();
        mailbox.messages.extend(messages(3..=5));
        mailbox.commands.clear();
    }
    worker.poll_new_messages().await.unwrap();
    assert_eq!(inbox_subjects(&store).len(), 5);
    assert_eq!(store.next_pending_body_at("acct").unwrap(), None);
    assert!(!mailbox
        .lock()
        .unwrap()
        .commands
        .iter()
        .any(|command| command.contains("FIELDS")));
    let _ = inbox;
    let _ = worker.provider.disconnect().await;
    let _ = std::fs::remove_dir_all(dir);
}

/// The exact commands of a first sync before header-first sync existed.
#[tokio::test]
async fn with_the_setting_off_the_server_sees_the_same_commands_as_before() {
    let mailbox: Shared = Arc::new(StdMutex::new(FakeMailbox {
        uid_validity: 7,
        messages: messages(1..=250),
        idle: true,
        ..Default::default()
    }));
    let port = start_fake_imap(Arc::clone(&mailbox)).await;
    let dir = tempfile_dir();
    let (worker, stop_tx, _message_rx) = running_harness_worker(port, harness_store(), &dir);
    let config = SyncConfig {
        poll_interval_secs: 3600,
        reconcile_interval_secs: 3600,
        idle_check_interval_secs: 3600,
        ..Default::default()
    };
    let run = tokio::spawn(async move { worker.run(config, None).await });
    let commands = || mailbox.lock().unwrap().commands.clone();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !commands().iter().any(|command| command == "IDLE") {
        assert!(Instant::now() < deadline, "{:#?}", commands());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(commands().join("\n"), COMMANDS_BEFORE);
    stop_tx.send(true).unwrap();
    run.await.unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

const COMMANDS_BEFORE: &str = r#"LOGIN "me" "secret"
LIST "" *
SELECT "INBOX"
SELECT "INBOX"
UID SEARCH ALL
SELECT "INBOX"
UID FETCH 51:250 (UID FLAGS RFC822.SIZE)
SELECT "INBOX"
UID FETCH 51:100 (UID BODY.PEEK[])
SELECT "INBOX"
UID FETCH 101:150 (UID BODY.PEEK[])
SELECT "INBOX"
UID FETCH 151:200 (UID BODY.PEEK[])
SELECT "INBOX"
UID FETCH 201:250 (UID BODY.PEEK[])
SELECT "INBOX"
UID FETCH 1:50 (UID FLAGS RFC822.SIZE)
SELECT "INBOX"
UID FETCH 1:50 (UID BODY.PEEK[])
CAPABILITY
CAPABILITY
LOGIN "me" "secret"
SELECT "INBOX"
IDLE"#;

/// 1,000 messages; 30% have one attachment of 100 to 300 KB (200 KB on
/// average), sent as base64.
fn mailbox_to_measure() -> Vec<FakeMessage> {
    (1..=1000)
        .map(|uid| {
            let text = "A line of an ordinary message, as people write them.\r\n".repeat(60);
            let attachment = if uid % 10 < 3 {
                let bytes = 100_000 + (uid as usize * 7919) % 200_000;
                let line = format!("{}\r\n", "QUJD".repeat(19));
                line.repeat(bytes * 4 / 3 / 76)
            } else {
                String::new()
            };
            let attachment = if attachment.is_empty() {
                attachment
            } else {
                format!(
                    "--b\r\nContent-Type: application/pdf; name=\"a.pdf\"\r\n\
                     Content-Disposition: attachment; filename=\"a.pdf\"\r\n\
                     Content-Transfer-Encoding: base64\r\n\r\n{attachment}"
                )
            };
            let received = "Received: from a.fake.test by b.fake.test; Mon, 1 Jan 2024 10:00:00 +0000\r\n".repeat(20);
            let raw = format!(
                "{received}Message-ID: <m{uid}@fake.test>\r\nFrom: Sender <sender@fake.test>\r\n\
                 To: me@fake.test\r\nSubject: Message {uid}\r\n\
                 Date: Mon, 1 Jan 2024 {:02}:{:02}:00 +0000\r\n\
                 Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
                 --b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{text}\r\n{attachment}--b--\r\n",
                uid / 60,
                uid % 60,
            );
            FakeMessage {
                uid,
                seen: false,
                raw: raw.into_bytes(),
            }
        })
        .collect()
}

/// `cargo test --release -p pebble-mail --lib measure_header_first -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes five minutes; prints how long a first sync takes with and without header-first"]
async fn measure_header_first() {
    let messages = mailbox_to_measure();
    let megabytes = messages.iter().map(|m| m.raw.len()).sum::<usize>() as f64 / 1e6;
    println!("1,000 messages, {megabytes:.1} MB, 50 ms RTT, 20 Mbps");
    for (label, header_first, connections, open) in [
        ("off", false, None, false),
        ("on", true, None, false),
        ("on, one connection allowed", true, Some(1), false),
        ("on, opening messages meanwhile", true, None, true),
        ("on, opening, one connection", true, Some(1), true),
    ] {
        let mailbox: Shared = Arc::new(StdMutex::new(FakeMailbox {
            uid_validity: 7,
            messages: messages.clone(),
            round_trip: Duration::from_millis(50),
            bytes_per_second: Some(20_000_000 / 8),
            max_connections: connections,
            ..Default::default()
        }));
        let port = start_fake_imap(Arc::clone(&mailbox)).await;
        let dir = tempfile_dir();
        let store = file_store(&dir);
        let started = Instant::now();
        let running = start_worker(mailbox, port, store, dir, quiet_config());
        running.setting.store(header_first, Ordering::Relaxed);
        let wait_for = |count: usize| {
            let store = Arc::clone(&running.store);
            async move {
                while store.list_message_ids_by_account("acct").unwrap().len() < count {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                started.elapsed().as_secs_f64()
            }
        };
        let first_50 = wait_for(50).await;
        let all_listed = wait_for(1000).await;
        let mut opened = Vec::new();
        while running
            .store
            .next_pending_body_at("acct")
            .unwrap()
            .is_some()
        {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if !open {
                continue;
            }
            // The oldest is the last one its turn would come to.
            let oldest = running
                .all()
                .into_iter()
                .filter(|message| !message.body_state.is_complete())
                .min_by_key(|message| message.date);
            if let Some(oldest) = oldest {
                let asked = Instant::now();
                running.requests.fetch(&oldest.id).await.unwrap().unwrap();
                opened.push(asked.elapsed().as_millis());
            }
        }
        let total = started.elapsed().as_secs_f64();
        assert_eq!(running.complete(), 1000);
        println!("{label}: first 50 listed {first_50:.2} s, all listed {all_listed:.2} s, all complete {total:.2} s");
        opened.sort_unstable();
        if !opened.is_empty() {
            println!(
                "  opened {}: median {} ms, p95 {} ms, max {} ms",
                opened.len(),
                opened[opened.len() / 2],
                opened[opened.len() * 95 / 100],
                opened[opened.len() - 1]
            );
        }
        running.finish().await;
    }
}
