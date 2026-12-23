//! The two ways of listing unread threads must agree exactly, order included.

use super::{
    folder_unread_thread_keys, rank_unread_thread_keys, walk_unread_thread_keys, UNREAD_WALK_MIN,
};
use crate::Store;
use rusqlite::params;

/// Small deterministic generator (SplitMix64), so failures reproduce.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }
}

struct Shape {
    messages: u64,
    threads: u64,
    dates: u64,
    unread_percent: u64,
}

/// Random mail in folders f0..f2 (some in several), two accounts sharing
/// thread ids, some messages without a thread, some deleted.
fn random_store(rng: &mut Rng, shape: &Shape) -> Store {
    let store = Store::open_in_memory().unwrap();
    store
        .with_write(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(
                "INSERT INTO accounts (id, email, provider, created_at, updated_at)
                 VALUES ('a0', 'a0@example.com', 'imap', 1, 1), ('a1', 'a1@example.com', 'imap', 1, 1);
                 INSERT INTO folders (id, account_id, remote_id, name, folder_type)
                 VALUES ('f0', 'a0', 'f0', 'f0', 'folder'), ('f1', 'a0', 'f1', 'f1', 'folder'),
                        ('f2', 'a1', 'f2', 'f2', 'folder');",
            )?;
            for i in 0..shape.messages {
                let id = format!("m{:04}-{i}", rng.below(10_000));
                let thread = (rng.below(10) > 0).then(|| format!("t{}", rng.below(shape.threads)));
                tx.execute(
                    "INSERT INTO messages (id, account_id, remote_id, thread_id, date, is_read,
                                           is_deleted, created_at, updated_at)
                     VALUES (?1, ?2, '', ?3, ?4, ?5, ?6, 1, 1)",
                    params![
                        id,
                        format!("a{}", rng.below(2)),
                        thread,
                        rng.below(shape.dates) as i64,
                        rng.below(100) >= shape.unread_percent,
                        rng.below(8) == 0,
                    ],
                )?;
                let first = rng.below(3);
                for folder in 0..3 {
                    if folder == first || rng.below(4) == 0 {
                        tx.execute(
                            "INSERT INTO message_folders (message_id, folder_id) VALUES (?1, ?2)",
                            params![id, format!("f{folder}")],
                        )?;
                    }
                }
            }
            tx.commit()?;
            Ok(())
        })
        .unwrap();
    store
}

#[test]
fn walk_and_rank_agree_on_random_folders() {
    let mut rng = Rng(29);
    for round in 0..120 {
        let messages = 1 + rng.below(250);
        let shape = Shape {
            messages,
            threads: 1 + rng.below(messages),
            // Few distinct dates: page ends usually fall inside a tie.
            dates: 1 + rng.below(40),
            unread_percent: [0, 5, 50, 100][rng.below(4) as usize],
        };
        let store = random_store(&mut rng, &shape);
        store
            .with_read(|conn| {
                for folder in ["f0", "f1", "f2", "missing"] {
                    for want in [0, 1, 2, 3, 7, 20, 50, 1000] {
                        let expected = rank_unread_thread_keys(conn, folder, want)?;
                        let context = format!("round {round}, {folder}, want {want}");
                        assert_eq!(
                            walk_unread_thread_keys(conn, folder, want, usize::MAX)?,
                            Some(expected.clone()),
                            "{context}"
                        );
                        // A short budget gives up; it never returns a wrong page.
                        if let Some(keys) = walk_unread_thread_keys(conn, folder, want, 10)? {
                            assert_eq!(keys, expected, "{context}, small budget");
                        }
                        assert_eq!(
                            folder_unread_thread_keys(conn, folder, want)?,
                            expected,
                            "{context}, chosen"
                        );
                    }
                }
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn many_unread_messages_give_the_same_page() {
    let mut rng = Rng(500);
    let shape = Shape {
        messages: 6_000,
        threads: 2_500,
        dates: 1_500,
        unread_percent: 40,
    };
    let store = random_store(&mut rng, &shape);
    let check = || {
        store
            .with_read(|conn| {
                for folder in ["f0", "f1", "f2"] {
                    let unread: i64 = conn.query_row(
                        "SELECT COUNT(*) FROM message_folders
                         WHERE folder_id = ?1 AND is_read = 0 AND is_deleted = 0",
                        [folder],
                        |row| row.get(0),
                    )?;
                    assert!(unread >= UNREAD_WALK_MIN as i64);
                    for want in [1, 50, 51, 400, 5_000] {
                        assert_eq!(
                            folder_unread_thread_keys(conn, folder, want)?,
                            rank_unread_thread_keys(conn, folder, want)?,
                            "{folder}, want {want}"
                        );
                    }
                }
                Ok(())
            })
            .unwrap();
    };
    check();
    // Only old mail unread: the walk runs out of budget and falls back.
    store
        .with_write(|conn| {
            conn.execute_batch(
                "UPDATE messages SET is_read = (date >= 700);
                 UPDATE messages SET thread_id = NULL WHERE is_read = 1;",
            )?;
            Ok(())
        })
        .unwrap();
    store
        .with_read(|conn| {
            assert_eq!(walk_unread_thread_keys(conn, "f0", 50, 1_000)?, None);
            Ok(())
        })
        .unwrap();
    check();
}
