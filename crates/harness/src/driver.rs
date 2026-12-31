//! Advance admitted model turns, settle execution and recover durable Runs.
mod admission;
use crate::model::{ModelClient, ModelReply};
use crate::store::{emit, now, terminal};
use crate::{
    budgets, costs, domain_control, recovery, stream_writer, Harness, HarnessError, Inner, Result,
};
use aros_protocol::*;
use aros_storage::{params, OptionalExtension};
use serde_json::{json, Value};
use std::{
    future::{poll_fn, Future},
    sync::{atomic::Ordering, Arc, OnceLock},
    task::Poll,
    time::Instant,
};

struct DriveGuard {
    inner: Arc<Inner>,
    run_id: String,
}

pub(crate) struct AdmittedAttempt {
    pub identity: (String, String),
    body: String,
}

enum PreparedAttempt {
    Reprepare,
    Stopped,
    Request(AdmittedAttempt, ModelConfig, Option<Arc<crate::scheduling::Probe>>),
}

impl Drop for DriveGuard {
    fn drop(&mut self) {
        if let Ok(mut driving) = self.inner.driving.lock() {
            driving.remove(&self.run_id);
        }
        self.inner.driver_finished.notify_waiters();
    }
}

impl Harness {
    /// Drive until a model final answer, an explicit wait, pause or cancellation.
    /// Host owns scheduling; this method never starts another research Step.
    pub async fn drive(&self, id: &str) -> Result<RunSnapshot> {
        let result = self.drive_run(id).await;
        match &result {
            Ok(snapshot) if terminal(&snapshot.status) || matches!(snapshot.status, RunStatus::Paused | RunStatus::Cancelling) => {
                self.inner.scheduler.clear_dependencies(&snapshot.spec.scope.user_id, id, None)?;
            }
            Err(_) => {
                if let Ok((scope, _)) = self.blocking_run(id, Self::run_identity).await {
                    if let Err(error) = self.inner.scheduler.clear_dependencies(&scope.user_id, id, None) {
                        tracing::error!(run_id = id, %error, "Run scheduler dependencies could not be cleared");
                    }
                }
            }
            _ => (),
        }
        result
    }

    async fn drive_run(&self, id: &str) -> Result<RunSnapshot> {
        let state_changed = self.inner.store.state_notify_for(id)?;
        let _guard = loop {
            let notified = self.inner.driver_finished.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.shutting_down.load(Ordering::Acquire) {
                return self.blocking_run(id, |harness, id| {
                    harness.suspend_for_shutdown(id)?;
                    harness.get_run(id)
                }).await;
            }
            let claimed = self
                .inner
                .driving
                .lock()
                .map_err(|_| HarnessError::LockPoisoned)?
                .insert(id.into());
            if claimed {
                break DriveGuard {
                    inner: self.inner.clone(),
                    run_id: id.into(),
                };
            }
            notified.await;
        };
        let result = self.drive_owned(id, &state_changed).await;
        if let Err(error) = &result {
            let saved = self.persist_received(id, error.info(), Self::record_driver_error).await;
            match saved {
                Ok(RunStatus::Cancelling) if !self.inner.shutting_down.load(Ordering::Acquire) => {
                    if let Err(stopped) = self.settle_stopped(id).await {
                        tracing::error!(run_id = id, %stopped, "Run cancellation could not finish after driver failure");
                    }
                }
                Err(saved) => tracing::error!(run_id = id, %error, %saved, "Run driver failure could not be persisted"),
                _ => (),
            }
        }
        result
    }

    async fn drive_owned(&self, id: &str, state_changed: &tokio::sync::Notify) -> Result<RunSnapshot> {
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return self.settle_stopped(id).await;
        }
        let snapshot = self.blocking_run(id, |harness, id| harness.inner.store.get_state(id)).await?;
        if terminal(&snapshot.status) || snapshot.status == RunStatus::Paused {
            return self.blocking_run(id, Self::get_run).await;
        }
        if snapshot.status == RunStatus::Cancelling {
            return self.settle_stopped(id).await;
        }
        if snapshot.status == RunStatus::Waiting
            && !matches!(
                snapshot.waiting_reason.as_deref(),
                Some("tools" | "recovery" | "host_shutdown" | "license")
            )
        {
            return self.blocking_run(id, Self::get_run).await;
        }
        self.blocking_run(id, move |harness, _| harness.restore_output_marker(&snapshot)).await?;
        self.blocking_run(id, |harness, id| {
            harness.inner.store.mutate_state(id, |transaction, snapshot| {
                #[cfg(feature = "licensing")]
                if snapshot.status == RunStatus::Waiting
                    && snapshot.waiting_reason.as_deref() == Some("license")
                    && harness.license_allows_start()
                {
                    snapshot.status = RunStatus::Ready;
                    snapshot.waiting_reason = None;
                    snapshot.error = None;
                }
                domain_control::enforce(transaction, snapshot)?;
                #[cfg(feature = "licensing")]
                if !harness.license_admission(transaction, snapshot)? { return Ok(()); }
                // A pause may have arrived after the scheduling check.
                if !harness.inner.shutting_down.load(Ordering::Acquire)
                    && (matches!(snapshot.status, RunStatus::Ready | RunStatus::Running)
                        || (snapshot.status == RunStatus::Waiting
                            && matches!(snapshot.waiting_reason.as_deref(), Some("tools" | "recovery" | "host_shutdown"))))
                {
                    snapshot.status = RunStatus::Running;
                    snapshot.waiting_reason = None;
                    emit(
                        transaction,
                        snapshot,
                        RunEventKind::StatusChanged,
                        json!({"status":"running"}),
                    )?;
                }
                Ok(())
            })
        })
        .await?;
        loop {
            if self.blocking_run(id, Self::should_stop).await? {
                return self.settle_stopped(id).await;
            }
            if !self.process_pending_tools(id).await? {
                return self.settle_stopped(id).await;
            }
            if self.blocking_run(id, Self::should_stop).await? {
                return self.settle_stopped(id).await;
            }
            // All tool results precede newly received user messages, preserving
            // native assistant/tool adjacency across input and pause races.
            let pending = self.blocking_run(id, Self::has_pending_turn).await?;
            if pending {
                if let Some((turn, attempt, model, reply)) = self.blocking_run(id, Self::retained_reply).await? {
                    if !self.settle_model_reply(id, &turn, &attempt, model, reply).await? {
                        return self.blocking_run(id, Self::get_run).await;
                    }
                    continue;
                }
            }
            // A retry keeps its original request boundary. Input accepted after
            // that boundary stays queued until the attempt has returned.
            if !pending {
                let (final_answer, allowed) = self.blocking_run(id, |harness, id| {
                    harness.deliver_own_jobs(id)?;
                    harness.apply_inputs(id)?;
                    let snapshot = harness.inner.store.get_state(id)?;
                    if harness.has_final_answer(&snapshot)? { return Ok((true, true)); }
                    harness.apply_pending_model_update(id)?;
                    let snapshot = harness.inner.store.get_state(id)?;
                    let snapshot = harness.finalization_boundary(snapshot)?;
                    Ok((false, snapshot.status == RunStatus::Running && harness.budget_allows_turn(&snapshot)?))
                }).await?;
                if final_answer {
                    let snapshot = self.blocking_run(id, |harness, id| {
                        harness.finish_completed(id)?;
                        harness.get_run(id)
                    }).await?;
                    if terminal(&snapshot.status) || snapshot.status == RunStatus::Paused { return Ok(snapshot); }
                    continue;
                }
                if !allowed { return self.blocking_run(id, Self::get_run).await; }
            }
            let changes = self.inner.settlements.budget_changes();
            let Some(route) = self.blocking_run(id, Self::configured_route).await? else {
                return self.blocking_run(id, Self::get_run).await;
            };
            let recovery::ConfiguredRoute { scope, domain, pool, recovery, limited } = route;
            let queue = OnceLock::new();
            // Drop the queued ticket before awaiting tool and process cleanup.
            let admitted = 'admit: {
                let admission = async {
                    // A shared provider wait must not occupy a model or budget slot.
                    while let Err(wait) = self.inner.scheduler.limits.admission(&pool, false) {
                        let _ = queue.set("rate_limited");
                        let changed = state_changed.notified();
                        tokio::pin!(changed);
                        changed.as_mut().enable();
                        if self.blocking_run(id, |h, id| {
                            Ok(h.inner.store.get_state(id)?.pending_model_update.is_some())
                        }).await? {
                            // Preparation will select and check the replacement route.
                            break;
                        }
                        tokio::select! {
                            _ = wait.ready() => {}
                            _ = changed => {}
                        }
                    }
                    self.acquire_run_model(id, (!limited).then_some(changes),
                        || self.inner.scheduler.acquire_for_run(&scope, &domain, id, Some(&queue))).await
                };
                tokio::pin!(admission);
                let immediate = poll_fn(|cx| Poll::Ready(match admission.as_mut().poll(cx) {
                    Poll::Ready(permits) => Some(permits),
                    Poll::Pending => None,
                })).await;
                let permits = if let Some(permits) = immediate { permits? } else {
                    let mut started = Instant::now();
                    let since = now();
                    let source = queue.get().copied().unwrap_or("settlement");
                    self.persist_received(id, (since, source), |harness, id, (since, source)| {
                        harness.inner.store.mutate_state(id, |transaction, snapshot| {
                            if snapshot.status == RunStatus::Running && snapshot.waiting_reason.is_none() {
                                snapshot.waiting_reason = Some("model_queue".into());
                                emit(transaction, snapshot, RunEventKind::StatusChanged,
                                    json!({"status":"running","waiting_reason":"model_queue",
                                        "model_queue_source":source,"model_queue_since":since}))?;
                            }
                            Ok(())
                        })
                    }).await?;
                    let permits = loop {
                        let notified = state_changed.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        let (stop, since) = self.persist_received(id, started, |harness, id, previous| {
                            let mut started = *previous;
                            let stop = harness.check_control(id, Some(&mut started))?;
                            Ok((stop, started))
                        }).await?;
                        if stop {
                            break 'admit None;
                        }
                        started = since;
                        #[cfg(feature = "licensing")]
                        tokio::select! {
                            p = &mut admission => break p?,
                            _ = notified => {}
                            _ = self.license_blocked() => {}
                        }
                        #[cfg(not(feature = "licensing"))]
                        tokio::select! {
                            p = &mut admission => break p?,
                            _ = notified => {}
                        }
                    };
                    let waited = started.elapsed().as_millis() as u64;
                    self.persist_received(id, waited, |harness, id, waited| {
                        harness.inner.store.mutate_state(id, |transaction, snapshot| {
                            if snapshot.status == RunStatus::Running && snapshot.waiting_reason.as_deref() == Some("model_queue") {
                                snapshot.waiting_reason = None;
                                emit(transaction, snapshot, RunEventKind::StatusChanged,
                                    json!({"status":"running","model_queue_ms":waited}))?;
                            }
                            Ok(())
                        })
                    }).await?;
                    permits
                };
                Some(permits)
            };
            let Some(permits) = admitted else {
                return self.settle_stopped(id).await;
            };
            if self.blocking_run(id, Self::should_stop).await? {
                drop(permits);
                return self.settle_stopped(id).await;
            }
            let user = scope.user_id.clone();
            if !self.blocking_run(id, move |harness, id| harness.model_dependencies_current(id, &user)).await? {
                drop(permits);
                continue;
            }
            let prepared = self
                .persist_received(id, (), move |harness, id, _| {
                    // Queued Runs retain only control identities. Materialize
                    // native histories and a retry request after admission, and
                    // consume new input accepted while this fresh Turn waited.
                    harness.apply_pending_model_update(id)?;
                    if harness.should_stop(id)? { return Ok(PreparedAttempt::Stopped); }
                    let retrying = harness.has_pending_turn(id)?;
                    if !retrying {
                        harness.deliver_own_jobs(id)?;
                        harness.apply_inputs(id)?;
                    }
                    let mut snapshot = harness.inner.store.model_input(id)?;
                    if harness.initial_context_needs_refresh(&snapshot)? {
                        return Ok(PreparedAttempt::Stopped);
                    }
                    if harness.restore_legacy_prepared_context(&snapshot)? {
                        return Ok(PreparedAttempt::Reprepare);
                    }
                    let pending = harness.pending_turn(id)?;
                    if retrying != pending.is_some() { return Ok(PreparedAttempt::Reprepare); }
                    let selected_model = recovery::selected_model(&snapshot)?.clone();
                    // A previous permit holder may have reported a limit while
                    // this Run was queued. Rejoin without writing a new attempt.
                    let Ok(probe) = harness.inner.scheduler.limits.admission(&(&selected_model).into(), true) else {
                        return Ok(PreparedAttempt::Reprepare);
                    };
                    let request_body = |snapshot: &RunSnapshot| {
                        let mut routed = snapshot.spec.clone();
                        routed.model = selected_model.clone();
                        harness.project_execution_tools(&mut routed);
                        ModelClient::request_body(&routed, &snapshot.messages)
                    };
                    let original_len = snapshot.messages.len();
                    let mut prepared_from = original_len;
                    let (pending, request) = if let Some((turn, mut request)) = pending {
                        ModelClient::project_pending_tools(&selected_model, &snapshot.spec.external_tools, &mut request)?;
                        (Some(turn), request)
                    } else {
                        let continuation = crate::output_continuation::instruction(&snapshot.messages);
                        let closing = crate::finalization::instruction(&snapshot);
                        snapshot.messages.extend(continuation);
                        if harness.add_usage_observation(&mut snapshot)? {
                            prepared_from = snapshot.messages.len() - 1;
                        }
                        snapshot.messages.extend(closing);
                        match request_body(&snapshot) {
                            Ok(body) => (None, body),
                            Err(error) => {
                                return Ok(if harness.recover_request_configuration(id, &selected_model, &error)? {
                                    PreparedAttempt::Reprepare
                                } else {
                                    PreparedAttempt::Stopped
                                });
                            }
                        }
                    };
                    let mut request = match ModelClient::prepare_transport_body(&selected_model, request) {
                        Ok(request) => request,
                        Err(error) => {
                            return Ok(if harness.recover_request_configuration(id, &selected_model, &error)? {
                                PreparedAttempt::Reprepare
                            } else {
                                PreparedAttempt::Stopped
                            });
                        }
                    };
                    let mut estimate = harness.admission_context_estimate(&snapshot, &selected_model, &request)?;
                    if let Some(estimate) = estimate.as_mut().filter(|_| pending.is_none() && snapshot.messages.len() == original_len) {
                        if crate::runtime_observation::advise_long_context(&mut snapshot, estimate.estimated_input, prepared_from < original_len) {
                            prepared_from = original_len - 1;
                            request = ModelClient::prepare_transport_body(&selected_model, request_body(&snapshot)?)?;
                            estimate.update_request(&request)?;
                        }
                    }
                    // Only the trailing input can gain an observation. Keep the
                    // added instructions for admission, but use the original
                    // response boundary for finalization and budget decisions.
                    let prepared = snapshot.messages.iter().enumerate().skip(prepared_from)
                        .map(|(index, message)| crate::store::messages::PreparedMessage::new(index, message))
                        .collect::<Result<Vec<_>>>()?;
                    snapshot.messages.truncate(original_len);
                    if pending.is_none() {
                        if harness.request_finalization(&mut snapshot, &selected_model, estimate.as_ref())? {
                            return Ok(PreparedAttempt::Reprepare);
                        }
                        if harness.context_needs_refresh(&snapshot, &selected_model, estimate.as_ref())? {
                            return Ok(PreparedAttempt::Stopped);
                        }
                    }
                    let mut forecast = budgets::request_forecast(&snapshot, &selected_model, estimate.as_ref(), pending.is_some(),
                        crate::output_continuation::unfinished_response(&snapshot.messages).is_some());
                    if forecast.request_tokens.is_none()
                        && (snapshot.spec.budget.max_total_tokens.is_some()
                            || harness.has_limited_group(&snapshot)?)
                    {
                        forecast.request_tokens = Some(crate::context_pressure::prepared_input_tokens(&request)?);
                        forecast.input_only = true;
                    }
                    Ok(harness
                        .begin_attempt_prepared(id, snapshot.revision, pending, &request, &selected_model, &prepared, &forecast)?
                        .map(|attempt| PreparedAttempt::Request(attempt, selected_model, probe))
                        .unwrap_or(PreparedAttempt::Reprepare))
                })
                .await?;
            let (attempt, selected_model, probe) = match prepared {
                PreparedAttempt::Reprepare => continue,
                PreparedAttempt::Stopped => {
                    drop(permits);
                    return self.blocking_run(id, Self::get_run).await;
                }
                PreparedAttempt::Request(attempt, model, probe) => (attempt, model, probe),
            };
            let (turn_id, attempt_id) = attempt.identity;
            let (on_delta, stream_written) = stream_writer::start(
                self.clone(),
                id.to_owned(),
                turn_id.clone(),
                attempt_id.clone(),
                probe.clone(),
            );
            #[cfg(feature = "licensing")]
            let mut license_stopped = false;
            let mut attempt_interrupted = false;
            let response: Result<_> = async {
                let receipt = on_delta.clone();
                let complete = self.inner.model.complete_prepared(
                    &selected_model, attempt.body, ModelClient::streaming(&selected_model), on_delta,
                );
                tokio::pin!(complete);
                loop {
                    let notified = state_changed.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.blocking_run(id, Self::control_state).await?.0 == RunStatus::Cancelling
                    {
                        break Ok(if receipt.response_received() { Some(complete.await) } else { None });
                    }
                    let attempt = attempt_id.clone();
                    if self.blocking_run(id, move |harness, _| harness.model_attempt_interrupt_requested(&attempt)).await? {
                        attempt_interrupted = true;
                        break Ok(if receipt.response_received() { Some(complete.await) } else { None });
                    }
                    #[cfg(not(feature = "licensing"))]
                    tokio::select! {
                        biased;
                        reply = &mut complete => break Ok(Some(reply)),
                        _ = notified => {}
                    }
                    #[cfg(feature = "licensing")]
                    tokio::select! {
                        biased;
                        reply = &mut complete => break Ok(Some(reply)),
                        _ = notified => {}
                        _ = self.license_drained() => {
                            license_stopped = true;
                            break Ok(if receipt.response_received() { Some(complete.await) } else { None });
                        }
                    }
                }
            }.await;
            let retry_until = match &response {
                Ok(Some(Err(HarnessError::Model {
                    code, retryable: true, retry_after_ms, ..
                }))) if code == "rate_limited" => {
                    self.inner.scheduler.limits.rejected((&selected_model).into(), &recovery, *retry_after_ms);
                    retry_after_ms.filter(|ms| *ms > 0).and_then(|ms| {
                        chrono::Utc::now().timestamp_millis().checked_add(ms.try_into().ok()?)
                    })
                }
                _ => None,
            };
            if let (Some(probe), Ok(Some(Ok(_)))) = (&probe, &response) { probe.accept(); }
            drop(probe);
            let settling = self.inner.settlements.begin(budgets::BudgetOwner::Run(id.to_owned()));
            drop(permits);
            let stream_error = stream_written.finish().await.err();
            match response? {
                Some(Ok(reply)) => {
                    let continued = self.settle_model_reply(id, &turn_id, &attempt_id, selected_model, reply).await?;
                    if let Some(error) = stream_error {
                        tracing::warn!(run_id = id, %error, "Stream storage failed; the complete model response was retained");
                    }
                    if !continued {
                        return self.blocking_run(id, Self::get_run).await;
                    }
                }
                Some(Err(error)) => {
                    let error = Arc::new(stream_error.unwrap_or(error));
                    let turn = turn_id.clone();
                    let attempt = attempt_id.clone();
                    self.persist_received(id, (turn, attempt, error.clone()), move |harness, id, (turn, attempt, error)| {
                        harness.settle_attempt_error(id, turn, attempt, error, "failed", retry_until)
                    }).await?;
                    drop(settling);
                    self.blocking_run(id, Self::apply_pending_model_update).await?;
                    if self.recover_model_error(id, &turn_id, &selected_model, &error).await? {
                        continue;
                    }
                    return self.blocking_run(id, Self::get_run).await;
                }
                None => {
                    if let Some(error) = stream_error { return Err(error); }
                    let error = if attempt_interrupted {
                        let info = crate::model_attempts::interruption_info(&attempt_id, "interrupted");
                        HarnessError::Model { code: info.code, message: info.message, retryable: false, retry_after_ms: None, details: info.details }
                    } else {
                        let cancelled = || HarnessError::Provider("local request cancelled; remote processing may already have occurred".into());
                        #[cfg(feature = "licensing")]
                        if license_stopped {
                            aros_licensing::Error::new("license_drain_ended", "Product license drain ended; partial output is saved and provider processing may already have occurred").into()
                        } else { cancelled() }
                        #[cfg(not(feature = "licensing"))]
                        cancelled()
                    };
                    #[cfg(feature = "licensing")]
                    let attempt_interrupted = attempt_interrupted || license_stopped;
                    let status = if attempt_interrupted { "interrupted" } else { "cancelled" };
                    self.persist_received(id, (turn_id, attempt_id, error), move |harness, id, (turn, attempt, error)| {
                        harness.record_attempt_error(id, turn, attempt, error, status)
                    }).await?;
                    #[cfg(feature = "licensing")]
                    if license_stopped {
                        self.blocking_run(id, |harness, id| {
                            harness.inner.store.mutate_state(id, |tx, state| {
                                domain_control::enforce(tx, state)?;
                                harness.license_admission(tx, state)?;
                                Ok(())
                            })
                        }).await?;
                    }
                    return self.settle_stopped(id).await;
                }
            }
        }
    }

    pub(super) fn record_driver_error(&self, id: &str, error: &ErrorInfo) -> Result<RunStatus> {
        let (status, ready) = self.inner.store.mutate_state(id, |transaction, snapshot| {
            if terminal(&snapshot.status) { return Ok((snapshot.status, Vec::new())); }
            let tools = transaction.prepare(crate::store::queries::INTERRUPTED_TOOLS)?
                .query_map([id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for (call_id, call) in tools {
                let call: ToolCall = serde_json::from_str(&call)?;
                let status = self.interrupted_tool_status(&call)?;
                transaction.execute(crate::store::queries::UPDATE_TOOL_STATUS, params![call_id, status])?;
            }
            let attempts = transaction.prepare(aros_storage::Sql::new("unsettled driver attempts",
                "SELECT a.turn_id,a.attempt_id FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id WHERE t.run_id=?1 AND a.status='requesting'",
                "SELECT a.turn_id,a.attempt_id FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id WHERE t.run_id=$1 AND a.status='requesting'"))?
                .query_map([id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut ready = Vec::new();
            for (turn, attempt) in attempts {
                if snapshot.status == RunStatus::Paused && snapshot.error.as_ref().is_some_and(|previous| {
                    previous.code == "model_attempt_interrupted"
                        && previous.details.get("attempt_id").and_then(Value::as_str) == Some(&attempt)
                }) {
                    let mut info = error.clone();
                    info.retryable = false;
                    info.details.insert("attempt_id".into(), json!(attempt));
                    snapshot.error = Some(info);
                    emit(transaction, snapshot, RunEventKind::StatusChanged,
                        json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error}))?;
                }
                transaction.execute(crate::store::queries::FAIL_ATTEMPT,
                    params![attempt, "interrupted", now(), serde_json::to_string(error)?])?;
                transaction.execute(crate::store::queries::RETRY_TURN, [&turn])?;
                let usage = budgets::recover_attempt_usage(transaction, &attempt)?;
                costs::record(transaction, &attempt)?;
                if let Some(usage) = usage {
                    emit(transaction, snapshot, RunEventKind::UsageRecorded,
                        json!({"turn_id":turn,"attempt_id":attempt,"usage":usage,"source":"terminal_response"}))?;
                }
                ready.extend(budgets::reservation_released(transaction, snapshot)?);
            }
            domain_control::enforce(transaction, snapshot)?;
            if matches!(snapshot.status, RunStatus::Ready | RunStatus::Running) {
                snapshot.status = RunStatus::Waiting;
                snapshot.waiting_reason = Some("harness_error".into());
                let mut error = error.clone();
                error.retryable = false;
                snapshot.error = Some(error);
                emit(transaction, snapshot, RunEventKind::StatusChanged,
                    json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error}))?;
            }
            Ok((snapshot.status, ready))
        })?;
        self.inner.store.notify_states(&ready)?;
        Ok(status)
    }

    async fn settle_model_reply(
        &self,
        id: &str,
        turn_id: &str,
        attempt_id: &str,
        model: ModelConfig,
        reply: ModelReply,
    ) -> Result<bool> {
        let finish_reason = reply.finish_reason.clone();
        let turn = turn_id.to_owned();
        let attempt = attempt_id.to_owned();
        let continued = self.persist_received(id, (turn, attempt, reply), |harness, id, (turn, attempt, reply)| {
            harness.commit_reply(id, turn, attempt, reply)
        }).await?;
        if matches!(finish_reason.as_str(), "stop" | "tool_calls") || (finish_reason == "output_limit" && continued) {
            return Ok(true);
        }
        self.blocking_run(id, Self::apply_pending_model_update).await?;
        let reason = if matches!(finish_reason.as_str(), "context_limit" | "output_limit") {
            finish_reason.as_str()
        } else {
            "model_limit"
        };
        let message = if finish_reason == "output_limit" {
            "The model reached its output limit without new output to continue; the native response and usage are retained. Change the per-response output setting or model to continue.".into()
        } else { format!("model stopped with finish_reason={finish_reason}; partial output is retained") };
        let error = HarnessError::Model { code: reason.into(), message, retryable: false, retry_after_ms: None,
            details: [("finish_reason".into(), json!(finish_reason))].into() };
        let reason = reason.to_owned();
        self.blocking_run(id, move |harness, id| harness.wait_model_error(id, &model, &reason, &error)).await
    }

    fn retained_reply(&self, id: &str) -> Result<Option<(String, String, ModelConfig, ModelReply)>> {
        let value: Option<(String, String, String, String)> = self.inner.store.reader()?.query_row(
            aros_storage::Sql::new("received model reply awaiting context commit",
                "SELECT t.turn_id,a.attempt_id,m.config,a.response FROM turns t JOIN model_attempts a ON a.turn_id=t.turn_id JOIN attempt_models m ON m.attempt_id=a.attempt_id WHERE t.run_id=?1 AND t.status IN ('requesting','retryable') AND a.status='completed' AND a.response IS NOT NULL ORDER BY t.ordinal DESC,a.rowid DESC LIMIT 1",
                "SELECT t.turn_id,a.attempt_id,m.config,a.response FROM turns t JOIN model_attempts a ON a.turn_id=t.turn_id JOIN attempt_models m ON m.attempt_id=a.attempt_id WHERE t.run_id=$1 AND t.status IN ('requesting','retryable') AND a.status='completed' AND a.response IS NOT NULL ORDER BY t.ordinal DESC,a.row_order DESC LIMIT 1"),
            [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).optional()?;
        value.map(|(turn, attempt, model, response)| {
            let model: ModelConfig = serde_json::from_str(&model)?;
            let reply = ModelClient::restore_reply(&model.provider, serde_json::from_str(&response)?)?;
            Ok((turn, attempt, model, reply))
        }).transpose()
    }

    pub(super) fn should_stop(&self, id: &str) -> Result<bool> {
        self.check_control(id, None)
    }

    fn check_control(&self, id: &str, queued_since: Option<&mut Instant>) -> Result<bool> {
        // A late resume/control is durable intent for the next process; it must
        // not reopen admission while this process is draining.
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return Ok(true);
        }
        let (mut status, domain, interrupted) = {
            let db = self.inner.store.reader()?;
            domain_control::run_state(&db, id)?
        };
        let enforce = match domain.as_deref() {
            Some("paused") => matches!(status, RunStatus::Ready | RunStatus::Running),
            Some("cancelled") => !terminal(&status) && status != RunStatus::Cancelling,
            _ => false,
        };
        #[cfg(feature = "licensing")]
        let interrupted = interrupted || !self.license_allows_start();
        if enforce || (interrupted && matches!(status, RunStatus::Ready | RunStatus::Running))
            || (status == RunStatus::Ready && !self.inner.shutting_down.load(Ordering::Acquire))
        {
            status = self.inner.store.mutate_state(id, |transaction, snapshot| {
                domain_control::enforce(transaction, snapshot)?;
                #[cfg(feature = "licensing")]
                if !self.license_admission(transaction, snapshot)? { return Ok(snapshot.status); }
                if snapshot.status == RunStatus::Ready
                    && !self.inner.shutting_down.load(Ordering::Acquire)
                {
                    snapshot.status = RunStatus::Running;
                    let data = if let Some(started) = queued_since {
                        *started = Instant::now();
                        snapshot.waiting_reason = Some("model_queue".into());
                        json!({"status":"running","waiting_reason":"model_queue","model_queue_since":now()})
                    } else {
                        json!({"status":"running"})
                    };
                    emit(transaction, snapshot, RunEventKind::StatusChanged, data)?;
                }
                Ok(snapshot.status)
            })?;
        }
        if status == RunStatus::Cancelling {
            return Ok(true);
        }
        Ok(terminal(&status) || status == RunStatus::Paused || status == RunStatus::Waiting)
    }

    pub(super) async fn settle_stopped(&self, id: &str) -> Result<RunSnapshot> {
        // The admission flag precedes the shutdown scan. A driver may observe
        // it first; persist its own boundary before returning or releasing ownership.
        if self.inner.shutting_down.load(Ordering::Acquire) {
            self.blocking_run(id, Self::suspend_for_shutdown).await?;
        }
        if self.blocking_run(id, Self::control_state).await?.0 == RunStatus::Cancelling {
            self.cancel_run_mcp(id).await?;
            self.blocking_run(id, Self::cancel_executions).await?;
            self.drain_executions_for(Some(id)).await?;
            self.blocking_run(id, Self::finish_cancel).await?;
        }
        self.blocking_run(id, Self::get_run).await
    }

    pub(super) fn control_state(&self, id: &str) -> Result<(RunStatus, Option<String>)> {
        let connection = self.inner.store.reader()?;
        let value: Option<(String, Option<String>)> = connection
            .query_row(crate::store::queries::RUN_CONTROL_STATE, [id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        let (status, reason) = value.ok_or_else(|| HarnessError::NotFound(id.into()))?;
        Ok((serde_json::from_value(Value::String(status))?, reason))
    }

    pub(super) fn apply_inputs(&self, id: &str) -> Result<()> {
        let pending: bool = {
            let connection = self.inner.store.reader()?;
            connection.query_row(crate::store::queries::HAS_INPUTS, [id], |row| row.get(0))?
        };
        // New input after this observation remains queued for the next boundary.
        // When work exists, the transaction below still reads the actual rows.
        if !pending {
            return Ok(());
        }
        self.inner.store.append_messages(id, |transaction, snapshot| {
            let mut statement = transaction.prepare(crate::store::queries::PENDING_INPUTS)?;
            let values = statement
                .query_map([id], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for value in values {
                let message: Message = serde_json::from_str(&value)?;
                transaction.execute(crate::store::queries::APPLY_INPUT, [&message.message_id])?;
                snapshot.messages.push(message.clone());
                emit(
                    transaction,
                    snapshot,
                    RunEventKind::MessageAdded,
                    json!({"message":message}),
                )?;
            }
            Ok(())
        })
    }

    fn has_pending_turn(&self, id: &str) -> Result<bool> {
        let connection = self.inner.store.reader()?;
        Ok(connection.query_row(crate::store::queries::HAS_PENDING_TURN, [id], |row| row.get(0))?)
    }

    pub(super) fn pending_turn(&self, id: &str) -> Result<Option<(String, Value)>> {
        let result: Option<(String, String)> = {
            let connection = self.inner.store.reader()?;
            connection.query_row(crate::store::queries::PENDING_TURN, [id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            }).optional()?
        };
        result
            .map(|(id, value)| Ok((id, serde_json::from_str(&value)?)))
            .transpose()
    }

    pub(super) fn commit_reply(
        &self,
        id: &str,
        turn_id: &str,
        attempt_id: &str,
        reply: &ModelReply,
    ) -> Result<bool> {
        let limited = reply.finish_reason == "output_limit";
        let response_body = serde_json::to_string(&reply.raw)?;
        let usage_body = serde_json::to_string(&reply.usage)?;
        let mut message = std::borrow::Cow::Borrowed(&reply.message);
        let result = (|| {
            let (progressed, ready) = self.inner.store.append_messages(id, |transaction, snapshot| {
                if let Some(progressed) = Self::committed_reply(transaction, id, turn_id, attempt_id)? {
                    return Ok((progressed, Vec::new()));
                }
                crate::model_attempts::settle_interrupt(transaction, snapshot, attempt_id, "completed")?;
                let progressed = if limited {
                    let previous = crate::store::messages::partial_tail(transaction, id)?;
                    crate::output_continuation::mark(message.to_mut(), &previous)
                } else { false };
                transaction.execute(
                    crate::store::queries::COMPLETE_ATTEMPT,
                    params![attempt_id, now(), response_body],
                )?;
                transaction.execute(
                    crate::store::queries::RESPOND_TURN,
                    params![turn_id, response_body, usage_body],
                )?;
                transaction.execute(
                    crate::store::queries::FINAL_USAGE,
                    params![attempt_id, reply.usage.input_tokens, reply.usage.output_tokens, reply.usage.total_tokens],
                )?;
                costs::record(transaction, attempt_id)?;
                for (position, call) in message.tool_calls.iter().enumerate() {
                    transaction.execute(
                        crate::store::queries::INSERT_TOOL,
                        params![call.tool_call_id, id, turn_id, position as i64, serde_json::to_string(call)?, crate::store::content_index::tool(call, None)?],
                    )?;
                }
                snapshot.messages.push(message.as_ref().clone());
                emit(transaction, snapshot, RunEventKind::MessageAdded,
                    json!({"turn_id":turn_id,"message":message}))?;
                if limited {
                    crate::output_continuation::close_truncated_tools(transaction, snapshot, &message)?;
                } else if !message.tool_calls.is_empty() && crate::tools::pending_correction(transaction, id)? {
                    // A correction may have arrived while this reply was still in flight.
                    for call in &message.tool_calls {
                        crate::tools::return_for_reconsideration(transaction, snapshot, call)?;
                    }
                }
                emit(transaction, snapshot, RunEventKind::UsageRecorded,
                    json!({"turn_id":turn_id,"attempt_id":attempt_id,"usage":reply.usage}))?;
                let ready = budgets::reservation_released(transaction, snapshot)?;
                Ok((progressed, ready))
            })?;
            self.inner.store.notify_states(&ready)?;
            Ok(progressed)
        })();
        match result {
            Err(error) if matches!(&error, HarnessError::Database(source) if source.is_transaction_contention()) => Err(error),
            Err(error) => {
                let committed = self.inner.store.reader().and_then(|db| {
                    Self::committed_reply(&db, id, turn_id, attempt_id)
                });
                match committed {
                    Ok(Some(progressed)) => Ok(progressed),
                    _ => {
                        self.record_reply_error(id, turn_id, attempt_id, &response_body, &error)?;
                        Err(error)
                    }
                }
            }
            result => result,
        }
    }

    fn committed_reply(
        db: &aros_storage::Connection,
        id: &str,
        turn_id: &str,
        attempt_id: &str,
    ) -> Result<Option<bool>> {
        let receipt: Option<(bool, Option<bool>)> = db.query_row(aros_storage::Sql::new(
            "committed model reply",
            "SELECT a.status='completed' AND t.status='responded',CASE WHEN a.status='completed' AND t.status='responded' THEN (SELECT COALESCE(json_extract(event,'$.data.message.provider_extensions._aros_output_continuation.progressed'),0) FROM events WHERE run_id=?1 AND json_extract(event,'$.kind')='message_added' AND json_extract(event,'$.data.turn_id')=?2 ORDER BY seq DESC LIMIT 1) END FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id WHERE t.run_id=?1 AND t.turn_id=?2 AND a.attempt_id=?3",
            "SELECT a.status='completed' AND t.status='responded',CASE WHEN a.status='completed' AND t.status='responded' THEN (SELECT COALESCE((index_data::jsonb#>>'{data,message,provider_extensions,_aros_output_continuation,progressed}')::boolean,false) FROM events WHERE run_id=$1 AND index_data::jsonb->>'kind'='message_added' AND index_data::jsonb#>>'{data,turn_id}'=$2 ORDER BY seq DESC LIMIT 1) END FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id WHERE t.run_id=$1 AND t.turn_id=$2 AND a.attempt_id=$3",
        ), params![id, turn_id, attempt_id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
        match receipt {
            Some((true, Some(progressed))) => Ok(Some(progressed)),
            Some((true, None)) => Err(HarnessError::Configuration("Committed model response has no authored message record".into())),
            _ => Ok(None),
        }
    }

    pub(super) fn record_attempt_error(
        &self,
        id: &str,
        turn_id: &str,
        attempt_id: &str,
        error: &HarnessError,
        status: &str,
    ) -> Result<()> {
        self.settle_attempt_error(id, turn_id, attempt_id, error, status, None)
    }

    fn settle_attempt_error(
        &self,
        id: &str,
        turn_id: &str,
        attempt_id: &str,
        error: &HarnessError,
        status: &str,
        retry_until: Option<i64>,
    ) -> Result<()> {
        let info = error.info();
        let error_body = serde_json::to_string(&info)?;
        let settled = |db: &aros_storage::Connection| -> Result<bool> {
            Ok(db.query_row(crate::store::queries::ATTEMPT_ERROR_SETTLED,
                params![id, turn_id, attempt_id, status, error_body], |row| row.get(0))?)
        };
        // The attempt's writer has drained. Its events and provider are
        // immutable, so recovering usage need not block unrelated writers.
        let mut counters = costs::StreamCounters::new();
        let recovered = budgets::read_attempt_usage(
            attempt_id, || self.inner.store.reader(), |event| counters.observe(event),
        )?;
        self.inner.store.mutate_state(id, |transaction, snapshot| {
            if settled(transaction)? { return Ok(Vec::new()); }
            crate::model_attempts::settle_interrupt(transaction, snapshot, attempt_id, status)?;
            transaction.execute(crate::store::queries::FAIL_ATTEMPT,
                params![attempt_id, status, now(), error_body])?;
            transaction.execute(crate::store::queries::RETRY_TURN, [turn_id])?;
            if let Some(until) = retry_until {
                let at = chrono::Utc::now().timestamp_millis();
                transaction.execute(crate::store::queries::EXPIRE_RETRY_AFTER, [at])?;
                if until > at {
                    transaction.execute(crate::store::queries::SAVE_RETRY_AFTER, params![attempt_id, until])?;
                }
            }
            let reported = budgets::save_attempt_usage(transaction, attempt_id, recovered)?;
            costs::record_with_stream(transaction, attempt_id, Some(counters))?;
            if let Some(usage) = reported {
                emit(transaction, snapshot, RunEventKind::UsageRecorded,
                    json!({"turn_id":turn_id,"attempt_id":attempt_id,"usage":usage,"source":"terminal_response"}))?;
            }
            budgets::release_rejected(transaction, attempt_id, &info)?;
            budgets::reservation_released(transaction, snapshot)
        }).and_then(|ready| self.inner.store.notify_states(&ready))
    }

    fn record_reply_error(&self, id: &str, turn_id: &str, attempt_id: &str, response: &str, error: &HarnessError) -> Result<()> {
        let ready = self.inner.store.mutate_state(id, |transaction, snapshot| {
            crate::model_attempts::settle_interrupt(transaction, snapshot, attempt_id, "completed")?;
            transaction.execute(crate::store::queries::COMPLETE_ATTEMPT, params![attempt_id, now(), response])?;
            let usage = budgets::recover_attempt_usage(transaction, attempt_id)?;
            costs::record(transaction, attempt_id)?;
            if let Some(usage) = usage {
                emit(transaction, snapshot, RunEventKind::UsageRecorded,
                    json!({"turn_id":turn_id,"attempt_id":attempt_id,"usage":usage,"source":"terminal_response"}))?;
            }
            let ready = budgets::reservation_released(transaction, snapshot)?;
            domain_control::enforce(transaction, snapshot)?;
            if matches!(snapshot.status, RunStatus::Ready | RunStatus::Running)
                || (snapshot.status == RunStatus::Waiting && snapshot.waiting_reason.as_deref() == Some("host_shutdown"))
            {
                snapshot.status = RunStatus::Waiting;
                snapshot.waiting_reason = Some("harness_error".into());
                let mut info = error.info();
                info.retryable = false;
                info.details.insert("turn_id".into(), json!(turn_id));
                info.details.insert("attempt_id".into(), json!(attempt_id));
                info.details.insert("phase".into(), json!("model_response_commit"));
                snapshot.error = Some(info);
                emit(transaction, snapshot, RunEventKind::StatusChanged,
                    json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error}))?;
            }
            Ok(ready)
        })?;
        self.inner.store.notify_states(&ready)
    }

    pub(super) fn wait_error_if_current(&self, id: &str, revision: u64, reason: &str, error: ErrorInfo) -> Result<bool> {
        self.inner.store.mutate_state(id, |transaction, snapshot| {
            domain_control::enforce(transaction, snapshot)?;
            let settling_shutdown = snapshot.status == RunStatus::Waiting
                && snapshot.waiting_reason.as_deref() == Some("host_shutdown");
            if snapshot.revision != revision || (snapshot.status != RunStatus::Running && !settling_shutdown) {
                return Ok(false);
            }
            snapshot.status = RunStatus::Waiting;
            snapshot.waiting_reason = Some(reason.into());
            snapshot.error = Some(error);
            emit(transaction, snapshot, RunEventKind::StatusChanged,
                json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error}))?;
            Ok(true)
        })
    }

    pub(super) fn budget_allows_turn(&self, snapshot: &RunSnapshot) -> Result<bool> {
        let reason = if snapshot.spec.budget.max_turns.is_some_and(|limit| snapshot.turn_count >= limit) {
            Some("maximum model turns reached")
        } else if let Some(limit) = snapshot.spec.budget.max_total_tokens {
            let mut reader = self.inner.store.reader()?;
            let db = reader.snapshot_transaction()?;
            let usage = budgets::run_usage(&db, &snapshot.spec.run_id)?;
            db.commit()?;
            if usage.known_total_tokens >= limit {
                Some("total token budget reached")
            } else {
                None
            }
        } else {
            None
        };
        if let Some(reason) = reason {
            // Admission rechecks actual allowances before starting a call. If
            // this observation is stale, prepare from the current authority.
            Ok(!self.wait_error_if_current(
                &snapshot.spec.run_id, snapshot.revision, "budget",
                HarnessError::InvalidRequest(reason.into()).info(),
            )?)
        } else {
            Ok(true)
        }
    }

    pub(super) fn finish_cancel(&self, id: &str) -> Result<()> {
        self.cancel_executions(id)?;
        self.collect_file_tool_results(id)?;
        self.inner.store.mutate_state(id, |transaction, snapshot| {
            if !terminal(&snapshot.status) {
                snapshot.status = RunStatus::Cancelled;
                snapshot.pending_model_update = None;
                snapshot.waiting_reason = None;
                emit(
                    transaction,
                    snapshot,
                    RunEventKind::StatusChanged,
                    json!({"status":"cancelled"}),
                )?;
            }
            Ok(())
        })
    }

    pub(super) fn cancel_executions(&self, id: &str) -> Result<()> {
        let mut execution_ids = {
            let connection = self.inner.store.reader()?;
            let mut statement = connection.prepare(crate::store::queries::EXECUTION_IDS)?;
            let rows = statement
                .query_map([id], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        execution_ids.extend(self.inner.executor.owned_execution_ids(&[id.into()])
            .map_err(|error| HarnessError::Execution(error.to_string()))?
            .into_iter().map(|(id, _)| id));
        execution_ids.sort_unstable();
        execution_ids.dedup();
        let mut failure = None;
        for execution_id in execution_ids {
            let requested = (|| {
                let Some(receipt) = self.inner.executor.receipt_snapshot(&execution_id)
                    .map_err(|error| HarnessError::Execution(error.to_string()))? else { return Ok(()); };
                if !self.lost_execution_owner(id, &execution_id, &receipt)? {
                    self.inner.executor.request_cancel(&execution_id)
                        .map_err(|error| HarnessError::Execution(error.to_string()))?;
                }
                Ok(())
            })();
            if let Err(error) = requested {
                // An uncertain execution does not prevent cancellation being
                // durably requested for the Run's other registered jobs.
                if failure.is_none() { failure = Some(error); }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    pub(super) fn recover(&self) -> Result<()> {
        self.recover_execution_tools()?;
        self.recover_restart_domains()?;
        let ids = {
            let connection = self.inner.store.reader()?;
            self.inner.scheduler.limits.restore(&connection)?;
            let mut statement = connection.prepare(crate::store::queries::RECOVERY_RUN_IDS)?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        for id in ids {
            self.inner.store.mutate_state(&id,|transaction,snapshot| {
                if terminal(&snapshot.status) {return Ok(());}
                let model_interrupted:bool=transaction.query_row(crate::store::queries::HAS_REQUESTING_ATTEMPT,[&id],|row|row.get(0))?;
                let mut statement=transaction.prepare(crate::store::queries::INTERRUPTED_TOOLS)?;
                let tools=statement.query_map([&id],|row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?)))?.collect::<std::result::Result<Vec<_>,_>>()?;
                let mut uncertain=false;
                for (call_id,call) in tools {
                    let call:ToolCall=serde_json::from_str(&call)?;
                    let status=self.interrupted_tool_status(&call)?;
                    uncertain |= status == "uncertain";
                    transaction.execute(crate::store::queries::UPDATE_TOOL_STATUS,params![call_id,status])?;
                }
                let mut explicitly_interrupted = false;
                if model_interrupted {
                    let interrupted=transaction.prepare(crate::store::queries::REQUESTING_ATTEMPTS)?.query_map([&id],|r|r.get::<_,String>(0))?.collect::<std::result::Result<Vec<_>,_>>()?;
                    for attempt in interrupted {
                        costs::record(transaction,&attempt)?;
                        explicitly_interrupted |= crate::model_attempts::settle_interrupt(transaction, snapshot, &attempt, "interrupted")?;
                    }
                    transaction.execute(crate::store::queries::INTERRUPT_ATTEMPTS,params![id,now()])?;
                    transaction.execute(crate::store::queries::RETRY_REQUESTING_TURNS,[&id])?;
                }
                let reason=if uncertain {Some("uncertain_tool")} else if model_interrupted && !explicitly_interrupted {Some("model_recovery")} else {None};
                if let Some(reason)=reason {
                    if snapshot.status!=RunStatus::Paused && snapshot.status!=RunStatus::Cancelling {snapshot.status=if uncertain {RunStatus::Waiting}else{RunStatus::Ready};snapshot.waiting_reason=Some(reason.into());}
                    snapshot.error=Some(ErrorInfo {code:reason.into(),message:if uncertain {"tool execution may have completed without a known result; it will not be replayed"} else {"model request was interrupted; continuation resumes the recorded request as a new physical attempt"}.into(),retryable:!uncertain,details:Default::default()});
                    emit(transaction,snapshot,RunEventKind::StatusChanged,json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error}))?;
                } else if snapshot.status==RunStatus::Waiting && matches!(snapshot.waiting_reason.as_deref(),Some("budget"|"budget_group")) {
                    if budgets::can_resume_after_restart(transaction, snapshot)? {
                        snapshot.status=RunStatus::Ready;snapshot.waiting_reason=None;snapshot.error=None;
                        emit(transaction,snapshot,RunEventKind::StatusChanged,json!({"status":"ready","reason":"budget_usage_reconciled"}))?;
                    }
                } else if snapshot.status==RunStatus::Running {
                    snapshot.status=RunStatus::Ready;snapshot.waiting_reason=Some("recovery".into());
                    emit(transaction,snapshot,RunEventKind::StatusChanged,json!({"status":"ready","reason":"recovery"}))?;
                }
                if reason.is_some() || snapshot.waiting_reason.as_deref()==Some("recovery") {
                    domain_control::enforce(transaction,snapshot)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn interrupted_tool_status(&self, call: &ToolCall) -> Result<&'static str> {
        let file_mutation = matches!(crate::tools::builtin_name(&call.name), "write_file" | "edit_file")
            || (call.name == "files" && matches!(call.arguments["action"].as_str(), Some("move" | "delete" | "download")))
            || (call.name == "remote_compute" && call.arguments["action"] == "download");
        Ok(if (file_mutation && !self.file_tool_has_result(call)?) || self.mcp_outcome_unknown(call)? {
            "uncertain"
        } else {
            "pending"
        })
    }
}
