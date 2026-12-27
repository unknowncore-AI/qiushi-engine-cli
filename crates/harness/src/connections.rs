//! Saved model endpoints and named service credentials. Public configuration never
//! includes the credential value; adapters resolve it only when making a call.
use crate::{domain_control, recovery::selected_model, store, Harness, HarnessError, Result};
use aros_execution::Workspace;
use aros_protocol::{
    ErrorInfo, ModelConfig, ModelConnection, ModelConnectionCredential, ModelConnectionWrite,
    ModelDiscoveryRequest, ModelMetadataRequest, RunEventKind, RunSnapshot, RunStatus,
    StoredCredential, StoredCredentialWrite,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

#[derive(Serialize, Deserialize)]
struct SavedConnection {
    label: String,
    model: ModelConfig,
    key: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct SavedCredential {
    label: String,
    key: Option<String>,
}

pub(crate) struct Connections {
    files: Workspace,
    policy: aros_mcp::ConnectionPolicy,
    entries: Mutex<BTreeMap<String, SavedConnection>>,
    credentials: Mutex<BTreeMap<String, SavedCredential>>,
}

impl Connections {
    #[cfg(test)]
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_policy(path, aros_mcp::ConnectionPolicy::default())
    }

    pub fn open_with_policy(path: &Path, policy: aros_mcp::ConnectionPolicy) -> Result<Self> {
        let files = Workspace::open(path).map_err(|e| HarnessError::Execution(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(files.root(), std::fs::Permissions::from_mode(0o700))?;
        }
        let file = files.root().join("models.json");
        let entries = match std::fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e.into()),
        };
        let credentials = match std::fs::read(files.root().join("credentials.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            files,
            policy,
            entries: Mutex::new(entries),
            credentials: Mutex::new(credentials),
        })
    }

    fn public(&self, id: &str, saved: &SavedConnection) -> ModelConnection {
        ModelConnection {
            connection_id: id.into(),
            label: saved.label.clone(),
            model: saved.model.clone(),
            configured: if let Some(name) = &saved.model.api_key_env {
                self.policy.environment_credential(name).is_ok_and(|value| !value.is_empty())
            } else {
                saved.model.credential_ref.is_none()
                    || saved.key.as_ref().is_some_and(|key| !key.is_empty())
            },
        }
    }

    pub fn resolve(&self, reference: &str) -> Result<String> {
        if let Some(id) = reference.strip_prefix("secret:") {
            return self.service_credential(id)?.api_key.ok_or_else(|| {
                HarnessError::Configuration(format!("service credential {id:?} has no configured key"))
            });
        }
        self.credential(reference, None)
    }

    pub fn resolve_model(&self, reference: &str, model: &ModelConfig) -> Result<String> {
        self.credential(reference, Some(model))
    }

    fn credential(&self, reference: &str, model: Option<&ModelConfig>) -> Result<String> {
        let id = reference
            .strip_prefix("connection:")
            .ok_or_else(|| HarnessError::Configuration("unknown credential reference".into()))?;
        let entries = self.entries.lock().map_err(|_| HarnessError::LockPoisoned)?;
        let saved = entries.get(id).ok_or_else(|| HarnessError::MissingModelKey(id.into()))?;
        if model.is_some_and(|model| !same_credential_route(model, &saved.model)) {
            return Err(HarnessError::Configuration(
                "This saved model connection now uses a different provider or API address. Select its current model for this Run before retrying.".into()));
        }
        saved.key.clone().ok_or_else(|| HarnessError::MissingModelKey(id.into()))
    }

    pub(crate) fn restored_key<'a>(
        &self,
        state: &'a RunSnapshot,
        error: &ErrorInfo,
        changed: Option<&str>,
    ) -> Result<Option<&'a str>> {
        let active = selected_model(state)?;
        let id_of = |model: &'a ModelConfig| {
            model.credential_ref.as_deref().and_then(|name| name.strip_prefix("connection:"))
        };
        let Some(id) = id_of(active) else { return Ok(None) };
        let rejected = error.details.get("rejected_routes").and_then(|routes| routes.as_array());
        let missing = if rejected.is_some() {
            error.details.get("source_missing_connection_id").and_then(|v| v.as_str()) == Some(id)
        } else if error.code != "configuration_incomplete" {
            false
        } else if let Some(name) = error.details.get("missing_connection_id") {
            name.as_str() == Some(id)
        } else {
            // Older waits recorded only the exact local error.
            error.message == HarnessError::MissingModelKey(id.into()).to_string()
        };
        if !missing { return Ok(None); }

        let entries = self.entries.lock().map_err(|_| HarnessError::LockPoisoned)?;
        let usable = |id: &str, model: &ModelConfig| {
            changed.is_none_or(|name| name == id) && entries.get(id).is_some_and(|saved| {
                saved.key.as_ref().is_some_and(|k| !k.is_empty()) && same_credential_route(model, &saved.model)
            })
        };
        if usable(id, active) { return Ok(Some(id)); }
        // An unselected route is relevant only if it actually failed for lack
        // of its key. Let normal fallback selection validate and prepare it.
        for failure in rejected.into_iter().flatten() {
            let Some(index) = failure["model_index"].as_u64() else { continue };
            if index <= u64::from(state.model_index) { continue; }
            let Some(model) = state.spec.fallback_models.get(index as usize - 1) else { continue };
            let Some(id) = id_of(model) else { continue };
            if failure["error"]["details"]["missing_connection_id"].as_str() == Some(id)
                && usable(id, model)
            {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    fn list(&self) -> Result<Vec<ModelConnection>> {
        Ok(self
            .entries
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?
            .iter()
            .map(|(id, saved)| self.public(id, saved))
            .collect())
    }

    fn saved_credential(&self, id: &str) -> Result<ModelConnectionCredential> {
        let entries = self.entries.lock().map_err(|_| HarnessError::LockPoisoned)?;
        let saved = entries
            .get(id)
            .ok_or_else(|| HarnessError::NotFound(format!("model connection {id}")))?;
        Ok(ModelConnectionCredential {
            api_key: saved.key.clone(),
        })
    }

    fn remove(&self, id: &str) -> Result<()> {
        let mut entries = self.entries.lock().map_err(|_| HarnessError::LockPoisoned)?;
        let Some(previous) = entries.remove(id) else {
            return Ok(());
        };
        let write = (|| {
            self.files.write("models.json", &serde_json::to_vec(&*entries)?, None)
                .map_err(|error| HarnessError::Execution(error.to_string()))?;
            Ok(())
        })();
        if write.is_err() {
            entries.insert(id.into(), previous);
        }
        write
    }

    fn public_credential(id: &str, saved: &SavedCredential) -> StoredCredential {
        StoredCredential {
            credential_id: id.into(),
            label: saved.label.clone(),
            configured: saved.key.as_ref().is_some_and(|key| !key.is_empty()),
        }
    }

    fn list_credentials(&self) -> Result<Vec<StoredCredential>> {
        Ok(self
            .credentials
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?
            .iter()
            .map(|(id, saved)| Self::public_credential(id, saved))
            .collect())
    }

    fn service_credential(&self, id: &str) -> Result<ModelConnectionCredential> {
        let credentials = self.credentials.lock().map_err(|_| HarnessError::LockPoisoned)?;
        let saved = credentials
            .get(id)
            .ok_or_else(|| HarnessError::NotFound(format!("service credential {id}")))?;
        Ok(ModelConnectionCredential {
            api_key: saved.key.clone(),
        })
    }

    fn save_credential(&self, id: &str, request: StoredCredentialWrite) -> Result<StoredCredential> {
        if id.is_empty()
            || !id.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        {
            return Err(HarnessError::InvalidRequest(
                "credential_id uses letters, digits, dash, underscore or dot".into(),
            ));
        }
        let mut credentials = self.credentials.lock().map_err(|_| HarnessError::LockPoisoned)?;
        let key = match request.api_key {
            Some(value) if value.is_empty() => None,
            Some(value) => Some(value),
            None => credentials.get(id).and_then(|saved| saved.key.clone()),
        };
        let saved = SavedCredential {
            label: request.label,
            key,
        };
        let public = Self::public_credential(id, &saved);
        let old = credentials.insert(id.into(), saved);
        let write = self
            .files
            .write("credentials.json", &serde_json::to_vec(&*credentials)?, None)
            .map_err(|e| HarnessError::Execution(e.to_string()));
        if let Err(error) = write {
            if let Some(old) = old {
                credentials.insert(id.into(), old);
            } else {
                credentials.remove(id);
            }
            return Err(error);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                self.files.root().join("credentials.json"),
                std::fs::Permissions::from_mode(0o600),
            )?;
        }
        Ok(public)
    }

    fn save(&self, request: ModelConnectionWrite) -> Result<ModelConnection> {
        crate::model::capabilities::validate(&request.model)?;
        if request.connection_id.is_empty()
            || !request
                .connection_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        {
            return Err(HarnessError::InvalidRequest(
                "connection_id uses letters, digits, dash, underscore or dot".into(),
            ));
        }
        let url = reqwest::Url::parse(&request.model.base_url)
            .map_err(|_| HarnessError::InvalidRequest("model base_url must be HTTP(S)".into()))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(HarnessError::InvalidRequest(
                "model base_url must be HTTP(S) without embedded credentials".into(),
            ));
        }
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        let key = match request.api_key {
            Some(value) if value.is_empty() => None,
            Some(value) => Some(value),
            None => entries
                .get(&request.connection_id)
                .and_then(|saved| saved.key.clone()),
        };
        let mut model = request.model;
        // A saved connection owns its key reference; the value never enters a Run.
        if key.is_some() {
            model.api_key_env = None;
            model.credential_ref = Some(format!("connection:{}", request.connection_id));
        } else {
            model.credential_ref = None;
        }
        let saved = SavedConnection {
            label: request.label,
            model,
            key,
        };
        let public = self.public(&request.connection_id, &saved);
        let old = entries.insert(request.connection_id.clone(), saved);
        let write = self
            .files
            .write("models.json", &serde_json::to_vec(&*entries)?, None)
            .map_err(|e| HarnessError::Execution(e.to_string()));
        if let Err(error) = write {
            if let Some(old) = old {
                entries.insert(request.connection_id, old);
            } else {
                entries.remove(&request.connection_id);
            }
            return Err(error);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                self.files.root().join("models.json"),
                std::fs::Permissions::from_mode(0o600),
            )?;
        }
        Ok(public)
    }
}

// Keys may rotate while a Run waits, but a replacement connection must not
// send its new credential to that Run's formerly selected service.
fn same_credential_route(requested: &ModelConfig, saved: &ModelConfig) -> bool {
    fn protocol(name: &str) -> &str {
        match name {
            "openai" | "openai-compatible" | "openai_compatible" => "openai_compatible",
            other => other,
        }
    }
    fn endpoint(base: &str) -> Option<reqwest::Url> {
        let mut url = reqwest::Url::parse(base).ok()?;
        url.set_fragment(None);
        let path = url.path().trim_end_matches('/').to_owned();
        url.set_path(&path);
        Some(url)
    }
    protocol(&requested.provider) == protocol(&saved.provider)
        && matches!((endpoint(&requested.base_url), endpoint(&saved.base_url)),
            (Some(left), Some(right)) if left == right)
}

impl Harness {
    /// Preview an unsaved connection. Model selection and persistence happen
    /// only after the caller chooses from the returned directory.
    pub async fn discover_models(
        &self,
        request: ModelDiscoveryRequest,
    ) -> Result<serde_json::Value> {
        let model = ModelConfig {
            provider: request.provider,
            base_url: request.base_url,
            credential_ref: request.credential_ref,
            api_key_env: request.api_key_env,
            provider_options: request.provider_options,
            request_timeout_ms: request.request_timeout_ms,
            ..Default::default()
        };
        self.inner
            .model
            .discover_catalog(&model, request.api_key.as_deref())
            .await
    }

    pub async fn model_metadata(&self, request: ModelMetadataRequest) -> Result<serde_json::Value> {
        let model = ModelConfig {
            provider: request.provider,
            base_url: request.base_url,
            ..Default::default()
        };
        self.inner
            .model
            .public_metadata(&model, &request.model_ids)
            .await
    }

    /// Read the complete native catalog and its declared metadata without inference.
    pub async fn model_catalog(&self, model: &ModelConfig) -> Result<serde_json::Value> {
        self.inner.model.discover_catalog(model, None).await
    }
    pub async fn connection_catalog(&self, id: &str) -> Result<serde_json::Value> {
        let model = self
            .model_connections()?
            .into_iter()
            .find(|c| c.connection_id == id)
            .ok_or_else(|| HarnessError::NotFound(format!("model connection {id}")))?
            .model;
        self.model_catalog(&model).await
    }
    pub fn model_connections(&self) -> Result<Vec<ModelConnection>> {
        self.inner.connections.list()
    }

    pub fn connection_policy(&self) -> &aros_mcp::ConnectionPolicy {
        &self.inner.connections.policy
    }

    pub fn model_connection_credential(&self, id: &str) -> Result<ModelConnectionCredential> {
        self.inner.connections.saved_credential(id)
    }
    pub fn save_model_connection(&self, request: ModelConnectionWrite) -> Result<ModelConnection> {
        self.save_model_connection_with_wakeups(request).map(|(saved, _)| saved)
    }

    /// Return the runs the host must schedule after the state change commits.
    pub fn save_model_connection_with_wakeups(
        &self,
        request: ModelConnectionWrite,
    ) -> Result<(ModelConnection, Vec<String>)> {
        let saved = self.inner.connections.save(request)?;
        let ready = if saved.model.credential_ref.is_some() {
            self.wake_configuration_waiters(Some(&saved.connection_id))?
        } else {
            Vec::new()
        };
        Ok((saved, ready))
    }

    pub(crate) fn wake_configuration_waiters(&self, changed: Option<&str>) -> Result<Vec<String>> {
        if changed.is_none() {
            let saved = self.inner.connections.entries.lock().map_err(|_| HarnessError::LockPoisoned)?;
            if !saved.values().any(|entry| entry.key.is_some()) {
                return Ok(Vec::new());
            }
        }
        let store = &self.inner.store;
        let mut db = store.connection.lock().map_err(|_| HarnessError::LockPoisoned)?;
        let tx = db.transaction()?;
        let candidates = {
            let mut query = tx.prepare(store::queries::CONFIGURATION_WAITS)?;
            query.query_map([], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut ready = Vec::new();
        let mut updated = Vec::new();
        for id in candidates {
            let mut state = store::get_state(&tx, &id)?;
            let Some(error) = &state.error else { continue };
            let Some(connection) = self.inner.connections.restored_key(&state, error, changed)? else {
                continue;
            };
            let event = serde_json::json!({"status":"ready","reason":"credential_configured","connection_id":connection});
            state.status = RunStatus::Ready;
            state.waiting_reason = None;
            state.error = None;
            store::emit(&tx, &mut state, RunEventKind::StatusChanged, event)?;
            domain_control::enforce(&tx, &mut state)?;
            store::save_state(&tx, &state)?;
            if state.status == RunStatus::Ready {
                ready.push(id.clone());
            }
            updated.push(id);
        }
        tx.commit()?;
        drop(db);
        store.notify_states(&updated)?;
        Ok(ready)
    }

    pub fn delete_model_connection(&self, id: &str) -> Result<()> {
        self.inner.connections.remove(id)
    }

    pub fn stored_credentials(&self) -> Result<Vec<StoredCredential>> {
        self.inner.connections.list_credentials()
    }

    pub fn stored_credential_value(&self, id: &str) -> Result<ModelConnectionCredential> {
        self.inner.connections.service_credential(id)
    }

    pub fn save_stored_credential(&self, id: &str, request: StoredCredentialWrite) -> Result<StoredCredential> {
        self.inner.connections.save_credential(id, request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aros_protocol::ModelCapabilities;

    #[test]
    fn failed_account_deletion_keeps_the_saved_connection() {
        let directory = tempfile::tempdir().unwrap();
        let connections = Connections::open(directory.path()).unwrap();
        connections.save(ModelConnectionWrite {
            connection_id: "selected".into(), label: "Selected".into(),
            api_key: Some("fixture-key".into()),
            model: ModelConfig { base_url: "https://example.test".into(), ..Default::default() },
        }).unwrap();
        let file = directory.path().join("models.json");
        let bytes = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(connections.remove("selected").is_err());
        assert_eq!(connections.resolve("connection:selected").unwrap(), "fixture-key");
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, bytes).unwrap();
        connections.remove("selected").unwrap();
        assert!(Connections::open(directory.path()).unwrap().list().unwrap().is_empty());
    }

    #[test]
    fn saved_environment_connection_is_available_only_when_assigned() {
        let directory = tempfile::tempdir().unwrap();
        let key = format!("ORIGO_CONNECTION_TEST_{}", uuid::Uuid::new_v4().simple());
        std::env::set_var(&key, "synthetic-host-token");
        let mut policy = aros_mcp::ConnectionPolicy { ambient_credentials: false, ..Default::default() };
        let connection = Connections::open_with_policy(directory.path(), policy.clone()).unwrap();
        let saved = connection.save(ModelConnectionWrite {
            connection_id: "environment".into(), label: "Fixture".into(), api_key: None,
            model: ModelConfig { base_url: "https://example.test".into(), model: "fixture".into(), api_key_env: Some(key.clone()), ..Default::default() },
        }).unwrap();
        assert!(!saved.configured);
        drop(connection);
        policy.allowed_environment.insert(key.clone());
        assert!(Connections::open_with_policy(directory.path(), policy).unwrap().list().unwrap()[0].configured);
        assert!(Connections::open(directory.path()).unwrap().list().unwrap()[0].configured);
        std::env::remove_var(key);
    }

    #[test]
    fn service_credentials_resolve_without_creating_or_replacing_model_connections() {
        let dir = tempfile::tempdir().unwrap();
        let connections = Connections::open(dir.path()).unwrap();
        let saved = connections.save_credential("library", StoredCredentialWrite {
            label: "Private library".into(), api_key: Some("service-fixture-key".into()),
        }).unwrap();
        assert!(saved.configured);
        assert_eq!(connections.resolve("secret:library").unwrap(), "service-fixture-key");
        assert!(connections.list().unwrap().is_empty());
        assert!(connections.resolve("connection:library").is_err());
        assert!(connections.resolve_model("secret:library", &ModelConfig::default()).is_err());
        assert!(!dir.path().join("models.json").exists());
        connections.save_credential("library", StoredCredentialWrite {
            label: "Private library".into(), api_key: Some(String::new()),
        }).unwrap();
        assert!(connections.resolve("secret:library").is_err());
        assert!(!connections.list_credentials().unwrap()[0].configured);
    }

    #[test]
    fn anthropic_output_connection_keeps_unspecified_distinct_from_user_limit() {
        let dir = tempfile::tempdir().unwrap();
        let connections = Connections::open(dir.path()).unwrap();
        let mut request = ModelConnectionWrite {
            connection_id: "anthropic".into(),
            label: "Research model".into(),
            model: ModelConfig {
                provider: "anthropic".into(),
                base_url: "https://example.test".into(),
                model: "catalog-model".into(),
                capabilities: Some(ModelCapabilities {
                    max_output_tokens: Some(65536),
                    ..Default::default()
                }),
                ..Default::default()
            },
            api_key: None,
        };
        connections.save(request.clone()).unwrap();
        assert_eq!(
            Connections::open(dir.path()).unwrap().list().unwrap()[0]
                .model
                .max_output_tokens,
            None
        );
        request.model.max_output_tokens = Some(4096);
        connections.save(request).unwrap();
        assert_eq!(
            Connections::open(dir.path()).unwrap().list().unwrap()[0]
                .model
                .max_output_tokens,
            Some(4096)
        );
    }

    #[test]
    fn configuring_a_saved_connection_wakes_matching_configuration_waits_only() {
        use aros_execution::LocalExecutor;
        use aros_protocol::{DomainRef, Message, MessageRole, RunSpec, RunStatus, Scope};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let executor = Arc::new(
            LocalExecutor::open(dir.path().join("workspace"), dir.path().join("execution")).unwrap(),
        );
        let harness = Harness::open(dir.path().join("harness.sqlite"), executor.clone()).unwrap();
        let spec = |id: &str, base_url: &str, cred: &str| RunSpec {
            run_id: id.into(),
            domain: DomainRef { session_id: Some(format!("sess-{id}")), ..Default::default() },
            scope: Scope { user_id: "owner".into(), workspace_id: "ws".into(), ..Default::default() },
            workspace_root: executor.workspace().root().to_string_lossy().into(),
            model: ModelConfig {
                model: "fixture-model".into(),
                base_url: base_url.into(),
                credential_ref: Some(cred.into()),
                ..Default::default()
            },
            messages: vec![Message::text("m1", MessageRole::User, "Compare two estimates.")],
            ..Default::default()
        };

        for (id, url, cred) in [
            ("matching", "https://provider.example/v1", "connection:workload"),
            ("wrong-url", "https://other.example/v1", "connection:workload"),
            ("other-conn", "https://provider.example/v1", "connection:another"),
        ] {
            harness.submit_run(spec(id, url, cred)).unwrap();
            assert!(!harness.should_stop(id).unwrap());
            assert!(!harness.configured_route(id).unwrap());
            assert_eq!(harness.get_run(id).unwrap().status, RunStatus::Waiting);
            assert_eq!(harness.get_run(id).unwrap().waiting_reason.as_deref(), Some("configuration"));
        }

        // Save between the driver's failed lookup and its attempt to commit a wait.
        let pending = spec("concurrent", "https://provider.example/v1", "connection:workload");
        let model = pending.model.clone();
        harness.submit_run(pending).unwrap();
        assert!(!harness.should_stop("concurrent").unwrap());
        let lookup = harness.inner.connections.resolve_model("connection:workload", &model).unwrap_err();
        let write = ModelConnectionWrite {
            connection_id: "workload".into(),
            label: "Workload".into(),
            api_key: Some("fixture-key".into()),
            model: ModelConfig {
                model: "fixture-model".into(),
                base_url: "https://provider.example/v1".into(),
                ..Default::default()
            },
        };
        harness.save_model_connection(write.clone()).unwrap();
        assert!(harness.wait_model_error("concurrent", &model, "configuration", &lookup).unwrap());
        assert_eq!(harness.get_run("concurrent").unwrap().status, RunStatus::Running);

        let matching = harness.get_run("matching").unwrap();
        assert_eq!(matching.status, RunStatus::Ready);
        assert_eq!(matching.waiting_reason, None);
        assert!(matching.error.is_none());

        assert_eq!(harness.get_run("wrong-url").unwrap().status, RunStatus::Waiting);
        assert_eq!(harness.get_run("other-conn").unwrap().status, RunStatus::Waiting);

        let invalid = HarnessError::Configuration("Unsupported model setting".into());
        assert!(!harness.wait_model_error("concurrent", &model, "configuration", &invalid).unwrap());
        assert!(harness.save_model_connection_with_wakeups(write).unwrap().1.is_empty());
        assert_eq!(harness.get_run("concurrent").unwrap().error.unwrap().message, invalid.to_string());
    }
}
