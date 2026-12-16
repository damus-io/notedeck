//! Kind-1988 conversation events: the shared per-account subscription, the
//! per-session note processing that keeps a remote session's chat in order,
//! and the remote permission request/response and mode/interrupt actions
//! they carry.

use crate::note_ledger::{Delivered, Delivery};
use crate::publish::{ingest_live_event, publish_auto_accept_response};
use crate::session::{SessionManager, SessionMessage};
use crate::spec_runner::SessionBackends;
use crate::stream_events::HostCtx;
use crate::{
    messages, reconcile, session, session_events, session_loader, Dave, Message,
    PermissionResponse, SessionId,
};
use agentium_core::split_message;
use nostrdb::{NoteKey, Transaction};
use std::borrow::Cow;
use std::collections::HashMap;

/// A permission-mode change decoded from a remote command, to apply on the local
/// backend that runs `session` (see
/// [`SessionBackends::for_session`](crate::spec_runner::SessionBackends::for_session)).
/// See [`Dave::poll_remote_conversation_actions`].
pub(crate) struct ModeApply {
    pub(crate) session: SessionId,
    pub(crate) backend_sid: String,
    pub(crate) mode: claude_agent_sdk_rs::PermissionMode,
}

/// An interrupt decoded from a remote command, to apply on the local backend
/// that runs `session` by aborting its in-flight turn: a spec session's run
/// lives in its spec runner's backend, not the host's backend of its type. See
/// [`Dave::poll_remote_conversation_actions`].
pub(crate) struct InterruptApply {
    pub(crate) session: SessionId,
    pub(crate) backend_sid: String,
}

/// The backend applications a poll of remote conversation actions produces:
/// permission-mode changes and interrupts destined for the local CLI backend.
#[derive(Default)]
pub(crate) struct RemoteActionApplies {
    pub(crate) mode_changes: Vec<ModeApply>,
    pub(crate) interrupts: Vec<InterruptApply>,
}

impl Dave {
    /// Poll for remote conversation actions arriving via nostr relays.
    ///
    /// Dispatches kind-1988 events by `role` tag:
    /// - `permission_response`: route through oneshot channel (first-response-wins)
    /// - `set_permission_mode`: apply mode change locally
    /// - `interrupt`: abort the session's in-flight turn on the local backend
    /// - `set_issue`: link the session to an issue, or clear its link
    /// - `set_title`: rename the session, or clear its name
    ///
    /// Returns the backend applications (mode changes and interrupts) that
    /// [`Self::apply_remote_conversation_actions`] forwards to each session's
    /// backend.
    pub(crate) fn poll_remote_conversation_actions(
        &mut self,
        ndb: &nostrdb::Ndb,
    ) -> RemoteActionApplies {
        let mut applies = RemoteActionApplies::default();
        let Some(account) = self.pns_local_state.as_ref().map(|state| state.account) else {
            return applies;
        };
        let Some(sub) = self.conversation_action_sub else {
            return applies;
        };

        let note_keys = ndb.poll_for_notes(sub, 256);
        if note_keys.is_empty() {
            return applies;
        }

        // Route each conversation event to its session by `d`-tag. Only local
        // sessions process remote actions, so the index excludes remote ones.
        let by_dtag = self.conversation_session_index(true);

        let txn = match Transaction::new(ndb) {
            Ok(txn) => txn,
            Err(_) => return applies,
        };

        for key in note_keys {
            let Ok(note) = ndb.get_note_by_key(&txn, key) else {
                continue;
            };
            if *note.pubkey() != *account.bytes() {
                continue;
            }
            let Some(session_id) = session_events::get_tag_value(&note, "d")
                .and_then(|dtag| by_dtag.get(dtag).copied())
            else {
                continue;
            };
            let Some(session) = self.session_manager.get_mut(session_id) else {
                continue;
            };
            let Some(agentic) = &mut session.agentic else {
                continue;
            };

            match session_events::get_tag_value(&note, "role") {
                Some("permission_response") => {
                    handle_remote_permission_response(&note, session);
                }
                Some("set_permission_mode") => {
                    let content = note.content();
                    let mode_str = match serde_json::from_str::<serde_json::Value>(content) {
                        Ok(v) => v
                            .get("mode")
                            .and_then(|m| m.as_str())
                            .unwrap_or("default")
                            .to_string(),
                        Err(_) => continue,
                    };

                    let new_mode = crate::session::permission_mode_from_str(&mode_str);
                    agentic.permission_mode = new_mode;
                    session.state_dirty = true;

                    applies.mode_changes.push(ModeApply {
                        session: session_id,
                        backend_sid: format!("dave-session-{}", session_id),
                        mode: new_mode,
                    });

                    tracing::info!(
                        "remote command: set permission mode to {:?} for session {}",
                        new_mode,
                        session_id,
                    );
                }
                Some("interrupt") => {
                    // The backend's stream is interrupted below; the tool
                    // calls Dave runs for the turn are stopped here.
                    session.cancel_tool_round();
                    applies.interrupts.push(InterruptApply {
                        session: session_id,
                        backend_sid: format!("dave-session-{}", session_id),
                    });

                    tracing::info!("remote command: interrupt session {}", session_id);
                }
                Some(session_events::SET_ISSUE_ROLE) => {
                    handle_remote_set_issue(&note, session);
                }
                Some(session_events::SET_TITLE_ROLE) => {
                    handle_remote_set_title(&note, session);
                }
                _ => {}
            }
        }
        applies
    }

    /// Poll the remote conversation actions and apply their mode changes and
    /// interrupts on the backend that runs each session: a spec session's
    /// spec runner, else the host's backend of its type. Picking by
    /// `BackendType` alone sent a spec session's stop to the host's backend,
    /// so the spec's run went on to its step cap.
    pub(crate) fn apply_remote_conversation_actions(
        &mut self,
        ndb: &nostrdb::Ndb,
        waker: &notedeck::Waker,
    ) {
        let applies = self.poll_remote_conversation_actions(ndb);
        let backends = SessionBackends::new(&self.backends, &self.spec_runners);
        for apply in applies.mode_changes {
            backends
                .for_session(self.session_manager.get(apply.session))
                .set_permission_mode(apply.backend_sid, apply.mode, waker.clone());
        }
        for apply in applies.interrupts {
            backends
                .for_session(self.session_manager.get(apply.session))
                .interrupt_session(apply.backend_sid, waker.clone());
        }
    }

    /// Map each session's live-event `d`-tag (its `event_session_id`) to the
    /// session id, so a shared conversation subscription can route polled notes
    /// to the right session. `local_only` drops remote sessions (used by the
    /// action consumer, which only applies actions to local sessions).
    fn conversation_session_index(&self, local_only: bool) -> HashMap<String, SessionId> {
        let mut index = HashMap::new();
        for session_id in self.session_manager.session_ids() {
            let Some(session) = self.session_manager.get(session_id) else {
                continue;
            };
            if local_only && session.is_remote() {
                continue;
            }
            if let Some(agentic) = session.agentic.as_ref() {
                index.insert(agentic.event_session_id().to_string(), session_id);
            }
        }
        index
    }

    /// Poll for new kind-1988 conversation events.
    ///
    /// For remote sessions: process all roles (user, assistant, tool_call, etc.)
    /// to keep the phone UI in sync with the desktop's conversation.
    ///
    /// For local sessions: only process `role=user` messages arriving from
    /// remote clients (phone), collecting them for backend dispatch.
    /// Poll freshly-arrived conversation events and route them to their
    /// sessions.
    ///
    /// `fan_out_keys` is an out-param collecting the **wrapping PNS envelope**
    /// (kind-1080) note key of each account-authored conversation note seen this
    /// poll, resolved from the unwrapped rumor via
    /// [`rumor_giftwrap_id`](nostrdb::Note::rumor_giftwrap_id). The caller fans
    /// these out to the account's private relays: an event injected by the
    /// `agentium` CLI lands only on the local embedded relay (its default publish
    /// target), so without this re-broadcast the host renders it but the
    /// account's *other* devices never receive it. The envelope, not the
    /// plaintext rumor, is the sync unit (and the rumor would be dropped by
    /// [`fan_out_unseen_notes`](notedeck::fan_out_unseen_notes)'s `is_rumor`
    /// guard, never leaking cleartext).
    pub(crate) fn poll_remote_conversation_events(
        &mut self,
        host: &HostCtx<'_>,
        fan_out_keys: &mut Vec<NoteKey>,
    ) -> Vec<SessionMessage> {
        let ndb = host.ndb;
        let remote_user_messages: Vec<SessionMessage> = Vec::new();
        let Some(account) = self.pns_local_state.as_ref().map(|state| state.account) else {
            return remote_user_messages;
        };
        let Some(sub) = self.conversation_feed.as_ref().map(|feed| feed.sub) else {
            return remote_user_messages;
        };

        let note_keys = ndb.poll_for_notes(sub, 256);
        if note_keys.is_empty() {
            return remote_user_messages;
        }

        // Route each polled conversation event to its session by `d`-tag. Both
        // local and remote sessions consume conversation events, so the index
        // keeps remote sessions too.
        let by_dtag = self.conversation_session_index(false);

        let txn = match Transaction::new(ndb) {
            Ok(txn) => txn,
            Err(_) => return remote_user_messages,
        };

        // Group polled notes by their target session, preserving arrival order
        // within each session so `process_conversation_notes` sees a coherent
        // batch.
        let mut by_session: HashMap<SessionId, Vec<nostrdb::NoteKey>> = HashMap::new();
        for key in note_keys {
            // Handed over, whatever becomes of it below: an install from here
            // on treats it as history.
            if let Some(feed) = &mut self.conversation_feed {
                feed.mark_polled(key);
            }
            let Ok(note) = ndb.get_note_by_key(&txn, key) else {
                continue;
            };
            if *note.pubkey() != *account.bytes() {
                continue;
            }
            let dtag = session_events::get_tag_value(&note, "d");
            let session_id = dtag.and_then(|dtag| by_dtag.get(dtag).copied());

            // Collect the wrapping envelope for the caller's outbound fan-out
            // (see the doc on this fn), but only for a note we did not publish
            // ourselves. Notes dave builds ride `pending_relay_events` and are
            // recorded in the ledger at build time, so skipping them avoids a
            // second, redundant envelope on the relay; a note that isn't own
            // reached ndb some other way — chiefly an agentium-CLI injection into
            // the local embedded relay, which nothing else propagates. A note
            // whose session isn't materialized here has no ledger to ask, so
            // fan it out (it isn't one of ours).
            let self_published = session_id
                .and_then(|sid| self.session_manager.get(sid))
                .and_then(|s| s.agentic.as_ref())
                .zip(Delivered::of(&note))
                .is_some_and(|(a, delivered)| a.ledger.is_own(delivered));
            if !self_published {
                if let Some(gw_id) = note.rumor_giftwrap_id() {
                    if let Ok(gw_key) = ndb.get_notekey_by_id(&txn, gw_id) {
                        fan_out_keys.push(gw_key);
                    }
                }
            }

            let Some(session_id) = session_id else {
                // No session owns it (yet). A background restore that
                // installs one later replays it from here.
                if let (Some(dtag), Some(feed)) = (dtag, &mut self.conversation_feed) {
                    feed.record_drop(dtag, key);
                }
                continue;
            };
            by_session.entry(session_id).or_default().push(key);
        }

        // Drop the read txn before delivery, which opens its own.
        drop(txn);

        deliver_notes(&mut self.session_manager, host, by_session)
    }
}

/// Hand each session its batch of conversation notes, as the poll does: run
/// [`process_conversation_notes`] on it, then rebuild the remote sessions whose
/// batch reordered their chat and try the reconcile at rest on the local ones.
/// Returns the remote user messages to dispatch.
///
/// Shared by the poll and a background restore's replay of the notes the poll
/// dropped before the session existed (see
/// [`ConversationFeed`](crate::conversation_feed::ConversationFeed)), so a
/// replayed note gets exactly the handling a polled one does. It touches only
/// the sessions, so a test delivers through it with no [`Dave`].
pub(crate) fn deliver_notes(
    sessions: &mut SessionManager,
    host: &HostCtx<'_>,
    by_session: HashMap<SessionId, Vec<NoteKey>>,
) -> Vec<SessionMessage> {
    let (ndb, secret_key, account) = (host.ndb, host.sk(), &host.author);
    let mut remote_user_messages: Vec<SessionMessage> = Vec::new();
    let mut rebuild_ids: Vec<SessionId> = Vec::new();
    // Local sessions that got notes: each may now be at rest with all of
    // its own notes indexed.
    let mut reconcile_ids: Vec<SessionId> = Vec::new();

    let txn = match Transaction::new(ndb) {
        Ok(txn) => txn,
        Err(_) => return remote_user_messages,
    };
    for (session_id, keys) in by_session {
        let Some(session) = sessions.get_mut(session_id) else {
            continue;
        };
        let is_remote = session.is_remote();
        if !is_remote {
            reconcile_ids.push(session_id);
        }
        let notes: Vec<_> = keys
            .iter()
            .filter_map(|key| ndb.get_note_by_key(&txn, *key).ok())
            .collect();

        let result =
            process_conversation_notes(notes, session, session_id, is_remote, secret_key, ndb);
        remote_user_messages.extend(result.remote_user_messages);
        if result.rebuild_chat {
            rebuild_ids.push(session_id);
        }
    }

    // Drop the read txn before the rebuild pass, which opens its own fresh
    // transaction per session (avoids nested transactions).
    drop(txn);

    // A new displayable note landed for each of these remote sessions:
    // rebuild each chat from ndb in sorted order. This is the single display
    // path for remote sessions, so the result is independent of arrival/poll
    // order. Done after the processing loop so each rebuild uses a fresh
    // transaction (no nested txns).
    for session_id in rebuild_ids {
        let Ok(txn) = Transaction::new(ndb) else {
            continue;
        };
        let Some(session) = sessions.get_mut(session_id) else {
            continue;
        };
        rebuild_chat_from_fold(session, ndb, &txn, account);
        tracing::debug!(
            "rebuilt remote session {} chat from ndb ({} messages)",
            session_id,
            session.chat.len(),
        );
    }

    for session_id in reconcile_ids {
        if let Some(session) = sessions.get_mut(session_id) {
            reconcile::maybe_reconcile_at_rest(session, ndb, account);
        }
    }

    remote_user_messages
}

/// Subscribe to every kind-1988 conversation event authored by `account`.
///
/// This is the shared, session-independent subscription that replaces the old
/// per-session (kind + author + `d`-tag) subscriptions: callers poll it once and
/// demux notes to the owning session by their `d`-tag. Returns `None` if nostrdb
/// refuses the subscription (e.g. cap reached), matching the old warn-and-skip
/// behavior.
pub(crate) fn subscribe_conversation_events(
    ndb: &nostrdb::Ndb,
    account: nostrdb_net::Pubkey,
) -> Option<nostrdb::Subscription> {
    let filter = nostrdb::Filter::new()
        .kinds([session_events::AI_CONVERSATION_KIND as u64])
        .authors([account.bytes()])
        .build();
    match ndb.subscribe(&[filter]) {
        Ok(sub) => Some(sub),
        Err(e) => {
            tracing::warn!("failed to subscribe for conversation events: {:?}", e);
            None
        }
    }
}

/// Result of processing a batch of conversation notes.
pub(crate) struct ProcessedNotes {
    /// User messages received from remote clients (for local sessions).
    pub remote_user_messages: Vec<SessionMessage>,
    /// True if this batch needs the caller to rebuild the remote session's chat
    /// from ndb (see [`rebuild_chat_from_fold`]) — set only on the slow path, when
    /// a new displayable note sorts at or before what's already shown. In-order
    /// notes are appended directly here and do NOT set this.
    pub rebuild_chat: bool,
}

/// The message a remote client's `user` note brings a local session, as
/// [`remote_user_message`] gathers it.
struct RemoteUserMessage<'n> {
    /// The message's id: the note's own, or a split message's first part's.
    id: [u8; 32],
    /// The message's text, whole.
    text: Cow<'n, str>,
    /// The `agentium:` ref of the session that sent it, when one did (see
    /// [`session_events::from_session`]). Every part of a split message
    /// carries it.
    from_session: Option<&'n str>,
}

/// The message a remote client's `user` note brings a local session, or
/// `None` while there is nothing to show yet.
///
/// A note is a message of its own. A part of a message split across notes
/// (see [`split_message`]) brings the whole message, under its first part's
/// id, once every part is in ndb, and only once: a part that arrives after the
/// message is shown brings nothing.
fn remote_user_message<'n>(
    note: &'n nostrdb::Note,
    chat: &[Message],
    ndb: &nostrdb::Ndb,
) -> Option<RemoteUserMessage<'n>> {
    let own = || {
        Some(RemoteUserMessage {
            id: *note.id(),
            text: Cow::Borrowed(note.content()),
            from_session: session_events::from_session(note),
        })
    };
    if !split_message::is_split_part(note) {
        return own();
    }
    let Some(txn) = note.txn() else {
        tracing::warn!("split user note without a transaction; showing the part alone");
        return own();
    };
    let split = split_message::gather_split(ndb, txn, note)?;
    if !split.complete {
        return None;
    }
    let shown = chat
        .iter()
        .any(|msg| matches!(msg, Message::User(user) if user.note_id == Some(split.head)));
    if shown {
        return None;
    }
    Some(RemoteUserMessage {
        id: split.head,
        text: Cow::Owned(split.content),
        from_session: session_events::from_session(note),
    })
}

/// Process a batch of kind-1988 notes for a single session.
///
/// Deduplicates via the session's [`NoteLedger`](crate::note_ledger::NoteLedger) and runs the side effects each note implies
/// (permission auto-accept + response tracking, compaction lifecycle,
/// proceed-after-compaction). Returns any remote user messages (for local
/// sessions) and events to publish.
///
/// For **remote** sessions display order must be a pure function of the
/// persisted event set. Two paths keep that guarantee:
/// - **fast path** — when every new displayable note in the batch sorts after
///   `agentic.tail_order` (what's already shown), they are appended in order via
///   [`render_conversation_note`](session_loader::render_conversation_note), the
///   *same* renderer the loader uses, so the result is byte-identical to a
///   rebuild. O(batch).
/// - **slow path** — any note at or before the tail (out-of-order relay
///   delivery / a fresh-machine backfill) sets `rebuild_chat`; the caller
///   reloads the whole chat from ndb sorted by
///   [`EventOrder`](session_loader::EventOrder), which reseeds `tail_order`.
///
/// `tail_order` is seeded from the loader on every rebuild; when `None` (never
/// loaded) the batch conservatively takes the slow path, so a missed seeding
/// can only cost an extra rebuild, never misorder.
///
/// Every note in the batch, processed or not, advances the ledger's `through`: the poll has
/// now handed it over, so a rebuild may fold it (see
/// [`rebuild_chat_from_fold`]).
///
/// For **local** sessions only incoming remote user messages are appended (the
/// live streaming path owns local display). Each is appended where it
/// arrived, and the reconcile at rest swaps the chat for the fold later (see
/// [`reconcile::maybe_reconcile_at_rest`]).
pub(crate) fn process_conversation_notes<'a>(
    mut notes: Vec<nostrdb::Note<'a>>,
    session: &mut session::ChatSession,
    session_id: SessionId,
    is_remote: bool,
    secret_key: Option<&[u8; 32]>,
    ndb: &nostrdb::Ndb,
) -> ProcessedNotes {
    let mut remote_user_messages: Vec<SessionMessage> = Vec::new();
    let mut rebuild_chat = false;
    // Newest `created_at` of a displayable remote note in this batch, applied
    // to `last_activity` after the loop (can't call `session.mark_activity`
    // inside — `session.agentic` is mutably borrowed below).
    let mut latest_activity: Option<u64> = None;
    // Indices (into the sorted `notes`) of new displayable remote notes, decided
    // into an append or a rebuild after the side-effect pass below.
    let mut new_display_idxs: Vec<usize> = Vec::new();
    // Whether a new note moves a queued user message: a dispatch marker, or a
    // queued note (which sorts at the tail, not at its own order).
    let mut queue_moved = false;
    // Whether a new note is part of a message split across notes.
    let mut split_arrived = false;
    // Requests this session's runtime allowlist covers, auto-accepted after
    // the loop (see `auto_accept_remote_request`).
    let mut auto_accepts: Vec<uuid::Uuid> = Vec::new();

    // Sort this batch by wall-clock time at millisecond resolution, keyed off
    // the same `EventOrder` the loader uses. For remote sessions display order
    // ultimately comes from the loader-driven rebuild, so this sort only matters
    // for the local-session user-message append below; for remote it keeps the
    // side-effect processing (compaction lifecycle) in a sensible order.
    notes.sort_by_key(|n| session_loader::EventOrder::from_note(n));

    for (idx, note) in notes.iter().enumerate() {
        // Skip events we've already processed (dedup). A note this host
        // published is one of those, but its arrival means nostrdb has indexed
        // it, which the reconcile at rest waits for. Either way the poll has
        // now handed it over, so a rebuild may fold it.
        let dominated = match (session.agentic.as_mut(), Delivered::of(note)) {
            (Some(a), Some(delivered)) => a.ledger.deliver(delivered) != Delivery::New,
            _ => true,
        };
        if dominated {
            continue;
        }

        let content = note.content();
        let role = session_events::get_tag_value(note, "role");

        // Local sessions: only process incoming user messages from remote clients
        if !is_remote {
            if role == Some("user") {
                tracing::info!("received remote user message for local session");
                // The host shows it below everything it has so far, but its
                // note is stamped by the sender's clock, when it was typed: a
                // phone's message typed while the reply was still streaming,
                // or sent from a clock running ahead, would fold elsewhere. So
                // it is always queued, and its dispatch marker places it where
                // the host does (see `record_dispatch`), whether it waits for
                // a running turn or is dispatched straight away.
                let Some(RemoteUserMessage {
                    id: message_id,
                    text,
                    from_session,
                }) = remote_user_message(note, &session.chat, ndb)
                else {
                    continue;
                };
                session.chat.push(Message::User(messages::UserMessage {
                    note_id: Some(message_id),
                    queued: true,
                    from_session: from_session.map(str::to_string),
                    sent_at: Some(note.created_at()),
                    ..messages::UserMessage::from(text.as_ref())
                }));
                // Appended where it arrived; the reconcile at rest moves it to
                // where the fold sorts it.
                if let Some(agentic) = &mut session.agentic {
                    agentic.fold_dirty = true;
                }
                session.update_title_from_last_message();
                remote_user_messages.push(SessionMessage {
                    session_id,
                    text: text.into_owned(),
                });
            }
            continue;
        }

        let Some(agentic) = &mut session.agentic else {
            continue;
        };

        // Collect newly-seen displayable notes; after the side-effect pass they
        // are either appended in order (fast path) or trigger a rebuild.
        let displayable = matches!(
            role,
            Some("user")
                | Some("assistant")
                | Some("tool_call")
                | Some("tool_result")
                | Some("permission_request")
                // A permission_response renders only when it carries a
                // user-authored reply (render_conversation_note drops the
                // rest); listing it here lets that reply append on the live
                // remote path instead of waiting for a full rebuild.
                | Some("permission_response")
                | Some("compaction_complete")
                // A later lifecycle note for a subagent already shown folds
                // into its row on append (see `fold_subagent`).
                | Some("subagent")
                | Some("error")
                | Some("system")
                | Some("todo")
        );
        queue_moved |= role == Some(session_events::DISPATCHED_ROLE)
            || (role == Some("user") && session_events::is_queued_note(note));
        // A turn-end marker renders no row, but goes through the display pass
        // all the same: it puts its turn's span on the last row shown before
        // it (see `session_loader::turn_span`), on the append path as in the
        // fold.
        let turn_end = role == Some(session_events::TURN_END_ROLE);
        // Only a rebuild joins a split message's parts into one row.
        split_arrived |= split_message::is_split_part(note);
        if displayable || turn_end {
            let created_at = note.created_at();
            latest_activity = Some(latest_activity.map_or(created_at, |p| p.max(created_at)));
            new_display_idxs.push(idx);
        }

        // Side effects only — display is rebuilt from ndb by the caller. The
        // arms below run effects that a reload can't recover (publishing
        // responses, advancing compaction state) or that are order-neutral
        // in-place updates (marking a permission responded).
        match role {
            Some("permission_request") => {
                auto_accepts.extend(handle_remote_permission_request(note, content, agentic));
            }
            Some("permission_response") => {
                // Track that this permission was responded to, and reflect it on
                // the existing chat message in place (order-neutral) so a lone
                // response with no displayable note in the batch still updates.
                if let Some(perm_id_str) = session_events::get_tag_value(note, "perm-id") {
                    if let Ok(perm_id) = uuid::Uuid::parse_str(perm_id_str) {
                        let decoded = session_events::decode_permission_response(content);
                        let response_type = decoded.response_type;
                        agentic.permissions.responded.insert(
                            perm_id,
                            crate::messages::PermissionDecision {
                                response: response_type,
                                auto_accepted: decoded.auto_accepted,
                            },
                        );
                        for msg in session.chat.iter_mut() {
                            if let Message::PermissionRequest(req) = msg {
                                if req.id == perm_id && req.response.is_none() {
                                    req.response = Some(response_type);
                                    req.auto_accepted = decoded.auto_accepted;
                                }
                            }
                        }
                    }
                }
            }
            Some("compaction_started") if agentic.compact_intent.is_none() => {
                agentic.compact_intent = Some(session::CompactIntent::Manual);
            }
            Some("compaction_complete") => {
                let pre_tokens = content.parse::<u64>().unwrap_or(0);
                agentic.last_compaction = Some(crate::messages::CompactionInfo { pre_tokens });

                // Advance compact-and-proceed: for remote sessions,
                // there's no stream-end to wait for, so go straight
                // to ReadyToProceed and consume immediately.
                match agentic.compact_intent {
                    Some(session::CompactIntent::ProceedAfterCompaction) => {
                        agentic.compact_intent = Some(session::CompactIntent::ReadyToProceed);
                    }
                    _ => {
                        agentic.compact_intent = None;
                    }
                }
            }
            _ => {
                // Skip progress, queue-operation, etc.
            }
        }

        // Handle proceed after compaction for remote sessions. Ingested locally;
        // the host's private-sync Session fans it out so the desktop backend
        // picks it up.
        if session.take_compact_and_proceed() {
            if let Some(sk) = secret_key {
                ingest_live_event(
                    session,
                    ndb,
                    sk,
                    session::PROCEED_MESSAGE,
                    "user",
                    session_events::LiveEventTags::default(),
                );
            }
        }
    }

    // Once every response in the batch is recorded, so a request the host
    // already answered, as it does one its own allowlist covers, isn't
    // answered a second time; and before the display pass, which renders the
    // decision this records.
    for perm_id in auto_accepts {
        auto_accept_remote_request(session, perm_id, secret_key, ndb);
    }

    // Reflect the new displayable notes. Fast path: if they all sort after
    // what's already shown (`tail_order`), append them in order using the same
    // renderer the loader uses — byte-identical to a rebuild, O(batch). Slow
    // path (any note at/before the tail, or an unseeded tail): flag a rebuild.
    //
    // A queued user note breaks the fast path's premise: it sorts at the tail
    // rather than at its own order, and a dispatch marker (which renders
    // nothing) moves an earlier note. So while either is in the batch, or a
    // queued row is still waiting at the end of the chat for new notes to sort
    // before it, rebuild instead.
    let queue_waiting = !new_display_idxs.is_empty()
        && session
            .chat
            .iter()
            .any(|m| matches!(m, Message::User(user) if user.queued));
    if queue_moved || queue_waiting || split_arrived {
        rebuild_chat = true;
    } else if let (false, Some(agentic)) = (new_display_idxs.is_empty(), &mut session.agentic) {
        let min_new = session_loader::EventOrder::from_note(&notes[new_display_idxs[0]]);
        let appendable = matches!(agentic.tail_order, Some(tail) if min_new > tail);
        if appendable {
            // Recorded once the loop is done with `agentic`.
            let mut ended = Vec::new();
            for &i in &new_display_idxs {
                if let Some(span) = session_loader::turn_span(&notes[i], &session.chat) {
                    ended.push(span);
                    continue;
                }
                let msg = session_loader::render_conversation_note(
                    &notes[i],
                    &agentic.permissions.responded,
                )
                .and_then(|msg| session_loader::fold_subagent(&mut session.chat, msg))
                .and_then(|msg| session_loader::fold_tool(&mut session.chat, msg));
                if let Some(msg) = msg {
                    session.chat.push(msg);
                }
            }
            let last = *new_display_idxs.last().expect("non-empty");
            agentic.tail_order = Some(session_loader::EventOrder::from_note(&notes[last]));
            for span in ended {
                session.push_turn(span);
            }
            // A subagent note may have added or folded into a row.
            session.mark_subagents_changed();
        } else {
            rebuild_chat = true;
        }
    }

    // Remote sessions never hit the local `append_token` path, so drive the
    // status-bar "last activity" indicator off the newest ingested note.
    if let Some(ts) = latest_activity {
        session.mark_activity(ts);
    }

    ProcessedNotes {
        remote_user_messages,
        rebuild_chat,
    }
}

/// Rebuild a session's chat from ndb: the fold over its kind-1988 notes.
///
/// This is the single source of truth for a remote session's display order,
/// and what a local session's chat becomes at rest (see
/// [`reconcile::maybe_reconcile_at_rest`]). Loads the session's notes the poll
/// has handed over, sorted by [`EventOrder`](session_loader::EventOrder), so
/// the result is a pure, total function of that event set, independent of the
/// order events arrived or were ingested (the fresh-machine backfill case),
/// then installs it with [`apply_loaded_chat`].
///
/// Only notes the poll has handed the session are folded (see
/// [`NoteLedger::through`](crate::note_ledger::NoteLedger::through)). `txn` is opened after the poll, so it
/// can hold a note stored since; it comes through the next poll, which
/// processes it and folds it then. The rebuild claims nothing: what it folds
/// isn't marked delivered, so a note it shows early would still be processed
/// by the poll.
///
/// This device's own notes are the exception, both ways:
/// - one stored past the cap is folded anyway once nostrdb committed it. It is
///   own then (see `record_self_note`), so it has no side effect left for the
///   poll to run.
///   Capping it out would drop a message the user just sent to a remote
///   session from the chat until some later rebuild;
/// - one still in flight, which nostrdb may not have stored yet, isn't
///   folded, so the ledger records it as unshown: the poll then treats it as
///   new when it arrives and shows it.
///
/// The fold is O(session) and runs on the UI thread: once per turn for a local
/// session, and on each out-of-order batch for a remote one.
#[profiling::function]
pub(crate) fn rebuild_chat_from_fold(
    session: &mut session::ChatSession,
    ndb: &nostrdb::Ndb,
    txn: &Transaction,
    author: &nostrdb_net::Pubkey,
) {
    let Some(agentic) = session.agentic.as_mut() else {
        return;
    };
    let claude_sid = agentic.event_session_id();
    let loaded = match agentic.ledger.through() {
        Some(through) => session_loader::load_session_messages_seen_through(
            ndb,
            txn,
            author,
            claude_sid,
            through,
            agentic.ledger.own(),
        ),
        // Unreachable in production: a rebuild only follows a poll batch, a
        // reconcile only follows the poll handing back the host's own notes,
        // and a restore seeds the key, so by then a note has come through.
        // Only a test rebuilds a session the poll never fed.
        None => session_loader::load_session_messages_for_author(ndb, txn, author, claude_sid),
    };
    agentic.ledger.unshow_unfolded(&loaded);
    apply_loaded_chat(session, loaded);
}

/// Replace a session's chat with a loaded fold, and bring the state that
/// points into the chat along with it.
///
/// Shared by the rebuild ([`rebuild_chat_from_fold`]) and restore, so a
/// restored session starts with the same chat state as a rebuilt one. It
/// leaves the note ledger alone: a restore also installs the fold as history
/// ([`NoteLedger::install_history`](crate::note_ledger::NoteLedger::install_history)),
/// a rebuild doesn't.
/// - the permission state gains the fold's;
/// - the fast-path tail is seeded from the fold's highest order, so notes
///   that sort after it append instead of forcing another rebuild (a real
///   order, never the display order of a waiting message). A background
///   restore replays what the poll dropped before the session existed right
///   after this (see `Dave::drain_session_restore`), so the tail has no gap
///   behind it;
/// - the turn's tracked rows are re-indexed against the new chat
///   ([`ChatSession::replace_chat`](session::ChatSession::replace_chat)),
///   since a background subagent outlives its turn and finds its row there;
/// - the finished turns' spans are the fold's, from their markers, since they
///   point at rows of the chat they came with;
/// - in-memory permission decisions the fold can't know yet are laid over
///   it: an auto-accept recorded this poll, its response not yet ingested,
///   would otherwise render as pending (and collapsed).
pub(crate) fn apply_loaded_chat(
    session: &mut session::ChatSession,
    loaded: session_loader::LoadedSession,
) {
    session.replace_chat(loaded.messages);
    session.set_turns(loaded.turns);

    let Some(agentic) = &mut session.agentic else {
        return;
    };
    agentic.tail_order = loaded.max_order;
    agentic.permissions.merge_loaded(loaded.permissions);

    for msg in session.chat.iter_mut() {
        let Message::PermissionRequest(req) = msg else {
            continue;
        };
        if let Some(&decision) = agentic.permissions.responded.get(&req.id) {
            if req.response.is_none() {
                req.response = Some(decision.response);
            }
            req.auto_accepted = decision.auto_accepted;
        }
    }
}

/// Handle a remote permission request from a kind-1988 conversation event.
///
/// Records the request note id, which a response links to, and returns the
/// perm id when this session's runtime allowlist covers the tool, for the
/// caller to auto-accept once the rest of the batch is processed (see
/// [`auto_accept_remote_request`]). The chat message itself is rendered by the
/// loader on the caller's rebuild (with the in-memory `responded` overlay), so
/// this never appends to chat.
fn handle_remote_permission_request(
    note: &nostrdb::Note,
    content: &str,
    agentic: &mut session::AgenticSessionData,
) -> Option<uuid::Uuid> {
    let content_json = serde_json::from_str::<serde_json::Value>(content).ok()?;
    let tool_name = content_json["tool_name"].as_str().unwrap_or("unknown");
    let tool_input = content_json
        .get("tool_input")
        .unwrap_or(&serde_json::Value::Null);
    let perm_id = session_events::get_tag_value(note, "perm-id")
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
        .unwrap_or_else(uuid::Uuid::new_v4);

    // Store the note ID for linking responses
    agentic
        .permissions
        .request_note_ids
        .insert(perm_id, *note.id());

    agentic
        .should_runtime_allow(tool_name, tool_input)
        .then_some(perm_id)
}

/// Auto-accept a remote request this session's runtime allowlist covers,
/// unless it already has a response.
///
/// The host publishes its own `permission_response{auto}` for a request its
/// allowlist covers, and the user's "Allow Always" usually grants the same
/// tool on both devices. Answering again would be harmless to the backend,
/// whose oneshot is already gone, but doubles the note on the wire and in
/// the fold.
///
/// Records the decision in memory, so the overlay renders it as allowed (and
/// expanded) before the response round-trips through ndb, then publishes it
/// the way a local auto-accept is ([`publish_auto_accept_response`]); the
/// host's private-sync Session fans it out so the remote backend sees it.
fn auto_accept_remote_request(
    session: &mut session::ChatSession,
    perm_id: uuid::Uuid,
    secret_key: Option<&[u8; 32]>,
    ndb: &nostrdb::Ndb,
) {
    let Some(agentic) = session.agentic.as_mut() else {
        return;
    };
    if agentic.permissions.responded.contains_key(&perm_id) {
        return;
    }
    tracing::info!("runtime allow: auto-accepting remote request {perm_id} for this session");
    agentic.permissions.responded.insert(
        perm_id,
        crate::messages::PermissionDecision {
            response: crate::messages::PermissionResponseType::Allowed,
            auto_accepted: true,
        },
    );
    if let Some(sk) = secret_key {
        publish_auto_accept_response(session, perm_id, ndb, sk);
    }
}

/// Handle a remote permission response from a kind-1988 event on a local
/// session: first-response-wins, so it resolves the request only while its
/// oneshot is still pending.
///
/// A winning response also shows the reply text it carries (a deny reason, a
/// question set's formatted answers) as a user row, as the fold renders the
/// same note. The local click paths push that row as they publish (see
/// `update::push_local_permission_reply`); a response another device issued
/// arrives only here.
pub(crate) fn handle_remote_permission_response(
    note: &nostrdb::Note,
    session: &mut session::ChatSession,
) {
    let Some(agentic) = &mut session.agentic else {
        return;
    };
    let Some(perm_id_str) = session_events::get_tag_value(note, "perm-id") else {
        tracing::warn!("permission_response event missing perm-id tag");
        return;
    };
    let Ok(perm_id) = uuid::Uuid::parse_str(perm_id_str) else {
        tracing::warn!("invalid perm-id UUID: {}", perm_id_str);
        return;
    };

    let decoded = session_events::decode_permission_response(note.content());
    let message = decoded.message;
    let cancel_turn = decoded.cancel_turn;
    let allowed = decoded.response_type == crate::messages::PermissionResponseType::Allowed;

    let response = if allowed {
        PermissionResponse::Allow {
            message: message.clone(),
        }
    } else if cancel_turn {
        PermissionResponse::Cancel {
            reason: message
                .clone()
                .unwrap_or_else(|| messages::DEFAULT_REMOTE_EXIT_REASON.to_string()),
        }
    } else {
        PermissionResponse::Deny {
            reason: message
                .clone()
                .unwrap_or_else(|| messages::DEFAULT_REMOTE_DENY_REASON.to_string()),
        }
    };
    // Through the tracker, so a waiter that reads its answer on the host's
    // pass (the native tool loop) is woken. A request no longer pending was
    // already answered (first response wins), so this one changes nothing.
    if !agentic.permissions.answer(perm_id, response) {
        return;
    }
    session.insert_permission_reply(message.as_deref());
    for msg in session.chat.iter_mut() {
        if let Message::PermissionRequest(req) = msg {
            if req.id == perm_id {
                req.response = Some(decoded.response_type);
                req.auto_accepted = decoded.auto_accepted;
                break;
            }
        }
    }
    tracing::info!(
        "remote permission response for {}: {}",
        perm_id,
        if allowed { "allowed" } else { "denied" }
    );
}

/// Handle a remote set-issue command (see
/// [`build_set_issue_event`](session_events::build_set_issue_event)) on a
/// local session: link it to the issue the command names, or clear its link.
///
/// Needs no backend — the issue lives only in the session's kind-31988 state —
/// so marking the session dirty is the whole apply: the next state publish
/// carries the new link to every reader. A command whose content doesn't decode
/// is ignored rather than read as a clear.
pub(crate) fn handle_remote_set_issue(note: &nostrdb::Note, session: &mut session::ChatSession) {
    let Some(issue_url) = session_events::decode_set_issue(note.content()) else {
        tracing::warn!("set_issue command with an undecodable payload");
        return;
    };
    tracing::info!(
        "remote command: link session {} to issue {:?}",
        session.id,
        issue_url,
    );
    session.details.issue_url = issue_url;
    session.state_dirty = true;
}

/// Handle a remote set-title command (see
/// [`build_set_title_event`](session_events::build_set_title_event)) on a
/// local session: rename it, or clear its name so it shows its derived title.
///
/// The same apply as a rename in the UI (`Dave::rename_session`): the name is
/// the sticky `custom_title`, which lives only in the session's kind-31988
/// state, so marking the session dirty publishes it. A command without a
/// `custom_title` tag is ignored rather than read as a clear.
pub(crate) fn handle_remote_set_title(note: &nostrdb::Note, session: &mut session::ChatSession) {
    let Some(title) = session_events::decode_set_title(note) else {
        tracing::warn!("set_title command without a custom_title tag");
        return;
    };
    tracing::info!(
        "remote command: rename session {} to {:?}",
        session.id,
        title
    );
    session.details.custom_title = title;
    session.state_dirty = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::BackendType;
    use crate::config::AiMode;
    use crate::publish::pns_ingest;
    use crate::session::SessionSource;
    use crate::session_events::{
        build_live_event, build_permission_request_event, LiveEventTags, ThreadingState,
    };
    use crate::tests::{test_config, test_secret_key};
    use nostrdb::{IngestMetadata, Ndb, Transaction};

    use std::path::PathBuf;

    use tempfile::TempDir;

    /// Outbound fan-out primitive (headway:dave/light-hobby-upgrade): a
    /// conversation note injected by the `agentium` CLI reaches only the local
    /// embedded relay, so the host re-broadcasts its *wrapping* PNS envelope to
    /// the account's private relays. This guards the mechanism that makes that
    /// possible — an unwrapped rumor resolves to its kind-1080 envelope note key,
    /// and that envelope is a non-rumor note that
    /// [`notedeck::fan_out_unseen_notes`] will actually publish (it skips the
    /// plaintext rumor via its `is_rumor` guard, so the inner note must not be
    /// what we fan out).
    #[tokio::test]
    async fn conversation_rumor_resolves_to_fannable_envelope() {
        let sk = test_secret_key();
        let mut threading = ThreadingState::new();
        let user_evt = build_live_event(
            "hello from the CLI",
            "user",
            "envelope-fanout-test",
            None,
            LiveEventTags::default(),
            &mut threading,
            &sk,
        )
        .unwrap();

        let tmp = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp.path().to_str().unwrap(), &test_config()).unwrap();
        // Register the account key so ndb's ingester unwraps the kind-1080
        // envelope into its inner rumor (mirrors how notedeck configures ndb).
        assert!(ndb.add_key(&sk), "ndb must accept the giftwrap key");

        // Ingest the PNS-wrapped note exactly as it arrives over a relay and wait
        // for the ingester to produce the inner rumor.
        let sub = ndb
            .subscribe(&[nostrdb::Filter::new()
                .kinds([session_events::AI_CONVERSATION_KIND as u64])
                .build()])
            .unwrap();
        pns_ingest(&ndb, &user_evt.note_json, &sk);
        let keys = ndb.wait_for_notes(sub, 1).await.unwrap();

        let txn = Transaction::new(&ndb).unwrap();
        let inner = ndb.get_note_by_key(&txn, keys[0]).unwrap();
        // The inner note is a rumor: fanning it out would leak plaintext, and
        // `fan_out_unseen_notes` deliberately skips it — which is exactly why the
        // fix fans out the envelope instead.
        assert!(inner.is_rumor(), "unwrapped conversation note is a rumor");
        assert_eq!(inner.content(), "hello from the CLI");

        // Resolve the wrapping envelope the fix collects and fans out.
        let gw_id = inner
            .rumor_giftwrap_id()
            .expect("rumor carries its giftwrap id");
        let gw_key = ndb
            .get_notekey_by_id(&txn, gw_id)
            .expect("wrapping envelope is in ndb");
        let envelope = ndb.get_note_by_key(&txn, gw_key).unwrap();
        assert_eq!(
            u64::from(envelope.kind()),
            nostrdb_net::pns::PNS_KIND as u64,
            "the resolved envelope is the kind-1080 PNS wrapper"
        );
        assert!(
            !envelope.is_rumor(),
            "the envelope is a real note fan_out_unseen_notes will publish"
        );
    }

    /// The poll fans out the envelope of a conversation note this host didn't
    /// publish, and not of one it did (headway:dave/found-logic-despair,
    /// headway:notedeck/cushion-audit-embark). The CLI's note is folded by a
    /// rebuild before the poll reaches it, which used to claim it, so the
    /// poll took it for the host's own: it was neither fanned out nor
    /// dispatched.
    #[tokio::test]
    async fn poll_fans_out_only_what_the_host_did_not_publish() {
        let mut test = crate::test_support::TestDave::new();
        test.subscribe_feed();
        let [sid] = test.add_sessions(["/tmp"], BackendType::Claude);
        let session_id = "fan-out-own";
        let (ndb, sk, author) = (test.ndb.clone(), test.sk, test.account);
        let session = test.dave.session_manager.get_mut(sid).unwrap();
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id(session_id.to_string());

        let sub = ndb
            .subscribe(&[nostrdb::Filter::new()
                .kinds([session_events::AI_CONVERSATION_KIND as u64])
                .build()])
            .unwrap();
        crate::publish::record_user_message(session, &ndb, Some(&sk), "own".into(), vec![]);
        let cli = build_live_event(
            "from the CLI",
            "user",
            session_id,
            None,
            LiveEventTags::default(),
            &mut ThreadingState::new(),
            &sk,
        )
        .unwrap();
        assert!(pns_ingest(&ndb, &cli.note_json, &sk));
        // Both notes: `wait_for_notes` returns on the first that lands.
        ndb.wait_for_all_notes_within(sub, 2, std::time::Duration::from_secs(5))
            .await
            .unwrap();

        {
            let txn = Transaction::new(&ndb).unwrap();
            rebuild_chat_from_fold(session, &ndb, &txn, &author);
        }
        assert!(
            session
                .agentic
                .as_ref()
                .unwrap()
                .ledger
                .delivered()
                .is_empty(),
            "the rebuild claims nothing"
        );

        let mut fan_out = Vec::new();
        let parts = test.parts();
        let dispatched = parts
            .dave
            .poll_remote_conversation_events(&parts.host, &mut fan_out);

        let envelope_of = |id: &[u8; 32]| {
            let txn = Transaction::new(&ndb).unwrap();
            let note = ndb.get_note_by_id(&txn, id).unwrap();
            ndb.get_notekey_by_id(&txn, note.rumor_giftwrap_id().unwrap())
                .unwrap()
        };
        assert_eq!(fan_out, [envelope_of(&cli.note_id)], "only the CLI's note");
        assert_eq!(dispatched.len(), 1, "and the poll dispatches it");
        assert_eq!(dispatched[0].text, "from the CLI");
    }

    /// The selected account's pubkey alongside the author pubkeys of every
    /// note the shared conversation subscription matched.
    struct ConversationSubAuthors {
        account: [u8; 32],
        matched: Vec<[u8; 32]>,
    }

    async fn conversation_subscription_author_pubkeys() -> ConversationSubAuthors {
        let account = nostrdb_net::FullKeypair::generate();
        let other_account = nostrdb_net::FullKeypair::generate();
        let account_pubkey = *account.pubkey.bytes();
        let session_id_str = "same-d-live-scope";
        let mut account_threading = ThreadingState::new();
        let mut other_threading = ThreadingState::new();

        let account_event = build_live_event(
            "account event",
            "user",
            session_id_str,
            None,
            LiveEventTags::default(),
            &mut account_threading,
            &account.secret_key.secret_bytes(),
        )
        .expect("account live event");
        let other_event = build_live_event(
            "other event",
            "user",
            session_id_str,
            None,
            LiveEventTags::default(),
            &mut other_threading,
            &other_account.secret_key.secret_bytes(),
        )
        .expect("other live event");

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let sub =
            subscribe_conversation_events(&ndb, account.pubkey).expect("conversation subscription");

        ndb.process_event_with(
            &other_event.to_event_json(),
            IngestMetadata::new().client(true),
        )
        .expect("ingest other event");
        ndb.process_event_with(
            &account_event.to_event_json(),
            IngestMetadata::new().client(true),
        )
        .expect("ingest account event");

        let mut keys = ndb
            .wait_for_notes(sub, 1)
            .await
            .expect("subscription notes");
        keys.extend(ndb.poll_for_notes(sub, 16));
        let txn = Transaction::new(&ndb).expect("txn");
        let pubkeys = keys
            .iter()
            .map(|key| *ndb.get_note_by_key(&txn, *key).expect("note").pubkey())
            .collect();
        ConversationSubAuthors {
            account: account_pubkey,
            matched: pubkeys,
        }
    }

    #[tokio::test]
    async fn conversation_subscription_filters_selected_account_author() {
        let authors = conversation_subscription_author_pubkeys().await;

        assert_eq!(
            authors.matched,
            vec![authors.account],
            "same-d events from another account must not match the conversation subscription"
        );
    }

    /// Every `Message::Assistant` body in a chat, in order — for asserting the
    /// rebuilt remote transcript's ordering by content.
    fn assistant_texts(chat: &[Message]) -> Vec<&str> {
        chat.iter()
            .filter_map(|m| match m {
                Message::Assistant(a) => Some(a.text()),
                _ => None,
            })
            .collect()
    }

    /// Integration test for the remote conversation display path: events
    /// ingested out of order into ndb produce a correctly ordered chat after
    /// the loader-driven rebuild (`rebuild_chat_from_fold`), the single ordering
    /// source `poll_remote_conversation_events` uses.
    #[tokio::test]
    async fn test_process_conversation_notes_ordering() {
        let sk = test_secret_key();
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&sk)
            .unwrap()
            .pubkey;
        let mut threading = ThreadingState::new();
        let session_id_str = "poll-ordering-test";

        // Build events: tool_call (seq=0), permission_request (seq=1), tool_result (seq=2).
        // The call and result share a tool id, so they fold into one row.
        let tool_call_evt = build_live_event(
            r#"{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}}"#,
            "tool_call",
            session_id_str,
            None,
            LiveEventTags {
                tool_id: Some("toolu_1"),
                tool_name: Some("Bash"),
                ..Default::default()
            },
            &mut threading,
            &sk,
        )
        .unwrap();

        let perm_id = uuid::Uuid::new_v4();
        let perm_evt = build_permission_request_event(
            &perm_id,
            "Bash",
            &serde_json::json!({"command": "rm -rf /tmp/test"}),
            session_id_str,
            &mut threading,
            &sk,
        )
        .unwrap();

        let tool_result_evt = build_live_event(
            "file1.txt\nfile2.txt",
            "tool_result",
            session_id_str,
            None,
            LiveEventTags {
                tool_id: Some("toolu_1"),
                tool_name: Some("Bash"),
                ..Default::default()
            },
            &mut threading,
            &sk,
        )
        .unwrap();

        // Set up ndb
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();

        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();

        // Ingest in REVERSED order to simulate out-of-order relay delivery
        for event in [&tool_result_evt, &perm_evt, &tool_call_evt] {
            let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
            ndb.process_event_with(&event.to_event_json(), IngestMetadata::new().client(true))
                .expect("ingest failed");
            let _keys = ndb.wait_for_notes(sub, 1).await.unwrap();
        }

        // Create a remote agentic session whose event identity matches the
        // events' `d`-tag, so the rebuild loader can find them.
        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Claude,
        );
        session.source = SessionSource::Remote;
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id(session_id_str.to_string());

        // First poll: process the batch (side effects + rebuild flag), then
        // rebuild the chat from ndb exactly as the caller does.
        {
            let txn = Transaction::new(&ndb).unwrap();
            let results = ndb.query(&txn, std::slice::from_ref(&filter), 128).unwrap();
            let notes: Vec<_> = results
                .iter()
                .filter_map(|qr| ndb.get_note_by_key(&txn, qr.note_key).ok())
                .collect();
            assert_eq!(notes.len(), 3, "should have 3 events in ndb");

            // Remote sessions never hit `append_token`, so last_activity must be
            // driven off the newest ingested note's wall-clock `created_at`.
            let newest_created_at = notes.iter().map(|n| n.created_at()).max();
            assert_eq!(session.last_activity, None, "starts unset");

            let result = process_conversation_notes(
                notes,
                &mut session,
                1,
                true, // is_remote
                Some(&sk),
                &ndb,
            );

            assert!(result.remote_user_messages.is_empty());
            assert!(
                result.rebuild_chat,
                "a batch of new displayable notes must request a rebuild"
            );
            assert_eq!(
                session.last_activity, newest_created_at,
                "last_activity should track the newest ingested note's created_at"
            );

            rebuild_chat_from_fold(&mut session, &ndb, &txn, &author);
        }

        // Assert correct ordering in the rebuilt chat. The tool_result arrived
        // first but still completes the tool_call's row, in the call's place.
        assert_eq!(
            session.chat.len(),
            2,
            "should have 2 chat messages, got {:?}",
            session.chat
        );
        assert!(
            matches!(&session.chat[0], Message::ToolResponse(_)),
            "chat[0] should be the tool_call's row, completed by its tool_result",
        );
        assert!(
            matches!(&session.chat[1], Message::PermissionRequest(_)),
            "chat[1] should be PermissionRequest",
        );

        // Verify permission request has correct tool name
        if let Message::PermissionRequest(req) = &session.chat[1] {
            assert_eq!(req.tool_name, "Bash");
            assert_eq!(req.id, perm_id);
        }

        // Second poll of the same events: all already seen, so no rebuild is
        // requested and the chat is unchanged (dedup).
        {
            let txn = Transaction::new(&ndb).unwrap();
            let results = ndb.query(&txn, &[filter], 128).unwrap();
            let notes: Vec<_> = results
                .iter()
                .filter_map(|qr| ndb.get_note_by_key(&txn, qr.note_key).ok())
                .collect();

            let result = process_conversation_notes(notes, &mut session, 1, true, Some(&sk), &ndb);
            assert!(
                !result.rebuild_chat,
                "already-seen notes must not request a rebuild"
            );
        }
        assert_eq!(
            session.chat.len(),
            2,
            "dedup should prevent duplicate messages"
        );
    }

    /// Fresh-machine regression (dave#pledge-grief-close): on a machine that
    /// rebuilt ndb from a negentropy backfill, a session's events arrive in
    /// arbitrary order across polls. An early-order event that backfills *after*
    /// the initial load must still land in its correct position.
    ///
    /// The old path appended live notes incrementally and relied on a
    /// `max_seen_order` detector to trigger a rebuild on inversion — but that
    /// detector was never seeded from the initial load, so on a fresh machine
    /// the first backfilled event that belonged mid-list was appended at the end
    /// and never noticed, leaving the chat permanently misordered. The single
    /// loader-driven rebuild path (`rebuild_chat_from_fold`) is order-independent by
    /// construction: `process_conversation_notes` never appends display for
    /// remote sessions, it only flags that a rebuild is needed.
    #[tokio::test]
    async fn fresh_machine_backfill_rebuilds_in_order() {
        let sk = test_secret_key();
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&sk)
            .unwrap()
            .pubkey;
        let mut threading = ThreadingState::new();
        let session_id_str = "backfill-test";

        // Authored order A < B < C (increasing seq, and non-decreasing ms).
        let mut mk = |text: &str| {
            build_live_event(
                text,
                "assistant",
                session_id_str,
                None,
                LiveEventTags::default(),
                &mut threading,
                &sk,
            )
            .unwrap()
        };
        let a = mk("A");
        let b = mk("B");
        let c = mk("C");

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();

        let ingest = |ndb: &Ndb, evt: &session_events::BuiltEvent| {
            let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
            ndb.process_event_with(&evt.to_event_json(), IngestMetadata::new().client(true))
                .expect("ingest failed");
            sub
        };

        // Initial backfill delivered only the middle and last events (A hasn't
        // arrived yet).
        for event in [&b, &c] {
            let sub = ingest(&ndb, event);
            let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
        }

        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Claude,
        );
        session.source = SessionSource::Remote;
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id(session_id_str.to_string());

        // Initial load populates the chat with what's present so far: [B, C].
        {
            let txn = Transaction::new(&ndb).unwrap();
            rebuild_chat_from_fold(&mut session, &ndb, &txn, &author);
        }
        assert_eq!(
            assistant_texts(&session.chat),
            vec!["B", "C"],
            "initial load has only the backfilled-so-far events"
        );

        // A backfills late; a subsequent poll delivers it on its own.
        {
            let sub = ingest(&ndb, &a);
            let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
        }
        {
            let txn = Transaction::new(&ndb).unwrap();
            let a_batch: Vec<_> = ndb
                .query(&txn, std::slice::from_ref(&filter), 128)
                .unwrap()
                .iter()
                .filter_map(|qr| ndb.get_note_by_key(&txn, qr.note_key).ok())
                .filter(|n| n.content() == "A")
                .collect();
            assert_eq!(a_batch.len(), 1, "the poll batch is just A");

            let result =
                process_conversation_notes(a_batch, &mut session, 1, true, Some(&sk), &ndb);
            assert!(
                result.rebuild_chat,
                "an out-of-order backfill note (before the tail) must take the \
                 slow path and request a rebuild"
            );
            // The out-of-order note is not appended (that would misorder); the
            // chat is left for the rebuild to fix.
            assert_eq!(
                assistant_texts(&session.chat),
                vec!["B", "C"],
                "an out-of-order note must not be appended"
            );
            rebuild_chat_from_fold(&mut session, &ndb, &txn, &author);
        }

        // A lands in its correct position despite arriving last.
        assert_eq!(
            assistant_texts(&session.chat),
            vec!["A", "B", "C"],
            "a backfilled early event must sort into place, not append at the end"
        );
    }

    /// Fast path: when a polled note sorts after everything already displayed
    /// (in-order delivery, the common case), it is appended directly — no
    /// rebuild — and the result matches a from-scratch loader rebuild. This is
    /// the O(batch) optimization over always reloading the whole chat.
    #[tokio::test]
    async fn in_order_note_appends_without_rebuild() {
        let sk = test_secret_key();
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&sk)
            .unwrap()
            .pubkey;
        let mut threading = ThreadingState::new();
        let session_id_str = "fast-path-test";

        let mut mk = |text: &str| {
            build_live_event(
                text,
                "assistant",
                session_id_str,
                None,
                LiveEventTags::default(),
                &mut threading,
                &sk,
            )
            .unwrap()
        };
        let a = mk("A");
        let b = mk("B");

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();
        let ingest = |ndb: &Ndb, evt: &session_events::BuiltEvent| {
            let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
            ndb.process_event_with(&evt.to_event_json(), IngestMetadata::new().client(true))
                .expect("ingest failed");
            sub
        };

        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Claude,
        );
        session.source = SessionSource::Remote;
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id(session_id_str.to_string());

        // Initial load with A only (seeds tail_order at A).
        {
            let sub = ingest(&ndb, &a);
            let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
            let txn = Transaction::new(&ndb).unwrap();
            rebuild_chat_from_fold(&mut session, &ndb, &txn, &author);
        }
        assert_eq!(assistant_texts(&session.chat), vec!["A"]);

        // B arrives in order; the poll appends it without asking for a rebuild.
        {
            let sub = ingest(&ndb, &b);
            let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
            let txn = Transaction::new(&ndb).unwrap();
            let batch: Vec<_> = ndb
                .query(&txn, std::slice::from_ref(&filter), 128)
                .unwrap()
                .iter()
                .filter_map(|qr| ndb.get_note_by_key(&txn, qr.note_key).ok())
                .filter(|n| n.content() == "B")
                .collect();
            let result = process_conversation_notes(batch, &mut session, 1, true, Some(&sk), &ndb);
            assert!(
                !result.rebuild_chat,
                "an in-order note must be appended, not trigger a rebuild"
            );
        }

        // Appended directly, and identical to what a full rebuild would produce.
        assert_eq!(assistant_texts(&session.chat), vec!["A", "B"]);
        let txn = Transaction::new(&ndb).unwrap();
        let rebuilt =
            session_loader::load_session_messages_for_author(&ndb, &txn, &author, session_id_str);
        assert_eq!(
            assistant_texts(&session.chat),
            assistant_texts(&rebuilt.messages),
            "the fast-path append must match a from-scratch rebuild"
        );
    }

    /// A remote observer follows a queued message through its turn: while a
    /// `queued` note or a dispatch marker is in the batch, or a queued row is
    /// still waiting in the chat, the fast path would misplace it, so the batch
    /// asks for a rebuild. Once the marker has placed it, appends are fast again.
    #[tokio::test]
    async fn queued_note_takes_the_rebuild_path_until_dispatched() {
        let sk = test_secret_key();
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&sk)
            .unwrap()
            .pubkey;
        let mut threading = ThreadingState::new();
        let session_id_str = "fast-path-queued";
        let mut mk = |text: &str, role: &str, tags: LiveEventTags<'_>| {
            build_live_event(text, role, session_id_str, None, tags, &mut threading, &sk).unwrap()
        };
        let first = mk("first", "user", LiveEventTags::default());
        let queued = LiveEventTags {
            queued: true,
            ..Default::default()
        };
        let second = mk("second", "user", queued);
        let reply = mk("reply to first", "assistant", LiveEventTags::default());
        let marker = mk(
            "",
            session_events::DISPATCHED_ROLE,
            LiveEventTags {
                refs: Some(&second.note_id),
                ..Default::default()
            },
        );
        let answer = mk("reply to second", "assistant", LiveEventTags::default());

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();

        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Claude,
        );
        session.source = SessionSource::Remote;
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id(session_id_str.to_string());

        // Ingest one note, hand it to the poll as its own batch, and rebuild
        // when asked. Returns whether the batch asked.
        let mut deliver = async |session: &mut session::ChatSession,
                                 evt: &session_events::BuiltEvent| {
            let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
            ndb.process_event_with(&evt.to_event_json(), IngestMetadata::new().client(true))
                .expect("ingest failed");
            let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
            let txn = Transaction::new(&ndb).unwrap();
            let batch = vec![ndb.get_note_by_id(&txn, &evt.note_id).unwrap()];
            let result = process_conversation_notes(batch, session, 1, true, Some(&sk), &ndb);
            if result.rebuild_chat {
                rebuild_chat_from_fold(session, &ndb, &txn, &author);
            }
            result.rebuild_chat
        };
        let texts = |chat: &[Message]| -> Vec<String> {
            session_loader::view_signature(chat)
                .into_iter()
                .map(|row| format!("{row:?}"))
                .collect()
        };

        {
            let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
            ndb.process_event_with(&first.to_event_json(), IngestMetadata::new().client(true))
                .expect("ingest failed");
            let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
            let txn = Transaction::new(&ndb).unwrap();
            rebuild_chat_from_fold(&mut session, &ndb, &txn, &author);
        }

        assert!(
            deliver(&mut session, &second).await,
            "a queued note rebuilds"
        );
        assert!(
            deliver(&mut session, &reply).await,
            "a note arriving while a queued row waits rebuilds"
        );
        assert_eq!(
            user_texts_and_queued(&session.chat),
            [
                UserRow {
                    text: "first",
                    queued: false
                },
                UserRow {
                    text: "second",
                    queued: true
                },
            ],
            "the reply sorts before the waiting message: {:?}",
            texts(&session.chat)
        );
        assert!(matches!(&session.chat[1], Message::Assistant(_)));

        assert!(deliver(&mut session, &marker).await, "a marker rebuilds");
        assert_eq!(
            user_texts_and_queued(&session.chat),
            [
                UserRow {
                    text: "first",
                    queued: false
                },
                UserRow {
                    text: "second",
                    queued: false
                },
            ],
        );

        assert!(
            !deliver(&mut session, &answer).await,
            "with nothing queued, an in-order note appends"
        );
        let txn = Transaction::new(&ndb).unwrap();
        let rebuilt =
            session_loader::load_session_messages_for_author(&ndb, &txn, &author, session_id_str);
        assert_eq!(texts(&session.chat), texts(&rebuilt.messages));
        assert_eq!(session.chat.len(), 4, "{:?}", texts(&session.chat));
    }

    /// A remote user message that reaches a host mid-turn queues like a local
    /// send: the host records its note id, and dispatching it publishes the
    /// marker that places it for every fold.
    #[tokio::test]
    async fn remote_user_message_mid_turn_gets_a_dispatch_marker() {
        let sk = test_secret_key();
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&sk)
            .unwrap()
            .pubkey;
        let session_id_str = "host-remote-queued";
        let mut threading = ThreadingState::new();
        let remote = build_live_event(
            "from my phone",
            "user",
            session_id_str,
            None,
            LiveEventTags::default(),
            &mut threading,
            &sk,
        )
        .unwrap();

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();
        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Claude,
        );
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id(session_id_str.to_string());
        session.chat.push(Message::User("first".into()));
        session.mark_dispatched();

        {
            let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
            ndb.process_event_with(&remote.to_event_json(), IngestMetadata::new().client(true))
                .expect("ingest failed");
            let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
            let txn = Transaction::new(&ndb).unwrap();
            let batch = vec![ndb.get_note_by_id(&txn, &remote.note_id).unwrap()];
            process_conversation_notes(batch, &mut session, 1, false, Some(&sk), &ndb);
        }
        let Some(Message::User(user)) = session.chat.last() else {
            panic!("the remote message is appended: {:?}", session.chat);
        };
        assert!(user.queued, "it waits for the running turn");
        assert_eq!(user.note_id, Some(remote.note_id));

        // The marker is PNS-wrapped, so ndb needs the key to index it.
        assert!(ndb.add_key(&sk));
        let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
        session.dispatch_state.stream_ended();
        crate::publish::record_dispatch(&mut session, &ndb, Some(&sk));
        assert!(matches!(session.chat.last(), Some(Message::User(u)) if !u.queued));
        let _ = ndb.wait_for_notes(sub, 1).await.unwrap();

        let txn = Transaction::new(&ndb).unwrap();
        let markers = ndb
            .query(
                &txn,
                &[nostrdb::Filter::new()
                    .kinds([session_events::AI_CONVERSATION_KIND as u64])
                    .authors([author.bytes()])
                    .build()],
                16,
            )
            .unwrap()
            .into_iter()
            .filter_map(|qr| ndb.get_note_by_key(&txn, qr.note_key).ok())
            .filter(|note| {
                session_events::get_tag_value(note, "role") == Some(session_events::DISPATCHED_ROLE)
            })
            .map(|note| session_events::referenced_note_id(&note).copied())
            .collect::<Vec<_>>();
        assert_eq!(markers, [Some(remote.note_id)], "one marker, for that note");
    }

    /// A message another session sent (`agentium send` from inside it)
    /// reaches a local session naming its sender, so the chat can show who it
    /// came from; the remote fold's half is the shared renderer's, tested in
    /// agentium-core.
    #[tokio::test]
    async fn remote_user_message_from_a_session_names_its_sender() {
        let sk = test_secret_key();
        let session_id_str = "host-from-session";
        let sender = "agentium:loud-review-oyster";
        let remote = build_live_event(
            "your result is in",
            "user",
            session_id_str,
            None,
            LiveEventTags {
                from_session: Some(sender),
                ..Default::default()
            },
            &mut ThreadingState::new(),
            &sk,
        )
        .unwrap();

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();
        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Claude,
        );
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id(session_id_str.to_string());

        let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
        ndb.process_event_with(&remote.to_event_json(), IngestMetadata::new().client(true))
            .expect("ingest failed");
        let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
        let txn = Transaction::new(&ndb).unwrap();
        let batch = vec![ndb.get_note_by_id(&txn, &remote.note_id).unwrap()];
        process_conversation_notes(batch, &mut session, 1, false, Some(&sk), &ndb);

        let Some(Message::User(user)) = session.chat.last() else {
            panic!("the remote message is appended: {:?}", session.chat);
        };
        assert_eq!(user.from_session.as_deref(), Some(sender));
    }

    /// A user row, as [`user_texts_and_queued`] reads it.
    #[derive(Debug, PartialEq)]
    struct UserRow<'a> {
        /// The row's text.
        text: &'a str,
        /// Whether it is still queued.
        queued: bool,
    }

    /// Each user row's text and whether it is still queued.
    fn user_texts_and_queued(chat: &[Message]) -> Vec<UserRow<'_>> {
        chat.iter()
            .filter_map(|m| match m {
                Message::User(user) => Some(UserRow {
                    text: user.as_str(),
                    queued: user.queued,
                }),
                _ => None,
            })
            .collect()
    }

    /// `system`, `todo` and `error` notes that arrive in order append on the
    /// remote fast path (no rebuild) as the same rows a from-scratch rebuild
    /// shows.
    #[tokio::test]
    async fn notice_roles_append_on_the_fast_path() {
        let sk = test_secret_key();
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&sk)
            .unwrap()
            .pubkey;
        let mut threading = ThreadingState::new();
        let session_id_str = "fast-path-notices";
        let mut mk = |text: &str, role: &str| {
            build_live_event(
                text,
                role,
                session_id_str,
                None,
                LiveEventTags::default(),
                &mut threading,
                &sk,
            )
            .unwrap()
        };
        let first = mk("A", "assistant");
        let notices = [
            mk("cwd set", "system"),
            mk(r#"{"todos":[]}"#, "todo"),
            mk("rate limited", "error"),
        ];

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();
        let ingest = |ndb: &Ndb, evt: &session_events::BuiltEvent| {
            let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
            ndb.process_event_with(&evt.to_event_json(), IngestMetadata::new().client(true))
                .expect("ingest failed");
            sub
        };

        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Claude,
        );
        session.source = SessionSource::Remote;
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id(session_id_str.to_string());

        {
            let sub = ingest(&ndb, &first);
            let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
            let txn = Transaction::new(&ndb).unwrap();
            rebuild_chat_from_fold(&mut session, &ndb, &txn, &author);
        }

        {
            for notice in &notices {
                let sub = ingest(&ndb, notice);
                let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
            }
            let txn = Transaction::new(&ndb).unwrap();
            let mut batch: Vec<_> = ndb
                .query(&txn, std::slice::from_ref(&filter), 128)
                .unwrap()
                .iter()
                .filter_map(|qr| ndb.get_note_by_key(&txn, qr.note_key).ok())
                .filter(|n| n.content() != "A")
                .collect();
            batch.sort_by_key(session_loader::EventOrder::from_note);
            let result = process_conversation_notes(batch, &mut session, 1, true, Some(&sk), &ndb);
            assert!(!result.rebuild_chat, "in-order notices must append");
        }

        assert_eq!(session.chat.len(), 4, "{:?}", session.chat);
        let txn = Transaction::new(&ndb).unwrap();
        let rebuilt =
            session_loader::load_session_messages_for_author(&ndb, &txn, &author, session_id_str);
        assert_eq!(
            session_loader::view_signature(&session.chat),
            session_loader::view_signature(&rebuilt.messages),
            "the fast-path append must match a from-scratch rebuild"
        );
    }

    /// A remote observer sees a subagent as ONE row: its spawn note appends a
    /// running row, and the in-order completion note folds into that row on
    /// the fast path (no rebuild, no second row) — matching what a
    /// from-scratch loader rebuild produces (headway:dave/good-note-salute).
    #[tokio::test]
    async fn remote_subagent_completion_folds_into_its_row() {
        use crate::messages::{SubagentInfo, SubagentStatus};

        let sk = test_secret_key();
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&sk)
            .unwrap()
            .pubkey;
        let mut threading = ThreadingState::new();
        let session_id_str = "remote-subagent-test";

        let first = build_live_event(
            "working on it",
            "assistant",
            session_id_str,
            None,
            LiveEventTags::default(),
            &mut threading,
            &sk,
        )
        .unwrap();
        let mut info = SubagentInfo::running("toolu_sub", "Survey the crate", "Explore");
        let spawned =
            session_events::build_subagent_event(&info, session_id_str, &mut threading, &sk)
                .unwrap();
        info.status = SubagentStatus::Completed;
        info.output = "three modules".to_string();
        let completed =
            session_events::build_subagent_event(&info, session_id_str, &mut threading, &sk)
                .unwrap();

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();

        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Claude,
        );
        session.source = SessionSource::Remote;
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id(session_id_str.to_string());

        // Seed the tail with the assistant note, then poll each subagent note
        // in order, the way `poll_remote_conversation_events` would.
        for (i, evt) in [&first, &spawned, &completed].into_iter().enumerate() {
            let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
            ndb.process_event_with(&evt.to_event_json(), IngestMetadata::new().client(true))
                .expect("ingest failed");
            let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
            let txn = Transaction::new(&ndb).unwrap();
            if i == 0 {
                rebuild_chat_from_fold(&mut session, &ndb, &txn, &author);
                continue;
            }
            let note = ndb.get_note_by_id(&txn, &evt.note_id).unwrap();
            let result =
                process_conversation_notes(vec![note], &mut session, 1, true, Some(&sk), &ndb);
            assert!(
                !result.rebuild_chat,
                "an in-order subagent note must append/fold, not rebuild"
            );
        }

        let subagents = |chat: &[Message]| -> Vec<(String, SubagentStatus, String)> {
            chat.iter()
                .filter_map(|m| match m {
                    Message::Subagent(s) => Some((s.task_id.clone(), s.status, s.output.clone())),
                    _ => None,
                })
                .collect()
        };
        let expected = vec![(
            "toolu_sub".to_string(),
            SubagentStatus::Completed,
            "three modules".to_string(),
        )];
        assert_eq!(subagents(&session.chat), expected, "one row, final status");
        assert_eq!(session.chat.len(), 2, "assistant row + one subagent row");

        let txn = Transaction::new(&ndb).unwrap();
        let rebuilt =
            session_loader::load_session_messages_for_author(&ndb, &txn, &author, session_id_str);
        assert_eq!(
            subagents(&rebuilt.messages),
            expected,
            "the live fold must match a from-scratch rebuild"
        );
    }

    /// Every user and assistant row's text, in chat order.
    fn chat_texts(chat: &[Message]) -> Vec<&str> {
        chat.iter()
            .filter_map(|m| match m {
                Message::User(user) => Some(user.as_str()),
                Message::Assistant(a) => Some(a.text()),
                _ => None,
            })
            .collect()
    }

    /// Where the stored conversation note whose content is `text` is, and its
    /// id.
    fn stored(ndb: &Ndb, text: &str) -> Delivered {
        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();
        let txn = Transaction::new(ndb).unwrap();
        let notes: Vec<_> = ndb
            .query(&txn, std::slice::from_ref(&filter), 128)
            .unwrap()
            .iter()
            .filter_map(|qr| ndb.get_note_by_key(&txn, qr.note_key).ok())
            .filter(|n| n.content() == text)
            .filter_map(|n| Delivered::of(&n))
            .collect();
        assert_eq!(notes.len(), 1, "exactly one {text:?} note is stored");
        notes[0]
    }

    /// Hand the session the stored conversation note whose content is `text`
    /// through the poll, and rebuild when the batch asks for it, as
    /// `poll_remote_conversation_events` does, after settling the session's
    /// publishes as the frame does first. Returns whether it rebuilt.
    fn deliver(
        ndb: &Ndb,
        session: &mut session::ChatSession,
        sk: &[u8; 32],
        author: &nostrdb_net::Pubkey,
        text: &str,
    ) -> bool {
        if let Some(agentic) = session.agentic.as_mut() {
            agentic.ledger.settle(ndb, std::time::Instant::now());
        }
        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();
        let txn = Transaction::new(ndb).unwrap();
        let batch: Vec<_> = ndb
            .query(&txn, std::slice::from_ref(&filter), 128)
            .unwrap()
            .iter()
            .filter_map(|qr| ndb.get_note_by_key(&txn, qr.note_key).ok())
            .filter(|n| n.content() == text)
            .collect();
        assert_eq!(batch.len(), 1, "exactly one {text:?} note is stored");
        let result = process_conversation_notes(batch, session, 1, true, Some(sk), ndb);
        if result.rebuild_chat {
            rebuild_chat_from_fold(session, ndb, &txn, author);
        }
        result.rebuild_chat
    }

    /// What [`remote_session_behind_an_early_note`] sets up.
    struct BehindEarlyNote {
        /// The remote session, showing `A`.
        session: session::ChatSession,
        /// `H`, built but not stored.
        early: session_events::BuiltEvent,
    }

    /// A remote session with the host's assistant note `A` shown, and `H`, a
    /// host note stamped before it, built but not stored: once stored and
    /// delivered, `H` sorts before the tail and forces a rebuild.
    async fn remote_session_behind_an_early_note(ndb: &Ndb, session_id: &str) -> BehindEarlyNote {
        let sk = test_secret_key();
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&sk)
            .unwrap()
            .pubkey;
        let mut threading = ThreadingState::new();
        let mut host = |text: &str| {
            build_live_event(
                text,
                "assistant",
                session_id,
                None,
                LiveEventTags::default(),
                &mut threading,
                &sk,
            )
            .unwrap()
        };
        let h = host("H");
        let a = host("A");

        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Claude,
        );
        session.source = SessionSource::Remote;
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id(session_id.to_string());

        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();
        let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
        ndb.process_event_with(&a.to_event_json(), IngestMetadata::new().client(true))
            .unwrap();
        let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
        assert!(deliver(ndb, &mut session, &sk, &author, "A"));
        assert_eq!(chat_texts(&session.chat), ["A"]);
        BehindEarlyNote { session, early: h }
    }

    /// A set-issue command from another device (the `agentium link` CLI) links
    /// a local session to its card and marks it dirty, so the next state
    /// publish carries the link; a clear command unlinks it the same way.
    #[tokio::test]
    async fn remote_set_issue_links_and_clears_a_local_session() {
        let sk = test_secret_key();
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();

        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Claude,
        );
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id("set-issue".to_string());
        session.state_dirty = false;

        let mut threading = ThreadingState::new();
        let link = session_events::build_set_issue_event(
            Some("headway:gamedev/wall-harsh-hip"),
            "set-issue",
            &mut threading,
            &sk,
        )
        .unwrap();
        let clear =
            session_events::build_set_issue_event(None, "set-issue", &mut threading, &sk).unwrap();
        let apply = |evt: &session_events::BuiltEvent, session: &mut session::ChatSession| {
            let txn = Transaction::new(&ndb).unwrap();
            let note = ndb.get_note_by_id(&txn, &evt.note_id).unwrap();
            handle_remote_set_issue(&note, session);
        };

        store(&ndb, &link).await;
        apply(&link, &mut session);
        assert_eq!(
            session.details.issue_url.as_deref(),
            Some("headway:gamedev/wall-harsh-hip")
        );
        assert!(session.state_dirty, "the link must be republished");

        session.state_dirty = false;
        store(&ndb, &clear).await;
        apply(&clear, &mut session);
        assert_eq!(session.details.issue_url, None);
        assert!(session.state_dirty, "the clear must be republished");
    }

    /// A set-title command from another device (the `agentium rename` CLI)
    /// renames a local session and marks it dirty, so the next state publish
    /// carries the name; a clear command drops the name the same way.
    #[tokio::test]
    async fn remote_set_title_renames_and_clears_a_local_session() {
        let sk = test_secret_key();
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();

        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Claude,
        );
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id("set-title".to_string());
        session.state_dirty = false;

        let mut threading = ThreadingState::new();
        let rename = session_events::build_set_title_event(
            Some("headway:dave/wall-harsh-hip"),
            "set-title",
            &mut threading,
            &sk,
        )
        .unwrap();
        let clear =
            session_events::build_set_title_event(None, "set-title", &mut threading, &sk).unwrap();
        let apply = |evt: &session_events::BuiltEvent, session: &mut session::ChatSession| {
            let txn = Transaction::new(&ndb).unwrap();
            let note = ndb.get_note_by_id(&txn, &evt.note_id).unwrap();
            handle_remote_set_title(&note, session);
        };

        store(&ndb, &rename).await;
        apply(&rename, &mut session);
        assert_eq!(
            session.details.custom_title.as_deref(),
            Some("headway:dave/wall-harsh-hip")
        );
        assert!(session.state_dirty, "the rename must be republished");

        session.state_dirty = false;
        store(&ndb, &clear).await;
        apply(&clear, &mut session);
        assert_eq!(session.details.custom_title, None);
        assert!(session.state_dirty, "the clear must be republished");
    }

    /// Store `evt` and wait until nostrdb has it.
    async fn store(ndb: &Ndb, evt: &session_events::BuiltEvent) {
        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();
        let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
        ndb.process_event_with(&evt.to_event_json(), IngestMetadata::new().client(true))
            .unwrap();
        let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
    }

    /// A controller's send on a remote session is recorded as own when it is
    /// built. If the poll delivers an earlier-stored host note that forces a
    /// rebuild before the send comes back through it, the rebuild still folds
    /// the send (headway:dave/pledge-pilot-bind): capping it out left it
    /// hidden, since its arrival is skipped as own and asks for no rebuild.
    ///
    /// Folding it claims nothing (headway:notedeck/cushion-audit-embark): the
    /// send stays undelivered and the cap stays at `H` until the poll hands
    /// the send over.
    #[tokio::test]
    async fn capped_rebuild_keeps_an_unpolled_own_send() {
        let sk = test_secret_key();
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&sk)
            .unwrap()
            .pubkey;
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        assert!(ndb.add_key(&sk), "ndb must accept the PNS key");
        let BehindEarlyNote {
            mut session,
            early: h,
        } = remote_session_behind_an_early_note(&ndb, "own-send-cap").await;

        // H is stored, then the controller sends M: stored after H.
        store(&ndb, &h).await;
        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();
        let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
        crate::publish::record_user_message(&mut session, &ndb, Some(&sk), "M".into(), vec![]);
        let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
        assert_eq!(chat_texts(&session.chat), ["A", "M"]);

        // Only H comes through the poll; it sorts before A, so the chat is
        // rebuilt through H's key. M must survive it.
        assert!(deliver(&ndb, &mut session, &sk, &author, "H"));
        assert_eq!(chat_texts(&session.chat), ["H", "A", "M"]);

        let key_of = |text: &str| stored(&ndb, text).key;
        let m = stored(&ndb, "M");
        let ledger = &session.agentic.as_ref().unwrap().ledger;
        assert!(ledger.is_own(m), "M is own");
        assert!(
            !ledger.delivered().contains(&m.key),
            "the rebuild folded M without claiming it"
        );
        assert_eq!(ledger.through(), Some(key_of("H")), "nor moving the cap");

        // M comes through: already shown, so no rebuild and no second row.
        assert!(!deliver(&ndb, &mut session, &sk, &author, "M"));
        assert_eq!(chat_texts(&session.chat), ["H", "A", "M"]);
        let ledger = &session.agentic.as_ref().unwrap().ledger;
        assert!(ledger.delivered().contains(&m.key));
        assert_eq!(ledger.through(), Some(key_of("M")), "its delivery does");

        let txn = Transaction::new(&ndb).unwrap();
        let fold =
            session_loader::load_session_messages_for_author(&ndb, &txn, &author, "own-send-cap");
        assert_eq!(chat_texts(&session.chat), chat_texts(&fold.messages));
    }

    /// An own send nostrdb hasn't stored when a rebuild runs can't be folded.
    /// The rebuild records it as unshown, so the poll shows it when it arrives
    /// rather than skipping it as own.
    #[tokio::test]
    async fn rebuild_leaves_an_unstored_own_send_to_the_poll() {
        let sk = test_secret_key();
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&sk)
            .unwrap()
            .pubkey;
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        let session_id = "own-send-unstored";
        let BehindEarlyNote {
            mut session,
            early: h,
        } = remote_session_behind_an_early_note(&ndb, session_id).await;

        // The send as `ingest_remote_user_message` records it, with the note
        // still on its way into nostrdb.
        let m = build_live_event(
            "M",
            "user",
            session_id,
            None,
            LiveEventTags::default(),
            &mut ThreadingState::new(),
            &sk,
        )
        .unwrap();
        session.chat.push(Message::User(messages::UserMessage {
            note_id: Some(m.note_id),
            ..messages::UserMessage::from("M")
        }));
        session
            .agentic
            .as_mut()
            .unwrap()
            .record_self_note(m.note_id, None);

        store(&ndb, &h).await;
        assert!(deliver(&ndb, &mut session, &sk, &author, "H"));
        assert_eq!(
            chat_texts(&session.chat),
            ["H", "A"],
            "not stored: not folded"
        );

        store(&ndb, &m).await;
        deliver(&ndb, &mut session, &sk, &author, "M");
        assert_eq!(chat_texts(&session.chat), ["H", "A", "M"]);
    }

    /// A controller's send to a remote session that is working is queued
    /// (headway:dave/pottery-brother-tooth): before any dispatch marker exists
    /// it waits after the reply still streaming, on this device and in the
    /// fold every other one shows, rather than sitting inside that reply. The
    /// host's marker then puts it where the host dispatched it.
    #[tokio::test]
    async fn controller_send_to_a_working_session_waits_at_the_tail() {
        let sk = test_secret_key();
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&sk)
            .unwrap()
            .pubkey;
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        assert!(ndb.add_key(&sk), "ndb must accept the PNS key");
        let session_id = "controller-queued-send";
        let BehindEarlyNote { mut session, .. } =
            remote_session_behind_an_early_note(&ndb, session_id).await;
        session.agentic.as_mut().unwrap().remote_status =
            Some(crate::agent_status::AgentStatus::Working);
        session.update_status();

        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();
        let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
        crate::publish::record_user_message(&mut session, &ndb, Some(&sk), "M".into(), vec![]);
        let _ = ndb.wait_for_notes(sub, 1).await.unwrap();
        let Some(Message::User(sent)) = session.chat.last() else {
            panic!("the send is the last row");
        };
        assert!(sent.queued, "a send to a working session is queued");
        let m_id = sent.note_id.expect("the send has a note");

        // The host's reply keeps streaming, stamped after M. Its own clock
        // must read later than M's, so wait out the millisecond.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let mut threading = ThreadingState::new();
        let mut host = |text: &str, role: &str, tags: LiveEventTags<'_>| {
            build_live_event(text, role, session_id, None, tags, &mut threading, &sk).unwrap()
        };
        let b = host("B", "assistant", LiveEventTags::default());
        store(&ndb, &b).await;
        deliver(&ndb, &mut session, &sk, &author, "B");
        assert_eq!(chat_texts(&session.chat), ["A", "B", "M"]);

        let fold = |session: &session::ChatSession| {
            let txn = Transaction::new(&ndb).unwrap();
            let fold =
                session_loader::load_session_messages_for_author(&ndb, &txn, &author, session_id);
            assert_eq!(chat_texts(&session.chat), chat_texts(&fold.messages));
        };
        fold(&session);

        // The turn ends and the host dispatches M, then answers it.
        let marker = host(
            "",
            session_events::DISPATCHED_ROLE,
            LiveEventTags {
                refs: Some(&m_id),
                ..Default::default()
            },
        );
        store(&ndb, &marker).await;
        assert!(deliver(&ndb, &mut session, &sk, &author, ""));
        assert!(
            matches!(session.chat.last(), Some(Message::User(u)) if !u.queued),
            "dispatched: off the queue"
        );
        let c = host("C", "assistant", LiveEventTags::default());
        store(&ndb, &c).await;
        deliver(&ndb, &mut session, &sk, &author, "C");
        assert_eq!(chat_texts(&session.chat), ["A", "B", "M", "C"]);
        fold(&session);
    }

    /// A controller's send to an idle remote session starts the next turn
    /// straight away, so it isn't queued: an older host that publishes no
    /// dispatch marker would leave a queued note at the tail for good.
    #[tokio::test]
    async fn controller_send_to_an_idle_session_is_not_queued() {
        let sk = test_secret_key();
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        assert!(ndb.add_key(&sk), "ndb must accept the PNS key");
        let BehindEarlyNote { mut session, .. } =
            remote_session_behind_an_early_note(&ndb, "controller-idle").await;
        session.agentic.as_mut().unwrap().remote_status =
            Some(crate::agent_status::AgentStatus::Done);
        session.update_status();

        crate::publish::record_user_message(&mut session, &ndb, Some(&sk), "M".into(), vec![]);
        assert!(matches!(session.chat.last(), Some(Message::User(u)) if !u.queued));
    }

    /// A denied permission_response event must set PermissionResponseType::Denied
    /// on the matching chat PermissionRequest, not hardcode Allowed.
    ///
    /// This test processes events in two passes (simulating real polling):
    /// first the permission_request, then the permission_response. This
    /// ensures the response branch sees an existing pending request in chat.
    #[tokio::test]
    async fn test_permission_response_denied_is_decoded() {
        let sk = test_secret_key();
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&sk)
            .unwrap()
            .pubkey;
        let mut threading = ThreadingState::new();
        let session_id_str = "perm-deny-test";
        let perm_id = uuid::Uuid::new_v4();

        // 1) Build a permission_request event.
        let perm_req_evt = build_permission_request_event(
            &perm_id,
            "Bash",
            &serde_json::json!({"command": "rm -rf /"}),
            session_id_str,
            &mut threading,
            &sk,
        )
        .unwrap();

        // 2) Build a permission_response event with allowed=false (deny).
        let perm_resp_evt = session_events::build_permission_response_event(
            &perm_id,
            &[0u8; 32], // dummy request note id
            false,      // DENIED
            Some("too dangerous"),
            false,
            false, // not auto-accepted
            session_id_str,
            &mut threading,
            &sk,
        )
        .unwrap();

        // Set up ndb
        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();

        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();

        // Create a remote agentic session whose event identity matches the
        // events' `d`-tag so the rebuild loader can find them.
        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Remote,
        );
        session.source = SessionSource::Remote;
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id(session_id_str.to_string());

        // Pass 1: ingest and process only the permission_request, then rebuild
        // the chat from ndb so it holds a pending PermissionRequest
        // (response=None). The response is not in ndb yet.
        {
            let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
            ndb.process_event_with(
                &perm_req_evt.to_event_json(),
                IngestMetadata::new().client(true),
            )
            .expect("ingest failed");
            let _ = ndb.wait_for_notes(sub, 1).await.unwrap();

            let txn = Transaction::new(&ndb).unwrap();
            let results = ndb.query(&txn, std::slice::from_ref(&filter), 128).unwrap();
            let notes: Vec<_> = results
                .iter()
                .filter_map(|qr| ndb.get_note_by_key(&txn, qr.note_key).ok())
                .collect();
            assert_eq!(notes.len(), 1, "should have 1 permission_request");

            let result = process_conversation_notes(notes, &mut session, 1, true, Some(&sk), &ndb);
            assert!(
                result.rebuild_chat,
                "a permission_request must request a rebuild"
            );
            rebuild_chat_from_fold(&mut session, &ndb, &txn, &author);
        }

        // Verify the request is pending (response=None)
        let pending = session.chat.iter().find_map(|m| {
            if let Message::PermissionRequest(req) = m {
                Some(req.response)
            } else {
                None
            }
        });
        assert_eq!(
            pending,
            Some(None),
            "request should be pending before response"
        );

        // Pass 2: the denied response arrives on a later poll. It is
        // order-neutral, so `process_conversation_notes` marks the existing chat
        // request in place (no rebuild needed).
        {
            let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
            ndb.process_event_with(
                &perm_resp_evt.to_event_json(),
                IngestMetadata::new().client(true),
            )
            .expect("ingest failed");
            let _ = ndb.wait_for_notes(sub, 1).await.unwrap();

            let txn = Transaction::new(&ndb).unwrap();
            let results = ndb.query(&txn, &[filter], 128).unwrap();
            let notes: Vec<_> = results
                .iter()
                .filter_map(|qr| ndb.get_note_by_key(&txn, qr.note_key).ok())
                .collect();

            let _result = process_conversation_notes(notes, &mut session, 1, true, Some(&sk), &ndb);
        }

        // Find the PermissionRequest in chat and verify it was marked Denied
        let perm_msg = session
            .chat
            .iter()
            .find_map(|m| {
                if let Message::PermissionRequest(req) = m {
                    if req.id == perm_id {
                        Some(req)
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .expect("should have a PermissionRequest in chat");

        assert_eq!(
            perm_msg.response,
            Some(crate::messages::PermissionResponseType::Denied),
            "denied permission_response should set Denied, not Allowed"
        );
    }

    /// When both permission_request and permission_response arrive in the
    /// same batch, the response may sort before the request. Either way the
    /// row must show the stored decision, not Allowed.
    #[tokio::test]
    async fn test_permission_denied_single_batch() {
        let sk = test_secret_key();
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&sk)
            .unwrap()
            .pubkey;
        let mut threading = ThreadingState::new();
        let session_id_str = "perm-single-batch";
        let perm_id = uuid::Uuid::new_v4();

        let perm_req_evt = build_permission_request_event(
            &perm_id,
            "Bash",
            &serde_json::json!({"command": "rm -rf /"}),
            session_id_str,
            &mut threading,
            &sk,
        )
        .unwrap();

        let perm_resp_evt = session_events::build_permission_response_event(
            &perm_id,
            &[0u8; 32],
            false, // DENIED
            Some("too dangerous"),
            false,
            false, // not auto-accepted
            session_id_str,
            &mut threading,
            &sk,
        )
        .unwrap();

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();

        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();

        for event in [&perm_req_evt, &perm_resp_evt] {
            let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
            ndb.process_event_with(&event.to_event_json(), IngestMetadata::new().client(true))
                .expect("ingest failed");
            let _keys = ndb.wait_for_notes(sub, 1).await.unwrap();
        }

        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Remote,
        );
        session.source = SessionSource::Remote;
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id(session_id_str.to_string());

        // Process all events in one batch, then rebuild the chat from ndb.
        {
            let txn = Transaction::new(&ndb).unwrap();
            let results = ndb.query(&txn, &[filter], 128).unwrap();
            let notes: Vec<_> = results
                .iter()
                .filter_map(|qr| ndb.get_note_by_key(&txn, qr.note_key).ok())
                .collect();
            assert_eq!(notes.len(), 2);

            let _result = process_conversation_notes(notes, &mut session, 1, true, Some(&sk), &ndb);
            rebuild_chat_from_fold(&mut session, &ndb, &txn, &author);
        }

        // Find the PermissionRequest — regardless of processing order,
        // the denied response must be reflected.
        let perm_msg = session
            .chat
            .iter()
            .find_map(|m| {
                if let Message::PermissionRequest(req) = m {
                    if req.id == perm_id {
                        Some(req)
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .expect("should have a PermissionRequest in chat");

        assert_eq!(
            perm_msg.response,
            Some(crate::messages::PermissionResponseType::Denied),
            "single-batch denied response should not be marked Allowed"
        );
    }

    /// Regression: an auto-accepted remote permission must reconstruct as
    /// `auto_accepted` from ndb alone. The remote chat is rebuilt purely from the
    /// persisted event set (`rebuild_chat_from_fold`), so if the `"auto"` provenance
    /// isn't carried on the response event and reconstructed by the loader, the
    /// responded row starts collapsed on a fresh machine — the regression this
    /// test guards. No in-memory decision is seeded here; the flag must come
    /// entirely from persisted events.
    #[tokio::test]
    async fn test_auto_accepted_permission_survives_ndb_rebuild() {
        let sk = test_secret_key();
        let author = nostrdb_net::FullKeypair::from_secret_bytes(&sk)
            .unwrap()
            .pubkey;
        let mut threading = ThreadingState::new();
        let session_id_str = "perm-auto-rebuild";
        let perm_id = uuid::Uuid::new_v4();

        let perm_req_evt = build_permission_request_event(
            &perm_id,
            "Bash",
            &serde_json::json!({"command": "cargo test --all"}),
            session_id_str,
            &mut threading,
            &sk,
        )
        .unwrap();

        // An auto-accepted (runtime allowlist) allow response: allowed=true,
        // auto_accepted=true.
        let perm_resp_evt = session_events::build_permission_response_event(
            &perm_id,
            &perm_req_evt.note_id,
            true,  // allowed
            None,  // no message
            false, // not a turn interrupt
            true,  // AUTO-ACCEPTED
            session_id_str,
            &mut threading,
            &sk,
        )
        .unwrap();

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();

        let filter = nostrdb::Filter::new()
            .kinds([session_events::AI_CONVERSATION_KIND as u64])
            .build();

        for event in [&perm_req_evt, &perm_resp_evt] {
            let sub = ndb.subscribe(std::slice::from_ref(&filter)).unwrap();
            ndb.process_event_with(&event.to_event_json(), IngestMetadata::new().client(true))
                .expect("ingest failed");
            let _keys = ndb.wait_for_notes(sub, 1).await.unwrap();
        }

        // Fresh remote session — nothing in memory, mimicking a newly-synced
        // machine whose chat is reconstructed purely from ndb.
        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Remote,
        );
        session.source = SessionSource::Remote;
        session
            .agentic
            .as_mut()
            .unwrap()
            .set_event_id(session_id_str.to_string());

        {
            let txn = Transaction::new(&ndb).unwrap();
            rebuild_chat_from_fold(&mut session, &ndb, &txn, &author);
        }

        let perm_msg = session
            .chat
            .iter()
            .find_map(|m| match m {
                Message::PermissionRequest(req) if req.id == perm_id => Some(req),
                _ => None,
            })
            .expect("should have a PermissionRequest in chat");

        assert_eq!(
            perm_msg.response,
            Some(crate::messages::PermissionResponseType::Allowed),
            "auto-accepted response should reconstruct as Allowed"
        );
        assert!(
            perm_msg.auto_accepted,
            "auto-accept provenance must survive the ndb rebuild so the row \
             starts expanded on a fresh machine"
        );
    }

    /// An observer whose runtime allowlist covers a tool the host's allowlist
    /// also covers (the user clicked "Allow Always" on both) receives the
    /// request and the host's `auto` response in one batch, and publishes
    /// nothing itself: the request is already answered. A request the host
    /// left pending, in a later batch, is still auto-accepted and published,
    /// which shows the observer would have published the first one.
    #[tokio::test]
    async fn observer_skips_auto_accept_for_an_answered_request() {
        let sk = test_secret_key();
        let mut threading = ThreadingState::new();
        let session_id_str = "perm-observer-auto";
        let tool_input = serde_json::json!({"command": "cargo test --all"});
        let answered = uuid::Uuid::new_v4();
        let pending = uuid::Uuid::new_v4();

        let answered_req = build_permission_request_event(
            &answered,
            "Bash",
            &tool_input,
            session_id_str,
            &mut threading,
            &sk,
        )
        .unwrap();
        let host_auto_resp = session_events::build_permission_response_event(
            &answered,
            &answered_req.note_id,
            true,  // allowed
            None,  // no message
            false, // not a turn interrupt
            true,  // auto-accepted by the host's allowlist
            session_id_str,
            &mut threading,
            &sk,
        )
        .unwrap();
        let pending_req = build_permission_request_event(
            &pending,
            "Bash",
            &tool_input,
            session_id_str,
            &mut threading,
            &sk,
        )
        .unwrap();

        let tmp_dir = TempDir::new().unwrap();
        let ndb = Ndb::new(tmp_dir.path().to_str().unwrap(), &test_config()).unwrap();
        for event in [&answered_req, &host_auto_resp, &pending_req] {
            store(&ndb, event).await;
        }

        let mut session = session::ChatSession::new(
            1,
            PathBuf::from("/tmp"),
            AiMode::Agentic,
            BackendType::Remote,
        );
        session.source = SessionSource::Remote;
        let agentic = session.agentic.as_mut().unwrap();
        agentic.set_event_id(session_id_str.to_string());
        agentic.add_runtime_allow("Bash", &tool_input).unwrap();

        let txn = Transaction::new(&ndb).unwrap();
        let note = |evt: &session_events::BuiltEvent| {
            ndb.get_note_by_id(&txn, &evt.note_id).expect("stored note")
        };

        process_conversation_notes(
            vec![note(&answered_req), note(&host_auto_resp)],
            &mut session,
            1,
            true,
            Some(&sk),
            &ndb,
        );
        let agentic = session.agentic.as_ref().unwrap();
        assert!(
            agentic.ledger.all_settled(),
            "the observer must not answer a request the host already answered"
        );
        let decision = agentic.permissions.responded[&answered];
        assert_eq!(
            decision.response,
            crate::messages::PermissionResponseType::Allowed
        );
        assert!(decision.auto_accepted, "the host's response says auto");

        process_conversation_notes(
            vec![note(&pending_req)],
            &mut session,
            1,
            true,
            Some(&sk),
            &ndb,
        );
        let agentic = session.agentic.as_ref().unwrap();
        assert_eq!(
            agentic.ledger.published(),
            1,
            "an unanswered allowlisted request is auto-accepted and published"
        );
        let decision = agentic.permissions.responded[&pending];
        assert!(decision.auto_accepted);
    }
}
