use super::{checked, endpoint, ResearchApi, Result, Scope, Value};
use clap::Args;

type Query = Vec<(&'static str, String)>;

#[derive(Args, Clone, Default)]
pub(super) struct ScopeArgs {
    #[arg(long, env = crate::USER_ENV, global = true)]
    pub user: Option<String>,
    #[arg(long, env = crate::WORKSPACE_ENV, global = true)]
    pub workspace: Option<String>,
    #[arg(long, global = true)]
    pub project: Option<String>,
}
impl ScopeArgs {
    pub fn resolve(&self, api: &ResearchApi) -> Result<Scope> {
        let capabilities = api.capabilities(false)?;
        self.resolve_with(api, &capabilities)
    }
    pub fn resolve_with(
        &self,
        api: &ResearchApi,
        capabilities: &aros_protocol::HostCapabilities,
    ) -> Result<Scope> {
        let (user_id, workspace_id) =
            if capabilities.workspace_mode == aros_protocol::WorkspaceMode::Account {
                let identity: Value = checked(
                    api.client
                        .get(endpoint(&api.base, &["auth", "session"])?)
                        .send()?,
                )?
                .json()?;
                let user = identity["user"]["id"]
                    .as_str()
                    .ok_or("Server identity has no user")?;
                let workspace = identity["user"]["workspace_id"]
                    .as_str()
                    .ok_or("Server identity has no workspace")?;
                if self.user.as_deref().is_some_and(|v| v != user)
                    || self.workspace.as_deref().is_some_and(|v| v != workspace)
                {
                    return Err(
                        "Research scope must match the authenticated account and workspace".into(),
                    );
                }
                (user.into(), workspace.into())
            } else {
                (
                    self.user.clone().unwrap_or_else(|| "local".into()),
                    self.workspace.clone().unwrap_or_else(|| "default".into()),
                )
            };
        Ok(Scope {
            user_id,
            workspace_id,
            project_id: self.project.clone(),
        })
    }
    pub fn query(&self, api: &ResearchApi) -> Result<Query> {
        Ok(self.query_with_workspace(api)?.0)
    }
    pub fn query_with_workspace(&self, api: &ResearchApi) -> Result<(Query, Option<String>)> {
        if let Some(route) = &api.shared {
            route.check_project(self.project.as_deref())?;
            return Ok((Vec::new(), None)); // The server injects the selected project's scope.
        }
        let caps = api.capabilities(false)?;
        let scope = self.resolve_with(api, &caps)?;
        let root = (caps.workspace_mode == aros_protocol::WorkspaceMode::Single
            && !caps.workspace_root.is_empty())
        .then_some(caps.workspace_root);
        Ok((query(&scope), root))
    }
    pub fn add_to_body(&self, api: &ResearchApi, body: &mut Value) -> Result<()> {
        if let Some(route) = &api.shared {
            route.check_project(self.project.as_deref())?;
        } else {
            body["scope"] = serde_json::to_value(self.resolve(api)?)?;
        }
        Ok(())
    }
}
pub(super) fn query(scope: &Scope) -> Query {
    let mut values = vec![
        ("user_id", scope.user_id.clone()),
        ("workspace_id", scope.workspace_id.clone()),
    ];
    if let Some(project) = &scope.project_id {
        values.push(("project_id", project.clone()));
    }
    values
}
pub(super) fn from_record(value: &Value) -> Result<Scope> {
    Ok(Scope {
        user_id: value["user_id"]
            .as_str()
            .ok_or("Research object has no user_id")?
            .into(),
        workspace_id: value["workspace_id"]
            .as_str()
            .ok_or("Research object has no workspace_id")?
            .into(),
        project_id: value["project_id"].as_str().map(str::to_owned),
    })
}
pub(super) fn pair(value: &str) -> std::result::Result<(String, String), String> {
    let (key, value) = value.split_once('=').ok_or("Use NAME=VALUE")?;
    if key.trim().is_empty() || value.trim().is_empty() {
        return Err("NAME and VALUE must contain text".into());
    }
    Ok((key.into(), value.into()))
}
