//! User actions: a refusal or a lost connection is never a success.

use super::*;
use crate::imap::ImapProvider;

pub(super) fn config(port: u16) -> ImapConfig {
    ImapConfig {
        host: "127.0.0.1".to_string(),
        port,
        username: "me".to_string(),
        password: "secret".to_string(),
        security: ConnectionSecurity::Plain,
        accept_invalid_certs: false,
        proxy: None,
    }
}

pub(super) fn mailbox() -> Shared {
    Arc::new(StdMutex::new(FakeMailbox {
        uid_validity: 1,
        messages: vec![FakeMessage {
            uid: 5,
            seen: false,
            raw: raw_message(5, "Five"),
        }],
        ..FakeMailbox::default()
    }))
}

async fn connected(mailbox: &Shared) -> ImapProvider {
    let provider = ImapProvider::new(config(start_fake_imap(Arc::clone(mailbox)).await));
    provider.connect().await.unwrap();
    provider
}

pub(super) fn sent(mailbox: &Shared, prefix: &str) -> usize {
    let mailbox = mailbox.lock().unwrap();
    let matching = |command: &&String| command.to_ascii_uppercase().starts_with(prefix);
    mailbox.commands.iter().filter(matching).count()
}

#[tokio::test]
async fn refused_and_cut_off_changes_are_errors() {
    for refuse in [true, false] {
        for prefix in ["UID STORE", "EXPUNGE"] {
            let mailbox = mailbox();
            {
                let mut mailbox = mailbox.lock().unwrap();
                if refuse {
                    mailbox.refuse = Some(prefix);
                } else {
                    mailbox.hang_up_on = Some(prefix);
                }
            }
            let provider = connected(&mailbox).await;
            assert!(
                provider.delete_message("INBOX", 5).await.is_err(),
                "{prefix}, refuse: {refuse}"
            );
        }
        let mailbox = mailbox();
        {
            let mut mailbox = mailbox.lock().unwrap();
            if refuse {
                mailbox.refuse = Some("LIST");
            } else {
                mailbox.hang_up_on = Some("LIST");
            }
        }
        let provider = connected(&mailbox).await;
        assert!(provider.list_folders("acct").await.is_err());
        if refuse {
            assert!(provider.folder_delimiter(None).await.is_err());
        }
    }
}

#[tokio::test]
async fn refused_move_falls_back_to_copy() {
    let mailbox = mailbox();
    mailbox.lock().unwrap().refuse = Some("UID MOVE");
    let provider = connected(&mailbox).await;
    provider
        .move_message("INBOX", 5, "Old \"mail\"")
        .await
        .unwrap();
    let commands = mailbox.lock().unwrap().commands.clone();
    let copy = r#"UID COPY 5 "Old \"mail\"""#.to_string();
    assert!(commands.contains(&copy), "{commands:?}");
    assert_eq!(sent(&mailbox, "EXPUNGE"), 1);
}

/// The server may have moved the message before the connection broke; a
/// copy could then duplicate it.
#[tokio::test]
async fn cut_off_move_is_not_followed_by_a_copy() {
    let mailbox = mailbox();
    mailbox.lock().unwrap().hang_up_on = Some("UID MOVE");
    let provider = connected(&mailbox).await;
    assert!(provider.move_message("INBOX", 5, "Archive").await.is_err());
    assert_eq!(sent(&mailbox, "UID COPY"), 0);
    assert_eq!(sent(&mailbox, "UID STORE"), 0);
}

#[tokio::test]
async fn refused_copy_leaves_the_original() {
    let mailbox = mailbox();
    // Refuses UID MOVE and UID COPY alike.
    mailbox.lock().unwrap().refuse = Some("UID ");
    let provider = connected(&mailbox).await;
    assert!(provider.move_message("INBOX", 5, "Archive").await.is_err());
    assert_eq!(sent(&mailbox, "UID COPY"), 1);
    assert_eq!(sent(&mailbox, "UID STORE"), 0);
    assert_eq!(sent(&mailbox, "EXPUNGE"), 0);
}
