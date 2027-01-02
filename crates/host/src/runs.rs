//! Run commands and projections over the single Harness state owner.
use crate::request_json::RequestJson;
use crate::{
    error::{blocking, blocking_json, json_response, ApiError},
    reconciliation, Host,
};
use aros_protocol::*;
use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;

pub(crate) fn routes() -> Router<Host> {
    Router::new()
        .route("/v1/runs", post(create).get(list))
        .route("/v1/runs/index", get(index))
        .route("/v1/runs/tool-history", get(tool_history))
        .route("/v1/runs/tool-history/stats", get(tool_statistics))
        .route("/v1/runs/research-bindings", post(research_bindings))
        .route("/v1/runs/purge", post(purge))
        .route("/v1/runs/purge/preview", post(purge_preview))
        .route("/v1/run-domains/control", post(domain_control))
        .route("/v1/run-domains/state", get(domain_state))
        .route("/v1/run-domains/states", post(domain_states))
        .route("/v1/run-domains/interruption", post(domain_interruption))
        .route("/v1/runs/{id}", get(snapshot))
        .route("/v1/runs/{id}/initial-messages", get(initial_messages))
        .route("/v1/runs/{id}/state", get(run_state))
        .route("/v1/runs/{id}/observation", get(observation))
        .route("/v1/runs/{id}/history", get(history))
        .route("/v1/runs/{id}/attempts/{attempt_id}", get(model_attempt))
        .route("/v1/runs/{id}/attempts/{attempt_id}/interrupt", post(interrupt_model_attempt))
        .route("/v1/runs/{id}/input", post(input))
        .route("/v1/runs/{id}/pause", post(pause))
        .route("/v1/runs/{id}/resume", post(resume))
        .route("/v1/runs/{id}/cancel", post(cancel))
        .route("/v1/runs/{id}/events", get(crate::events::stream))
        .route("/v1/runs/{id}/tools", get(pending_tools))
        .route("/v1/runs/{id}/tools/{tool_call_id}", get(read_tool_call))
        .route("/v1/runs/{id}/tool-results", post(tool_result))
        .route("/v1/runs/{id}/model", post(update_model))
        .route("/v1/runs/{id}/model-dependencies", post(model_dependencies))
        .route("/v1/runs/{id}/budget", post(update_budget))
}

async fn tool_history(
    State(host): State<Host>, Query(query): Query<RunToolHistoryQuery>,
) -> Result<Response, ApiError> {
    host.validate_user(&query.user_id)?;
    blocking_json(move || host.harness.tool_history(&query)).await
}

async fn tool_statistics(
    State(host): State<Host>, Query(query): Query<RunToolStatisticsQuery>,
) -> Result<Response, ApiError> {
    host.validate_user(&query.user_id)?;
    blocking_json(move || host.harness.tool_statistics(&query)).await
}

mod tool_page;

#[derive(Deserialize)]
struct ToolRead {
    display_offset: Option<usize>,
    source_offset: Option<usize>,
    source_limit: Option<usize>,
    #[serde(default)]
    summary: bool,
}

async fn read_tool_call(
    State(host): State<Host>, Path((run_id, tool_call_id)): Path<(String, String)>,
    Query(query): Query<ToolRead>,
) -> Result<Response, ApiError> {
    blocking(move || {
        let limit = query.source_limit.unwrap_or(8192).clamp(1, 32768);
        if query.display_offset.is_some() || query.source_offset.is_some() || query.summary {
            let page = host.harness.project_tool_text(&run_id, &tool_call_id, |record, size, len, positions, read| {
                if let Some(offset) = query.display_offset {
                    Ok(tool_page::read_text(&record, offset, len, read)?.map(|p| Json(p).into_response()))
                } else if let Some(offset) = query.source_offset {
                    let Some(stops) = positions else { return Ok(None) };
                    Ok(tool_page::source_page(&record, offset, limit, len, stops, read)?.map(|p| Json(p).into_response()))
                } else {
                    Ok(tool_page::text_summary(record, size, len, read)?.map(|p| Json(p).into_response()))
                }
            })?;
            if let Some(response) = page {
                return Ok(response);
            }
        }
        let record = host.harness.read_tool_call(&run_id, &tool_call_id)?;
        if let Some(offset) = query.display_offset {
            if let Some(page) = tool_page::read(&record, offset)? {
                return Ok(Json(page).into_response());
            }
        } else if let Some(offset) = query.source_offset {
            if let Some(page) = tool_page::source_record(&record, offset, limit) {
                return Ok(Json(page).into_response());
            }
        } else if query.summary {
            return Ok(Json(tool_page::summary(record)).into_response());
        }
        Ok(Json(record).into_response())
    }).await
}

async fn model_attempt(
    State(host): State<Host>,
    Path((id, attempt_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.read_model_attempt(&id, &attempt_id)).await
}

async fn interrupt_model_attempt(
    State(host): State<Host>,
    Path((id, attempt_id)): Path<(String, String)>,
    RequestJson(request): RequestJson<ControlRequest>,
) -> Result<Response, ApiError> {
    host.control_executor.clone().execute(move || {
        Ok(Json(host.harness.interrupt_model_attempt(&id, &attempt_id, request)?).into_response())
    }).await
}

#[derive(Deserialize)]
struct HistoryQuery {
    before_seq: Option<u64>,
    limit: Option<u32>,
}

async fn history(
    State(host): State<Host>, Path(id): Path<String>, Query(query): Query<HistoryQuery>,
) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.read_history(&id, query.before_seq, query.limit.unwrap_or(80))).await
}

async fn purge_preview(
    State(host): State<Host>,
    RequestJson(request): RequestJson<RunPurgePreviewRequest>,
) -> Result<Response, ApiError> {
    host.validate_user(&request.scope.user_id)?;
    blocking_json(move || {
        host.harness.preview_run_purge(
            &request.scope,
            &request.run_ids,
            request.session_id.as_deref(),
        )
    })
    .await
}

async fn purge(
    State(host): State<Host>,
    RequestJson(request): RequestJson<RunPurgeRequest>,
) -> Result<Response, ApiError> {
    host.validate_user(&request.scope.user_id)?;
    let harness = host.harness.clone();
    let accepted = request.clone();
    let mut result = blocking(move || {
        harness.purge_runs(
            &accepted.command_id,
            &accepted.scope,
            &accepted.run_ids,
            accepted.session_id.as_deref(),
        )
    })
    .await?;
    if result
        .pending_executions
        .iter()
        .any(|id| id.starts_with("mcp:"))
    {
        host.harness.advance_run_purge_mcp(&result.run_ids).await?;
        let harness = host.harness.clone();
        result = blocking(move || {
            harness.purge_runs(
                &request.command_id,
                &request.scope,
                &request.run_ids,
                request.session_id.as_deref(),
            )
        })
        .await?;
    }
    for id in &result.pending_runs {
        host.drive(id.clone());
    }
    json_response(result).await
}

#[derive(Deserialize)]
struct DomainQuery {
    user_id: String,
    workspace_id: String,
    project_id: Option<String>,
    session_id: String,
}

async fn domain_state(
    State(host): State<Host>, Query(query): Query<DomainQuery>,
) -> Result<Json<RunDomainControlState>, ApiError> {
    host.validate_user(&query.user_id)?;
    let scope = Scope { user_id: query.user_id, workspace_id: query.workspace_id, project_id: query.project_id };
    Ok(Json(blocking(move || host.harness.domain_control_state(&scope, &query.session_id)).await?))
}

async fn domain_states(
    State(host): State<Host>, RequestJson(queries): RequestJson<Vec<DomainQuery>>,
) -> Result<Json<Vec<RunDomainControlState>>, ApiError> {
    let mut domains = Vec::with_capacity(queries.len());
    for query in queries {
        host.validate_user(&query.user_id)?;
        let scope = Scope { user_id: query.user_id, workspace_id: query.workspace_id, project_id: query.project_id };
        domains.push((scope, query.session_id));
    }
    Ok(Json(blocking(move || host.harness.domain_control_states(&domains)).await?))
}

async fn domain_interruption(
    State(host): State<Host>, RequestJson(request): RequestJson<RunDomainInterruptionRequest>,
) -> Result<Response, ApiError> {
    host.validate_user(&request.scope.user_id)?;
    host.control_executor.clone().execute(move || {
        Ok(Json(host.harness.interrupt_domain(request)?).into_response())
    }).await
}

async fn domain_control(
    State(host): State<Host>,
    Json(request): Json<RunDomainControlRequest>,
) -> Result<Response, ApiError> {
    host.validate_user(&request.scope.user_id)?;
    host.control_executor.clone().execute(move || {
        let result = host.harness.control_domain(request)?;
        if result.state != RunDomainState::Paused {
            for id in &result.run_ids {
                host.drive(id.clone());
            }
        }
        Ok(Json(result).into_response())
    }).await
}

async fn pending_tools(
    State(host): State<Host>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.pending_tools(&id)).await
}

#[derive(Deserialize)]
struct ToolReply {
    #[serde(default)]
    ack: bool,
}

async fn tool_result(
    State(host): State<Host>,
    Path(id): Path<String>,
    Query(reply): Query<ToolReply>,
    RequestJson(request): RequestJson<ToolResultRequest>,
) -> Result<Response, ApiError> {
    let mode = if reply.ack { reconciliation::Delivery::Acknowledge } else { reconciliation::Delivery::Complete };
    reconciliation::record_result(host, id, request, mode).await
}

async fn update_model(
    State(host): State<Host>,
    Path(id): Path<String>,
    Json(request): Json<ModelUpdateRequest>,
) -> Result<Response, ApiError> {
    blocking_json(move || {
        let snapshot = host.harness.update_model_command(&id, request)?;
        if snapshot.status == RunStatus::Ready {
            host.drive(id);
        }
        Ok(snapshot)
    }).await
}

async fn model_dependencies(
    State(host): State<Host>,
    Path(id): Path<String>,
    Json(request): Json<ModelDependenciesRequest>,
) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.model_dependencies(&id, request)).await
}

async fn update_budget(
    State(host): State<Host>,
    Path(id): Path<String>,
    Json(request): Json<BudgetUpdateRequest>,
) -> Result<Response, ApiError> {
    blocking_json(move || {
        let snapshot = host.harness.update_budget_command(&id, request)?;
        if snapshot.status == RunStatus::Ready {
            host.drive(id);
        }
        Ok(snapshot)
    }).await
}

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<usize>,
}

async fn index(
    State(host): State<Host>,
    Query(query): Query<RunIndexQuery>,
) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.run_index(&query)).await
}

async fn research_bindings(
    State(host): State<Host>,
    RequestJson(request): RequestJson<ResearchRunBindingsRequest>,
) -> Result<Response, ApiError> {
    for binding in &request.bindings {
        host.validate_user(&binding.scope.user_id)?;
    }
    blocking_json(move || host.harness.register_research_runs(request)).await
}

async fn list(
    State(host): State<Host>,
    Query(query): Query<ListQuery>,
) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.list_runs(query.limit.unwrap_or(50).min(1_000))).await
}

async fn initial_messages(State(host): State<Host>, Path(id): Path<String>) -> Result<Response, ApiError> {
    let body = blocking(move || host.harness.initial_messages_json(&id)).await?;
    Ok(([(axum::http::header::CONTENT_TYPE, "application/json")], body).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservedRun {
    observed_revision: u64,
    observed_event: u64,
    observed_status: RunStatus,
    observed_stream: Option<u64>,
}

#[derive(serde::Serialize)]
struct Unchanged {
    unchanged: RunControlState,
}

async fn snapshot(
    State(host): State<Host>, Path(id): Path<String>, uri: axum::http::Uri,
) -> Result<Response, ApiError> {
    // Only a complete observation opts in. Older and partial requests still
    // receive a full snapshot, as does any Run with work for the caller.
    let observed = uri.query().and_then(|_| Query::<ObservedRun>::try_from_uri(&uri).ok());
    blocking(move || {
        if let Some(Query(previous)) = observed {
            let state = host.harness.run_control_state(&id)?;
            if matches!(state.status, RunStatus::Ready | RunStatus::Running)
                && state.waiting_reason.is_none()
                && state.revision == previous.observed_revision
                && state.last_event_seq == Some(previous.observed_event)
                && state.status == previous.observed_status
                && state.stream_after_seq == previous.observed_stream
                && host.harness.pending_tools(&id)?.is_empty()
            {
                return Ok(Json(Unchanged { unchanged: state }).into_response());
            }
        }
        Ok(Json(host.harness.get_run(&id)?).into_response())
    }).await
}

async fn observation(State(host): State<Host>, Path(id): Path<String>) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.read_observation(&id)).await
}

async fn run_state(
    State(host): State<Host>,
    Path(id): Path<String>,
) -> Result<Json<RunControlState>, ApiError> {
    blocking(move || host.harness.run_control_state(&id))
        .await
        .map(Json)
}

async fn create(
    State(host): State<Host>,
    RequestJson(request): RequestJson<CreateRunRequest>,
) -> Result<Response, ApiError> {
    host.validate_user(&request.spec.scope.user_id)?;
    blocking_json(move || {
        let snapshot = host.harness.submit_command(request)?;
        host.drive(snapshot.spec.run_id.clone());
        Ok(snapshot)
    }).await
}

async fn input(
    State(host): State<Host>,
    Path(id): Path<String>,
    RequestJson(request): RequestJson<InputRequest>,
) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.input_command(&id, request)).await
}

async fn control(
    host: Host,
    id: String,
    operation: &'static str,
    request: ControlRequest,
) -> Result<Response, ApiError> {
    host.control_executor.clone().execute(move || {
        let snapshot = host.harness.control_command(&id, operation, request)?;
        if operation == "resume" || snapshot.status == RunStatus::Cancelling {
            host.drive(id);
        }
        Ok(Json(snapshot).into_response())
    }).await
}

async fn pause(
    State(host): State<Host>,
    Path(id): Path<String>,
    Json(request): Json<ControlRequest>,
) -> Result<Response, ApiError> {
    control(host, id, "pause", request).await
}
async fn resume(
    State(host): State<Host>,
    Path(id): Path<String>,
    Json(request): Json<ControlRequest>,
) -> Result<Response, ApiError> {
    control(host, id, "resume", request).await
}
async fn cancel(
    State(host): State<Host>,
    Path(id): Path<String>,
    Json(request): Json<ControlRequest>,
) -> Result<Response, ApiError> {
    control(host, id, "cancel", request).await
}
