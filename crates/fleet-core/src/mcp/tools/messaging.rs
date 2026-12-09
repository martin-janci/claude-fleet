//! MCP tools: prompts, broadcasts, messages, inbox and history.

use super::*;
use crate::ipc_error::lock;

#[tool_router(router = messaging_router, vis = "pub(super)")]
impl FleetTools {
    #[tool(description = "Send and SUBMIT a prompt to a Claude \
        session's REPL (pasted, then one Enter); the first prompt to an \
        unnamed session also names it. Marked untrusted unless raw=true \
        (master) or the caller is a trusted client. Returns { delivered, session_id, turn_seq_before, queued, acked }: \
        pass turn_seq_before to wait_for_session { until: \"turn_gt\" } or \
        session_transcript { since_turn } for the reply (run_prompt does all \
        three). Refuses a blocked or stuck session (E_INVALID_STATE) unless \
        force=true, and one whose agent has exited (E_INVALID_STATE) even with \
        force: use Restart or the terminal; a working one queues it. acked: true = hook-confirmed, \
        false = not within 1.5 s (check capture_session), null = unknowable.")]
    pub(super) async fn send_prompt(
        &self,
        Extension(caller): Extension<Caller>,
        Parameters(p): Parameters<SendPromptParams>,
    ) -> Result<CallToolResult, McpError> {
        // An answer-only device (M15 step G2.10) presses a dialog key and
        // never types: refused before the target is even resolved.
        if caller.mode == TokenMode::Answer && p.keys.is_none() {
            return Err(mcp_err(
                codes::E_FORBIDDEN,
                "an answer-only device answers a dialog (keys) and never sends a prompt",
                None,
            ));
        }
        // Prompt body intentionally not logged.
        audit(
            "send_prompt",
            &format!(
                "session_id={:?} host={:?} session={:?} keys={:?}",
                p.session_id, p.host_alias, p.tmux_name, p.keys
            ),
        );
        let row = self.resolve_target_row(
            &caller,
            p.session_id,
            p.host_alias.as_deref(),
            p.tmux_name.as_deref(),
            // `drive`: a pane write is exactly what a `drive` grant is for (spec
            // §4.3, invariant 5's closing paragraph). A key alone is `answer`
            // (Orbit Fleet 11.7), narrowed below for a caller who cannot drive.
            if p.keys.is_some() {
                Reach::Answer
            } else {
                Reach::Drive
            },
            "the session to prompt",
        )?;
        // The operator's text (or key) reaches the session only once a
        // person approves it (F21); for any other caller this is a no-op.
        self.confirm_gate_target(
            "send_prompt",
            p.confirm_nonce.as_deref(),
            &prompt_summary(&row, &p.prompt, p.keys.as_deref(), p.submit, p.force, p.raw),
            &caller,
            GateTarget::Session(row.id),
        )?;
        if let Some(k) = p.keys.as_deref() {
            let key = crate::tmux::NamedKey::parse(k).ok_or_else(|| {
                mcp_err(
                    codes::E_VALIDATE,
                    format!(
                        "keys must be {}, not {k:?}",
                        crate::tmux::NamedKey::VOCABULARY
                    ),
                    None,
                )
            })?;
            if !p.prompt.is_empty() {
                return Err(mcp_err(
                    codes::E_VALIDATE,
                    "keys and a non-empty prompt cannot be sent together",
                    None,
                ));
            }
            // An answer-only device is held to the answer rule on its own
            // sessions too: the key must answer the dialog on screen.
            let drives = caller.mode != TokenMode::Answer && {
                let s = lock(&self.store).map_err(to_mcp_err)?;
                reaches_row(&s, &caller, &row, Reach::Drive)?
            };
            if !drives {
                // An `answer` grant: the key must answer the dialog a FRESH
                // read of the pane shows, not the row's (up to a tick old).
                // The dialog can still close between this read and the press,
                // exactly as it can for the owner's card; what the read rules
                // out is pressing into a pane that shows no dialog at all.
                answer_key_kind(key).map_err(|why| mcp_err(codes::E_FORBIDDEN, why, None))?;
                let probe = sessions::session_activity(&self.store, &self.ssh, row.id)
                    .await
                    .map_err(to_mcp_err)?;
                answer_key_allowed(key, probe.pending_input.as_ref())
                    .map_err(|why| mcp_err(codes::E_FORBIDDEN, why, None))?;
            }
            // A choice that outlives the request it answers (a saved folder
            // rule, auto mode, bypass: `PendingOption::persists`) is a
            // person's on a full device that drives the session (HumanLayer
            // plan v2, R0). Control, an agent, a peer, a named token, an
            // answer-only device and a device holding only an `answer` grant
            // are refused its digit and any Enter that could pick it from the
            // cursor.
            if !presses_folder_rules(&caller, drives) && picks_an_option(key) {
                self.refuse_persistent_choice(&row, key).await?;
            }
            // The client's check and its press, made one step here: the pane
            // is re-read now and the key goes out right after, with no round
            // trip to the client in between.
            // The session's typing lane across the check and the press
            // (review w24-4): two devices answering one dialog at once would
            // both pass the check, and the second key went into Claude's
            // input line. The second now re-reads a pane without the dialog.
            let lane = match &p.expect {
                Some(_) => Some(sessions::deferred::typing_lane(&self.store, row.id).await),
                None => None,
            };
            if let Some(expect) = &p.expect {
                sessions::check_expected_dialog(&self.store, &self.ssh, row.id, expect, key)
                    .await
                    .map_err(to_mcp_err)?;
            }
            sessions::send_keys(&row.host_alias, &row.tmux_name, key, &self.store, &self.ssh)
                .await
                .map_err(to_mcp_err)?;
            drop(lane);
            // Re-read just this pane so the answered dialog leaves the row
            // (and a following one comes up) now, not on the next tick: an
            // answer mid-turn fires no hook.
            sessions::spawn_dialog_followup(
                Arc::clone(&self.store),
                Arc::clone(&self.ssh),
                row.id,
                sessions::DialogFollowup::Answered,
            );
            return ok_json(&serde_json::json!({
                "delivered": true,
                "session_id": row.id,
                "turn_seq_before": row.turn_seq,
            }));
        }
        // An empty prompt is a bare Enter ([`bypasses_gate`]): the same key
        // as `keys: "Enter"`, so it meets the same rule. Without this an
        // arrow key (never an answer by itself) and then an empty prompt
        // walked the cursor onto the folder rule and pressed it. Forced text
        // into a dialog that offers a persistent choice is refused too: its
        // first character may be that option's digit. Every caller here
        // reached the row at `drive`.
        if !presses_folder_rules(&caller, true) {
            if p.prompt.is_empty() && p.submit {
                self.refuse_persistent_choice(&row, crate::tmux::NamedKey::Enter)
                    .await?;
            } else if p.force {
                self.refuse_forced_text(&row).await?;
            }
        }
        let label = caller.label();
        // The key is RESERVED before the send, not written after it. A send
        // is an SSH round trip plus up to 1.5 s of ack wait, and a caller
        // that gives up and retries does so DURING that window — which a
        // write-on-success cache does not cover at all: both calls miss, both
        // deliver, and the session gets the prompt twice.
        // The key names the TARGET as well as the id: the label is shared by
        // every agent behind one host token, so a bare id reused for another
        // session answered the first call's cached result and never sent.
        // The `send_prompt:` prefix keeps it apart from `send_message`'s.
        let dedupe_id = p
            .client_msg_id
            .as_deref()
            .map(|id| format!("send_prompt:{}:{id}", row.id));
        if let Some(id) = dedupe_id.as_deref() {
            match lock_sends(&self.recent_sends).reserve(&label, id) {
                Reservation::Fresh => {}
                Reservation::Done(hit) => {
                    audit("send_prompt", &format!("dedupe client_msg_id={id}"));
                    return ok_json(&hit);
                }
                Reservation::Pending => {
                    audit("send_prompt", &format!("in flight client_msg_id={id}"));
                    return Err(mcp_err(
                        "E_IN_FLIGHT",
                        "a send with this client_msg_id is still in progress",
                        None,
                    ));
                }
            }
        }
        // From here every exit must either complete the reservation or
        // release it: a key left `Pending` refuses the caller's own retry,
        // which is the one thing `client_msg_id` exists to allow.
        let delivered = async {
            let prompt = apply_marker(p.prompt, &marker_origin(&caller), &caller, p.raw)?;
            let head = crate::store::prompt_head(&prompt);
            let out = self.deliver_prompt(&row, prompt, p.submit, p.force).await?;
            note_prompt_author(&self.store, &caller, row.id, &head);
            Ok(out)
        }
        .await;
        let out = match delivered {
            Ok(out) => out,
            Err(e) => {
                if let Some(id) = dedupe_id.as_deref() {
                    lock_sends(&self.recent_sends).release(&label, id);
                }
                return Err(e);
            }
        };
        if let Some(id) = dedupe_id.as_deref() {
            lock_sends(&self.recent_sends).complete(&label, id, out.clone());
        }
        ok_json(&out)
    }

    #[tool(description = "Send a prompt as a new turn when the session is \
        idle: typed now if it is, else kept and typed once its turn ends \
        (never into a dialog). Send later: not_before (unix secs) holds it \
        until then, until_limit_reset while the account is at its limit, \
        skip_if_archived drops it if the session is archived first. Marked \
        untrusted unless raw=true (master) or the caller is a trusted \
        client. client_msg_id makes a retry answer the first result instead \
        of queueing twice. Returns { session_id, delivered, queued_id }.")]
    pub(super) async fn queue_prompt(
        &self,
        Extension(caller): Extension<Caller>,
        Parameters(p): Parameters<QueuePromptParams>,
    ) -> Result<CallToolResult, McpError> {
        // Prompt body intentionally not logged.
        audit("queue_prompt", &format!("session_id={}", p.session_id));
        let row = self.resolve_target_row(
            &caller,
            Some(p.session_id),
            None,
            None,
            // `drive`, as `send_prompt`: it ends as a pane write.
            Reach::Drive,
            "the session to prompt",
        )?;
        // As `send_prompt`: the operator's text waits for a person (F21).
        self.confirm_gate_target(
            "queue_prompt",
            p.confirm_nonce.as_deref(),
            &prompt_summary(&row, &p.prompt, None, true, false, p.raw),
            &caller,
            GateTarget::Session(row.id),
        )?;
        // A retry whose first answer was lost (a phone on a bad line)
        // answers the first call's result instead of queueing the prompt
        // twice: `send_prompt`'s reservation, under its own prefix
        // (review w17-3). Reserved after the confirm gate, so the approved
        // replay (same id) is not E_IN_FLIGHT.
        let label = caller.label();
        let dedupe_id = p
            .client_msg_id
            .as_deref()
            .map(|id| format!("queue_prompt:{}:{id}", row.id));
        if let Some(id) = dedupe_id.as_deref() {
            match lock_sends(&self.recent_sends).reserve(&label, id) {
                Reservation::Fresh => {}
                Reservation::Done(hit) => {
                    audit("queue_prompt", &format!("dedupe client_msg_id={id}"));
                    return ok_json(&hit);
                }
                Reservation::Pending => {
                    audit("queue_prompt", &format!("in flight client_msg_id={id}"));
                    return Err(mcp_err(
                        "E_IN_FLIGHT",
                        "a send with this client_msg_id is still in progress",
                        None,
                    ));
                }
            }
        }
        // From here every exit completes the reservation or releases it.
        let queued = async {
            let prompt = apply_marker(p.prompt, &marker_origin(&caller), &caller, p.raw)?;
            let head = crate::store::prompt_head(&prompt);
            let out = sessions::queue_prompt(
                sessions::QueuePromptArgs {
                    session_id: row.id,
                    prompt,
                    not_before: p.not_before,
                    until_limit_reset: p.until_limit_reset,
                    skip_if_archived: p.skip_if_archived,
                    // Deduped above, in this tool.
                    client_msg_id: None,
                },
                &self.store,
                &self.ssh,
            )
            .await
            .map_err(to_mcp_err)?;
            note_prompt_author(&self.store, &caller, row.id, &head);
            serde_json::to_value(&out).map_err(|e| mcp_err("E_INTERNAL", e, None))
        }
        .await;
        let out = match queued {
            Ok(out) => out,
            Err(e) => {
                if let Some(id) = dedupe_id.as_deref() {
                    lock_sends(&self.recent_sends).release(&label, id);
                }
                return Err(e);
            }
        };
        if let Some(id) = dedupe_id.as_deref() {
            lock_sends(&self.recent_sends).complete(&label, id, out.clone());
        }
        ok_json(&out)
    }

    #[tool(description = "A session's prompts from queue_prompt still \
        waiting, and any whose typing failed. cancel=<id> takes one back \
        instead.")]
    pub(super) async fn queued_prompts(
        &self,
        Extension(caller): Extension<Caller>,
        Parameters(p): Parameters<QueuedPromptsParams>,
    ) -> Result<CallToolResult, McpError> {
        audit(
            "queued_prompts",
            &format!("session_id={} cancel={:?}", p.session_id, p.cancel),
        );
        let row = self.resolve_target_row(
            &caller,
            Some(p.session_id),
            None,
            None,
            // Taking a prompt back changes what the pane will get: `drive`.
            // A list is the session's own pending input, read at `drive`
            // too, so a watcher never reads what an owner is about to send.
            Reach::Drive,
            "the session whose prompts to list",
        )?;
        if let Some(id) = p.cancel {
            sessions::cancel_queued_prompt(
                sessions::CancelQueuedPromptArgs {
                    session_id: row.id,
                    id,
                },
                &self.store,
            )
            .map_err(to_mcp_err)?;
        }
        let rows = sessions::queued_prompts(
            sessions::QueuedPromptsArgs { session_id: row.id },
            &self.store,
        )
        .map_err(to_mcp_err)?;
        ok_json(&rows)
    }

    #[tool(description = "Review notes on a session's diff. list \
        (default); send {client_msg_id, notes}: one numbered prompt, a repeated \
        id types nothing; resolve {note_id, resolved?}.")]
    pub(super) async fn review_notes(
        &self,
        Extension(caller): Extension<Caller>,
        Parameters(p): Parameters<ReviewNotesParams>,
    ) -> Result<CallToolResult, McpError> {
        let action = p.action.as_deref().unwrap_or("list");
        // Note bodies intentionally not logged.
        audit(
            "review_notes",
            &format!("session_id={} action={action}", p.session_id),
        );
        // Reading what was sent is the session's conversation (`read`); a
        // send types into the pane and a resolve changes what every device
        // shows (`drive`).
        // A note is a person's: an agent's host token, Control (the
        // operator, whose `send_prompt` waits on a card this tool has none
        // of), a peer and an answer-only device neither send nor resolve
        // one, refused before the session is even looked up.
        // A named `act` token may (it may send prompts too): the stricter
        // [`presses_folder_rules`] is for a press that saves a lasting
        // choice, and a note's send types a prompt, never a dialog's option.
        if action != "list" && !sends_review_notes(&caller) {
            return Err(mcp_err(
                codes::E_FORBIDDEN,
                "a person sends and resolves review notes",
                None,
            ));
        }
        let reach = if action == "list" {
            Reach::Read
        } else {
            Reach::Drive
        };
        let row = self.resolve_target_row(
            &caller,
            Some(p.session_id),
            None,
            None,
            reach,
            "the session whose review notes to read or send",
        )?;
        let (author, person) = {
            let s = lock(&self.store).map_err(to_mcp_err)?;
            review_author(&s, &caller)
        };
        match action {
            "list" => {
                let s = lock(&self.store).map_err(to_mcp_err)?;
                let mut rows = s.review_notes(row.id).map_err(to_mcp_err)?;
                // The rule `session_conversation` keeps (`veil_authors`): the
                // owner and the master read every author; anyone else the
                // owner and themselves. A send still waiting is the owner's
                // pending input, read at `drive` as `queued_prompts` is.
                let drives = super::support::reaches_row(&s, &caller, &row, Reach::Drive)?;
                let (me, owner, known, sees_all) = review_veil_basis(&s, &caller, &row, &author);
                veil_review_notes(&mut rows, me, owner, &known, sees_all, drives);
                ok_json(&rows)
            }
            "send" => {
                if caller.mode == TokenMode::Answer {
                    return Err(mcp_err(
                        codes::E_FORBIDDEN,
                        "an answer-only device does not send review notes",
                        None,
                    ));
                }
                let args = sessions::review_notes::SendReviewNotesArgs {
                    session_id: row.id,
                    client_msg_id: p.client_msg_id.unwrap_or_default(),
                    notes: p.notes.unwrap_or_default(),
                };
                let origin = marker_origin(&caller);
                let mut typed: Option<String> = None;
                let typed_author = {
                    let s = lock(&self.store).map_err(to_mcp_err)?;
                    review_typed_author(&s, &caller, &author)
                };
                let out = sessions::review_notes::send(
                    args,
                    &author,
                    &typed_author,
                    person,
                    |prompt| {
                        let marked =
                            apply_marker(prompt, &origin, &caller, false).map_err(|e| {
                                IpcError::new(codes::E_FORBIDDEN, e.message.to_string())
                            })?;
                        typed = Some(crate::store::prompt_head(&marked));
                        Ok(marked)
                    },
                    &self.store,
                    &self.ssh,
                )
                .await
                .map_err(to_mcp_err)?;
                if let Some(t) = typed.as_deref() {
                    note_prompt_author(&self.store, &caller, row.id, t);
                }
                ok_json(&out)
            }
            "resolve" => {
                let id = p
                    .note_id
                    .ok_or_else(|| mcp_err(codes::E_INVALID, "resolve needs note_id", None))?;
                let s = lock(&self.store).map_err(to_mcp_err)?;
                let out = s
                    .resolve_review_note(
                        row.id,
                        id,
                        p.resolved.unwrap_or(true),
                        &author,
                        crate::store::now_unix(),
                    )
                    .map_err(to_mcp_err)?
                    .ok_or_else(|| {
                        mcp_err(
                            codes::E_NOTFOUND,
                            format!("review note {id} not found"),
                            None,
                        )
                    })?;
                // The reply is the row `list` would show this caller: the
                // same veil, or a resolve reads any co-grantee's name (w03-2).
                // A resolve is a `drive` call, so nothing waiting is hidden.
                let (me, owner, known, sees_all) = review_veil_basis(&s, &caller, &row, &author);
                let mut rows = vec![out];
                veil_review_notes(&mut rows, me, owner, &known, sees_all, true);
                ok_json(&rows[0])
            }
            other => Err(mcp_err(
                codes::E_INVALID,
                format!("review_notes action {other:?}; list, send or resolve"),
                None,
            )),
        }
    }

    #[tool(description = "Send one prompt to every matching work session \
        (not the controller), skipping blocked or stuck ones unless \
        status=\"blocked\". Returns per-session results. Rate-limited per \
        caller (default one call per 30 s; E_RATE_LIMITED with \
        retry_after_secs). Marked untrusted unless raw=true (master) or \
        the caller is a trusted client. May return E_CONFIRM_REQUIRED when confirmation is on \
        (mcp.confirm_destructive).")]
    pub(super) async fn broadcast_prompt(
        &self,
        Extension(caller): Extension<Caller>,
        Parameters(p): Parameters<BroadcastPromptParams>,
    ) -> Result<CallToolResult, McpError> {
        // Prompt body intentionally not logged.
        audit(
            "broadcast_prompt",
            &format!(
                "host={:?} project_id={:?} status={:?}",
                p.host, p.project_id, p.status
            ),
        );
        // An unknown status matched nothing and answered `{sent: 0}`
        // (review w25-4); refuse it before the confirm gate asks a person.
        super::session_ops::check_claude_status_filter(p.status.as_deref())?;
        let filter_summary = broadcast_summary(
            p.host.as_deref(),
            p.project_id,
            p.status.as_deref(),
            &p.prompt,
        );
        // Confirmation first: a refused-then-approved retry must not burn the
        // caller's rate-limit slot on the initial E_CONFIRM_REQUIRED.
        self.confirm_gate(
            "broadcast_prompt",
            p.confirm_nonce.as_deref(),
            &filter_summary,
            &caller,
        )?;
        let interval = {
            let s = lock(&self.store).map_err(to_mcp_err)?;
            guard::broadcast_interval(
                s.get_setting(guard::SETTING_BROADCAST_INTERVAL)
                    .ok()
                    .flatten(),
            )
        };
        if let Err(wait) = self.guards.rate.check(&caller.label(), interval) {
            let secs = wait.as_secs().max(1);
            return Err(mcp_err(
                codes::E_RATE_LIMITED,
                format!(
                    "broadcast_prompt is limited to one call per {}s per caller; retry in {secs}s",
                    interval.as_secs()
                ),
                Some(serde_json::json!({ "retry_after_secs": secs })),
            ));
        }
        // Who is broadcasting (multi-user M1, T7). The view scope is NOT
        // optional for a caller: a fan-out reaches only the sessions this
        // caller could have prompted one at a time, and a `None` here would
        // mean "every session in the fleet", which is the shape the whole
        // milestone exists to remove. Work graph M5's separate org scope is
        // gone with T10 — `view.org` is the same answer, and `may_drive`
        // already composes it.
        let view = {
            let s = lock(&self.store).map_err(to_mcp_err)?;
            caller.view_scope(&s).map_err(to_mcp_err)?
        };
        let filter = sessions::BroadcastFilter {
            host: p.host,
            project_id: p.project_id,
            status: p.status,
            // `BroadcastFilter.view` is the whole fence THIS layer applies:
            // it composes the org boundary (`may_drive` ->
            // `sees_session_row`) with the person half, so the `scope` field
            // M5 kept beside it is gone (multi-user M1, T10).
            //
            // It is not the whole fence the broadcast applies, and this
            // comment used to claim it was. The scope judges a snapshot
            // here; `service::sessions::broadcast_prompt` re-reads each
            // target's row by id and re-asks `may_drive` immediately before
            // that target's send, because delivery is one SSH round trip per
            // session and a tmux name is reusable (the T7 review).
            view,
        };
        let submit = p.submit.unwrap_or(true);
        let prompt = apply_marker(p.prompt, &marker_origin(&caller), &caller, p.raw)?;
        let summary = sessions::broadcast_prompt(filter, prompt, submit, &self.store, &self.ssh)
            .await
            .map_err(to_mcp_err)?;
        ok_json_compact(&summary)
    }

    #[tool(description = "A session's recorded event timeline, newest first: \
        status changes, prompts, stuck, kills, and conversation events \
        (conversation_started, conversation_ended, compact_started, \
        compact_done, turn_done).")]
    pub(super) async fn session_history(
        &self,
        Extension(caller): Extension<Caller>,
        Parameters(p): Parameters<SessionHistoryParams>,
    ) -> Result<CallToolResult, McpError> {
        audit(
            "session_history",
            &format!("session_id={} fresh_for={:?}", p.session_id, p.fresh_for),
        );
        // `watch`: a session's recorded timeline is one of the four reads
        // the spec calls the substance of a watch grant. Until multi-user
        // M1's T7 this was `require_visible_session`, whose first line
        // (`if !caller.is_scoped()`) let every paired client past without a
        // check — so a second person's phone read anybody's timeline.
        self.resolve_row_person_gated(
            &caller,
            p.session_id,
            Reach::Read,
            "the session whose history to read",
        )?;
        let limit = bounded_limit(p.limit, 50);

        // fresh_for absent: no cursor touched, and 0 => [] as always. A
        // negative or huge `limit` no longer reaches SQLite as "no limit":
        // see `bounded_limit`.
        let Some(reader) = p.fresh_for else {
            let events = {
                let s = lock(&self.store).map_err(to_mcp_err)?;
                s.list_session_events(p.session_id, limit)
                    .map_err(to_mcp_err)?
            };
            return ok_json_compact(&events);
        };

        // ≥ 1, for the fresh_for path only: 0 or negative would either loop
        // `more:true, data:[]` forever (history/inbox's paging is
        // `limit`-driven, not offset-driven) or, unclamped, reach
        // `session_events_after` as an effectively unlimited SQL `LIMIT`.
        let limit = limit.max(1);

        let resource_key = p.session_id.to_string();
        let payload = {
            let s = lock(&self.store).map_err(to_mcp_err)?;
            let reader_exists = resolve_reader(&s, &caller, reader)?;
            let stored = s
                .get_read_cursor(reader, "session_history", &resource_key)
                .map_err(to_mcp_err)?;
            let head = s.max_session_event_id(p.session_id).map_err(to_mcp_err)?;
            // No generation for this tool: pass None on both sides.
            let decision = stream_decision(reader_exists, stored.as_ref(), head, None);
            let (rows, more) = match decision {
                fresh::StreamStart::Unchanged => (Vec::new(), false),
                fresh::StreamStart::After(after) => {
                    page_events(&s, p.session_id, after, limit).map_err(to_mcp_err)?
                }
                // An unknown reader gets no cursor, so paging it from id 0
                // would hand it the same oldest page with `more: true` on
                // every call — forever, for a caller following `more`. It
                // gets the DEFAULT newest-first page instead (what no
                // `fresh_for` returns), `more: false`, reason stated.
                fresh::StreamStart::Full(Some(fresh::ResetReason::ReaderUnknown)) => (
                    s.list_session_events(p.session_id, limit)
                        .map_err(to_mcp_err)?,
                    false,
                ),
                fresh::StreamStart::Full(_) => {
                    page_events(&s, p.session_id, 0, limit).map_err(to_mcp_err)?
                }
            };
            let reset = match decision {
                fresh::StreamStart::Full(r) => r,
                _ => None,
            };
            let unchanged = matches!(decision, fresh::StreamStart::Unchanged);
            let mut data = serde_json::to_value(&rows)
                .map_err(|e| McpError::internal_error(format!("serialize result: {e}"), None))?;
            crate::json::strip_nulls(&mut data);
            // The cursor advances only now that serialisation succeeded — a
            // failure building the response must not silently mark rows as
            // delivered.
            if let (Some(last), false) = (
                rows.last().map(|e| e.id),
                reset == Some(fresh::ResetReason::ReaderUnknown),
            ) {
                s.put_stream_cursor(
                    reader,
                    "session_history",
                    &resource_key,
                    Some(p.session_id),
                    last,
                    None,
                    None,
                )
                .map_err(to_mcp_err)?;
            }
            fresh::envelope(unchanged, reset, more, data)
        };
        ok_json(&payload)
    }

    #[tool(description = "The Claude conversations a session has run, newest \
        first: claude_session_id, started_at, ended_at, start_source \
        (startup, resume, clear, compact, fork, fleet, unknown), end_reason, \
        model, first_prompt, turns, compactions, current. Read an earlier \
        one with session_conversation. Read-only; a per-host token only for \
        sessions on its own host.")]
    pub(super) async fn session_conversations(
        &self,
        Extension(caller): Extension<Caller>,
        Parameters(p): Parameters<SessionConversationsParams>,
    ) -> Result<CallToolResult, McpError> {
        audit(
            "session_conversations",
            &format!("session_id={} limit={:?}", p.session_id, p.limit),
        );
        // `watch`: the conversation list is a read of the session's own
        // history.
        let row = self.resolve_target_row(
            &caller,
            Some(p.session_id),
            None,
            None,
            Reach::Read,
            "the session",
        )?;
        let limit = p.limit.unwrap_or(20).clamp(1, 500);
        let rows = {
            let s = lock(&self.store).map_err(to_mcp_err)?;
            s.list_conversations(row.id, limit).map_err(to_mcp_err)?
        };
        ok_json_compact(&rows)
    }

    #[tool(description = "Send a peer-to-peer message (to_session_id or \
        to_addr) to the recipient's inbox; deliver also pastes it into the \
        pane, wake nudges an idle one. reply_to threads an answer. A \
        per-host token needs its own host (E_FORBIDDEN); the body is marked \
        untrusted unless raw=true (master) or the caller is a trusted \
        client.")]
    pub(super) async fn send_message(
        &self,
        Extension(caller): Extension<Caller>,
        Parameters(p): Parameters<SendMessageParams>,
    ) -> Result<CallToolResult, McpError> {
        // Body intentionally not logged.
        audit(
            "send_message",
            &format!(
                "from={} to={} to_addr={:?} kind={:?} deliver={} wake={}",
                p.from_session_id, p.to_session_id, p.to_addr, p.kind, p.deliver, p.wake
            ),
        );
        // The SENDER, through the same gate as the recipient (multi-user M1,
        // T7). It must exist and, for a per-host caller, live on that host —
        // otherwise any agent could spoof any `from_session_id` — and it must
        // be a session this caller may speak IN. The bare `get_session_by_id`
        // this replaces was both halves of the hole at once: an existence
        // oracle over the whole `sessions` table (an unknown id answered
        // `E_NOTFOUND` while another person's real one passed), and a way for
        // B to write an inbox row and a `"session <A's id> on <A's host>"`
        // marker line attributed to A's private session.
        //
        // `drive`, like the recipient: a proven pane `may_drive`, so the
        // in-pane agent still speaks for its own session, while a watcher is
        // refused the right to speak in the owner's name. `Reach::Read`
        // would close the oracle and leave the spoof standing.
        let from_host = self
            .resolve_target_row(
                &caller,
                Some(p.from_session_id),
                None,
                None,
                Reach::Drive,
                "from_session_id",
            )?
            .host_alias;
        // The RECIPIENT, gated here (multi-user M1, T7). Until this task the
        // only check on the far end lived inside `service/messages.rs`'s
        // `if !scope.is_all()` blocks — which never run for a person's
        // device, so `send_message { deliver: true, submit: true }` typed
        // arbitrary text into any session's pane and pressed Enter. That is
        // a watch grant silently conferring drive, by a route revision 3's
        // deny list did not list at all.
        //
        // `drive`, not `own`: `send_message { deliver, submit }` IS
        // `send_prompt` by another route, and the spec settles it in
        // invariant 5's closing paragraph ("a pane write … sits at `drive`,
        // not at `own` … refusing it to a driver while allowing
        // `send_prompt` would be theatre"). `wake` is the same pane write
        // with a fixed nudge for a body, so it takes the same level. What
        // none of them may do is reach a caller with only `watch`, and
        // `Reach::Drive` is exactly that refusal.
        self.require_message_recipient(&caller, &p)?;
        // `deliver` and `wake` type into the recipient's pane: `send_prompt`
        // by another route, so the operator's waits for a person as its
        // `send_prompt` does (F21). Asked before the `client_msg_id` is
        // reserved, so the approved replay (same id) is not E_IN_FLIGHT. A
        // plain inbox message types nothing and is not asked about here.
        // Another fleet's address has no local session to pre-approve.
        if p.deliver || p.wake {
            let target = if p.to_addr.is_some() {
                GateTarget::Other
            } else {
                GateTarget::Session(p.to_session_id)
            };
            self.confirm_gate_target(
                "send_message",
                p.confirm_nonce.as_deref(),
                &message_summary(&p),
                &caller,
                target,
            )?;
        }
        let body = apply_marker(
            p.body,
            &format!("session {} on {from_host}", p.from_session_id),
            &caller,
            p.raw,
        )?;
        let label = caller.label();
        // The key is RESERVED before the send, not written after it — see
        // the doc comment on `send_prompt`'s identical dance. Reusing
        // `recent_sends` here (rather than a second table) means the raw
        // `(caller, id)` pair is shared with `send_prompt` — a caller that
        // reused one `client_msg_id` across both tools would otherwise get
        // `send_prompt`'s cached `{ delivered, session_id, turn_seq_before
        // }` replayed as a `send_message` "success" with no inbox row ever
        // written. The `send_message:` prefix gives this tool its own slice
        // of the shared map instead; `send_prompt`'s own key stays bare so
        // its behaviour and tests are untouched.
        let dedupe_id = p.client_msg_id.clone();
        // Sender and recipient are in the key too (see `send_prompt`): the
        // same id from another agent on this host, or to another recipient,
        // is another message.
        let dedupe_key = dedupe_id.as_deref().map(|id| {
            format!(
                "send_message:{}:{}:{}:{id}",
                p.from_session_id,
                p.to_session_id,
                p.to_addr.as_deref().unwrap_or("")
            )
        });
        if let Some(key) = dedupe_key.as_deref() {
            match lock_sends(&self.recent_sends).reserve(&label, key) {
                Reservation::Fresh => {}
                Reservation::Done(hit) => {
                    audit(
                        "send_message",
                        &format!(
                            "dedupe client_msg_id={}",
                            dedupe_id.as_deref().unwrap_or("")
                        ),
                    );
                    return ok_json(&hit);
                }
                Reservation::Pending => {
                    audit(
                        "send_message",
                        &format!(
                            "in flight client_msg_id={}",
                            dedupe_id.as_deref().unwrap_or("")
                        ),
                    );
                    return Err(mcp_err(
                        "E_IN_FLIGHT",
                        "a send with this client_msg_id is still in progress",
                        None,
                    ));
                }
            }
        }
        // From here every exit must either complete the reservation or
        // release it: a key left `Pending` refuses the caller's own retry,
        // which is the one thing `client_msg_id` exists to allow.
        let args = crate::service::messages::SendMessageArgs {
            from_session_id: p.from_session_id,
            to_session_id: p.to_session_id,
            to_addr: p.to_addr,
            body,
            kind: p.kind,
            deliver: p.deliver,
            submit: p.submit,
            reply_to: p.reply_to,
            wake: p.wake,
        };
        let scope = match self.org_scope(&caller) {
            Ok(sc) => sc,
            Err(e) => {
                if let Some(key) = dedupe_key.as_deref() {
                    lock_sends(&self.recent_sends).release(&label, key);
                }
                return Err(e);
            }
        };
        let sent =
            crate::service::messages::send_message_scoped(args, &self.store, &self.ssh, &scope)
                .await;
        let result = match sent {
            Ok(r) => r,
            Err(e) => {
                if let Some(key) = dedupe_key.as_deref() {
                    lock_sends(&self.recent_sends).release(&label, key);
                }
                return Err(to_mcp_err(e));
            }
        };
        let value = serde_json::to_value(&result)
            .map_err(|e| McpError::internal_error(format!("serialize result: {e}"), None))?;
        if let Some(key) = dedupe_key.as_deref() {
            lock_sends(&self.recent_sends).complete(&label, key, value.clone());
        }
        ok_json(&value)
    }

    #[tool(description = "Block until the next message arrives for a \
        session, or timeout_s (instead of polling inbox). Returns { status: \
        satisfied | timeout, message }. Read-only.")]
    pub(super) async fn wait_for_reply(
        &self,
        Extension(caller): Extension<Caller>,
        Parameters(p): Parameters<WaitForReplyParams>,
    ) -> Result<CallToolResult, McpError> {
        audit(
            "wait_for_reply",
            &format!(
                "session_id={} after_message_id={:?} timeout_s={:?}",
                p.session_id, p.after_message_id, p.timeout_s
            ),
        );
        // `watch`: a bounded wait over the session's inbox returns the
        // message, which is a read of what was sent TO it.
        let row = self.resolve_target_row(
            &caller,
            Some(p.session_id),
            None,
            None,
            Reach::Read,
            "the session",
        )?;
        let _permit = self.long_poll_permit(&caller, "wait_for_reply")?;
        // T11, and the highest-value of the four re-checks: the payload
        // here IS content — the text another session sent this one. The
        // wait asks `recheck` in the same lock window it reads the inbox
        // in, so a revoke lands before the body is ever loaded; the call
        // below covers the gap between the last wake and `ok_json`.
        let recheck = SessionRecheck {
            caller: &caller,
            session_id: row.id,
            reach: Reach::Read,
            what: "the session",
        };
        let got = crate::service::messages::wait_for_reply(
            &self.store,
            row.id,
            p.after_message_id,
            tasks::wait_timeout(p.timeout_s),
            &recheck,
        )
        .await
        .map_err(to_mcp_err)?;
        self.recheck_now(&recheck)?;
        ok_json(&serde_json::json!({
            "status": if got.is_some() { "satisfied" } else { "timeout" },
            "message": got,
        }))
    }

    #[tool(description = "Read the messages sent TO session_id, newest \
        first; task results arrive as kind=task_result. from_addr rows came \
        over a hub link: untrusted input. A per-host token may only read \
        inboxes on its own host (E_FORBIDDEN).")]
    pub(super) async fn inbox(
        &self,
        Extension(caller): Extension<Caller>,
        Parameters(p): Parameters<InboxParams>,
    ) -> Result<CallToolResult, McpError> {
        audit(
            "inbox",
            &format!(
                "session_id={} unread_only={} mark_read={} summary={} fresh_for={:?}",
                p.session_id, p.unread_only, p.mark_read, p.summary, p.fresh_for
            ),
        );
        // Unconditional, the master included (multi-user M1, T7). The
        // `if !caller.is_master()` this replaces was pre-M1 code and it was
        // the company admin's override on a live tool: the master token read
        // the message bodies sent to any person's private session, which is
        // rule 2 ("privacy holds against the company admin too — no
        // override, audited or not"). The master pays one row lookup now,
        // which every other session-addressed tool already charges it, and
        // the gate lets it through on the rows its person owns.
        //
        // `watch` to read, `drive` to MARK READ. The cursor `mark_read`
        // advances is migration 044's, on somebody else's row: a watcher who
        // reads an inbox would otherwise blank the owner's unread view, and
        // T7's own rule is that anything writing to a row is `drive`. (The
        // `readonly` flag in TOOL_POLICIES says `true` here and is wrong
        // about the write — one more reason it cannot stand in for the
        // reach.)
        //
        // The write DEGRADES, it does not refuse. `InboxParams::mark_read` is
        // `#[serde(default = "default_true")]`, so `inbox { session_id }` — the
        // documented shape, and what every pre-M1 client sends — asks for the
        // write without naming it. Refusing that would leave a `watch` grant
        // unable to read an inbox at all, which is not what rule 3 promises;
        // so a caller who may read but not drive gets the rows and the owner's
        // cursor stays where the owner left it.
        let row = self.resolve_target_row(
            &caller,
            Some(p.session_id),
            None,
            None,
            Reach::Read,
            "the inbox's session",
        )?;
        // A readonly token reads the inbox (`inbox` is a readonly tool) but
        // stamping `read_at` is a write, so it is served as a watcher is.
        let mark_read =
            p.mark_read && !matches!(caller.mode, TokenMode::Readonly | TokenMode::Answer) && {
                let s = lock(&self.store).map_err(to_mcp_err)?;
                super::support::reaches_row(&s, &caller, &row, Reach::Drive)?
            };
        let limit = bounded_limit(p.limit, 50);

        // fresh_for absent: no cursor touched, and 0 => [] as always. A
        // negative or huge `limit` no longer reaches SQLite as "no limit":
        // see `bounded_limit`.
        let Some(reader) = p.fresh_for else {
            let msgs = crate::service::messages::list_inbox(
                p.session_id,
                p.unread_only,
                limit,
                mark_read,
                &self.store,
            )
            .map_err(to_mcp_err)?;
            return if p.summary {
                let slim: Vec<InboxSummary> = msgs.into_iter().map(InboxSummary::from).collect();
                ok_json_compact(&slim)
            } else {
                ok_json_compact(&msgs)
            };
        };

        // ≥ 1, matching session_history, for the fresh_for path only: 0 or
        // negative would either page forever (`more:true, data:[]`) or
        // reach the store as an effectively unlimited SQL `LIMIT`.
        let limit = limit.max(1);

        // `unread_only` is part of the resource key: a `true` cursor and a
        // `false` cursor watch different, independent sequences of "what
        // this reader has seen" — sharing one would let a `true` read
        // advance past rows a later `false` read never got to return (a
        // skip across filters), or vice versa.
        let resource_key = format!("{}:{}", p.session_id, p.unread_only);
        let payload = {
            let s = lock(&self.store).map_err(to_mcp_err)?;
            let reader_exists = resolve_reader(&s, &caller, reader)?;
            let stored = s
                .get_read_cursor(reader, "inbox", &resource_key)
                .map_err(to_mcp_err)?;
            let head = s.max_inbox_id(p.session_id).map_err(to_mcp_err)?;
            // No generation for this tool: pass None on both sides.
            let decision = stream_decision(reader_exists, stored.as_ref(), head, None);
            let (rows, more) = match decision {
                fresh::StreamStart::Unchanged => (Vec::new(), false),
                fresh::StreamStart::After(after) => {
                    page_inbox(&s, p.session_id, after, p.unread_only, limit).map_err(to_mcp_err)?
                }
                // See `session_history`: an unknown reader gets the default
                // newest-first page with `more: false`, never an endless
                // oldest page.
                fresh::StreamStart::Full(Some(fresh::ResetReason::ReaderUnknown)) => (
                    s.list_inbox(p.session_id, p.unread_only, limit)
                        .map_err(to_mcp_err)?,
                    false,
                ),
                fresh::StreamStart::Full(_) => {
                    page_inbox(&s, p.session_id, 0, p.unread_only, limit).map_err(to_mcp_err)?
                }
            };
            let reset = match decision {
                fresh::StreamStart::Full(r) => r,
                _ => None,
            };
            // mark_read applies to the rows actually returned — exactly as
            // the non-fresh_for path, just sourced from this page instead of
            // list_inbox's own newest-first fetch. Best-effort, matching
            // `service::messages::list_inbox`: a failure here must not fail
            // the read that already succeeded.
            if mark_read {
                let ids: Vec<i64> = rows
                    .iter()
                    .filter(|m| m.read_at.is_none())
                    .map(|m| m.id)
                    .collect();
                if !ids.is_empty() {
                    let _ = s.mark_messages_read(&ids, p.session_id);
                }
            }
            let last_id = rows.last().map(|m| m.id);
            let unchanged = matches!(decision, fresh::StreamStart::Unchanged);
            let mut data = if p.summary {
                let slim: Vec<InboxSummary> = rows.into_iter().map(InboxSummary::from).collect();
                serde_json::to_value(&slim)
            } else {
                serde_json::to_value(&rows)
            }
            .map_err(|e| McpError::internal_error(format!("serialize result: {e}"), None))?;
            crate::json::strip_nulls(&mut data);
            // The cursor advances only now that serialisation succeeded — a
            // failure building the response must not silently mark rows as
            // delivered.
            if let (Some(last), false) = (last_id, reset == Some(fresh::ResetReason::ReaderUnknown))
            {
                s.put_stream_cursor(
                    reader,
                    "inbox",
                    &resource_key,
                    Some(p.session_id),
                    last,
                    None,
                    None,
                )
                .map_err(to_mcp_err)?;
            }
            fresh::envelope(unchanged, reset, more, data)
        };
        ok_json(&payload)
    }

    #[tool(description = "What is a peer session doing: claude_status, \
        current_activity, stuck_kind, context_pct (plus host/name/status). \
        Cheap check before send_message or broadcast_prompt.")]
    pub(super) async fn peer_status(
        &self,
        Extension(caller): Extension<Caller>,
        Parameters(p): Parameters<PeerStatusParams>,
    ) -> Result<CallToolResult, McpError> {
        audit("peer_status", &format!("session_id={}", p.session_id));
        // It reads a LOCAL row and answers its host, tmux name, status,
        // `claude_status`, `current_activity`, `stuck_kind` and
        // `context_pct` — so it is gated like every other read of one named
        // row (multi-user M1, T9b). Its table row used to say "`session_id`
        // names a session on the PEER fleet … there is no local row to gate",
        // which `service::messages::peer_status` contradicts on its first
        // statement; nothing leaked only because `PeerStatus` happens to
        // carry the three keys `looks_like_session_row` recognises, i.e. the
        // NET was the whole of the fence.
        self.resolve_row_person_gated(&caller, p.session_id, Reach::Read, "the peer status")?;
        let scope = self.org_scope(&caller)?;
        let status = crate::service::messages::peer_status(p.session_id, &self.store, &scope)
            .map_err(to_mcp_err)?;
        ok_json(&status)
    }
}

// ---- fresh_for paging: oldest-first, `more` when truncated ------------------

/// One page of `session_history`'s timeline strictly after `after`, oldest
/// first. `more` is true when the underlying page was longer than `limit` —
/// fetched as `limit + 1` and truncated, never `LIMIT limit` alone, so a
/// truncated page is always detectable rather than silently equal to a
/// complete one.
fn page_events(
    s: &Store,
    session_id: i64,
    after: i64,
    limit: i64,
) -> Result<(Vec<crate::store::SessionEvent>, bool), IpcError> {
    let limit = limit.max(1);
    // `saturating_add`, not `+`: callers already clamp `limit` to ≥ 1, but
    // an unclamped `i64::MAX` here would panic (debug) or wrap (release)
    // instead of just capping the page at `MAX_READ_BYTES`-scale reality.
    let mut rows = s.session_events_after(session_id, after, limit.saturating_add(1))?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    Ok((rows, more))
}

/// [`page_events`]'s `inbox` counterpart.
fn page_inbox(
    s: &Store,
    session_id: i64,
    after: i64,
    unread_only: bool,
    limit: i64,
) -> Result<(Vec<crate::store::SessionMessage>, bool), IpcError> {
    let limit = limit.max(1);
    let mut rows = s.inbox_after(session_id, after, unread_only, limit.saturating_add(1))?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    Ok((rows, more))
}

/// The most rows `session_history` / `inbox` answer in one call.
pub(super) const READ_LIMIT_MAX: i64 = 500;

/// A caller's `limit`, bounded. A negative one used to reach SQLite as `LIMIT
/// -1`, i.e. no limit at all: any reader (a readonly phone included) could
/// dump a long-lived session's whole timeline, or its whole inbox with full
/// bodies, built and serialised under the one store lock every other caller
/// waits on — and with `mark_read`, stamp all of it read at once. Negative
/// and over-large both mean "as many as allowed"; 0 still answers nothing.
pub(super) fn bounded_limit(limit: Option<i64>, default: i64) -> i64 {
    match limit.unwrap_or(default) {
        n if n < 0 => READ_LIMIT_MAX,
        n => n.min(READ_LIMIT_MAX),
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    #[test]
    fn a_limit_is_bounded_both_ways() {
        assert_eq!(bounded_limit(None, 50), 50);
        assert_eq!(bounded_limit(Some(0), 50), 0);
        assert_eq!(bounded_limit(Some(7), 50), 7);
        assert_eq!(bounded_limit(Some(-1), 50), READ_LIMIT_MAX);
        assert_eq!(bounded_limit(Some(i64::MIN), 50), READ_LIMIT_MAX);
        assert_eq!(bounded_limit(Some(i64::MAX), 50), READ_LIMIT_MAX);
    }
}

/// May an `answer` grantee press `key` on a pane showing `dialog` (Orbit
/// Fleet 11.7)? PURE, so the rule is tested without a pane.
///
/// Only while a dialog is on screen, and only a key that answers one: a
/// digit the dialog numbers, Enter (the highlighted option), Escape (cancel)
/// and Tab (a multi-select question's next step). Never `C-c`, which
/// interrupts the session rather than answering it.
pub(crate) fn answer_key_allowed(
    key: crate::tmux::NamedKey,
    dialog: Option<&crate::service::pane_intel::PendingInput>,
) -> Result<(), String> {
    use crate::tmux::NamedKey;
    answer_key_kind(key)?;
    let Some(dialog) = dialog else {
        return Err("an answer grant only answers a dialog, and the pane shows none".into());
    };
    match key {
        NamedKey::Digit(d) if !dialog.options.iter().any(|o| o.n == d.get()) => {
            Err(format!("the dialog on the pane has no option {}", d.get()))
        }
        _ => Ok(()),
    }
}

/// Whether `caller` may send or resolve review notes: anyone but an agent's
/// host token, Control (the operator), an answer-only device and a peer. A
/// named `act` token (CI, a script) may, as it may send prompts.
fn sends_review_notes(caller: &Caller) -> bool {
    caller.host_alias.is_none()
        && !caller.is_operator()
        && caller.mode != TokenMode::Answer
        && caller.mode != TokenMode::Readonly
        && caller.mode != TokenMode::Peer
}

/// Whether `caller` may press a dialog option that saves a rule for the
/// whole folder, or otherwise outlives the request ([`folder_rule_refused`]):
/// the master token (an `admin` named token is one), or a person's paired
/// full device that may `drive` the session (`drives`). Never Control (the
/// operator), an agent's host token, a peer or updater, a named `read`/`act`
/// token (CI), an answer-only device, or a full device holding only an
/// `answer` grant on someone else's session — a rule it saved would outlive
/// its grant.
fn presses_folder_rules(caller: &Caller, drives: bool) -> bool {
    if !drives {
        return false;
    }
    if caller.is_master() {
        return true;
    }
    caller.host_alias.is_none()
        && caller.client.is_some()
        && !caller.is_operator()
        && caller.mode == TokenMode::Full
}

/// PURE: stamp `mine` and hide a co-grantee. The session's owner (and the
/// master token) reads every author; anyone else reads the owner's name and
/// their own, and another person's prompt as "someone else" with no person
/// id, so one grantee never learns who the others are or what devices they
/// use. An author with no person (the hub's own name) is nobody's secret.
pub(super) fn veil_authors<'a>(
    authors: impl Iterator<Item = &'a mut crate::service::transcript::TurnAuthor>,
    me: Option<i64>,
    owner: Option<i64>,
    sees_all: bool,
) {
    for a in authors {
        a.mine = me.is_some() && a.person_id == me;
        let theirs = a.person_id.is_some() && a.person_id != owner;
        if !sees_all && !a.mine && theirs {
            a.name = "someone else".into();
            a.person_id = None;
        }
    }
}

/// PURE: [`veil_authors`]'s rule over `review_notes { list }`. Unless
/// `sees_all` (the owner, the master), a note another person wrote reads
/// "someone else" with no person id, and a `resolved_by` that is not one of
/// the `known` names (the caller's own, the owner's: a name alone or
/// "name · device") reads the same. The bodies stay. Without `drives`, a
/// send still `waiting` is left out: it is what the session is about to be
/// typed, which `queued_prompts` keeps from a watcher.
/// Who a review-note reader is, for [`veil_review_notes`]: their person,
/// the session's owner, the names they may read, and whether they read
/// every author (the owner and the master do).
fn review_veil_basis(
    s: &crate::store::Store,
    caller: &Caller,
    row: &crate::store::SessionRow,
    author: &str,
) -> (Option<i64>, Option<i64>, Vec<String>, bool) {
    let me = caller_person(s, caller);
    let owner = row.owner_person_id;
    let sees_all = caller.is_master() || (me.is_some() && me == owner);
    let name_of = |id: Option<i64>| {
        id.and_then(|id| s.get_person(id).ok().flatten())
            .map(|p| p.display_name.unwrap_or(p.name))
    };
    let known: Vec<String> = [Some(author.to_string()), name_of(me), name_of(owner)]
        .into_iter()
        .flatten()
        .collect();
    (me, owner, known, sees_all)
}

pub(super) fn veil_review_notes(
    rows: &mut Vec<crate::store::ReviewNoteRow>,
    me: Option<i64>,
    owner: Option<i64>,
    known: &[String],
    sees_all: bool,
    drives: bool,
) {
    if !drives {
        rows.retain(|r| r.delivery.as_deref() != Some("waiting"));
    }
    if sees_all {
        return;
    }
    let named = |n: &str| {
        known.iter().any(|k| {
            n == k
                || n.strip_prefix(k.as_str())
                    .is_some_and(|t| t.starts_with(" · "))
        })
    };
    for r in rows.iter_mut() {
        if r.author_person_id.is_some() && r.author_person_id != me && r.author_person_id != owner {
            r.author = "someone else".into();
            r.author_person_id = None;
        }
        if r.resolved_by.as_deref().is_some_and(|b| !named(b)) {
            r.resolved_by = Some("someone else".into());
        }
    }
}

/// PURE: refuse text forced into `dialog` when one of its options outlives
/// the request ([`crate::service::pane_intel::PendingOption::persists`]): a
/// typed character may be that option's digit. A multi-select only toggles
/// boxes.
fn forced_text_refused(
    dialog: Option<&crate::service::pane_intel::PendingInput>,
) -> Result<(), String> {
    match dialog
        .filter(|d| !d.multi)
        .and_then(|d| d.options.iter().find(|o| o.persists))
    {
        Some(o) => Err(format!(
            "the dialog on the pane offers option {}, which answers more than this request \
             (it saves a rule or stops later prompts); text is not forced into it (answer it \
             with keys, or a person does on the desktop)",
            o.n
        )),
        None => Ok(()),
    }
}

/// PURE: a key that can choose a dialog's option: its digit, or an Enter
/// (M-Enter included: what a dialog does with it is not ours to assume).
fn picks_an_option(key: crate::tmux::NamedKey) -> bool {
    use crate::tmux::NamedKey;
    matches!(key, NamedKey::Digit(_) | NamedKey::Enter) || is_meta_enter(key)
}

fn is_meta_enter(key: crate::tmux::NamedKey) -> bool {
    crate::tmux::NamedKey::parse("M-Enter") == Some(key)
}

/// PURE: refuse `key` when it would, or could, pick a choice that outlives
/// the request ([`crate::service::pane_intel::PendingOption::persists`]).
/// A digit is refused on that option. An Enter is refused with the cursor on
/// it, and also when the dialog has such an option but shows no cursor: the
/// press cannot be shown to land elsewhere. `blocked` with no dialog read is
/// a dialog fleet could not parse, refused for the same reason. A
/// multi-select only toggles boxes.
pub(crate) fn folder_rule_refused(
    key: crate::tmux::NamedKey,
    dialog: Option<&crate::service::pane_intel::PendingInput>,
    blocked: bool,
) -> Result<(), String> {
    use crate::tmux::NamedKey;
    let Some(d) = dialog else {
        return if blocked {
            Err("the session waits on a dialog fleet could not read; a person answers it".into())
        } else {
            Ok(())
        };
    };
    if d.multi {
        return Ok(());
    }
    let refuse = |n: u8| {
        Err(format!(
            "option {n} answers more than this request (it saves a rule or stops \
             later prompts); a person presses it on the desktop"
        ))
    };
    match key {
        NamedKey::Digit(n) => match d.options.iter().find(|o| o.n == n.get()) {
            Some(o) if o.persists => refuse(o.n),
            _ => Ok(()),
        },
        k if k == NamedKey::Enter || is_meta_enter(k) => {
            match d.options.iter().find(|o| o.selected) {
                Some(o) if o.persists => refuse(o.n),
                Some(_) => Ok(()),
                None => match d.options.iter().find(|o| o.persists) {
                    Some(o) => refuse(o.n),
                    None => Ok(()),
                },
            }
        }
        _ => Ok(()),
    }
}

impl FleetTools {
    /// Read the pane now and refuse `key` when it could pick a persistent
    /// choice ([`folder_rule_refused`]). One fresh read, right before the
    /// press: the row's own dialog is up to a tick old.
    async fn refuse_persistent_choice(
        &self,
        row: &crate::store::SessionRow,
        key: crate::tmux::NamedKey,
    ) -> Result<(), McpError> {
        let probe = sessions::session_activity(&self.store, &self.ssh, row.id)
            .await
            .map_err(to_mcp_err)?;
        let blocked = probe.claude_status.as_deref() == Some("blocked");
        folder_rule_refused(key, probe.pending_input.as_ref(), blocked)
            .map_err(|why| mcp_err(codes::E_FORBIDDEN, why, None))
    }

    /// Read the pane now and refuse forced text when its dialog offers a
    /// persistent choice ([`forced_text_refused`]).
    async fn refuse_forced_text(&self, row: &crate::store::SessionRow) -> Result<(), McpError> {
        let probe = sessions::session_activity(&self.store, &self.ssh, row.id)
            .await
            .map_err(to_mcp_err)?;
        forced_text_refused(probe.pending_input.as_ref())
            .map_err(|why| mcp_err(codes::E_FORBIDDEN, why, None))
    }
}

/// The half of [`answer_key_allowed`] that needs no pane: refused before the
/// pane is read, so a key no dialog takes costs no round trip.
fn answer_key_kind(key: crate::tmux::NamedKey) -> Result<(), String> {
    use crate::tmux::NamedKey;
    match key {
        // A dialog's keys: its options, its cursor, confirm and cancel.
        NamedKey::Enter
        | NamedKey::Escape
        | NamedKey::Tab
        | NamedKey::Up
        | NamedKey::Down
        | NamedKey::Digit(_) => Ok(()),
        // Interrupting, editing the input line or switching modes drives
        // the session; it answers nothing.
        NamedKey::CtrlC
        | NamedKey::Ctrl(_)
        | NamedKey::Meta(_)
        | NamedKey::Left
        | NamedKey::Right
        | NamedKey::BackTab => Err(format!(
            "an answer grant presses a dialog's keys, not {}",
            key.tmux_name()
        )),
    }
}

#[cfg(test)]
mod answer_key_tests {
    use super::{answer_key_allowed, folder_rule_refused};
    use crate::service::pane_intel::{PendingInput, PendingOption};
    use crate::tmux::NamedKey;

    fn dialog(n: u8) -> PendingInput {
        PendingInput {
            kind: "permission".into(),
            question: Some("Do you want to proceed?".into()),
            options: (1..=n)
                .map(|i| PendingOption {
                    n: i,
                    label: format!("option {i}"),
                    selected: i == 1,
                    checked: false,
                    persists: false,
                })
                .collect(),
            multi: false,
            detail: None,
        }
    }

    fn key(s: &str) -> NamedKey {
        NamedKey::parse(s).expect("a key")
    }

    #[test]
    fn an_answer_grant_presses_the_dialogs_own_keys() {
        let d = dialog(3);
        for k in ["1", "2", "3", "Enter", "Escape", "Tab", "Up", "Down"] {
            assert_eq!(answer_key_allowed(key(k), Some(&d)), Ok(()), "{k}");
        }
    }

    #[test]
    fn an_answer_grant_presses_nothing_else() {
        let d = dialog(3);
        assert!(
            answer_key_allowed(key("4"), Some(&d)).is_err(),
            "no option 4"
        );
        assert!(
            answer_key_allowed(key("C-c"), Some(&d)).is_err(),
            "C-c interrupts"
        );
        // The phone key bar's driving keys (14.14) are not a dialog's.
        for k in ["C-r", "C-u", "Left", "Right", "BTab"] {
            assert!(answer_key_allowed(key(k), Some(&d)).is_err(), "{k}");
        }
        for k in ["1", "Enter", "Escape", "Tab"] {
            assert!(
                answer_key_allowed(key(k), None).is_err(),
                "{k} with no dialog"
            );
        }
    }

    #[test]
    fn a_grantee_is_not_told_who_the_other_grantees_are() {
        use crate::service::transcript::TurnAuthor;
        let authors = || {
            vec![
                TurnAuthor {
                    name: "Owner · laptop".into(),
                    person_id: Some(1),
                    mine: false,
                },
                TurnAuthor {
                    name: "Ada · pixel".into(),
                    person_id: Some(2),
                    mine: false,
                },
                TurnAuthor {
                    name: "Bo · phone".into(),
                    person_id: Some(3),
                    mine: false,
                },
                TurnAuthor {
                    name: "hub".into(),
                    person_id: None,
                    mine: false,
                },
            ]
        };
        // Bo (a grantee) reads the owner, himself, and not Ada.
        let mut a = authors();
        super::veil_authors(a.iter_mut(), Some(3), Some(1), false);
        let names: Vec<&str> = a.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(
            names,
            ["Owner · laptop", "someone else", "Bo · phone", "hub"]
        );
        assert_eq!(a[1].person_id, None);
        assert!(a[2].mine && !a[0].mine);
        // The owner reads everyone.
        let mut a = authors();
        super::veil_authors(a.iter_mut(), Some(1), Some(1), true);
        assert_eq!(a[1].name, "Ada · pixel");
        assert!(a[0].mine);
    }

    #[test]
    fn a_grantee_reads_review_notes_without_the_other_grantees() {
        use crate::store::ReviewNoteRow;
        let note =
            |author: &str, person: Option<i64>, by: Option<&str>, waiting: bool| ReviewNoteRow {
                body: format!("from {author}"),
                author: author.into(),
                author_person_id: person,
                resolved_by: by.map(str::to_string),
                delivery: waiting.then(|| "waiting".to_string()),
                ..Default::default()
            };
        let rows = || {
            vec![
                note("Owner · laptop", Some(1), Some("Bo · tablet"), false),
                note("Ada · pixel", Some(2), Some("Ada · pixel"), false),
                note("Bo · phone", Some(3), Some("Owner · laptop"), false),
                note("token ci", None, None, false),
                note("Ada · pixel", Some(2), None, true),
            ]
        };
        let known = ["Bo · phone".to_string(), "Bo".into(), "Owner".into()];
        // Bo, a watcher: the owner and himself by name, Ada as someone else
        // (the body stays), and no send still waiting.
        let mut r = rows();
        super::veil_review_notes(&mut r, Some(3), Some(1), &known, false, false);
        let shown: Vec<(&str, Option<i64>, Option<&str>)> = r
            .iter()
            .map(|n| {
                (
                    n.author.as_str(),
                    n.author_person_id,
                    n.resolved_by.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("Owner · laptop", Some(1), Some("Bo · tablet")),
                ("someone else", None, Some("someone else")),
                ("Bo · phone", Some(3), Some("Owner · laptop")),
                ("token ci", None, None),
            ]
        );
        assert_eq!(r[1].body, "from Ada · pixel");
        // Bo with drive access sees the waiting send, still veiled.
        let mut r = rows();
        super::veil_review_notes(&mut r, Some(3), Some(1), &known, false, true);
        assert_eq!(r.len(), 5);
        assert_eq!(r[4].author, "someone else");
        // The owner reads everything.
        let mut r = rows();
        super::veil_review_notes(&mut r, Some(1), Some(1), &[], true, true);
        assert_eq!(r, rows());
    }

    fn rule_dialog(cursor: u8) -> PendingInput {
        let mut d = dialog(3);
        d.options[1].label =
            "Yes, and don\u{2019}t ask again for: git push:* in /home/user/claude-fleet".into();
        d.options[1].persists = true;
        for o in &mut d.options {
            o.selected = o.n == cursor;
        }
        d
    }

    #[test]
    fn a_folder_wide_rule_is_refused_by_digit_and_by_enter_on_it() {
        let d = rule_dialog(1);
        assert!(folder_rule_refused(key("2"), Some(&d), true).is_err());
        assert_eq!(folder_rule_refused(key("1"), Some(&d), true), Ok(()));
        assert_eq!(folder_rule_refused(key("3"), Some(&d), true), Ok(()));
        assert_eq!(folder_rule_refused(key("Enter"), Some(&d), true), Ok(()));
        assert!(folder_rule_refused(key("Enter"), Some(&rule_dialog(2)), true).is_err());
        assert!(folder_rule_refused(key("M-Enter"), Some(&rule_dialog(2)), true).is_err());
        assert_eq!(
            folder_rule_refused(key("Escape"), Some(&rule_dialog(2)), true),
            Ok(())
        );
        assert_eq!(folder_rule_refused(key("2"), None, false), Ok(()));
    }

    /// The fail-open cases the first guard had: an Enter with no cursor
    /// drawn, and a blocked pane whose dialog did not parse.
    #[test]
    fn an_enter_that_cannot_be_shown_to_land_elsewhere_is_refused() {
        assert!(folder_rule_refused(key("Enter"), Some(&rule_dialog(0)), true).is_err());
        let mut plain = rule_dialog(0);
        plain.options[1].persists = false;
        assert_eq!(
            folder_rule_refused(key("Enter"), Some(&plain), true),
            Ok(())
        );
        assert!(folder_rule_refused(key("Enter"), None, true).is_err());
        assert!(folder_rule_refused(key("2"), None, true).is_err());
        assert_eq!(folder_rule_refused(key("Enter"), None, false), Ok(()));
    }

    #[test]
    fn every_key_that_can_pick_an_option_is_checked() {
        for k in ["1", "9", "Enter", "M-Enter"] {
            assert!(super::picks_an_option(key(k)), "{k}");
        }
        for k in ["Down", "Up", "Tab", "Escape", "M-b"] {
            assert!(!super::picks_an_option(key(k)), "{k}");
        }
    }

    #[test]
    fn a_multi_select_box_is_never_a_folder_rule() {
        let mut d = rule_dialog(1);
        d.multi = true;
        assert_eq!(folder_rule_refused(key("2"), Some(&d), true), Ok(()));
    }

    /// Forced text is refused into a dialog that offers a persistent choice
    /// anywhere, and allowed into one that does not.
    #[test]
    fn forced_text_never_reaches_a_dialog_offering_a_folder_rule() {
        assert!(super::forced_text_refused(Some(&rule_dialog(1))).is_err());
        assert_eq!(super::forced_text_refused(Some(&dialog(3))), Ok(()));
        assert_eq!(super::forced_text_refused(None), Ok(()));
        let mut multi = rule_dialog(1);
        multi.multi = true;
        assert_eq!(super::forced_text_refused(Some(&multi)), Ok(()));
    }

    /// Who may press a folder rule (sec-access-4 b, c): the master or a
    /// person's full device that drives the session; never the operator, a
    /// named `act` token, a host token, an answer-only device, or a full
    /// device holding only an `answer` grant.
    #[test]
    fn only_a_driving_person_or_the_master_presses_folder_rules() {
        use super::presses_folder_rules;
        use crate::mcp::auth::{ApiTokenRef, ClientRef, TokenMode};
        use crate::mcp::Caller;
        use crate::store::ApiScope;
        let device = |name: &str, mode: TokenMode| Caller {
            host_alias: None,
            client: Some(ClientRef {
                id: 3,
                name: name.into(),
                trusted: true,
                org_id: None,
                person_id: Some(1),
            }),
            mode,
            pane: None,
            is_personal_owner: true,
            is_fleet_admin: true,
            api: None,
        };
        let token = |scope: ApiScope| Caller {
            api: Some(ApiTokenRef {
                id: 1,
                name: "ci".into(),
                scope,
                hosts: None,
            }),
            ..Caller::master()
        };
        assert!(presses_folder_rules(&Caller::master(), true));
        assert!(presses_folder_rules(&token(ApiScope::Admin), true));
        assert!(presses_folder_rules(
            &device("phone", TokenMode::Full),
            true
        ));
        assert!(
            !presses_folder_rules(&device("phone", TokenMode::Full), false),
            "a full device with only an answer grant"
        );
        assert!(!presses_folder_rules(&Caller::master(), false));
        assert!(
            !presses_folder_rules(&token(ApiScope::Act), true),
            "a CI act token"
        );
        assert!(!presses_folder_rules(&token(ApiScope::Read), true));
        assert!(!presses_folder_rules(
            &device(
                crate::service::operator::OPERATOR_CLIENT_NAME,
                TokenMode::Full
            ),
            true
        ));
        assert!(!presses_folder_rules(
            &device("phone", TokenMode::Answer),
            true
        ));
        assert!(!presses_folder_rules(
            &device("peer", TokenMode::Peer),
            true
        ));
        let host = Caller {
            host_alias: Some("mefistos".into()),
            client: None,
            ..Caller::master()
        };
        assert!(!presses_folder_rules(&host, true));
    }

    /// Review notes keep main's rule: a named `act` token sends them (it may
    /// send prompts), though it presses no folder rule; the operator, a host
    /// token, an answer-only device and a peer do not.
    #[test]
    fn a_named_act_token_sends_review_notes() {
        use super::sends_review_notes;
        use crate::mcp::auth::{ApiTokenRef, ClientRef, TokenMode};
        use crate::mcp::Caller;
        use crate::store::ApiScope;
        let device = |name: &str, mode: TokenMode| Caller {
            host_alias: None,
            client: Some(ClientRef {
                id: 3,
                name: name.into(),
                trusted: true,
                org_id: None,
                person_id: Some(1),
            }),
            mode,
            pane: None,
            is_personal_owner: true,
            is_fleet_admin: true,
            api: None,
        };
        let act = Caller {
            api: Some(ApiTokenRef {
                id: 1,
                name: "ci".into(),
                scope: ApiScope::Act,
                hosts: None,
            }),
            ..Caller::master()
        };
        assert!(sends_review_notes(&act), "a CI act token");
        assert!(sends_review_notes(&Caller::master()));
        assert!(sends_review_notes(&device("phone", TokenMode::Full)));
        assert!(!sends_review_notes(&device(
            crate::service::operator::OPERATOR_CLIENT_NAME,
            TokenMode::Full
        )));
        assert!(!sends_review_notes(&device("phone", TokenMode::Answer)));
        assert!(!sends_review_notes(&device("peer", TokenMode::Peer)));
        let host = Caller {
            host_alias: Some("mefistos".into()),
            client: None,
            ..Caller::master()
        };
        assert!(!sends_review_notes(&host));
    }
}

/// Note who typed the prompt whose [`crate::store::prompt_head`] is `head`
/// into session `session_id`, so the conversation shows the turn as theirs
/// (migration 224). The head, not the prompt, so a caller takes it before
/// the prompt moves into the send instead of cloning all of it. Best
/// effort: a failure costs the name on one turn, never the send.
pub(super) fn note_prompt_author(
    store: &std::sync::Mutex<crate::store::Store>,
    caller: &Caller,
    session_id: i64,
    head: &str,
) {
    let Ok(s) = lock(store) else { return };
    let (name, person) = review_author(&s, caller);
    if let Err(e) =
        s.record_prompt_author(session_id, head, &name, person, crate::store::now_unix())
    {
        tracing::warn!(session_id, code = %e.code, "prompt author not recorded");
    }
}

/// The name a review-notes prompt opens with: a paired device's person
/// alone, without the device ([`review_author`] stores "Ada · pixel"), so the
/// typed turn tells a co-grantee no device; anyone else as `stored`.
pub(super) fn review_typed_author(
    s: &crate::store::Store,
    caller: &Caller,
    stored: &str,
) -> String {
    match (&caller.host_alias, &caller.client) {
        (None, Some(c)) => c
            .person_id
            .and_then(|id| s.get_person(id).ok().flatten())
            .map(|p| p.display_name.unwrap_or(p.name))
            .unwrap_or_else(|| stored.to_string()),
        _ => stored.to_string(),
    }
}

/// The person `caller` speaks for, if any: a paired device's person, or the
/// hub's owner for the master token.
pub(super) fn caller_person(s: &crate::store::Store, caller: &Caller) -> Option<i64> {
    match (&caller.host_alias, &caller.client, &caller.api) {
        (None, Some(c), _) => c.person_id,
        (None, None, None) => s.personal_owner_id().ok().flatten(),
        _ => None,
    }
}

/// Bound confirmation summary for `send_message { deliver | wake }`: every
/// argument that decides what the recipient's pane gets.
fn message_summary(p: &SendMessageParams) -> String {
    format!(
        "from={} to={} to_addr={} kind={} deliver={} submit={} wake={} raw={} reply_to={:?} body={}",
        p.from_session_id,
        p.to_session_id,
        bound_text(p.to_addr.as_deref()),
        bound_text(p.kind.as_deref()),
        p.deliver,
        p.submit,
        p.wake,
        p.raw,
        p.reply_to,
        bound_text(Some(&p.body)),
    )
}

/// Who a review note is from, as the conversation shows it, and their
/// person: "Ada · phone" for a paired device, the owner's name for the
/// master token (the desktop on its own hub), the token's name otherwise.
pub(super) fn review_author(s: &crate::store::Store, caller: &Caller) -> (String, Option<i64>) {
    let name_of = |id: i64| {
        s.get_person(id)
            .ok()
            .flatten()
            .map(|p| p.display_name.unwrap_or(p.name))
    };
    match (&caller.host_alias, &caller.client, &caller.api) {
        (Some(h), _, _) => (format!("an agent on {h}"), None),
        (None, Some(c), _) => match c.person_id.and_then(|id| name_of(id).map(|n| (id, n))) {
            Some((id, n)) => (format!("{n} · {}", c.name), Some(id)),
            None => (c.name.clone(), c.person_id),
        },
        (None, None, Some(a)) => (format!("token {}", a.name), None),
        (None, None, None) => {
            let owner = s.personal_owner_id().ok().flatten();
            let name = owner.and_then(name_of).unwrap_or_else(|| "you".to_string());
            (name, owner)
        }
    }
}
