//! Times Pebble's local hot paths (SQLite, search index, HTML rendering) on a
//! synthetic mailbox, to compare two versions on the same machine. It measures
//! no network, IPC or UI, and is not a CI check. Options: `--help`.

mod mailbox;
mod report;

use std::process::ExitCode;
use std::time::Instant;

use pebble_core::{PebbleError, PrivacyMode, Result};
use pebble_privacy::PrivacyGuard;
use pebble_search::{AdvancedSearchParams, TantivySearch};
use pebble_store::messages::MessageCursor;
use pebble_store::Store;

use mailbox::{Messages, ACCOUNT_ID, INBOX_ID};
use report::Report;

const DEFAULT_MESSAGES: usize = 5_000;
/// Rows per page, as in the app's lists.
const PAGE: u32 = 50;
/// Pages in "reload loaded pages": a list scrolled down 2,000 messages.
const LOADED_PAGES: usize = 40;
/// The app's rebuild (`do_reindex` in src-tauri) uses the same two sizes.
const REINDEX_BATCH: u32 = 500;
const REINDEX_COMMIT_EVERY: usize = 5_000;

const HELP: &str = "Usage: cargo run --release -p pebble-bench -- [OPTIONS]

Times Pebble's local hot paths on a synthetic mailbox and prints the median
and p95 of each. The mailbox is built in a temporary folder, which is deleted
at the end. Your own mail is not touched.

Options:
  --messages N    Messages in the mailbox (default 5000, which takes seconds;
                  50000 takes about a minute).
  --help          Show this help.

Compare runs from the same machine only, with --release and little else running.";

#[derive(Debug, PartialEq)]
enum Command {
    Run { messages: usize },
    Help,
}

fn parse_args(args: impl IntoIterator<Item = String>) -> std::result::Result<Command, String> {
    let mut messages = DEFAULT_MESSAGES;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(Command::Help),
            "--messages" => {
                messages = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .filter(|count| *count > 0)
                    .ok_or("--messages takes a whole number, at least 1")?;
            }
            _ => return Err(format!("unknown option {arg}")),
        }
    }
    Ok(Command::Run { messages })
}

fn main() -> ExitCode {
    let messages = match parse_args(std::env::args().skip(1)) {
        Ok(Command::Run { messages }) => messages,
        Ok(Command::Help) => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("{error}\n\n{HELP}");
            return ExitCode::from(2);
        }
    };
    if cfg!(debug_assertions) {
        eprintln!("Debug build: these times say nothing about the app. Use --release.");
    }
    match run(messages) {
        Ok(report) => {
            println!("{messages} messages\n\n{report}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("Benchmark failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(messages: usize) -> Result<Report> {
    // Declared first, so it is deleted after the store and index are closed.
    let dir = tempfile::tempdir()
        .map_err(|e| PebbleError::Storage(format!("Failed to create a temporary folder: {e}")))?;
    let store = Store::open(&dir.path().join("bench.db"))?;
    let search = TantivySearch::open(&dir.path().join("index"))?;

    let mut report = Report::default();
    bench_writes(&mut report, &store, messages)?;
    bench_lists(&mut report, &store, messages)?;
    bench_search(&mut report, &store, &search)?;
    bench_rendering(&mut report)?;
    Ok(report)
}

/// Fills the mailbox the way sync stores new mail: one transaction each.
fn bench_writes(report: &mut Report, store: &Store, messages: usize) -> Result<()> {
    mailbox::create(store)?;
    let folders = [INBOX_ID.to_string()];
    let mut times = Vec::with_capacity(messages);
    for message in Messages::new(messages) {
        let start = Instant::now();
        store.replace_message_with_attachments(&message, &folders, &[])?;
        times.push(start.elapsed());
    }
    report.add("write one message", times, 1);
    Ok(())
}

fn bench_lists(report: &mut Report, store: &Store, messages: usize) -> Result<()> {
    let folders = [INBOX_ID.to_string()];

    report.measure("list: first page", 200, || {
        Ok(store.list_messages_page(&folders, None, PAGE, 0)?.len())
    })?;
    let middle = MessageCursor {
        date: mailbox::date_of(messages / 2),
        id: String::new(),
    };
    report.measure("list: page in the middle", 200, || {
        Ok(store
            .list_messages_page(&folders, Some(&middle), PAGE, 0)?
            .len())
    })?;
    report.measure(format!("list: reload {LOADED_PAGES} pages"), 30, || {
        let mut cursor = None;
        let mut count = 0;
        for _ in 0..LOADED_PAGES {
            let page = store.list_messages_page(&folders, cursor.as_ref(), PAGE, 0)?;
            let Some(last) = page.last() else { break };
            count += page.len();
            cursor = Some(MessageCursor {
                date: last.date,
                id: last.id.clone(),
            });
        }
        Ok(count)
    })?;

    for (name, unread_only) in [
        ("threads: first page", false),
        ("threads: first page, unread only", true),
    ] {
        report.measure(name, 50, || {
            Ok(store
                .list_threads_by_folders_filtered(&folders, PAGE, 0, unread_only)?
                .len())
        })?;
    }

    report.measure("starred: first page", 50, || {
        Ok(store
            .list_starred_messages(ACCOUNT_ID, None, PAGE, 0)?
            .len())
    })?;
    report.measure("unread counts", 50, || {
        Ok(store.get_folder_unread_counts(ACCOUNT_ID)?.len())
    })
}

fn bench_search(report: &mut Report, store: &Store, search: &TantivySearch) -> Result<()> {
    report.measure("search: rebuild the index", 3, || reindex(store, search))?;

    for query in [
        "w12345",
        "invoice",
        "invoice meeting report",
        "发票",
        "\"weekly plan\"",
        "subject:invoice",
    ] {
        report.measure(format!("search: {query}"), 50, || {
            Ok(search.search(query, PAGE as usize)?.len())
        })?;
    }
    report.measure("search: from user12", 50, || {
        let hits = search.advanced_search(AdvancedSearchParams {
            text: None,
            from: Some("user12"),
            to: None,
            subject: None,
            date_from: None,
            date_to: None,
            has_attachment: None,
            folder_id: None,
            account_ids: &[],
            limit: PAGE as usize,
        })?;
        Ok(hits.len())
    })
}

/// The same steps as the app's `do_reindex`, which lives in the Tauri crate.
fn reindex(store: &Store, search: &TantivySearch) -> Result<usize> {
    search.clear_index()?;
    let mut count = 0;
    let mut since_commit = 0;
    let mut after_rowid = 0;
    loop {
        let messages = store.list_full_messages_after_rowid(after_rowid, REINDEX_BATCH)?;
        let Some((last_rowid, _)) = messages.last() else {
            break;
        };
        after_rowid = *last_rowid;

        let ids: Vec<String> = messages.iter().map(|(_, m)| m.id.clone()).collect();
        let mut folder_map = store.get_message_folder_ids_batch(&ids)?;
        let batch: Vec<_> = messages
            .into_iter()
            .map(|(_, message)| {
                let folder_ids = folder_map.remove(&message.id).unwrap_or_default();
                (message, folder_ids)
            })
            .collect();
        search.index_messages_batch(&batch)?;
        count += batch.len();
        since_commit += batch.len();
        if since_commit >= REINDEX_COMMIT_EVERY {
            search.commit()?;
            since_commit = 0;
        }
    }
    search.commit()?;
    Ok(count)
}

fn bench_rendering(report: &mut Report) -> Result<()> {
    let guard = PrivacyGuard::new();

    for kilobytes in [20, 100, 500] {
        let html = newsletter(kilobytes * 1024);
        report.measure(format!("render: newsletter, {kilobytes} KB"), 20, || {
            let rendered = guard.render_message_html(&html, "", &PrivacyMode::Strict);
            Ok(rendered.html.len())
        })?;
    }
    // Forwarded mail can carry a <style> per part. The time should grow in
    // step with the number of blocks.
    for blocks in [250, 1_000, 4_000] {
        let part = "<style>.a{color:red}</style><p>hello world this is a forwarded part</p>";
        let html = format!("<html><body>{}</body></html>", part.repeat(blocks));
        report.measure(format!("render: {blocks} <style> blocks"), 10, || {
            let rendered = guard.render_message_html(&html, "", &PrivacyMode::LoadOnce);
            Ok(rendered.html.len())
        })?;
    }
    Ok(())
}

/// A table-based newsletter of about `bytes` bytes, with links and images.
fn newsletter(bytes: usize) -> String {
    let row = r#"<tr><td style="color:#333;padding:4px;font-family:Arial"><a href="https://example.com/a">Item</a><img src="https://cdn.example.com/x.png" width="40" height="40"></td></tr>"#;
    format!(
        "<html><head><style>.a{{color:red}}</style></head><body><table>{}</table></body></html>",
        row.repeat(bytes / row.len())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> std::result::Result<Command, String> {
        parse_args(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn parses_options() {
        assert_eq!(
            parse(&[]),
            Ok(Command::Run {
                messages: DEFAULT_MESSAGES
            })
        );
        assert_eq!(
            parse(&["--messages", "20"]),
            Ok(Command::Run { messages: 20 })
        );
        assert_eq!(parse(&["--help"]), Ok(Command::Help));
        for bad in [
            &["--messages"][..],
            &["--messages", "0"],
            &["--messages", "x"],
            &["--size"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    /// Keeps the store and search benchmarks working as their APIs change,
    /// without the time a real run takes.
    #[test]
    fn a_tiny_mailbox_runs() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("bench.db")).unwrap();
        let search = TantivySearch::open(&dir.path().join("index")).unwrap();
        let mut report = Report::default();
        bench_writes(&mut report, &store, 60).unwrap();
        bench_lists(&mut report, &store, 60).unwrap();
        assert_eq!(reindex(&store, &search).unwrap(), 60);
        assert!(!search.search("invoice", 50).unwrap().is_empty());

        let report = report.to_string();
        assert!(report.contains("write one message"), "{report}");
        assert!(
            report.contains("threads: first page, unread only"),
            "{report}"
        );
    }
}
