use super::*;

impl ImapProvider {
    /// List folders for the given account, returning `Folder` structs.
    pub async fn list_folders(&self, account_id: &str) -> Result<Vec<Folder>> {
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;

        let mailboxes: Vec<(String, Option<String>, Vec<NameAttribute<'static>>)> = {
            let stream = sess
                .list(None, Some("*"))
                .await
                .map_err(|e| PebbleError::Network(format!("LIST failed: {e}")))?;
            stream
                .map_ok(|n| {
                    let attributes = n
                        .attributes()
                        .iter()
                        .cloned()
                        .map(NameAttribute::into_owned)
                        .collect();
                    (
                        n.name().to_string(),
                        n.delimiter().map(str::to_owned),
                        attributes,
                    )
                })
                .try_collect()
                .await
                .map_err(|e| PebbleError::Network(format!("LIST collect: {e}")))?
        };

        let mut folders: Vec<Folder> = mailboxes
            .into_iter()
            .filter(|(_, _, attributes)| should_sync_listed_mailbox(attributes))
            .map(|(raw_name, delimiter, attributes)| {
                // Decode IMAP Modified UTF-7 folder name to UTF-8
                let display_name = utf7_imap::decode_utf7_imap(raw_name.clone());
                let role = detect_folder_role_from_attributes(&attributes)
                    .or_else(|| detect_folder_role(&raw_name))
                    .or_else(|| detect_folder_role(&display_name));
                let sort_order = folder_sort_order(&role);
                let parent_id = delimiter
                    .as_deref()
                    .filter(|d| !d.is_empty())
                    .and_then(|d| raw_name.rsplit_once(d).map(|(parent, _)| parent.to_owned()));
                let is_system = role.is_some()
                    || attributes.iter().any(|a| {
                        matches!(a, NameAttribute::All | NameAttribute::Flagged)
                            || matches!(a,
                    NameAttribute::Extension(value) if value.eq_ignore_ascii_case("\\Important"))
                    });
                Folder {
                    id: new_id(),
                    account_id: account_id.to_string(),
                    remote_id: raw_name,
                    name: display_name,
                    folder_type: FolderType::Folder,
                    role,
                    parent_id,
                    color: None,
                    is_system,
                    sort_order,
                }
            })
            .collect();

        folders.sort_by_key(|f| f.sort_order);
        Ok(folders)
    }

    /// Fetch raw message bytes from a mailbox.
    /// Returns a list of `(uid, raw_bytes)` pairs.
    pub async fn fetch_messages_raw(
        &self,
        mailbox: &str,
        since_uid: Option<u32>,
        limit: u32,
    ) -> Result<Vec<(u32, Vec<u8>)>> {
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;

        macro_rules! do_fetch {
            ($s:expr) => {{
                let mailbox_info = select_mailbox($s, mailbox).await?;

                let exists = mailbox_info.exists;
                if exists == 0 {
                    return Ok(Vec::new());
                }

                let mut results = Vec::new();

                if let Some(uid) = since_uid {
                    let next_uid = match uid.checked_add(1) {
                        Some(n) => n,
                        None => return Ok(Vec::new()),
                    };
                    if !should_search_incremental_uids(next_uid, mailbox_info.uid_next) {
                        return Ok(Vec::new());
                    }
                    let search_query = format!("UID {next_uid}:*");
                    let searched_uids: Vec<u32> =
                        uid_search_strict($s, "UID SEARCH", &search_query)
                            .await?
                            .into_iter()
                            .collect();
                    let fetch_uids = incremental_fetch_uids(Some(uid), &searched_uids);
                    if fetch_uids.is_empty() {
                        return Ok(Vec::new());
                    }
                    for uid_set in compress_uid_set(&fetch_uids) {
                        let reply =
                            Self::uid_fetch_collect($s, &uid_set, "(UID BODY.PEEK[])", "UID FETCH")
                                .await?;
                        results.extend(raw_bodies(reply, "UID FETCH")?);
                    }
                } else {
                    let start = if exists > limit {
                        exists - limit + 1
                    } else {
                        1
                    };
                    return Self::fetch_messages_sequence_range($s, start, exists).await;
                }

                results
            }};
        }

        let results = do_fetch!(sess);

        Ok(results)
    }

    /// Fetch the raw bytes of the messages whose sequence numbers fall within
    /// `[start_seq, end_seq]` (inclusive), after selecting `mailbox`.
    ///
    /// Sequence numbers are stable for the lifetime of a session; callers that
    /// page backwards through a mailbox must issue these fetches on the same
    /// connection. Returns `(uid, raw_bytes)` pairs ordered by the server
    /// response, which is ascending sequence number.
    pub async fn fetch_messages_page(
        &self,
        mailbox: &str,
        start_seq: u32,
        end_seq: u32,
    ) -> Result<Vec<(u32, Vec<u8>)>> {
        if start_seq == 0 || end_seq < start_seq {
            return Ok(Vec::new());
        }
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;

        macro_rules! do_fetch {
            ($s:expr) => {{
                let mailbox_info = select_mailbox($s, mailbox).await?;
                if mailbox_info.exists == 0 || start_seq > mailbox_info.exists {
                    return Ok(Vec::new());
                }
                let end_seq = end_seq.min(mailbox_info.exists);
                Self::fetch_messages_sequence_range($s, start_seq, end_seq).await?
            }};
        }

        let results = do_fetch!(sess);

        Ok(results)
    }

    pub async fn search_uids_since(
        &self,
        mailbox: &str,
        cutoff: i64,
        since_uid: Option<u32>,
    ) -> Result<(Vec<u32>, Option<u32>)> {
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;
        let mailbox_info = select_mailbox(sess, mailbox).await?;
        let Some(criteria) = imap_since_search_criteria(cutoff, since_uid) else {
            return Ok((Vec::new(), mailbox_info.uid_next));
        };
        let mut uids = uid_search_strict(sess, "UID SEARCH", &criteria)
            .await?
            .into_iter()
            .collect::<Vec<_>>();
        uids.sort_unstable();
        uids.dedup();
        Ok((uids, mailbox_info.uid_next))
    }

    /// Fetch full message bodies for exactly `uids`; errors when the server
    /// does not return every requested UID.
    pub async fn fetch_messages_by_uids(
        &self,
        mailbox: &str,
        uids: &[u32],
    ) -> Result<Vec<(u32, Vec<u8>)>> {
        self.fetch_uid_sections(mailbox, uids, UidSection::Body, true, true)
            .await
    }

    /// Fetch full message bodies for `uids`. A UID that is missing from the
    /// result was expunged in the meantime or could not be delivered:
    /// callers must find out which before they treat it as handled. Callers
    /// are expected to bound `uids` (see [`plan_imap_body_batches`]).
    pub async fn fetch_bodies_by_uids(
        &self,
        mailbox: &str,
        uids: &[u32],
    ) -> Result<Vec<(u32, Vec<u8>)>> {
        self.fetch_uid_sections(mailbox, uids, UidSection::Body, true, false)
            .await
    }

    /// [`Self::fetch_bodies_by_uids`] on a session that already has `mailbox`
    /// selected, which saves a round trip per batch. Only for a caller that
    /// is the sole user of this connection and issued its last command for
    /// the same mailbox.
    pub(crate) async fn fetch_bodies_of_selected(
        &self,
        mailbox: &str,
        uids: &[u32],
    ) -> Result<Vec<(u32, Vec<u8>)>> {
        self.fetch_uid_sections(mailbox, uids, UidSection::Body, false, false)
            .await
    }

    /// Fetch only the header section of `uids` (used for oversized messages).
    /// Missing UIDs mean the same as in [`Self::fetch_bodies_by_uids`].
    pub async fn fetch_headers_by_uids(
        &self,
        mailbox: &str,
        uids: &[u32],
    ) -> Result<Vec<(u32, Vec<u8>)>> {
        self.fetch_uid_sections(mailbox, uids, UidSection::Header, true, false)
            .await
    }

    pub(super) async fn fetch_uid_sections(
        &self,
        mailbox: &str,
        uids: &[u32],
        section: UidSection,
        select: bool,
        strict: bool,
    ) -> Result<Vec<(u32, Vec<u8>)>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let query = match section {
            UidSection::Body => "(UID BODY.PEEK[])",
            UidSection::Header => "(UID BODY.PEEK[HEADER])",
        };
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;
        if select {
            select_mailbox(sess, mailbox).await?;
        }
        let requested: HashSet<_> = uids.iter().copied().collect();
        let mut fetched = Vec::with_capacity(requested.len());
        let mut fetched_uids = HashSet::with_capacity(requested.len());
        for uid_set in compress_uid_set(uids) {
            let reply = Self::uid_fetch_collect(sess, &uid_set, query, "UID FETCH").await?;
            for fetch in reply.messages {
                let Some(uid) = fetch.uid else {
                    continue;
                };
                if !requested.contains(&uid) {
                    continue;
                }
                let bytes = match section {
                    UidSection::Body => fetch.body,
                    UidSection::Header => fetch.header,
                };
                let Some(bytes) = bytes else {
                    if strict {
                        return Err(PebbleError::Network(format!(
                            "IMAP UID FETCH returned no body for UID {uid}"
                        )));
                    }
                    continue;
                };
                if fetched_uids.insert(uid) {
                    fetched.push((uid, bytes));
                }
            }
        }
        if strict && fetched_uids != requested {
            return Err(PebbleError::Network(
                "IMAP UID FETCH did not return every requested UID".to_string(),
            ));
        }
        Ok(fetched)
    }

    /// Return size and flags of the requested UIDs without fetching any
    /// message content. UIDs no longer on the server, or refused by it, are
    /// omitted.
    pub async fn fetch_uid_sizes_and_flags(
        &self,
        mailbox: &str,
        uids: &[u32],
    ) -> Result<Vec<ImapMessageInfo>> {
        self.fetch_uid_info(mailbox, uids, "(UID FLAGS RFC822.SIZE)")
            .await
    }

    /// Return `(uid, RFC822.SIZE)` for the requested UIDs without fetching
    /// any message content. UIDs no longer on the server, or refused by it,
    /// are omitted.
    pub async fn fetch_uid_sizes(&self, mailbox: &str, uids: &[u32]) -> Result<Vec<(u32, u32)>> {
        let info = self
            .fetch_uid_info(mailbox, uids, "(UID RFC822.SIZE)")
            .await?;
        Ok(info.iter().map(|info| (info.uid, info.size)).collect())
    }

    /// Everything needed to list `uids` before their bodies are downloaded:
    /// size, flags and the headers in [`LISTED_HEADER_FIELDS`]. Messages the
    /// server did not return all of are omitted.
    pub(crate) async fn fetch_listing(
        &self,
        mailbox: &str,
        uids: &[u32],
    ) -> Result<Vec<(ImapMessageInfo, Vec<u8>)>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let query =
            format!("(UID FLAGS RFC822.SIZE BODY.PEEK[HEADER.FIELDS ({LISTED_HEADER_FIELDS})])");
        let requested: HashSet<u32> = uids.iter().copied().collect();
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;
        select_mailbox(sess, mailbox).await?;
        let mut listed = Vec::with_capacity(uids.len());
        for uid_set in compress_uid_set(uids) {
            let reply =
                Self::uid_fetch_collect(sess, &uid_set, &query, "UID FETCH HEADERS").await?;
            for fetch in reply.messages {
                let (Some(uid), Some(size), Some(header)) = (fetch.uid, fetch.size, fetch.header)
                else {
                    continue;
                };
                if !requested.contains(&uid) {
                    continue;
                }
                let info = ImapMessageInfo {
                    uid,
                    size,
                    is_read: fetch.is_read,
                    is_starred: fetch.is_starred,
                };
                listed.push((info, header));
            }
        }
        Ok(listed)
    }

    async fn fetch_uid_info(
        &self,
        mailbox: &str,
        uids: &[u32],
        query: &str,
    ) -> Result<Vec<ImapMessageInfo>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;
        select_mailbox(sess, mailbox).await?;
        let mut messages = Vec::with_capacity(uids.len());
        for uid_set in compress_uid_set(uids) {
            let reply = Self::uid_fetch_collect(sess, &uid_set, query, "UID FETCH SIZE").await?;
            for fetch in reply.messages {
                if let Some(uid) = fetch.uid {
                    messages.push(ImapMessageInfo {
                        uid,
                        size: fetch.size.unwrap_or(0),
                        is_read: fetch.is_read,
                        is_starred: fetch.is_starred,
                    });
                }
            }
        }
        Ok(messages)
    }

    /// Run `UID SEARCH <criteria>` after selecting `mailbox`. Returns the
    /// sorted UIDs together with the SELECT status snapshot.
    pub async fn search_uids(
        &self,
        mailbox: &str,
        criteria: &str,
    ) -> Result<(Vec<u32>, ImapMailboxStatus)> {
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;
        let mailbox_info = select_mailbox(sess, mailbox).await?;
        let status = ImapMailboxStatus {
            uid_validity: mailbox_info.uid_validity,
            highest_modseq: mailbox_info.highest_modseq,
            uid_next: mailbox_info.uid_next,
            exists: mailbox_info.exists,
        };
        if status.exists == 0 {
            return Ok((Vec::new(), status));
        }
        let mut uids = uid_search_strict(sess, "UID SEARCH", criteria)
            .await?
            .into_iter()
            .collect::<Vec<_>>();
        uids.sort_unstable();
        uids.dedup();
        Ok((uids, status))
    }

    /// UIDs strictly greater than `since_uid`, ascending. Skips the search
    /// entirely when UIDNEXT shows nothing new arrived.
    pub async fn search_uids_after(&self, mailbox: &str, since_uid: u32) -> Result<Vec<u32>> {
        let Some(next_uid) = since_uid.checked_add(1) else {
            return Ok(Vec::new());
        };
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;
        let mailbox_info = select_mailbox(sess, mailbox).await?;
        if mailbox_info.exists == 0
            || !should_search_incremental_uids(next_uid, mailbox_info.uid_next)
        {
            return Ok(Vec::new());
        }
        let searched: Vec<u32> = uid_search_strict(sess, "UID SEARCH", format!("UID {next_uid}:*"))
            .await?
            .into_iter()
            .collect();
        Ok(incremental_fetch_uids(Some(since_uid), &searched))
    }

    /// Return the UIDs among `uids` that still exist on the server. Commands
    /// are issued per compressed chunk so they stay below line-length limits.
    pub async fn existing_uids_among(&self, mailbox: &str, uids: &[u32]) -> Result<Vec<u32>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;
        let mailbox_info = select_mailbox(sess, mailbox).await?;
        if mailbox_info.exists == 0 {
            return Ok(Vec::new());
        }
        let mut existing = Vec::new();
        for uid_set in compress_uid_set(uids) {
            let hits = uid_search_strict(sess, "UID SEARCH", format!("UID {uid_set}")).await?;
            existing.extend(hits);
        }
        existing.sort_unstable();
        existing.dedup();
        Ok(existing)
    }

    /// CONDSTORE flag delta: `UID FETCH 1:* (FLAGS) (CHANGEDSINCE modseq)`.
    /// Returns `(uid, is_read, is_starred)` for every message whose flags
    /// changed after `modseq`, plus the highest MODSEQ observed (0 if none).
    /// A refused FETCH is an error, since the changes it left out would never
    /// be asked for again.
    pub async fn fetch_flags_changed_since(
        &self,
        mailbox: &str,
        modseq: u64,
    ) -> Result<(Vec<(u32, bool, bool)>, u64)> {
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;
        let mailbox_info = select_mailbox(sess, mailbox).await?;
        if mailbox_info.exists == 0 {
            return Ok((Vec::new(), 0));
        }
        let query = format!("(UID FLAGS) (CHANGEDSINCE {modseq})");
        let operation = "UID FETCH CHANGEDSINCE";
        let reply = Self::uid_fetch_collect(sess, "1:*", &query, operation).await?;
        if let Some(refusal) = reply.refusal {
            return Err(PebbleError::Network(format!(
                "{operation} failed: {refusal}"
            )));
        }
        let mut highest = 0u64;
        let mut results = Vec::with_capacity(reply.messages.len());
        for fetch in reply.messages {
            let Some(uid) = fetch.uid else {
                continue;
            };
            if let Some(ms) = fetch.modseq {
                highest = highest.max(ms);
            }
            results.push((uid, fetch.is_read, fetch.is_starred));
        }
        Ok((results, highest))
    }

    /// UID of the newest message in the mailbox (0 when empty), together
    /// with the SELECT status. Uses `FETCH * (UID)` instead of listing every
    /// UID in the mailbox.
    pub async fn highest_uid(&self, mailbox: &str) -> Result<(ImapMailboxStatus, u32)> {
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;
        let mailbox_info = select_mailbox(sess, mailbox).await?;
        let status = ImapMailboxStatus {
            uid_validity: mailbox_info.uid_validity,
            highest_modseq: mailbox_info.highest_modseq,
            uid_next: mailbox_info.uid_next,
            exists: mailbox_info.exists,
        };
        if status.exists == 0 {
            return Ok((status, 0));
        }
        let reply = fetch_strict(sess, "FETCH * (UID)", "FETCH * (UID)").await?;
        let highest = reply
            .messages
            .iter()
            .filter_map(|fetch| fetch.uid)
            .max()
            .unwrap_or(0);
        Ok((status, highest))
    }

    /// Run one `UID FETCH` and collect its responses.
    pub(super) async fn uid_fetch_collect(
        sess: &mut ImapSession,
        uid_set: &str,
        query: &str,
        operation: &str,
    ) -> Result<FetchReply> {
        fetch_strict(sess, operation, &format!("UID FETCH {uid_set} {query}")).await
    }

    /// Fetch the raw bytes of the messages whose sequence numbers fall within
    /// `[start_seq, end_seq]` (inclusive). The caller must have already
    /// selected the mailbox on the same session.
    pub(super) async fn fetch_messages_sequence_range(
        sess: &mut ImapSession,
        start_seq: u32,
        end_seq: u32,
    ) -> Result<Vec<(u32, Vec<u8>)>> {
        let seq_set = if start_seq == end_seq {
            start_seq.to_string()
        } else {
            format!("{start_seq}:{end_seq}")
        };
        let command = format!("FETCH {seq_set} (UID BODY.PEEK[])");
        let reply = fetch_strict(sess, "FETCH", &command).await?;
        raw_bodies(reply, "FETCH")
    }

    /// Fetch flags for a set of UIDs. Returns `(uid, is_read, is_starred)`.
    pub async fn fetch_flags(&self, mailbox: &str, uids: &[u32]) -> Result<Vec<(u32, bool, bool)>> {
        Ok(self.fetch_flags_with_modseq(mailbox, uids).await?.flags)
    }
}

/// `(uid, raw_bytes)` of a FETCH that has to return everything it was asked
/// for: a refusal is an error.
fn raw_bodies(reply: FetchReply, operation: &str) -> Result<Vec<(u32, Vec<u8>)>> {
    if let Some(refusal) = reply.refusal {
        return Err(PebbleError::Network(format!(
            "{operation} failed: {refusal}"
        )));
    }
    let mut results = Vec::with_capacity(reply.messages.len());
    for fetch in reply.messages {
        match (fetch.uid, fetch.body) {
            (Some(uid), Some(body)) => results.push((uid, body)),
            (Some(_), None) => {}
            (None, _) => tracing::warn!("Skipping message without UID"),
        }
    }
    Ok(results)
}
