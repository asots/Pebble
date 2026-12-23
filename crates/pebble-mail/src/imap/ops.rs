use super::*;

impl ImapProvider {
    /// Set flags on a message identified by UID.
    pub async fn set_flags(
        &self,
        mailbox: &str,
        uid: u32,
        is_read: Option<bool>,
        is_starred: Option<bool>,
    ) -> Result<()> {
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;

        select_mailbox(sess, mailbox).await?;
        for (flag, value) in [("\\Seen", is_read), ("\\Flagged", is_starred)] {
            let Some(set) = value else { continue };
            let sign = if set { '+' } else { '-' };
            run_accepted(
                sess,
                &format!("STORE {flag}"),
                &format!("UID STORE {uid} {sign}FLAGS ({flag})"),
                |_| {},
            )
            .await?;
        }
        Ok(())
    }

    /// Move a message by UID from one mailbox to another.
    ///
    /// Tries IMAP MOVE (uid_mv) first, falls back to UID COPY + UID STORE \Deleted + EXPUNGE.
    /// One-shot wrapper around [`move_message_with_dedup`] with retry-dedup disabled.
    pub async fn move_message(
        &self,
        source_mailbox: &str,
        uid: u32,
        dest_mailbox: &str,
    ) -> Result<()> {
        self.move_message_with_dedup(source_mailbox, uid, dest_mailbox, None)
            .await
    }

    /// Move a message by UID with an idempotent COPY fallback.
    ///
    /// Pass the message's `Message-ID` header so that, on retry after a partial
    /// COPY/EXPUNGE failure, the destination is searched for a matching copy
    /// before COPY runs — preventing duplicate messages. `None` or an empty
    /// header disables the check (one-shot move). `STORE \Deleted` + `EXPUNGE`
    /// are always run and are themselves idempotent.
    pub async fn move_message_with_dedup(
        &self,
        source_mailbox: &str,
        uid: u32,
        dest_mailbox: &str,
        message_id_header: Option<&str>,
    ) -> Result<()> {
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;

        let destination = quoted(dest_mailbox)?;
        select_mailbox(sess, source_mailbox).await?;

        // Try the MOVE extension first. Only a refusal means that it is not
        // supported; after a lost connection the move may have happened.
        let command = format!("UID MOVE {uid} {destination}");
        let Some(refusal) = run_strict(sess, "UID MOVE", &command, |_| {}).await? else {
            debug!("MOVE UID {uid} from {source_mailbox} to {dest_mailbox} succeeded");
            return Ok(());
        };
        debug!("MOVE refused ({refusal}), falling back to COPY+DELETE for UID {uid}");

        // Idempotency: on retry after a partial COPY/EXPUNGE failure the
        // destination may already hold a copy (COPY preserves the Message-ID
        // header). Search the dest and skip COPY if a match is found, so a
        // retried move does not create duplicates. Any error here is treated
        // as "no match" (fall through to COPY) — never block the move.
        let mut already_copied = false;
        if let Some(header) = message_id_header.filter(|header| !header.is_empty()) {
            let criteria = format!(
                "HEADER \"Message-ID\" \"{}\"",
                header.replace('\\', "\\\\").replace('"', "\\\"")
            );
            if select_mailbox(sess, dest_mailbox).await.is_ok() {
                already_copied = uid_search_strict(sess, "UID SEARCH", criteria.as_str())
                    .await
                    .is_ok_and(|hits| !hits.is_empty());
            }
            // Restore the selection.
            select_mailbox(sess, source_mailbox).await?;
        }

        if !already_copied {
            let command = format!("UID COPY {uid} {destination}");
            run_accepted(sess, "UID COPY", &command, |_| {}).await?;
        }
        flag_deleted_and_expunge(sess, uid).await?;
        debug!("COPY+DELETE UID {uid} from {source_mailbox} to {dest_mailbox} succeeded");
        Ok(())
    }

    /// Resolve a Message-ID to its mailbox-local UID, including after MOVE.
    pub async fn find_uid_by_message_id(
        &self,
        mailbox: &str,
        message_id_header: &str,
    ) -> Result<Option<u32>> {
        if message_id_header.trim().is_empty() {
            return Ok(None);
        }
        if message_id_header.contains(['\r', '\n']) {
            return Err(PebbleError::Validation("Invalid Message-ID".into()));
        }
        let criteria = format!(
            "HEADER \"Message-ID\" \"{}\"",
            message_id_header.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;
        select_mailbox(sess, mailbox).await?;
        let hits = uid_search_strict(sess, "UID SEARCH", criteria.as_str()).await?;
        if hits.len() > 1 {
            return Err(PebbleError::Sync(
                "Message-ID matches multiple IMAP messages".into(),
            ));
        }
        Ok(hits.into_iter().next())
    }

    /// Delete a message by UID: flag as \Deleted and EXPUNGE.
    pub async fn delete_message(&self, mailbox: &str, uid: u32) -> Result<()> {
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;

        select_mailbox(sess, mailbox).await?;
        flag_deleted_and_expunge(sess, uid).await?;
        debug!("Deleted UID {uid} from {mailbox}");
        Ok(())
    }

    /// Fetch all UIDs in a mailbox via UID SEARCH ALL.
    pub async fn fetch_all_uids(&self, mailbox: &str) -> Result<Vec<u32>> {
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;

        macro_rules! do_search {
            ($s:expr) => {{
                select_mailbox($s, mailbox).await?;

                let uids: Vec<u32> = uid_search_strict($s, "UID SEARCH ALL", "ALL")
                    .await?
                    .into_iter()
                    .collect();
                uids
            }};
        }

        let results = do_search!(sess);

        Ok(results)
    }

    /// SELECT a mailbox and return the EXISTS count without fetching UIDs.
    pub async fn select_exists(&self, mailbox: &str) -> Result<u32> {
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;

        let mbox = select_mailbox(sess, mailbox).await?;

        Ok(mbox.exists)
    }

    /// Check if the server advertises the CONDSTORE capability (RFC 4551).
    pub async fn supports_condstore(&self) -> bool {
        let mut guard = self.session.lock().await;
        let sess = match guard.as_mut() {
            Some(s) => s,
            None => return false,
        };

        match with_imap_timeout("CAPABILITY", IMAP_COMMAND_TIMEOUT_SECS, sess.capabilities()).await
        {
            Ok(caps) => caps.has_str("CONDSTORE"),
            Err(_) => false,
        }
    }

    /// SELECT a mailbox and return the HIGHESTMODSEQ value if the server supports CONDSTORE.
    /// Returns `Ok(Some(modseq))` if available, `Ok(None)` otherwise.
    pub async fn get_highest_modseq(&self, mailbox: &str) -> Result<Option<u64>> {
        Ok(self.get_mailbox_status(mailbox).await?.highest_modseq)
    }

    /// SELECT a mailbox and return the UIDVALIDITY/HIGHESTMODSEQ values advertised by the server.
    pub async fn get_mailbox_status(&self, mailbox: &str) -> Result<ImapMailboxStatus> {
        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;

        macro_rules! do_select {
            ($s:expr) => {{
                let mailbox_info = select_mailbox($s, mailbox).await?;
                ImapMailboxStatus {
                    uid_validity: mailbox_info.uid_validity,
                    highest_modseq: mailbox_info.highest_modseq,
                    uid_next: mailbox_info.uid_next,
                    exists: mailbox_info.exists,
                }
            }};
        }

        let result = do_select!(sess);

        Ok(result)
    }

    /// Fetch flags for a set of UIDs along with per-message MODSEQ values.
    /// The result says when the server refused part of it, so callers do not
    /// record flags they never saw as applied.
    ///
    /// The UID set is compressed into ranges and split across several
    /// commands so each command line stays below server limits. MODSEQ is
    /// only requested when the server advertised HIGHESTMODSEQ on SELECT.
    pub async fn fetch_flags_with_modseq(
        &self,
        mailbox: &str,
        uids: &[u32],
    ) -> Result<ImapFlagFetch> {
        let mut result = ImapFlagFetch {
            flags: Vec::with_capacity(uids.len()),
            highest_modseq: 0,
            complete: true,
        };
        if uids.is_empty() {
            return Ok(result);
        }

        let mut guard = self.session.lock().await;
        let sess = guard
            .as_mut()
            .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?;
        let mailbox_info = select_mailbox(sess, mailbox).await?;
        let query = if mailbox_info.highest_modseq.is_some() {
            "(UID FLAGS MODSEQ)"
        } else {
            "(UID FLAGS)"
        };

        for uid_set in compress_uid_set(uids) {
            let reply = Self::uid_fetch_collect(sess, &uid_set, query, "UID FETCH FLAGS").await?;
            result.complete &= reply.refusal.is_none();
            for fetch in reply.messages {
                let Some(uid) = fetch.uid else {
                    tracing::warn!("Skipping flags for message without UID");
                    continue;
                };
                if let Some(modseq) = fetch.modseq {
                    result.highest_modseq = result.highest_modseq.max(modseq);
                }
                result.flags.push((uid, fetch.is_read, fetch.is_starred));
            }
        }
        Ok(result)
    }

    /// Check if the server advertises the IDLE capability (RFC 2177).
    pub async fn supports_idle(&self) -> bool {
        let mut guard = self.session.lock().await;
        let sess = match guard.as_mut() {
            Some(s) => s,
            None => return false,
        };

        match with_imap_timeout("CAPABILITY", IMAP_COMMAND_TIMEOUT_SECS, sess.capabilities()).await
        {
            Ok(caps) => caps.has_str("IDLE"),
            Err(_) => false,
        }
    }

    /// Enter IMAP IDLE mode and wait for server notifications or timeout.
    ///
    /// The session is temporarily taken out of `self.session` while IDLE is
    /// active and restored when the command completes (or on error).
    /// Timeout should be <= 29 minutes per RFC 2177 recommendation.
    pub async fn idle_wait(
        &self,
        mailbox: &str,
        timeout_dur: std::time::Duration,
    ) -> Result<crate::idle::IdleEvent> {
        // Take the session out so we can pass ownership to the idle handle.
        let sess = {
            let mut guard = self.session.lock().await;
            guard
                .take()
                .ok_or_else(|| PebbleError::Network("Not connected".to_string()))?
        };

        // Select the mailbox first.
        let mut session = sess;
        if let Err(e) = select_mailbox(&mut session, mailbox).await {
            // Restore session before returning error.
            let mut guard = self.session.lock().await;
            *guard = Some(session);
            return Err(e);
        }

        let mut idle_handle = session.idle();
        if let Err(e) =
            with_imap_timeout("IDLE init", IMAP_COMMAND_TIMEOUT_SECS, idle_handle.init()).await
        {
            // init() failed; the handle still owns the session.
            // Call done() to recover the session.
            match idle_handle.done().await {
                Ok(recovered) => {
                    let mut guard = self.session.lock().await;
                    *guard = Some(recovered);
                }
                Err(_) => {
                    // Session is lost; caller will need to reconnect.
                }
            }
            return Err(e);
        }

        let (wait_fut, _stop_source) = idle_handle.wait_with_timeout(timeout_dur);
        let idle_result = wait_fut.await;

        // Recover the session by sending DONE.
        let event = match idle_result {
            Ok(resp) => {
                use async_imap::extensions::idle::IdleResponse;
                match resp {
                    IdleResponse::NewData(_) => crate::idle::IdleEvent::NewMail,
                    IdleResponse::Timeout => crate::idle::IdleEvent::Timeout,
                    IdleResponse::ManualInterrupt => crate::idle::IdleEvent::Timeout,
                }
            }
            Err(e) => crate::idle::IdleEvent::Error(format!("IDLE wait error: {e}")),
        };

        match idle_handle.done().await {
            Ok(recovered) => {
                let mut guard = self.session.lock().await;
                *guard = Some(recovered);
            }
            Err(_) => {
                // Session is lost; caller will need to reconnect.
                tracing::warn!("Failed to recover session after IDLE DONE");
            }
        }

        Ok(event)
    }

    /// Disconnect from the IMAP server.
    pub async fn disconnect(&self) -> Result<()> {
        let mut guard = self.session.lock().await;
        if let Some(sess) = guard.as_mut() {
            // The goodbye is a courtesy: do not wait long on a dead connection.
            let _ = tokio::time::timeout(Duration::from_secs(3), sess.logout()).await;
            *guard = None;
        }
        Ok(())
    }
}

/// Remove a message from the selected mailbox.
async fn flag_deleted_and_expunge(sess: &mut ImapSession, uid: u32) -> Result<()> {
    let command = format!("UID STORE {uid} +FLAGS (\\Deleted)");
    run_accepted(sess, "STORE \\Deleted", &command, |_| {}).await?;
    run_accepted(sess, "EXPUNGE", "EXPUNGE", |_| {}).await
}
