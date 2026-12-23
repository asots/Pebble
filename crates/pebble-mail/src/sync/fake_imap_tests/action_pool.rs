//! Reuse of one connection for successive user actions.

use super::actions::{config, mailbox, sent};
use super::*;
use crate::imap::ImapActionPool;
use pebble_core::traits::{FlagUpdate, RemoteMailOps, RemoteMessageRef};

async fn mark_read(remote: &dyn RemoteMailOps) -> Result<()> {
    let message = RemoteMessageRef {
        remote_id: "5",
        message_id_header: None,
    };
    let update = FlagUpdate {
        is_read: Some(true),
        folder_remote_id: Some("INBOX"),
        ..FlagUpdate::default()
    };
    remote.apply_flags(message, update).await
}

/// Connect, mark one message read, give the connection back.
async fn act(pool: &ImapActionPool, config: &ImapConfig) -> Result<()> {
    let remote = pool.connect("acct", config.clone()).await?;
    let result = mark_read(remote.as_ref()).await;
    remote.close().await;
    result
}

async fn wait_for_connections(mailbox: &Shared, expected: usize) {
    for _ in 0..200 {
        if mailbox.lock().unwrap().connections == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let open = mailbox.lock().unwrap().connections;
    panic!("{open} connections open, expected {expected}");
}

#[tokio::test]
async fn actions_share_one_connection() {
    let mailbox = mailbox();
    let config = config(start_fake_imap(Arc::clone(&mailbox)).await);
    let pool = ImapActionPool::default();
    for _ in 0..3 {
        act(&pool, &config).await.unwrap();
    }
    assert_eq!(sent(&mailbox, "LOGIN"), 1);
    assert_eq!(sent(&mailbox, "UID STORE"), 3);
    assert_eq!(mailbox.lock().unwrap().most_connections, 1);

    pool.close("acct").await;
    wait_for_connections(&mailbox, 0).await;
}

/// The server hung up while the connection was parked: the action still
/// succeeds, on a new connection, and is sent once.
#[tokio::test]
async fn a_dead_parked_connection_is_replaced() {
    let mailbox = mailbox();
    let config = config(start_fake_imap(Arc::clone(&mailbox)).await);
    let pool = ImapActionPool::default();
    act(&pool, &config).await.unwrap();
    mailbox.lock().unwrap().hang_up_on = Some("NOOP");
    act(&pool, &config).await.unwrap();
    assert_eq!(sent(&mailbox, "LOGIN"), 2);
    assert_eq!(sent(&mailbox, "UID STORE"), 2);
}

#[tokio::test]
async fn a_failed_action_does_not_park_its_connection() {
    let mailbox = mailbox();
    let config = config(start_fake_imap(Arc::clone(&mailbox)).await);
    let pool = ImapActionPool::default();
    mailbox.lock().unwrap().refuse = Some("UID STORE");
    assert!(act(&pool, &config).await.is_err());
    wait_for_connections(&mailbox, 0).await;
    mailbox.lock().unwrap().refuse = None;
    act(&pool, &config).await.unwrap();
    assert_eq!(sent(&mailbox, "LOGIN"), 2);
}

#[tokio::test]
async fn changed_settings_open_a_new_connection() {
    let mailbox = mailbox();
    let mut config = config(start_fake_imap(Arc::clone(&mailbox)).await);
    let pool = ImapActionPool::default();
    act(&pool, &config).await.unwrap();
    config.password = "changed".to_string();
    act(&pool, &config).await.unwrap();
    assert_eq!(sent(&mailbox, "LOGIN"), 2);
    wait_for_connections(&mailbox, 1).await;
}

/// Two actions at once need two connections, but only one is kept.
#[tokio::test]
async fn one_connection_per_account_is_kept() {
    let mailbox = mailbox();
    let config = config(start_fake_imap(Arc::clone(&mailbox)).await);
    let pool = ImapActionPool::default();
    let first = pool.connect("acct", config.clone()).await.unwrap();
    let second = pool.connect("acct", config.clone()).await.unwrap();
    mark_read(first.as_ref()).await.unwrap();
    mark_read(second.as_ref()).await.unwrap();
    first.close().await;
    second.close().await;
    // Closing twice is harmless.
    second.close().await;
    drop((first, second));
    wait_for_connections(&mailbox, 1).await;
    act(&pool, &config).await.unwrap();
    assert_eq!(sent(&mailbox, "LOGIN"), 2);
}

#[tokio::test]
async fn a_parked_connection_is_closed_after_a_while() {
    let mailbox = mailbox();
    let config = config(start_fake_imap(Arc::clone(&mailbox)).await);
    let pool = ImapActionPool::parking_for(Duration::from_millis(50));
    act(&pool, &config).await.unwrap();
    wait_for_connections(&mailbox, 0).await;
    assert_eq!(sent(&mailbox, "LOGOUT"), 1);
}

#[tokio::test]
async fn a_reused_connection_takes_three_round_trips() {
    let mailbox = mailbox();
    let config = config(start_fake_imap(Arc::clone(&mailbox)).await);
    let pool = ImapActionPool::default();
    act(&pool, &config).await.unwrap();
    let before = mailbox.lock().unwrap().commands.len();
    act(&pool, &config).await.unwrap();
    let commands = mailbox.lock().unwrap().commands[before..].to_vec();
    assert_eq!(commands.len(), 3, "NOOP, SELECT, STORE: {commands:?}");
}
