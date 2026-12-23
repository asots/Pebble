use super::*;
use pebble_store::messages::MessageBatchObserver;
use std::collections::HashMap;

/// Server-side `(is_read, is_starred)` by UID. A UID that is missing counts
/// as unread and unstarred until the next flag reconcile.
type InitialFlags = HashMap<u32, (bool, bool)>;

/// Threads the messages of one fetch as they are written. Only messages that
/// were stored can become a thread parent of later ones.
#[derive(Clone)]
struct ImapThreads {
    /// `message_id_header -> thread_id`
    mappings: HashMap<String, String>,
    /// Threads to re-parent once everything is stored.
    merges: Vec<ThreadMerge>,
}

impl MessageBatchObserver for ImapThreads {
    fn before_write(&mut self, message: &mut Message) {
        message.thread_id = Some(compute_thread_id(message, &self.mappings));
    }

    fn after_write(&mut self, message: &Message) {
        // Later messages can now find this one as a thread parent, and any
        // thread that was filed under it or its ancestors before they
        // arrived is re-parented.
        let Some(thread_id) = &message.thread_id else {
            return;
        };
        if let Some(message_id) = &message.message_id_header {
            self.mappings.insert(message_id.clone(), thread_id.clone());
        }
        let aliases = thread_merge_aliases(message, thread_id);
        apply_thread_merge_to_mappings(&mut self.mappings, thread_id, &aliases);
        self.merges.push(ThreadMerge {
            thread_id: thread_id.clone(),
            aliases,
        });
    }
}

/// What is needed to report a message once its batch is written.
struct ImapMessageContext {
    uid: u32,
    repairing_incomplete: bool,
    /// Stored from its headers; see [`Fetched::Headers`].
    header_only: bool,
    signals: pebble_core::MailSignals,
}

/// What [`SyncWorker::store_fetched_messages`] is given for each message.
#[derive(Clone, Copy)]
pub(super) enum Fetched<'a> {
    /// The whole message.
    Messages,
    /// Only headers; the message's size on the server by UID. The rows are
    /// stored without a body and the body filler completes them later.
    Headers(&'a HashMap<u32, u32>),
}

impl SyncWorker {
    /// List the messages among `uids` that are not stored yet from their
    /// headers, in one FETCH, and leave their bodies to the body filler.
    ///
    /// Whatever does not fit that path goes through [`Self::sync_uid_page`],
    /// which owns every retry and failure rule: messages the server did not
    /// list, headers that do not parse, messages too large to download, and
    /// stored messages whose attachments went missing.
    pub(super) async fn sync_uid_page_headers(
        &self,
        folder: &pebble_core::Folder,
        uids: &[u32],
    ) -> Result<ImapStoreOutcome> {
        let account_id = self.base.account_id.clone();
        let folder_id = folder.id.clone();
        let remote_ids: Vec<String> = uids.iter().map(u32::to_string).collect();
        let existing = blocking_store(&self.base.store, move |store| {
            store.get_existing_remote_ids_in_folder(&account_id, &folder_id, &remote_ids)
        })
        .await?;
        let (mut others, missing): (Vec<u32>, Vec<u32>) = uids
            .iter()
            .copied()
            .partition(|uid| existing.contains(&uid.to_string()));

        let listed = self
            .provider
            .inner()
            .fetch_listing(&folder.remote_id, &missing)
            .await?;
        let mut flags = InitialFlags::with_capacity(listed.len());
        let mut sizes = HashMap::with_capacity(listed.len());
        let mut headers = Vec::with_capacity(listed.len());
        for (info, header) in listed {
            if info.size > MAX_IMAP_MESSAGE_BYTES || parse_raw_email(&header).is_err() {
                continue;
            }
            // A UID the server returned twice is stored once.
            if sizes.insert(info.uid, info.size).is_none() {
                flags.insert(info.uid, (info.is_read, info.is_starred));
                headers.push((info.uid, header));
            }
        }
        others.extend(missing.iter().filter(|uid| !sizes.contains_key(uid)));

        // Newest first, so that is also the order lists and search get them.
        headers.sort_unstable_by_key(|(uid, _)| std::cmp::Reverse(*uid));
        let mut outcome = self
            .store_fetched_messages(folder, headers, &flags, Fetched::Headers(&sizes), false)
            .await?;
        if outcome.stored > 0 {
            self.bodies.wake();
        }
        if !others.is_empty() {
            others.sort_unstable();
            let rest = self.sync_uid_page(folder, &others, false).await?;
            outcome.stored += rest.stored;
            outcome.failed_uids.extend(rest.failed_uids);
        }
        Ok(outcome)
    }

    /// Download and store the messages among `uids` that are not stored yet.
    ///
    /// Existence is checked locally first so already-synced messages cost no
    /// network traffic. One FETCH gets size and flags of the remaining ones,
    /// which are then fetched in bounded batches, and anything above
    /// [`MAX_IMAP_MESSAGE_BYTES`] is stored as a header-only placeholder.
    pub(super) async fn sync_uid_page(
        &self,
        folder: &pebble_core::Folder,
        uids: &[u32],
        notify_new: bool,
    ) -> Result<ImapStoreOutcome> {
        if uids.is_empty() {
            return Ok(ImapStoreOutcome::default());
        }
        let account_id = self.base.account_id.clone();
        let folder_id = folder.id.clone();
        let remote_ids: Vec<String> = uids.iter().map(u32::to_string).collect();
        let (existing, incomplete, has_failures) = blocking_store(&self.base.store, move |store| {
            Ok((
                store.get_existing_remote_ids_in_folder(&account_id, &folder_id, &remote_ids)?,
                store.get_incomplete_attachment_message_map_by_remote_ids(
                    &account_id,
                    Some(&folder_id),
                    &remote_ids,
                )?,
                store.has_sync_failures_for_folder(&account_id, &folder_id)?,
            ))
        })
        .await?;

        let mut missing = Vec::new();
        let mut present = Vec::new();
        for uid in uids {
            let remote_id = uid.to_string();
            if remote_message_requires_fetch(
                existing.contains(&remote_id),
                incomplete.contains_key(&remote_id),
            ) {
                missing.push(*uid);
            } else {
                present.push(remote_id);
            }
        }
        if has_failures && !present.is_empty() {
            let account_id = self.base.account_id.clone();
            let folder_id = folder.id.clone();
            blocking_store(&self.base.store, move |store| {
                for remote_id in present {
                    store.clear_sync_failure(&account_id, &folder_id, &remote_id)?;
                }
                Ok(())
            })
            .await?;
        }
        if missing.is_empty() {
            return Ok(ImapStoreOutcome::default());
        }

        let (sizes, flags) = self.fetch_sizes_and_flags(folder, &missing).await?;
        let plan = plan_imap_body_batches(
            &sizes,
            MAX_IMAP_MESSAGE_BYTES,
            IMAP_BODY_BATCH_MAX_MESSAGES,
            IMAP_BODY_BATCH_MAX_BYTES,
        );

        let mut outcome = ImapStoreOutcome::default();
        if sizes.len() < missing.len() {
            let answered: HashSet<u32> = sizes.iter().map(|(uid, _)| *uid).collect();
            let undelivered = self
                .undelivered_uids(folder, &missing, |uid| answered.contains(&uid))
                .await?;
            outcome.failed_uids.extend(
                self.record_undelivered(folder, undelivered, answered.is_empty())
                    .await?,
            );
        }
        for batch in &plan.batches {
            let (raw_messages, undelivered) = self.fetch_bodies(folder, batch).await?;
            outcome.failed_uids.extend(
                self.record_undelivered(folder, undelivered, raw_messages.is_empty())
                    .await?,
            );
            let stored = self
                .store_fetched_messages(folder, raw_messages, &flags, Fetched::Messages, notify_new)
                .await?;
            outcome.stored += stored.stored;
            outcome.failed_uids.extend(stored.failed_uids);
        }

        if !plan.oversized.is_empty() {
            let oversized_uids: Vec<u32> = plan.oversized.iter().map(|(uid, _)| *uid).collect();
            let sizes: std::collections::HashMap<u32, u32> =
                plan.oversized.iter().copied().collect();
            let headers = self
                .provider
                .inner()
                .fetch_headers_by_uids(&folder.remote_id, &oversized_uids)
                .await?;
            let mut with_headers = HashSet::new();
            let placeholders: Vec<(u32, Vec<u8>)> = headers
                .into_iter()
                .map(|(uid, header)| {
                    with_headers.insert(uid);
                    let size = sizes.get(&uid).copied().unwrap_or(0);
                    warn!(
                        "IMAP message UID {} in {} is {} bytes (limit {}); keeping headers only",
                        uid, folder.name, size, MAX_IMAP_MESSAGE_BYTES
                    );
                    (uid, oversized_placeholder_message(&header, size))
                })
                .collect();
            let stored = self
                .store_fetched_messages(folder, placeholders, &flags, Fetched::Messages, notify_new)
                .await?;
            outcome.stored += stored.stored;
            outcome.failed_uids.extend(stored.failed_uids);

            let headerless = self
                .undelivered_uids(folder, &oversized_uids, |uid| with_headers.contains(&uid))
                .await?;
            if !headerless.is_empty() {
                outcome.failed_uids.extend_from_slice(&headerless);
                let account_id = self.base.account_id.clone();
                let folder_id = folder.id.clone();
                blocking_store(&self.base.store, move |store| {
                    for uid in headerless {
                        let size = sizes.get(&uid).copied().unwrap_or(0);
                        store.upsert_sync_failure(
                            &account_id,
                            &folder_id,
                            &uid.to_string(),
                            "imap",
                            &format!(
                                "Message is {size} bytes, above the {MAX_IMAP_MESSAGE_BYTES}-byte download limit"
                            ),
                        )?;
                    }
                    Ok(())
                })
                .await?;
            }
        }
        Ok(outcome)
    }

    /// Download one body batch. Also returns the UIDs that are still on the
    /// server but were not delivered; UIDs expunged meanwhile are in neither.
    ///
    /// Some servers refuse the whole FETCH because of one broken message, so
    /// what is missing is asked for again message by message.
    pub(super) async fn fetch_bodies(
        &self,
        folder: &pebble_core::Folder,
        batch: &[u32],
    ) -> Result<(Vec<(u32, Vec<u8>)>, Vec<u32>)> {
        let imap = self.provider.inner();
        let mut messages = imap.fetch_bodies_by_uids(&folder.remote_id, batch).await?;
        let mut delivered: HashSet<u32> = messages.iter().map(|(uid, _)| *uid).collect();
        let missing = self
            .undelivered_uids(folder, batch, |uid| delivered.contains(&uid))
            .await?;
        if missing.is_empty() || batch.len() == 1 {
            return Ok((messages, missing));
        }
        let mut refused_in_a_row = 0;
        for uid in &missing {
            if refused_in_a_row >= MAX_REFUSED_BODIES_IN_A_ROW {
                break;
            }
            let single = imap
                .fetch_bodies_by_uids(&folder.remote_id, std::slice::from_ref(uid))
                .await?;
            if single.is_empty() {
                refused_in_a_row += 1;
            } else {
                refused_in_a_row = 0;
                delivered.insert(*uid);
                messages.extend(single);
            }
        }
        let undelivered = self
            .undelivered_uids(folder, &missing, |uid| delivered.contains(&uid))
            .await?;
        Ok((messages, undelivered))
    }

    /// The UIDs among `requested` that a FETCH left out although the server
    /// still has them. The others were expunged since they were listed. A
    /// connection that died is an error here, so no cursor moves past mail
    /// that was never downloaded.
    async fn undelivered_uids(
        &self,
        folder: &pebble_core::Folder,
        requested: &[u32],
        delivered: impl Fn(u32) -> bool,
    ) -> Result<Vec<u32>> {
        let missing: Vec<u32> = requested
            .iter()
            .copied()
            .filter(|uid| !delivered(*uid))
            .collect();
        if missing.is_empty() {
            return Ok(missing);
        }
        let undelivered = self
            .provider
            .inner()
            .existing_uids_among(&folder.remote_id, &missing)
            .await?;
        // An earlier failure of an expunged message has nothing left to retry.
        let expunged: Vec<u32> = missing
            .into_iter()
            .filter(|uid| undelivered.binary_search(uid).is_err())
            .collect();
        let account_id = self.base.account_id.clone();
        let folder_id = folder.id.clone();
        blocking_store(&self.base.store, move |store| {
            for uid in expunged {
                store.clear_sync_failure(&account_id, &folder_id, &uid.to_string())?;
            }
            Ok(())
        })
        .await?;
        Ok(undelivered)
    }

    /// Record messages the server did not hand over as sync failures and
    /// return them for the retry list.
    ///
    /// When it handed over nothing at all, the trouble is likely with the
    /// server or the account (such as a download quota), not with these
    /// messages. The sync then stops with an error, so the cursor stays here
    /// instead of running through the whole mailbox, until they have failed
    /// as often as a single message may.
    async fn record_undelivered(
        &self,
        folder: &pebble_core::Folder,
        uids: Vec<u32>,
        nothing_delivered: bool,
    ) -> Result<Vec<u32>> {
        if uids.is_empty() {
            return Ok(uids);
        }
        warn!(
            "IMAP server did not deliver {} messages of {}",
            uids.len(),
            folder.name
        );
        let account_id = self.base.account_id.clone();
        let folder_id = folder.id.clone();
        let (uids, attempts) = blocking_store(&self.base.store, move |store| {
            let mut attempts = i64::MAX;
            for uid in &uids {
                let remote_id = uid.to_string();
                store.upsert_sync_failure(
                    &account_id,
                    &folder_id,
                    &remote_id,
                    "imap",
                    "The server did not deliver this message",
                )?;
                let failure = store.get_sync_failure(&account_id, &folder_id, &remote_id)?;
                attempts = attempts.min(failure.map_or(0, |failure| failure.attempts));
            }
            Ok((uids, attempts))
        })
        .await?;
        if nothing_delivered
            && uids.len() >= MAX_REFUSED_BODIES_IN_A_ROW
            && attempts < MAX_IMAP_UID_RETRY_ATTEMPTS
        {
            return Err(PebbleError::Network(format!(
                "IMAP server did not deliver any of {} messages in {}",
                uids.len(),
                folder.name
            )));
        }
        Ok(uids)
    }

    /// Size and flags of `uids`, read before any body so new messages start
    /// with the server's read/star state. A change made on the server between
    /// this and storing the message is applied by the next flag reconcile:
    /// its MODSEQ is newer than the one recorded by the last reconcile, and
    /// without CONDSTORE all flags are compared.
    ///
    /// Flags are best effort: messages the combined FETCH did not return are
    /// asked for by size alone, and start unread and unstarred. A message
    /// that is missing after that is not proof that it is gone: the server
    /// may have refused both.
    async fn fetch_sizes_and_flags(
        &self,
        folder: &pebble_core::Folder,
        uids: &[u32],
    ) -> Result<(Vec<(u32, u32)>, InitialFlags)> {
        let imap = self.provider.inner();
        let messages = match imap
            .fetch_uid_sizes_and_flags(&folder.remote_id, uids)
            .await
        {
            Ok(messages) => messages,
            Err(error) => {
                warn!(
                    "Failed to fetch initial IMAP flags for {}: {error}",
                    folder.remote_id
                );
                Vec::new()
            }
        };
        let mut sizes = Vec::with_capacity(uids.len());
        let mut flags = InitialFlags::with_capacity(messages.len());
        for info in messages {
            sizes.push((info.uid, info.size));
            flags.insert(info.uid, (info.is_read, info.is_starred));
        }
        let unanswered: Vec<u32> = uids
            .iter()
            .copied()
            .filter(|uid| !flags.contains_key(uid))
            .collect();
        if !unanswered.is_empty() {
            sizes.extend(imap.fetch_uid_sizes(&folder.remote_id, &unanswered).await?);
        }
        Ok((sizes, flags))
    }

    /// Backfill the full history of a folder that has no sync cursor yet,
    /// e.g. a folder just re-added to the account's IMAP selection after
    /// being deselected (which clears its local data).
    pub async fn sync_folder_history(
        &self,
        folder: &pebble_core::Folder,
        notify_new: bool,
    ) -> Result<u32> {
        let mut cursor = self.stored_imap_folder_cursor_async(folder).await?;
        Ok(self
            .sync_folder_history_with_watermark(folder, &mut cursor, notify_new)
            .await?
            .count)
    }

    /// Walk the folder's UIDs from newest to oldest in pages, checkpointing
    /// the lowest finished UID after every page so an interrupted backfill
    /// resumes where it stopped. UIDs are listed first and only messages
    /// missing locally are downloaded.
    ///
    /// The returned `uid_next` is the UIDNEXT captured when this backfill
    /// first started; callers mark the backfill complete with it.
    pub(super) async fn sync_folder_history_with_watermark(
        &self,
        folder: &pebble_core::Folder,
        cursor: &mut ImapFolderCursor,
        notify_new: bool,
    ) -> Result<ImapHistorySyncOutcome> {
        if Self::is_local_folder(folder) {
            return Ok(ImapHistorySyncOutcome::default());
        }

        let account_id = self.base.account_id.clone();
        let sync_since = blocking_store(&self.base.store, move |store| {
            Ok(store
                .get_sync_state(&account_id)?
                .and_then(|state| state.sync_since))
        })
        .await?;
        let floor = cursor.backfill_floor_uid;

        let (mut uids, uid_next) = if let Some(cutoff) = sync_since {
            self.provider
                .inner()
                .search_uids_since(&folder.remote_id, cutoff, None)
                .await?
        } else {
            match floor {
                Some(floor) if floor <= 1 => {
                    let status = self
                        .provider
                        .inner()
                        .get_mailbox_status(&folder.remote_id)
                        .await?;
                    (Vec::new(), status.uid_next)
                }
                Some(floor) => {
                    let (uids, status) = self
                        .provider
                        .inner()
                        .search_uids(&folder.remote_id, &format!("UID 1:{}", floor - 1))
                        .await?;
                    (uids, status.uid_next)
                }
                None => {
                    let (uids, status) = self
                        .provider
                        .inner()
                        .search_uids(&folder.remote_id, "ALL")
                        .await?;
                    (uids, status.uid_next)
                }
            }
        };
        if let Some(floor) = floor {
            uids.retain(|uid| *uid < floor);
        }
        let fallback_uid_next = uids.last().and_then(|uid| uid.checked_add(1)).unwrap_or(1);
        let snapshot_uid_next = if floor.is_some() {
            cursor.backfill_uid_next.or(uid_next)
        } else {
            uid_next
        }
        .or(Some(fallback_uid_next));
        cursor.backfill_uid_next = snapshot_uid_next;
        // Keep the folder in backfill mode until the walk completes.
        cursor.scope_backfill_required = true;

        let mut total = 0u32;
        let mut index = 0;
        let mut rest = uids.as_slice();
        while !rest.is_empty() {
            let notify_page = notify_new && index == 0;
            // Read for every page: turning the setting off takes effect here.
            let header_first = !notify_page && self.header_first.load(Ordering::Relaxed);
            let page_size = if header_first && index == 0 {
                FIRST_HEADER_PAGE_SIZE
            } else {
                HISTORY_PAGE_SIZE as usize
            };
            let (older, page) = rest.split_at(rest.len().saturating_sub(page_size));
            rest = older;
            index += 1;
            let outcome = if header_first {
                self.sync_uid_page_headers(folder, page).await?
            } else {
                self.sync_uid_page(folder, page, notify_page).await?
            };
            total += outcome.stored;
            add_imap_retry_uids(cursor, &outcome.failed_uids);
            cursor.backfill_floor_uid = page.first().copied();
            if let Err(e) = self.checkpoint_imap_folder_cursor(folder, cursor).await {
                warn!(
                    "Failed to checkpoint IMAP backfill for {}: {}",
                    folder.name, e
                );
            }
        }

        Ok(ImapHistorySyncOutcome {
            count: total,
            uid_next: snapshot_uid_next,
        })
    }

    /// UIDVALIDITY changes invalidate every numeric UID in one mailbox. Fetch
    /// and stage the complete replacement first, then swap generations in one
    /// SQLite transaction so a network, parse, file, or DB failure leaves the
    /// old mailbox and its user-owned relations untouched.
    pub(super) async fn reconcile_folder_after_uidvalidity_change(
        &self,
        folder: &pebble_core::Folder,
    ) -> Result<ImapHistorySyncOutcome> {
        let status = self
            .provider
            .inner()
            .get_mailbox_status(&folder.remote_id)
            .await?;
        let (ranges, uid_next) = imap_uidvalidity_snapshot_plan(status.exists, status.uid_next);
        let mut snapshot: Vec<pebble_store::messages::ImapFolderSnapshotMessage> = Vec::new();
        let mut thread_mappings = std::collections::HashMap::new();
        for (start_seq, end_seq) in ranges {
            let raw_page = match self
                .provider
                .inner()
                .fetch_messages_page(&folder.remote_id, start_seq, end_seq)
                .await
            {
                Ok(page) => page,
                Err(error) => {
                    for entry in &snapshot {
                        cleanup_staged_attachment_files(&entry.attachments);
                    }
                    return Err(error);
                }
            };
            let page_uids: Vec<u32> = raw_page.iter().map(|(uid, _)| *uid).collect();
            let page_flags = self
                .fetch_initial_flags(&folder.remote_id, &page_uids)
                .await;
            for (uid, raw) in raw_page {
                let (page_is_read, page_is_starred) =
                    page_flags.get(&uid).copied().unwrap_or((false, false));
                let parsed = match parse_raw_email(&raw) {
                    Ok(parsed) => parsed,
                    Err(error) => {
                        for entry in &snapshot {
                            cleanup_staged_attachment_files(&entry.attachments);
                        }
                        return Err(PebbleError::Internal(format!(
                            "Failed to parse replacement IMAP message UID {uid}: {error}"
                        )));
                    }
                };
                drop(raw);

                let mut ref_ids = HashSet::new();
                for header in [&parsed.in_reply_to, &parsed.references_header]
                    .into_iter()
                    .flatten()
                {
                    for id in header.split_whitespace() {
                        ref_ids.insert(id.trim().to_string());
                    }
                }
                let ref_ids: Vec<_> = ref_ids.into_iter().collect();
                match self
                    .base
                    .store
                    .get_thread_mappings_for_refs(&self.base.account_id, &ref_ids)
                {
                    Ok(existing) => thread_mappings.extend(existing),
                    Err(error) => {
                        for entry in &snapshot {
                            cleanup_staged_attachment_files(&entry.attachments);
                        }
                        return Err(error);
                    }
                }

                let now = now_timestamp();
                let mut message = Message {
                    id: new_id(),
                    account_id: self.base.account_id.clone(),
                    remote_id: uid.to_string(),
                    message_id_header: parsed.message_id_header.clone(),
                    in_reply_to: parsed.in_reply_to.clone(),
                    references_header: parsed.references_header.clone(),
                    thread_id: None,
                    subject: parsed.subject.clone(),
                    snippet: parsed.snippet.clone(),
                    from_address: parsed.from_address.clone(),
                    from_name: parsed.from_name.clone(),
                    to_list: parsed.to_list.clone(),
                    cc_list: parsed.cc_list.clone(),
                    bcc_list: parsed.bcc_list.clone(),
                    body_text: parsed.body_text.clone(),
                    body_html_raw: parsed.body_html.clone(),
                    has_attachments: parsed.has_attachments,
                    body_state: pebble_core::BodyState::Complete,
                    is_read: page_is_read,
                    is_starred: page_is_starred,
                    is_draft: false,
                    date: parsed.date,
                    remote_version: None,
                    is_deleted: false,
                    deleted_at: None,
                    created_at: now,
                    updated_at: now,
                };
                message.thread_id = Some(compute_thread_id(&message, &thread_mappings));
                if let (Some(message_id), Some(thread_id)) =
                    (&message.message_id_header, &message.thread_id)
                {
                    thread_mappings.insert(message_id.clone(), thread_id.clone());
                }

                let attachments = match stage_message_attachments_async(
                    self.base.attachments_dir.clone(),
                    message.id.clone(),
                    parsed.attachments,
                )
                .await
                {
                    Ok(attachments) => attachments,
                    Err(error) => {
                        for entry in &snapshot {
                            cleanup_staged_attachment_files(&entry.attachments);
                        }
                        return Err(error);
                    }
                };
                snapshot.push(pebble_store::messages::ImapFolderSnapshotMessage {
                    message,
                    attachments,
                });
            }
        }

        if let Err(error) = self
            .check_uidvalidity_snapshot(folder, status, &snapshot)
            .await
        {
            for entry in &snapshot {
                cleanup_staged_attachment_files(&entry.attachments);
            }
            return Err(error);
        }

        let fresh_count = snapshot.len() as u32;
        let staged_attachments: Vec<_> = snapshot
            .iter()
            .flat_map(|entry| entry.attachments.iter().cloned())
            .collect();
        let reconcile = match self.base.store.reconcile_imap_folder_uidvalidity(
            &self.base.account_id,
            &folder.id,
            snapshot,
        ) {
            Ok(result) => result,
            Err(error) => {
                cleanup_staged_attachment_files(&staged_attachments);
                return Err(error);
            }
        };

        for path in &reconcile.unreferenced_attachment_paths {
            if let Err(error) = std::fs::remove_file(path) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    warn!("Failed to remove superseded IMAP attachment {path}: {error}");
                }
            }
        }
        for message_id in &reconcile.indexed_message_ids {
            if let Some(message) = self.base.store.get_message(message_id)? {
                self.base.emit_message(StoredMessage {
                    folder_ids: self.base.store.get_message_folder_ids(message_id)?,
                    message,
                    notify: false,
                    reconciliation: true,
                    signals: Default::default(),
                });
            }
        }
        for message in reconcile.removed_messages {
            self.base.emit_message(StoredMessage {
                message,
                folder_ids: Vec::new(),
                notify: false,
                reconciliation: true,
                signals: Default::default(),
            });
        }

        Ok(ImapHistorySyncOutcome {
            count: fresh_count,
            uid_next,
        })
    }

    /// The snapshot replaces the folder, so it must hold every message the
    /// server had when `status` was read. A message a FETCH left out would
    /// otherwise be deleted here.
    async fn check_uidvalidity_snapshot(
        &self,
        folder: &pebble_core::Folder,
        status: crate::imap::ImapMailboxStatus,
        snapshot: &[pebble_store::messages::ImapFolderSnapshotMessage],
    ) -> Result<()> {
        let (server_uids, current) = self
            .provider
            .inner()
            .search_uids(&folder.remote_id, "ALL")
            .await?;
        if current.uid_validity != status.uid_validity {
            return Err(PebbleError::Network(format!(
                "UIDVALIDITY of {} changed again while it was downloaded",
                folder.name
            )));
        }
        let fetched: HashSet<&str> = snapshot
            .iter()
            .map(|entry| entry.message.remote_id.as_str())
            .collect();
        let missing = server_uids
            .iter()
            .filter(|uid| status.uid_next.is_none_or(|uid_next| **uid < uid_next))
            .filter(|uid| !fetched.contains(uid.to_string().as_str()))
            .count();
        if missing > 0 {
            return Err(PebbleError::Network(format!(
                "IMAP server did not deliver {missing} messages of {}",
                folder.name
            )));
        }
        Ok(())
    }

    /// Best-effort `(is_read, is_starred)` for freshly downloaded UIDs, so new
    /// messages start with the server's read/star state instead of waiting
    /// for the next flag reconcile. On error every UID falls back to
    /// unread/unstarred (the reconcile pass corrects it later).
    async fn fetch_initial_flags(&self, mailbox: &str, uids: &[u32]) -> InitialFlags {
        if uids.is_empty() {
            return InitialFlags::new();
        }
        match self.provider.inner().fetch_flags(mailbox, uids).await {
            Ok(flags) => flags
                .into_iter()
                .map(|(uid, is_read, is_starred)| (uid, (is_read, is_starred)))
                .collect(),
            Err(error) => {
                warn!("Failed to fetch initial IMAP flags for {mailbox}: {error}");
                InitialFlags::new()
            }
        }
    }

    /// Store raw fetched messages, resolving threads and attachments.
    /// Returns the number of newly stored messages and the UIDs that failed
    /// to parse or store (also recorded in `sync_failures`).
    pub(super) async fn store_fetched_messages(
        &self,
        folder: &pebble_core::Folder,
        raw_messages: Vec<(u32, Vec<u8>)>,
        initial_flags: &InitialFlags,
        fetched: Fetched<'_>,
        notify_new: bool,
    ) -> Result<ImapStoreOutcome> {
        if raw_messages.is_empty() {
            return Ok(ImapStoreOutcome::default());
        }

        // Bulk-check which UIDs already exist to avoid N+1 queries
        let all_remote_ids: Vec<String> = raw_messages
            .iter()
            .map(|(uid, _)| uid.to_string())
            .collect();
        let account_id = self.base.account_id.clone();
        let folder_id = folder.id.clone();
        let (existing_ids, incomplete_attachments) =
            blocking_store(&self.base.store, move |store| {
                Ok((
                    store
                        .get_existing_remote_ids_in_folder(&account_id, &folder_id, &all_remote_ids)
                        .unwrap_or_default(),
                    store
                        .get_incomplete_attachment_message_map_by_remote_ids(
                            &account_id,
                            Some(&folder_id),
                            &all_remote_ids,
                        )
                        .unwrap_or_default(),
                ))
            })
            .await?;

        // Parse all raw messages upfront so we can collect In-Reply-To / References
        // before querying thread mappings (avoids loading the full account mapping).
        let parsed_messages: Vec<(u32, Result<crate::parser::ParsedMessage>)> = raw_messages
            .into_iter()
            .filter(|(uid, _)| {
                let remote_id = uid.to_string();
                if !remote_message_requires_fetch(
                    existing_ids.contains(&remote_id),
                    incomplete_attachments.contains_key(&remote_id),
                ) {
                    debug!(
                        "Message UID {} already stored in {}, skipping",
                        uid, folder.name
                    );
                    false
                } else {
                    true
                }
            })
            .map(|(uid, raw)| {
                let parsed = parse_raw_email(&raw);
                (uid, parsed)
            })
            .collect();

        // Collect all referenced message-ID headers from this batch.
        let ref_ids = collect_ref_ids_from_parsed(&parsed_messages);

        // Load thread mappings only for the IDs referenced by this batch.
        // `ImapThreads` extends them as messages are stored, so replies find
        // a parent that arrived with them.
        let account_id = self.base.account_id.clone();
        let mappings = blocking_store(&self.base.store, move |store| {
            Ok(store
                .get_thread_mappings_for_refs(&account_id, &ref_ids)
                .unwrap_or_default())
        })
        .await?;

        let mut threads = ImapThreads {
            mappings,
            merges: Vec::new(),
        };
        let mut outcome = ImapStoreOutcome::default();
        let mut batcher = MessageBatcher::new();

        for (uid, parse_result) in parsed_messages {
            let remote_id = uid.to_string();
            let repairing_incomplete = incomplete_attachments.contains_key(&remote_id);

            let parsed = match parse_result {
                Ok(p) => p,
                Err(e) => {
                    let reason = e.to_string();
                    let _ = self.base.store.upsert_sync_failure(
                        &self.base.account_id,
                        &folder.id,
                        &remote_id,
                        "imap",
                        &reason,
                    );
                    warn!("Failed to parse message UID {}: {}", uid, e);
                    outcome.failed_uids.push(uid);
                    continue;
                }
            };

            let now = now_timestamp();

            let remote_size = match fetched {
                Fetched::Messages => 0,
                Fetched::Headers(sizes) => sizes.get(&uid).copied().unwrap_or(0),
            };
            let body_state = match fetched {
                Fetched::Messages => pebble_core::BodyState::Complete,
                Fetched::Headers(_) => pebble_core::BodyState::HeaderOnly,
            };

            // The thread id is computed while the batch is written.
            let mut msg = Message {
                id: incomplete_attachments
                    .get(&remote_id)
                    .cloned()
                    .unwrap_or_else(new_id),
                account_id: self.base.account_id.clone(),
                remote_id: remote_id.clone(),
                message_id_header: parsed.message_id_header.clone(),
                in_reply_to: parsed.in_reply_to.clone(),
                references_header: parsed.references_header.clone(),
                thread_id: None,
                subject: parsed.subject.clone(),
                snippet: parsed.snippet.clone(),
                from_address: parsed.from_address.clone(),
                from_name: parsed.from_name.clone(),
                to_list: parsed.to_list.clone(),
                cc_list: parsed.cc_list.clone(),
                bcc_list: parsed.bcc_list.clone(),
                body_text: parsed.body_text.clone(),
                body_html_raw: parsed.body_html.clone(),
                has_attachments: parsed.has_attachments,
                body_state,
                is_read: initial_flags.get(&uid).is_some_and(|(read, _)| *read),
                is_starred: initial_flags.get(&uid).is_some_and(|(_, starred)| *starred),
                is_draft: false,
                date: parsed.date,
                remote_version: None,
                is_deleted: false,
                deleted_at: None,
                created_at: now,
                updated_at: now,
            };

            let mut folder_ids = vec![folder.id.clone()];
            if repairing_incomplete {
                // The user can change a stored message at any time, so its
                // state is read right before it is written again.
                self.store_batch(
                    folder,
                    batcher.take(),
                    &mut threads,
                    notify_new,
                    &mut outcome,
                )
                .await;
                if let Err(error) = preserve_local_state_for_attachment_repair(
                    &self.base.store,
                    &mut msg,
                    &mut folder_ids,
                ) {
                    let reason = error.to_string();
                    let _ = self.base.store.upsert_sync_failure(
                        &self.base.account_id,
                        &folder.id,
                        &remote_id,
                        "imap",
                        &reason,
                    );
                    error!("Failed to prepare incomplete IMAP message repair: {error}");
                    outcome.failed_uids.push(uid);
                    continue;
                }
            }

            let mut ready = batcher.push(NewMessage {
                message: msg,
                folder_ids,
                attachments: parsed.attachments,
                remote_size,
                context: ImapMessageContext {
                    uid,
                    repairing_incomplete,
                    header_only: !body_state.is_complete(),
                    signals: parsed.signals,
                },
            });
            if repairing_incomplete {
                ready.extend(batcher.take());
            }
            self.store_batch(folder, ready, &mut threads, notify_new, &mut outcome)
                .await;
        }
        self.store_batch(
            folder,
            batcher.take(),
            &mut threads,
            notify_new,
            &mut outcome,
        )
        .await;

        match merge_thread_aliases(&self.base.store, &self.base.account_id, threads.merges).await {
            Ok(moved) if moved.is_empty() => {}
            Ok(moved) => {
                debug!(
                    "Re-parented {} messages into their conversations in {}",
                    moved.len(),
                    folder.name
                );
                self.base.emit_thread_refresh(moved).await;
            }
            Err(e) => warn!("Failed to merge IMAP threads in {}: {}", folder.name, e),
        }

        Ok(outcome)
    }

    /// Write one batch, then record failures and announce what was committed.
    async fn store_batch(
        &self,
        folder: &pebble_core::Folder,
        batch: Vec<NewMessage<ImapMessageContext>>,
        threads: &mut ImapThreads,
        notify_new: bool,
        outcome: &mut ImapStoreOutcome,
    ) {
        if batch.is_empty() {
            return;
        }
        let results =
            store_new_messages(&self.base.store, &self.base.attachments_dir, batch, threads).await;

        let account_id = self.base.account_id.clone();
        let folder_id = folder.id.clone();
        let errors: Vec<(String, Option<String>)> = results
            .iter()
            .map(|stored| {
                (
                    stored.context.uid.to_string(),
                    stored.result.as_ref().err().cloned(),
                )
            })
            .collect();
        let _ = blocking_store(&self.base.store, move |store| {
            // Usually there is nothing to clear: ask once, not per message.
            let has_failures = store
                .has_sync_failures_for_folder(&account_id, &folder_id)
                .unwrap_or(true);
            for (remote_id, error) in errors {
                let _ = match error {
                    Some(reason) => store.upsert_sync_failure(
                        &account_id,
                        &folder_id,
                        &remote_id,
                        "imap",
                        &reason,
                    ),
                    None if has_failures => {
                        store.clear_sync_failure(&account_id, &folder_id, &remote_id)
                    }
                    None => Ok(()),
                };
            }
            Ok(())
        })
        .await;

        let mut listed = Vec::new();
        for stored in results {
            let ImapMessageContext {
                uid,
                repairing_incomplete,
                header_only,
                signals,
            } = stored.context;
            match stored.result {
                Ok((message, folder_ids)) => {
                    outcome.stored += 1;
                    if header_only {
                        listed.push(message.id.clone());
                    }
                    // Without a body only search hears of the message now;
                    // rules and signals run once, when it is complete.
                    // Notify listeners (e.g. search indexer) about the new message
                    self.base.emit_message(StoredMessage {
                        message,
                        folder_ids,
                        notify: notify_new && !repairing_incomplete,
                        reconciliation: repairing_incomplete || header_only,
                        signals,
                    });
                }
                Err(reason) => {
                    error!("Failed to store message UID {}: {}", uid, reason);
                    outcome.failed_uids.push(uid);
                }
            }
        }
        self.base.emit_list_refresh(vec![folder.id.clone()], listed);
    }
}
