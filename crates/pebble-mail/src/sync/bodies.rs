//! Downloads the bodies of messages that were listed from their headers.
//!
//! What is missing is recorded in the store, so the work resumes after a
//! restart. While nothing is missing, the filler sends nothing to the server.

use super::*;
use pebble_core::BodyState;
use pebble_store::messages::{BodyWrite, PendingBody};
use std::collections::{HashMap, VecDeque};
use tokio::sync::{oneshot, Notify, OwnedSemaphorePermit, Semaphore};

const BATCH_MAX_MESSAGES: u32 = 50;
/// A message the user opens waits for the batch being downloaded, so batches
/// are sized to take about this long.
const BATCH_TARGET: Duration = Duration::from_millis(300);
const BATCH_START_BYTES: u64 = 512 * 1024;
const BATCH_MIN_BYTES: u64 = 128 * 1024;
const BATCH_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Failures after which a body counts as failed. It is still retried.
const FAILED_AFTER_ATTEMPTS: i64 = 5;
const MAX_RETRY_DELAY_SECS: i64 = 3600;
/// A message that is not where it was seen is being moved or was deleted.
/// The next sync finds out which.
const MISSING_RETRY_SECS: i64 = 900;
/// After this many dropped connections in a row, the filler gives up its own
/// connection for a while: the server may not allow a second one.
const MAX_OWN_CONNECTION_DROPS: u32 = 3;
const OWN_CONNECTION_PAUSE: Duration = Duration::from_secs(300);

enum BodyCommand {
    Fetch {
        message_id: String,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Reply once nothing is left that can be downloaded now.
    Drain(oneshot::Sender<()>),
}

/// Asks a running [`SyncWorker`] for the body of a message.
#[derive(Clone)]
pub struct BodyRequests {
    commands: mpsc::UnboundedSender<BodyCommand>,
}

impl BodyRequests {
    /// Download the body of a message ahead of all others. `Ok` means that
    /// it is stored (or that the message is gone); `None` that the worker
    /// stopped before it got to it.
    pub async fn fetch(&self, message_id: &str) -> Option<Result<()>> {
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(BodyCommand::Fetch {
                message_id: message_id.to_string(),
                reply,
            })
            .ok()?;
        answer.await.ok()
    }
}

/// How far the worker's main connection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WorkerPhase {
    Connecting,
    /// The last attempt to connect failed; another one follows.
    Offline,
    InitialSync,
    Running,
}

/// The worker's side of the body filler.
pub(super) struct BodyQueue {
    commands: mpsc::UnboundedSender<BodyCommand>,
    /// Taken by [`SyncWorker::run`].
    receiver: std::sync::Mutex<Option<mpsc::UnboundedReceiver<BodyCommand>>>,
    wake: Arc<Notify>,
    phase: watch::Sender<WorkerPhase>,
    /// Held by whoever uses the account's second connection, so there are
    /// never more than two: the filler while it has work, otherwise IDLE.
    pub(super) second_connection: Arc<Semaphore>,
}

impl BodyQueue {
    pub(super) fn new() -> Self {
        let (commands, receiver) = mpsc::unbounded_channel();
        Self {
            commands,
            receiver: std::sync::Mutex::new(Some(receiver)),
            wake: Arc::new(Notify::new()),
            phase: watch::channel(WorkerPhase::Connecting).0,
            second_connection: Arc::new(Semaphore::new(1)),
        }
    }

    pub(super) fn requests(&self) -> BodyRequests {
        BodyRequests {
            commands: self.commands.clone(),
        }
    }

    /// New messages without a body were stored.
    pub(super) fn wake(&self) {
        self.wake.notify_one();
    }

    pub(super) fn set_phase(&self, phase: WorkerPhase) {
        self.phase.send_replace(phase);
    }

    /// Resolves when no body is left that can be downloaded now, or when
    /// there is no filler.
    pub(super) async fn drained(&self) {
        let (reply, drained) = oneshot::channel();
        if self.commands.send(BodyCommand::Drain(reply)).is_ok() {
            let _ = drained.await;
        }
    }
}

/// Stops the filler with the worker that started it. What it was writing to
/// the store is still finished.
pub(super) struct BodyFillerGuard(Option<tokio::task::JoinHandle<()>>);

impl Drop for BodyFillerGuard {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

impl SyncWorker {
    pub(super) async fn spawn_body_filler(&self) -> BodyFillerGuard {
        // With bodies to download, IDLE has to wait for the connection from
        // the start, however soon the initial sync is over.
        let account_id = self.base.account_id.clone();
        let expected = self.header_first.load(Ordering::Relaxed)
            || blocking_store(&self.base.store, move |store| {
                store.next_pending_body_at(&account_id)
            })
            .await
            .is_ok_and(|due| due.is_some());
        let reserved = expected
            .then(|| {
                Arc::clone(&self.bodies.second_connection)
                    .try_acquire_owned()
                    .ok()
            })
            .flatten();
        let receiver = self
            .bodies
            .receiver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        BodyFillerGuard(receiver.map(|commands| {
            let filler = BodyFiller {
                base: self.base.clone(),
                shared: Arc::clone(&self.provider),
                own: Arc::clone(&self.idle_provider),
                second_connection: Arc::clone(&self.bodies.second_connection),
                reserved,
                own_session: None,
                own_allowed_from: Some(tokio::time::Instant::now()),
                own_drops: 0,
                commands,
                wake: Arc::clone(&self.bodies.wake),
                phase: self.bodies.phase.subscribe(),
                requests: VecDeque::new(),
                drains: Vec::new(),
                target_bytes: BATCH_START_BYTES,
                one_by_one: 0,
                backoff: SyncBackoff::new(),
                paused_until: None,
                storing: None,
                being_stored: HashSet::new(),
            };
            tokio::spawn(filler.run())
        }))
    }
}

/// The filler's hold on the account's second connection.
struct OwnSession {
    _permit: OwnedSemaphorePermit,
    selected: Option<String>,
}

/// Where a message may be found on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Location {
    mailbox: String,
    uid: u32,
}

/// A message to fetch by UID, and where else to look for it.
type Wanted<'a> = (&'a PendingBody, u32, VecDeque<Location>);

/// A message without a body, why, and whether it is not where it was seen (as
/// opposed to refused or unreadable).
type Failure = (PendingBody, String, bool);

/// What became of the messages of one [`BodyFiller::fill`].
#[derive(Default)]
struct Filled {
    downloaded: Vec<(PendingBody, ParsedMessage)>,
    failed: Vec<Failure>,
    bytes: u64,
    /// The server refused several messages in a row, so the trouble is
    /// probably not with the messages.
    refusing: bool,
}

struct BodyFiller {
    base: SyncWorkerBase,
    /// The connection the worker syncs on. Every operation on it selects its
    /// mailbox, so the two can take turns.
    shared: Arc<ImapMailProvider>,
    own: Arc<ImapMailProvider>,
    second_connection: Arc<Semaphore>,
    /// The right to the second connection before it is opened.
    reserved: Option<OwnedSemaphorePermit>,
    own_session: Option<OwnSession>,
    /// When a connection of its own may be tried; `None` is never again.
    own_allowed_from: Option<tokio::time::Instant>,
    own_drops: u32,
    commands: mpsc::UnboundedReceiver<BodyCommand>,
    wake: Arc<Notify>,
    phase: watch::Receiver<WorkerPhase>,
    requests: VecDeque<(String, oneshot::Sender<Result<()>>)>,
    drains: Vec<oneshot::Sender<()>>,
    target_bytes: u64,
    /// Messages to download on their own, because the connection broke
    /// during a batch and one of them may be the reason.
    one_by_one: usize,
    backoff: SyncBackoff,
    paused_until: Option<tokio::time::Instant>,
    /// The last batch, written while the next one is downloaded.
    storing: Option<tokio::task::JoinHandle<Result<Vec<Failure>>>>,
    /// The messages of `storing`; the store still lists them as missing.
    being_stored: HashSet<String>,
}

impl BodyFiller {
    async fn run(mut self) {
        loop {
            while let Ok(command) = self.commands.try_recv() {
                self.accept(command);
            }
            let phase = *self.phase.borrow_and_update();
            if phase == WorkerPhase::Offline {
                for (_, reply) in self.requests.drain(..) {
                    let _ = reply.send(Err(PebbleError::Network(
                        "The mail server cannot be reached".to_string(),
                    )));
                }
            }
            let connected = matches!(phase, WorkerPhase::InitialSync | WorkerPhase::Running);
            if connected {
                if let Some((message_id, reply)) = self.requests.pop_front() {
                    let result = self.fill_requested(&message_id).await;
                    let _ = reply.send(result);
                    continue;
                }
            }

            let mut wait_until = None;
            if connected {
                let paused = self
                    .paused_until
                    .filter(|until| *until > tokio::time::Instant::now());
                match paused {
                    Some(until) => wait_until = Some(until),
                    None => match self.fill_next_batch().await {
                        Ok(true) => continue,
                        Ok(false) => wait_until = self.next_due().await,
                        Err(error) => {
                            if let Err(error) = self.finish_storing().await {
                                warn!("Failed to store message bodies: {error}");
                            }
                            let delay = self.backoff.record_failure();
                            warn!(
                                "Downloading message bodies for account {} stopped for {delay:?}: {error}",
                                self.base.account_id
                            );
                            self.paused_until = Some(tokio::time::Instant::now() + delay);
                            continue;
                        }
                    },
                }
                for drain in self.drains.drain(..) {
                    let _ = drain.send(());
                }
                // More headers are likely to follow during the initial sync;
                // after it, IDLE has better use for the connection.
                if phase == WorkerPhase::Running {
                    self.close_own_session().await;
                }
            }

            let sleep = async {
                match wait_until {
                    Some(until) => tokio::time::sleep_until(until).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = sleep => {}
                () = self.wake.notified() => {}
                changed = self.phase.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                command = self.commands.recv() => match command {
                    Some(command) => self.accept(command),
                    None => return,
                },
            }
        }
    }

    fn accept(&mut self, command: BodyCommand) {
        match command {
            BodyCommand::Fetch { message_id, reply } => {
                self.requests.push_back((message_id, reply));
            }
            BodyCommand::Drain(reply) => self.drains.push(reply),
        }
    }

    async fn next_due(&self) -> Option<tokio::time::Instant> {
        let account_id = self.base.account_id.clone();
        let due = blocking_store(&self.base.store, move |store| {
            store.next_pending_body_at(&account_id)
        })
        .await;
        let seconds = match due {
            Ok(None) => return None,
            Ok(Some(at)) => at.saturating_sub(now_timestamp()).max(1),
            Err(error) => {
                warn!("Failed to look for missing message bodies: {error}");
                60
            }
        };
        Some(tokio::time::Instant::now() + Duration::from_secs(seconds.unsigned_abs()))
    }

    async fn fill_requested(&mut self, message_id: &str) -> Result<()> {
        if self.being_stored.contains(message_id) {
            self.finish_storing().await?;
        }
        let id = message_id.to_string();
        let pending = blocking_store(&self.base.store, move |store| store.get_pending_body(&id));
        let Some(pending) = pending.await? else {
            return Ok(());
        };
        let failure = self.fill(vec![pending]).await?;
        let failure = failure.or(self.finish_storing().await?);
        match failure {
            None => Ok(()),
            Some(reason) => Err(PebbleError::Sync(reason)),
        }
    }

    /// Download the newest missing bodies. Returns whether there were any.
    async fn fill_next_batch(&mut self) -> Result<bool> {
        let account_id = self.base.account_id.clone();
        let limit = if self.one_by_one > 0 {
            1
        } else {
            BATCH_MAX_MESSAGES
        };
        let limit = limit + self.being_stored.len() as u32;
        let pending = blocking_store(&self.base.store, move |store| {
            store.list_pending_bodies(&account_id, now_timestamp(), limit)
        })
        .await?;
        let mut batch: Vec<PendingBody> = Vec::new();
        let mut bytes = 0;
        for body in pending {
            if self.being_stored.contains(&body.message_id) {
                continue;
            }
            if let Some(first) = batch.first() {
                // What does not fit now is first in line next time.
                if first.folder_id != body.folder_id
                    || bytes + u64::from(body.size) > self.target_bytes
                {
                    continue;
                }
            }
            bytes += u64::from(body.size);
            batch.push(body);
        }
        if batch.is_empty() {
            let was_storing = self.storing.is_some();
            self.finish_storing().await?;
            return Ok(was_storing);
        }
        self.one_by_one = self.one_by_one.saturating_sub(1);
        self.fill(batch).await?;
        Ok(true)
    }

    /// Download the bodies of `batch` and start storing them. An error means
    /// that the server could not be reached or the store not be written; a
    /// message that failed by itself is recorded, and the reason returned.
    async fn fill(&mut self, batch: Vec<PendingBody>) -> Result<Option<String>> {
        let account_id = self.base.account_id.clone();
        let folders = blocking_store(&self.base.store, move |store| {
            store.list_folders(&account_id)
        })
        .await?;
        let mailboxes: HashMap<String, String> = folders
            .into_iter()
            .filter(|folder| !SyncWorker::is_local_folder(folder))
            .map(|folder| (folder.id, folder.remote_id))
            .collect();

        let mut attempt = 0;
        let filled = loop {
            let imap = self.connection().await?;
            let started = Instant::now();
            match self.download(&imap, &mailboxes, &batch).await {
                Ok(filled) => {
                    self.adapt_batch_size(filled.bytes, started.elapsed());
                    break filled;
                }
                Err(error) => {
                    self.connection_failed(&imap, &error).await;
                    attempt += 1;
                    if attempt < 2 && is_retryable_imap_connection_error(&error) {
                        continue;
                    }
                    if batch.len() == 1 {
                        // Not to be the first in line again right away.
                        self.record_failures(vec![(
                            batch.into_iter().next().expect("one message"),
                            error.to_string(),
                            false,
                        )])
                        .await?;
                    } else {
                        self.one_by_one = batch.len();
                    }
                    return Err(error);
                }
            }
        };
        self.own_drops = 0;

        let reason = filled.failed.first().map(|(_, reason, _)| reason.clone());
        self.record_failures(filled.failed).await?;
        // What failed there was another batch's, not one of these messages.
        self.finish_storing().await?;
        self.being_stored = filled
            .downloaded
            .iter()
            .map(|(body, _)| body.message_id.clone())
            .collect();
        if !filled.downloaded.is_empty() {
            let base = self.base.clone();
            self.storing = Some(tokio::spawn(async move {
                store_bodies(&base, filled.downloaded).await
            }));
        }
        if filled.refusing {
            return Err(PebbleError::Network(
                "The mail server does not hand over messages".to_string(),
            ));
        }
        self.backoff.record_success();
        self.paused_until = None;
        Ok(reason)
    }

    /// Wait for the batch being written. Returns why a message of it could
    /// not be stored, if any.
    async fn finish_storing(&mut self) -> Result<Option<String>> {
        let Some(task) = self.storing.take() else {
            return Ok(None);
        };
        let stored = task.await;
        self.being_stored.clear();
        let failed = stored.map_err(|e| PebbleError::Internal(format!("spawn: {e}")))??;
        let reason = failed.first().map(|(_, reason, _)| reason.clone());
        self.record_failures(failed).await?;
        Ok(reason)
    }

    fn adapt_batch_size(&mut self, bytes: u64, elapsed: Duration) {
        // Small replies mostly measure the round trip.
        if bytes * 2 < self.target_bytes {
            return;
        }
        let factor = BATCH_TARGET.as_secs_f64() / elapsed.as_secs_f64().max(0.001);
        self.target_bytes = ((self.target_bytes as f64 * factor.clamp(0.5, 2.0)) as u64)
            .clamp(BATCH_MIN_BYTES, BATCH_MAX_BYTES);
    }

    async fn record_failures(&self, failed: Vec<Failure>) -> Result<()> {
        if failed.is_empty() {
            return Ok(());
        }
        blocking_store(&self.base.store, move |store| {
            let now = now_timestamp();
            for (body, reason, missing) in failed {
                debug!("No body for message {}: {reason}", body.message_id);
                let (state, delay) = if missing {
                    (body.body_state, MISSING_RETRY_SECS)
                } else {
                    let state = if body.attempts + 1 >= FAILED_AFTER_ATTEMPTS {
                        BodyState::Failed
                    } else {
                        BodyState::HeaderOnly
                    };
                    let delay = 60 * 5_i64.pow(body.attempts.clamp(0, 3) as u32);
                    (state, delay.min(MAX_RETRY_DELAY_SECS))
                };
                store.record_body_failure(&body.message_id, state, now + delay, &reason)?;
            }
            Ok(())
        })
        .await
    }

    /// The connection to download on: the second one when it is free and the
    /// server allows it, otherwise the one the worker syncs on.
    async fn connection(&mut self) -> Result<Arc<ImapMailProvider>> {
        if self.own_session.is_some() {
            return Ok(Arc::clone(&self.own));
        }
        let allowed = self
            .own_allowed_from
            .is_some_and(|from| from <= tokio::time::Instant::now());
        if !allowed {
            return Ok(Arc::clone(&self.shared));
        }
        let permit = match self.reserved.take() {
            Some(permit) => permit,
            None => match Arc::clone(&self.second_connection).try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => return Ok(Arc::clone(&self.shared)),
            },
        };
        match self.own.connect().await {
            Ok(()) => {
                self.own_session = Some(OwnSession {
                    _permit: permit,
                    selected: None,
                });
                Ok(Arc::clone(&self.own))
            }
            Err(error) => {
                info!(
                    "No second IMAP connection for account {}, sharing the first: {error}",
                    self.base.account_id
                );
                // The first connection logged in with the same password, so
                // a rejected login is the server's limit. Asking again could
                // get the account locked.
                self.own_allowed_from = (!matches!(error, PebbleError::Auth(_)))
                    .then(|| tokio::time::Instant::now() + OWN_CONNECTION_PAUSE);
                Ok(Arc::clone(&self.shared))
            }
        }
    }

    async fn close_own_session(&mut self) {
        self.reserved = None;
        // The permit is returned only after the connection is closed.
        if let Some(session) = self.own_session.take() {
            let _ = self.own.disconnect().await;
            drop(session);
        }
    }

    async fn connection_failed(&mut self, imap: &Arc<ImapMailProvider>, error: &PebbleError) {
        if Arc::ptr_eq(imap, &self.own) {
            self.close_own_session().await;
            self.own_drops += 1;
            if self.own_drops >= MAX_OWN_CONNECTION_DROPS {
                self.own_drops = 0;
                self.own_allowed_from = Some(tokio::time::Instant::now() + OWN_CONNECTION_PAUSE);
            }
        } else if is_retryable_imap_connection_error(error) {
            if let Err(error) = self.shared.connect().await {
                warn!(
                    "Reconnecting to download message bodies failed for account {}: {error}",
                    self.base.account_id
                );
            }
        }
    }

    /// Fetch `uids` of one mailbox. On the filler's own connection the
    /// mailbox is selected only when it changes.
    async fn fetch(
        &mut self,
        imap: &Arc<ImapMailProvider>,
        mailbox: &str,
        uids: &[u32],
    ) -> Result<Vec<(u32, Vec<u8>)>> {
        let own_session = self
            .own_session
            .as_mut()
            .filter(|_| Arc::ptr_eq(imap, &self.own));
        let Some(session) = own_session else {
            return imap.inner().fetch_bodies_by_uids(mailbox, uids).await;
        };
        if session.selected.as_deref() == Some(mailbox) {
            return imap.inner().fetch_bodies_of_selected(mailbox, uids).await;
        }
        session.selected = None;
        let messages = imap.inner().fetch_bodies_by_uids(mailbox, uids).await?;
        session.selected = Some(mailbox.to_string());
        Ok(messages)
    }

    /// Look for every message of `batch` where it is now, then where it was
    /// listed: a move made here may not have reached the server yet.
    async fn download(
        &mut self,
        imap: &Arc<ImapMailProvider>,
        mailboxes: &HashMap<String, String>,
        batch: &[PendingBody],
    ) -> Result<Filled> {
        let mut filled = Filled::default();
        let mut searching: Vec<(&PendingBody, VecDeque<Location>)> = batch
            .iter()
            .map(|body| (body, locations(body, mailboxes)))
            .collect();
        while !searching.is_empty() {
            let mut by_mailbox: Vec<(String, Vec<Wanted>)> = Vec::new();
            for (body, mut locations) in searching.drain(..) {
                let Some(Location { mailbox, uid }) = locations.pop_front() else {
                    filled.failed.push((
                        body.clone(),
                        "The message is not on the server where it was seen".to_string(),
                        true,
                    ));
                    continue;
                };
                match by_mailbox.iter_mut().find(|(name, _)| *name == mailbox) {
                    Some((_, wanted)) => wanted.push((body, uid, locations)),
                    None => by_mailbox.push((mailbox, vec![(body, uid, locations)])),
                }
            }
            for (mailbox, wanted) in by_mailbox {
                let mut uids: Vec<u32> = wanted.iter().map(|(_, uid, _)| *uid).collect();
                uids.sort_unstable();
                uids.dedup();
                let mut reply = self.fetch_all(imap, &mailbox, &uids).await?;
                filled.refusing |= reply.refusing;
                for (body, uid, locations) in wanted {
                    let Some(raw) = reply.messages.remove(&uid) else {
                        if reply.refused.contains(&uid) && locations.is_empty() {
                            filled.failed.push((
                                body.clone(),
                                "The mail server did not deliver this message".to_string(),
                                false,
                            ));
                        } else if !reply.not_tried.contains(&uid) {
                            searching.push((body, locations));
                        }
                        continue;
                    };
                    filled.bytes += raw.len() as u64;
                    match parse_blocking(raw).await? {
                        Ok(parsed) if is_same_message(body, &parsed) => {
                            filled.downloaded.push((body.clone(), parsed));
                        }
                        Ok(_) => searching.push((body, locations)),
                        Err(error) => {
                            filled.failed.push((body.clone(), error.to_string(), false));
                        }
                    }
                }
            }
        }
        Ok(filled)
    }

    /// Fetch `uids` of one mailbox. Some servers refuse a whole FETCH because
    /// of one broken message, so what is missing but still on the server is
    /// asked for again message by message.
    async fn fetch_all(
        &mut self,
        imap: &Arc<ImapMailProvider>,
        mailbox: &str,
        uids: &[u32],
    ) -> Result<FetchedBodies> {
        let mut fetched = FetchedBodies::default();
        match self.fetch(imap, mailbox, uids).await {
            Ok(messages) => fetched.messages.extend(messages),
            Err(error) if is_refusal(&error) => {
                warn!("IMAP mailbox {mailbox} cannot be opened for message bodies: {error}");
                fetched.refused.extend(uids);
                return Ok(fetched);
            }
            Err(error) => return Err(error),
        }
        let missing: Vec<u32> = uids
            .iter()
            .copied()
            .filter(|uid| !fetched.messages.contains_key(uid))
            .collect();
        if missing.is_empty() {
            return Ok(fetched);
        }
        let existing = imap.inner().existing_uids_among(mailbox, &missing).await?;
        if uids.len() == 1 {
            fetched.refused.extend(existing);
            return Ok(fetched);
        }
        let mut refused_in_a_row = 0;
        for uid in existing {
            if refused_in_a_row >= MAX_REFUSED_BODIES_IN_A_ROW {
                fetched.refusing = true;
                fetched.not_tried.insert(uid);
                continue;
            }
            let single = self.fetch(imap, mailbox, &[uid]).await?;
            if single.is_empty() {
                refused_in_a_row += 1;
                fetched.refused.insert(uid);
            } else {
                refused_in_a_row = 0;
                fetched.messages.extend(single);
            }
        }
        Ok(fetched)
    }
}

#[derive(Default)]
struct FetchedBodies {
    messages: HashMap<u32, Vec<u8>>,
    /// On the server, but not handed over.
    refused: HashSet<u32>,
    /// On the server, but not asked for again; see [`Filled::refusing`].
    not_tried: HashSet<u32>,
    refusing: bool,
}

/// A NO or BAD to a command, as opposed to a connection that failed.
fn is_refusal(error: &PebbleError) -> bool {
    matches!(error, PebbleError::Network(message)
        if message.contains("no response: ") || message.contains("bad response: "))
}

/// The folder a message is in now, then the one it was listed in.
fn locations(body: &PendingBody, mailboxes: &HashMap<String, String>) -> VecDeque<Location> {
    let mut locations = VecDeque::new();
    for (folder_id, uid) in [
        (&body.folder_id, body.remote_id.parse().ok()),
        (&body.listed_folder_id, body.listed_uid),
    ] {
        let mailbox = folder_id.as_ref().and_then(|id| mailboxes.get(id));
        if let (Some(mailbox), Some(uid)) = (mailbox, uid) {
            let location = Location {
                mailbox: mailbox.clone(),
                uid,
            };
            if !locations.contains(&location) {
                locations.push_back(location);
            }
        }
    }
    locations
}

/// Whether a downloaded message is the listed one. A UID can stand for
/// another message when the message was moved, or when the server renumbered
/// the mailbox.
fn is_same_message(body: &PendingBody, parsed: &ParsedMessage) -> bool {
    match (&body.message_id_header, &parsed.message_id_header) {
        (Some(listed), Some(downloaded)) => listed == downloaded,
        _ => {
            body.from_address == parsed.from_address
                && body.subject == parsed.subject
                && body.date == parsed.date
        }
    }
}

async fn parse_blocking(raw: Vec<u8>) -> Result<Result<ParsedMessage>> {
    tokio::task::spawn_blocking(move || parse_raw_email(&raw))
        .await
        .map_err(|e| PebbleError::Internal(format!("spawn_blocking: {e}")))
}

/// Store downloaded bodies and report their messages, which only now can be
/// matched by rules. Returns the messages that could not be stored.
///
/// All of it runs in one blocking task, so a worker that is stopped half-way
/// neither leaves files behind nor stores a body without reporting it.
async fn store_bodies(
    base: &SyncWorkerBase,
    downloaded: Vec<(PendingBody, ParsedMessage)>,
) -> Result<Vec<Failure>> {
    if downloaded.is_empty() {
        return Ok(Vec::new());
    }
    let base = base.clone();
    let store = Arc::clone(&base.store);
    blocking_store(&store, move |store| {
        let mut failed = Vec::new();
        let mut writes = Vec::with_capacity(downloaded.len());
        let mut bodies = Vec::with_capacity(downloaded.len());
        for (body, parsed) in downloaded {
            let staged = stage_message_attachments(
                &base.attachments_dir,
                &body.message_id,
                parsed.attachments,
            );
            match staged {
                Ok(attachments) => {
                    writes.push(BodyWrite {
                        message_id: body.message_id.clone(),
                        snippet: parsed.snippet,
                        body_text: parsed.body_text,
                        body_html_raw: parsed.body_html,
                        has_attachments: parsed.has_attachments,
                        attachments,
                    });
                    bodies.push((body, parsed.signals));
                }
                Err(error) => failed.push((body, error.to_string(), false)),
            }
        }
        let results = match store.complete_message_bodies(&writes) {
            Ok(results) => results,
            Err(error) => {
                for write in &writes {
                    cleanup_staged_attachment_files(&write.attachments);
                }
                return Err(error);
            }
        };
        for (((body, signals), write), result) in bodies.into_iter().zip(&writes).zip(results) {
            match result {
                Ok(true) => report_completed(&base, &body.message_id, signals),
                // Deleted, or complete already.
                Ok(false) => cleanup_staged_attachment_files(&write.attachments),
                Err(error) => {
                    cleanup_staged_attachment_files(&write.attachments);
                    failed.push((body, error.to_string(), false));
                }
            }
        }
        Ok(failed)
    })
    .await
}

/// Report a message like any other message of the history backfill.
fn report_completed(base: &SyncWorkerBase, message_id: &str, signals: pebble_core::MailSignals) {
    let stored = base.store.get_message(message_id).and_then(|message| {
        let folder_ids = base.store.get_message_folder_ids(message_id)?;
        Ok((message, folder_ids))
    });
    match stored {
        Ok((Some(message), folder_ids)) if !message.is_deleted => {
            base.emit_message(StoredMessage {
                message,
                folder_ids,
                notify: false,
                reconciliation: false,
                signals,
            });
        }
        Ok(_) => {}
        Err(error) => warn!("Failed to load message {message_id} with its body: {error}"),
    }
}
