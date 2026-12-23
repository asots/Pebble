//! The synthetic mailbox: one IMAP account with one inbox. The same size
//! always gives the same messages, so runs can be compared.

use pebble_core::{
    Account, EmailAddress, Folder, FolderRole, FolderType, Message, ProviderType, Result,
};
use pebble_store::Store;

pub const ACCOUNT_ID: &str = "bench-account";
pub const INBOX_ID: &str = "bench-inbox";

const FIRST_DATE: i64 = 1_600_000_000;
const SECONDS_APART: i64 = 60;
const WORDS_PER_BODY: usize = 350;
const MESSAGES_PER_THREAD: usize = 3;
const SENDERS: usize = 2_000;
/// Distinct rare words (`w0`, `w1`, …), so the index has a realistic long tail.
const RARE_WORDS: usize = 40_000;
const COMMON_WORDS: &[&str] = &[
    "invoice", "meeting", "project", "report", "schedule", "budget", "review", "design",
    "contract", "travel", "update", "team", "release", "customer", "support", "payment", "server",
    "deploy", "weekly", "plan", "draft", "会议", "报告", "发票",
];

/// Repeatable pseudo-random numbers (xorshift).
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }

    fn common_word(&mut self) -> &'static str {
        COMMON_WORDS[self.below(COMMON_WORDS.len())]
    }
}

/// Yields messages from oldest to newest. Half are unread, 5% are starred.
pub struct Messages {
    random: Random,
    next: usize,
    total: usize,
}

impl Messages {
    pub fn new(total: usize) -> Self {
        Self {
            random: Random(0x0139_408D_CBBF_7A44),
            next: 0,
            total,
        }
    }

    fn body(&mut self) -> String {
        let mut body = String::new();
        for _ in 0..WORDS_PER_BODY {
            if self.random.below(3) == 0 {
                body.push_str(&format!("w{}", self.random.below(RARE_WORDS)));
            } else {
                body.push_str(self.random.common_word());
            }
            body.push(' ');
        }
        body
    }
}

impl Iterator for Messages {
    type Item = Message;

    fn next(&mut self) -> Option<Message> {
        if self.next == self.total {
            return None;
        }
        let index = self.next;
        self.next += 1;

        let body = self.body();
        let sender = self.random.below(SENDERS);
        let date = date_of(index);
        Some(Message {
            // Ids are random in the app, so they must not follow the date here.
            id: format!("{:08x}-{index:08x}", self.random.below(1 << 32)),
            account_id: ACCOUNT_ID.to_string(),
            remote_id: index.to_string(),
            message_id_header: Some(format!("<{index}@bench.example>")),
            in_reply_to: None,
            references_header: None,
            thread_id: Some(format!("thread-{}", index / MESSAGES_PER_THREAD)),
            subject: format!(
                "{} {} {index}",
                self.random.common_word(),
                self.random.common_word()
            ),
            snippet: body.chars().take(150).collect(),
            from_address: format!("user{sender}@example.com"),
            from_name: format!("User {sender}"),
            to_list: vec![EmailAddress {
                name: Some("Me".to_string()),
                address: "me@example.com".to_string(),
            }],
            cc_list: Vec::new(),
            bcc_list: Vec::new(),
            body_html_raw: format!("<html><body><p>{body}</p></body></html>"),
            body_text: body,
            has_attachments: false,
            body_state: pebble_core::BodyState::Complete,
            is_read: index.is_multiple_of(2),
            is_starred: index.is_multiple_of(20),
            is_draft: false,
            date,
            remote_version: None,
            is_deleted: false,
            deleted_at: None,
            created_at: date,
            updated_at: date,
        })
    }
}

/// The date of the message at `index`, counted from the oldest.
pub fn date_of(index: usize) -> i64 {
    FIRST_DATE + index as i64 * SECONDS_APART
}

/// Adds the account and its inbox, without messages.
pub fn create(store: &Store) -> Result<()> {
    store.insert_account(&Account {
        id: ACCOUNT_ID.to_string(),
        email: "me@example.com".to_string(),
        display_name: "Bench".to_string(),
        account_label: None,
        provider_display_name: None,
        color: None,
        provider: ProviderType::Imap,
        created_at: FIRST_DATE,
        updated_at: FIRST_DATE,
    })?;
    store.insert_folder(&Folder {
        id: INBOX_ID.to_string(),
        account_id: ACCOUNT_ID.to_string(),
        remote_id: "INBOX".to_string(),
        name: "Inbox".to_string(),
        folder_type: FolderType::Folder,
        role: Some(FolderRole::Inbox),
        parent_id: None,
        color: None,
        is_system: true,
        sort_order: 0,
    })?;
    Ok(())
}
