//! Keeps the connection of a user action open for the next one.
//!
//! Marking a message read takes one command, but TCP, TLS and LOGIN take
//! several round trips. After an action its connection is parked for a short
//! while, at most one per account, so an account never holds more
//! connections than the action itself needed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex as StdMutex;
use std::time::SystemTime;

use async_trait::async_trait;
use pebble_core::traits::{
    CreateFolderRequest, FlagUpdate, MoveRequest, RemoteFolderRef, RemoteIdUpdate, RemoteMailOps,
    RemoteMessageRef, RenameFolderRequest,
};

use super::*;

/// How long a parked connection waits for the next action.
const PARKED_FOR: Duration = Duration::from_secs(60);
/// How long a parked connection may take to show that it still works.
const ALIVE_PATIENCE: Duration = Duration::from_secs(3);

struct Parked {
    provider: Arc<ImapProvider>,
    /// Wall-clock time: a monotonic clock may stand still while the computer
    /// sleeps, and the server has hung up by then.
    since: SystemTime,
    /// Tells this stay from a later one of the same connection.
    stay: u64,
}

type ParkedByAccount = Arc<StdMutex<HashMap<String, Parked>>>;

/// Connections for user actions, by account.
#[derive(Clone)]
pub struct ImapActionPool {
    parked: ParkedByAccount,
    stays: Arc<AtomicU64>,
    parked_for: Duration,
}

impl Default for ImapActionPool {
    fn default() -> Self {
        Self::parking_for(PARKED_FOR)
    }
}

impl ImapActionPool {
    pub(crate) fn parking_for(parked_for: Duration) -> Self {
        Self {
            parked: Default::default(),
            stays: Default::default(),
            parked_for,
        }
    }

    /// A connection for one action or batch: the parked one if it still
    /// answers, else a new one. [`RemoteMailOps::close`] parks it again.
    pub async fn connect(
        &self,
        account_id: &str,
        config: ImapConfig,
    ) -> Result<Box<dyn RemoteMailOps>> {
        let provider = match self.take_alive(account_id, &config).await {
            Some(provider) => provider,
            None => {
                let provider = ImapProvider::new(config);
                provider.connect().await?;
                Arc::new(provider)
            }
        };
        Ok(Box::new(PooledImap {
            pool: self.clone(),
            account_id: account_id.to_string(),
            provider,
            unusable: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }))
    }

    /// Close the account's parked connection, if there is one.
    pub async fn close(&self, account_id: &str) {
        let parked = self.parked.lock().unwrap().remove(account_id);
        if let Some(parked) = parked {
            let _ = parked.provider.disconnect().await;
        }
    }

    async fn take_alive(&self, account_id: &str, config: &ImapConfig) -> Option<Arc<ImapProvider>> {
        let parked = self.parked.lock().unwrap().remove(account_id)?;
        let fresh = parked
            .since
            .elapsed()
            .is_ok_and(|elapsed| elapsed < self.parked_for);
        // The server, password or proxy may have changed since.
        if !fresh || parked.provider.config != *config {
            log_out_later(parked.provider);
            return None;
        }
        // Commands are not retried, because a move may have happened before
        // the connection broke. So make sure of the connection first.
        if !parked.provider.is_alive(ALIVE_PATIENCE).await {
            debug!("The parked IMAP connection is gone; opening a new one");
            return None;
        }
        Some(parked.provider)
    }

    fn park(&self, account_id: &str, provider: Arc<ImapProvider>) {
        let stay = self.stays.fetch_add(1, Ordering::Relaxed);
        let replaced = self.parked.lock().unwrap().insert(
            account_id.to_string(),
            Parked {
                provider,
                since: SystemTime::now(),
                stay,
            },
        );
        // Two actions ran at once, each on its own connection.
        if let Some(replaced) = replaced {
            log_out_later(replaced.provider);
        }

        let pool = Arc::downgrade(&self.parked);
        let account_id = account_id.to_string();
        let parked_for = self.parked_for;
        tokio::spawn(async move {
            tokio::time::sleep(parked_for).await;
            let Some(pool) = pool.upgrade() else { return };
            let expired = {
                let mut parked = pool.lock().unwrap();
                match parked.get(&account_id) {
                    Some(current) if current.stay == stay => parked.remove(&account_id),
                    _ => None,
                }
            };
            if let Some(expired) = expired {
                let _ = expired.provider.disconnect().await;
            }
        });
    }
}

impl ImapProvider {
    /// Whether the session still answers.
    async fn is_alive(&self, patience: Duration) -> bool {
        let mut guard = self.session.lock().await;
        let Some(sess) = guard.as_mut() else {
            return false;
        };
        let noop = run_accepted(sess, "NOOP", "NOOP", |_| {});
        matches!(tokio::time::timeout(patience, noop).await, Ok(Ok(())))
    }
}

/// LOGOUT without making the user's action wait for it.
fn log_out_later(provider: Arc<ImapProvider>) {
    tokio::spawn(async move {
        let _ = provider.disconnect().await;
    });
}

/// A connection borrowed from the pool.
struct PooledImap {
    pool: ImapActionPool,
    account_id: String,
    provider: Arc<ImapProvider>,
    /// A command failed or was abandoned halfway.
    unusable: AtomicBool,
    closed: AtomicBool,
}

impl PooledImap {
    /// Run one operation. The connection counts as unusable until it
    /// succeeds, which also covers an operation cancelled in the middle.
    async fn run<T>(&self, operation: impl Future<Output = Result<T>>) -> Result<T> {
        let was_unusable = self.unusable.swap(true, Ordering::AcqRel);
        let result = operation.await;
        if result.is_ok() && !was_unusable {
            self.unusable.store(false, Ordering::Release);
        }
        result
    }
}

#[async_trait]
impl RemoteMailOps for PooledImap {
    async fn apply_flags(
        &self,
        message: RemoteMessageRef<'_>,
        update: FlagUpdate<'_>,
    ) -> Result<()> {
        self.run(self.provider.apply_flags(message, update)).await
    }

    async fn move_to_folder(
        &self,
        message: RemoteMessageRef<'_>,
        request: MoveRequest<'_>,
    ) -> Result<RemoteIdUpdate> {
        self.run(self.provider.move_to_folder(message, request))
            .await
    }

    async fn archive(
        &self,
        message: RemoteMessageRef<'_>,
        source: Option<RemoteFolderRef<'_>>,
        archive: Option<RemoteFolderRef<'_>>,
    ) -> Result<RemoteIdUpdate> {
        self.run(self.provider.archive(message, source, archive))
            .await
    }

    async fn restore_to_inbox(
        &self,
        message: RemoteMessageRef<'_>,
        source: Option<RemoteFolderRef<'_>>,
        inbox: RemoteFolderRef<'_>,
    ) -> Result<RemoteIdUpdate> {
        self.run(self.provider.restore_to_inbox(message, source, inbox))
            .await
    }

    async fn trash(
        &self,
        message: RemoteMessageRef<'_>,
        source: Option<RemoteFolderRef<'_>>,
        trash: Option<RemoteFolderRef<'_>>,
    ) -> Result<RemoteIdUpdate> {
        self.run(self.provider.trash(message, source, trash)).await
    }

    async fn delete_permanently(
        &self,
        message: RemoteMessageRef<'_>,
        source: Option<RemoteFolderRef<'_>>,
    ) -> Result<()> {
        self.run(self.provider.delete_permanently(message, source))
            .await
    }

    async fn create_remote_folder(&self, request: CreateFolderRequest<'_>) -> Result<Folder> {
        self.run(self.provider.create_remote_folder(request)).await
    }

    async fn rename_remote_folder(&self, request: RenameFolderRequest<'_>) -> Result<Vec<Folder>> {
        self.run(self.provider.rename_remote_folder(request)).await
    }

    async fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        if self.unusable.load(Ordering::Acquire) {
            log_out_later(Arc::clone(&self.provider));
        } else {
            self.pool.park(&self.account_id, Arc::clone(&self.provider));
        }
    }
}
