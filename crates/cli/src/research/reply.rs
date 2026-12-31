//! Current-reply presentation and recovery over the shared Host protocol.
use super::{checked, display, endpoint, field, ResearchApi, Result, Value};
use std::{error::Error, io, time::Duration};

pub(super) fn active_main(run: &Value) -> bool {
    matches!(
        field(run, "actor"),
        "Agent1" | "Agent2" | "Agent3" | "Agent4" | "SessionSpirit"
    ) && matches!(
        field(run, "kind"),
        "core" | "spirit" | "dialogue" | "branch"
    ) && !matches!(field(run, "status"), "completed" | "cancelled" | "failed")
}

pub(super) fn current(session: &Value) -> Option<&Value> {
    // Research selects the blocking Run even when a newer dialogue is active.
    // Only older servers without this field need a chronological fallback.
    let mut active = session["runs"]
        .as_array()?
        .iter()
        .rev()
        .filter(|run| active_main(run));
    if let Some(main) = session.get("main_run") {
        let id = main["id"].as_str()?;
        active.find(|run| run["id"] == id)
    } else {
        active.next()
    }
}

fn model_wait(run: &Value) -> bool {
    field(run, "status") == "waiting"
        && matches!(
            field(run, "waiting_reason"),
            "model_error"
                | "model_recovery"
                | "provider_unavailable"
                | "model_limit"
                | "output_limit"
                | "configuration"
        )
}

impl ResearchApi {
    pub(super) fn reply_url(&self, run: &str, tail: &[&str]) -> Result<reqwest::Url> {
        let mut path = vec!["runs", run];
        path.extend_from_slice(tail);
        if let Some(route) = &self.shared {
            route.endpoint(&self.base, &path)
        } else {
            path.insert(0, "v1");
            endpoint(&self.base, &path)
        }
    }

    pub(super) fn reply_request(
        &self,
        run: &str,
        tail: &[&str],
        body: Option<&Value>,
    ) -> Result<Value> {
        let url = self.reply_url(run, tail)?;
        let request = match body {
            Some(body) => self.client.post(url).json(body),
            None => self.client.get(url),
        };
        Ok(checked(request.timeout(Duration::from_secs(30)).send()?)?.json()?)
    }

    pub(super) fn reply_to_retry(&self, session: &str) -> Result<(String, u64)> {
        let session = self.workspace(session)?;
        if field(&session, "status") == "paused" || !session["deleted_at"].is_null() {
            return Err(
                "This conversation is paused or in the trash; its current reply was not resumed."
                    .into(),
            );
        }
        let run = current(&session).ok_or("No current reply is waiting to be retried.")?;
        let id = field(run, "id");
        let state = self.reply_request(id, &["state"], None)?;
        if !model_wait(&state) {
            return Err("The current reply is not waiting for a model retry. Use /status to read its current state.".into());
        }
        Ok((id.to_owned(), super::number(&state, "revision")?))
    }

    pub(super) fn conversation_status(&self, session: &Value) -> String {
        let mut text = display::status(session);
        let Some(meta) = current(session) else {
            return text;
        };
        match field(session, "status") {
            "waiting_for_model" => (),
            "needs_attention" if model_wait(meta) => (),
            _ => return text,
        }
        match self.reply_request(field(meta, "id"), &["state"], None) {
            Ok(run) if model_wait(&run) => {
                let error = &run["error"];
                let reason = match field(error, "code") {
                    "output_limit" => "The model reached its single-response output limit; the saved partial response can continue.",
                    "timeout" => "The model request timed out.",
                    "quota_exhausted" => "The model provider reported exhausted credits or quota.",
                    "authentication" => "The model provider rejected the credentials.",
                    "configuration_incomplete" => "The model connection is incomplete.",
                    "rate_limited" => "The model provider is rate limiting requests.",
                    "service_unavailable" => "The model provider is temporarily unavailable.",
                    "network" => "The connection to the model provider failed.",
                    "stream_interrupted" => "The model reply stream was interrupted.",
                    _ => "The current reply is waiting for the model.",
                };
                text.push_str(&format!("\n{reason}"));
                if !field(error, "message").is_empty() {
                    text.push_str(&format!("\n{}", display::plain(field(error, "message"))));
                }
                text.push_str("\nUse /retry in chat to retry this reply; completed messages and tool results stay in place.");
            }
            Ok(_) => {
                text.push_str("\nThe reply state has changed; conversation updates will follow.")
            }
            Err(error) => text.push_str(&format!(
                "\nCould not read the current reply: {}",
                request_failure(error.as_ref()).1
            )),
        }
        text
    }
}

// A transport error's Display includes the request URL but omits its cause.
pub(super) fn request_failure(error: &(dyn Error + 'static)) -> (&'static str, String) {
    let Some(request) = error.downcast_ref::<reqwest::Error>() else {
        let code = if error.is::<crate::ApiFailure>() {
            "http_error"
        } else {
            "invalid_response"
        };
        return (code, display::plain(&error.to_string()));
    };
    let causes = || std::iter::successors(request.source(), |&e| e.source());
    let (code, message) = if request.is_timeout() {
        ("timeout", "The research service request timed out.")
    } else if request.is_connect() {
        if causes().any(|e| {
            e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
        }) {
            (
                "connection_refused",
                "The connection to the research service was refused.",
            )
        } else {
            ("cannot_connect", "Cannot connect to the research service.")
        }
    } else if causes().any(|e| e.is::<serde_json::Error>()) {
        (
            "invalid_json",
            "The research service returned invalid JSON.",
        )
    } else if request.is_decode() || request.is_body() {
        (
            "incomplete_response",
            "Could not read the complete response from the research service.",
        )
    } else if request.is_request() {
        (
            "no_response",
            "No HTTP response was received from the research service.",
        )
    } else {
        ("request_failed", "The research service request failed.")
    };
    (code, message.into())
}

#[test]
fn a_newer_branch_does_not_redirect_a_blocked_reply() {
    use serde_json::json;
    let mut session = json!({
        "main_run": {"id":"step","status":"waiting","waiting_reason":"configuration"},
        "runs": [
            {"id":"step","actor":"Agent3","kind":"core","status":"waiting","waiting_reason":"configuration"},
            {"id":"parallel","actor":"SessionSpirit","kind":"dialogue","status":"running"}
        ]
    });
    let selected = current(&session).unwrap();
    assert_eq!(selected["id"], "step");
    assert!(model_wait(selected));
    session["runs"][0]["status"] = "completed".into();
    assert!(current(&session).is_none());
    session["main_run"] = Value::Null;
    assert!(current(&session).is_none());
    session.as_object_mut().unwrap().remove("main_run");
    assert_eq!(current(&session).unwrap()["id"], "parallel");
}
