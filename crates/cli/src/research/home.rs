use super::{
    briefing,
    chat::{console::projects, Drafts, Home},
    display, picker,
    scope::ScopeArgs,
    Goal, ResearchApi, Result,
};
use std::{fs, path::PathBuf};

const HELP: &str = "Write the objective, constraints and expected results, or load a draft.
  /projects           Choose a project or work without one
  /project-new TITLE  Create and select a project
  /goal-file goal.md
  /reference workspace:///Knowledge/materials/optics
  /reference /srv/optics/measurements
  /sources-file selections.json
  /briefing ./templates
Use /remove N to detach one numbered material or /clear to detach all added here.
Use /resume to reopen a study. Start with // for a literal slash.";

pub(super) enum Choice {
    Start(String),
    Resume(String),
    Exit,
}

fn latest(api: &ResearchApi, scope: &ScopeArgs) -> Result<String> {
    let mut query = scope.query(api)?;
    query.extend([
        ("life", "active".into()),
        ("archive", "active".into()),
        ("limit", "1".into()),
    ]);
    let recent = api.request(&["sessions"], &query, None)?;
    let Some(id) = recent
        .as_array()
        .or_else(|| recent["items"].as_array())
        .and_then(|rows| rows.first())
        .and_then(|row| row["id"].as_str())
    else {
        return Ok("No sessions yet. Enter a research objective to start one.".into());
    };
    let session = api.workspace(id)?;
    Ok([
        display::subject(&session),
        api.conversation_status(&session),
        display::usage(&session),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join("\n"))
}

#[derive(PartialEq)]
enum Material {
    Link(String),
    Copy(PathBuf),
    Selection(PathBuf),
}

impl Material {
    fn read(command: &str, arg: &str) -> Result<Self> {
        let path = PathBuf::from(arg);
        Ok(match command {
            "/reference" => Self::Link(arg.into()),
            "/sources-file" => {
                if arg == "-" {
                    return Err("Use a JSON file here. Standard input is editing the goal.".into());
                }
                briefing::sources(vec![path.clone()], false)?;
                Self::Selection(path)
            }
            _ => {
                let kind = path
                    .symlink_metadata()
                    .map_err(|err| format!("{arg}: {err}"))?;
                if !kind.is_file() && !kind.is_dir() {
                    return Err(format!("Expected a regular file or directory at {arg}.").into());
                }
                Self::Copy(path)
            }
        })
    }

    fn label(&self) -> (&'static str, String) {
        match self {
            Self::Link(uri) => ("Link", uri.clone()),
            Self::Copy(path) => ("Copy", path.display().to_string()),
            Self::Selection(path) => ("Sources", path.display().to_string()),
        }
    }
}

pub(super) fn read(
    api: &ResearchApi,
    task: &mut Goal,
    data_dir: Option<&std::path::Path>,
    project_label: Option<String>,
    drafts: &mut Drafts,
) -> Result<Choice> {
    let mut scope = ScopeArgs {
        user: task.user.clone(),
        workspace: task.workspace.clone(),
        project: task.project.clone(),
    };
    let mut project_label = project_label.or_else(|| scope.project.clone());
    let input = &mut task.input;
    let mut materials: Vec<_> = input
        .reference
        .iter()
        .cloned()
        .map(Material::Link)
        .chain(input.briefing.iter().cloned().map(Material::Copy))
        .chain(input.sources_file.iter().cloned().map(Material::Selection))
        .map(|m| (None, m))
        .collect();
    let mut next = 1;
    let mut creation = projects::Creation::default();
    let mut home = Home::open(api, &scope, project_label.as_deref())?;
    loop {
        home.materials(materials.iter().map(|(id, item)| (*id, item.label())));
        let Some(line) = home.read()? else {
            return Ok(Choice::Exit);
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if line == "-" {
            home.note("Enter the objective here or use /goal-file PATH.");
            continue;
        }
        if !line.starts_with('/') || line.starts_with("//") {
            for (_, material) in materials.into_iter().filter(|(id, _)| id.is_some()) {
                match material {
                    Material::Link(uri) => input.reference.push(uri),
                    Material::Copy(path) => input.briefing.push(path),
                    Material::Selection(path) => input.sources_file.push(path),
                }
            }
            let goal = line
                .strip_prefix("//")
                .map(|text| format!("/{text}"))
                .unwrap_or(line);
            return Ok(Choice::Start(goal));
        }
        let (name, arg) = trimmed
            .split_once(char::is_whitespace)
            .unwrap_or((trimmed, ""));
        let arg = arg.trim();
        let message = match name {
            "/exit" if arg.is_empty() => return Ok(Choice::Exit),
            "/help" if arg.is_empty() => HELP.into(),
            "/status" if arg.is_empty() => {
                latest(api, &scope).unwrap_or_else(|err| err.to_string())
            }
            "/projects" if arg.is_empty() => {
                let (draft, cursor) = home.take_draft();
                drop(home);
                let picked = picker::select_project(api, &scope, &mut creation);
                if let Ok(Some(item)) = &picked {
                    creation = projects::Creation::default();
                    task.project = (!item.id.is_empty()).then(|| item.id.clone());
                    scope.project.clone_from(&task.project);
                    project_label = task.project.as_ref().map(|_| item.label.clone());
                }
                home = Home::open(api, &scope, project_label.as_deref())?;
                home.draft(draft, cursor);
                if let Err(err) = picked {
                    home.note(&err.to_string());
                }
                continue;
            }
            "/project-new" if arg.is_empty() => "Use /project-new TITLE.".into(),
            "/project-new" => match creation.prepare(arg).submit(api, &scope) {
                Ok(item) => {
                    creation = projects::Creation::default();
                    task.project = Some(item.id);
                    scope.project.clone_from(&task.project);
                    project_label = Some(item.label);
                    home.project(api, &scope, project_label.as_deref());
                    String::new()
                }
                Err(err) => err.to_string(),
            },
            "/resume" if arg.is_empty() => {
                let (draft, cursor) = home.take_draft();
                drop(home);
                let picked = scope
                    .query(api)
                    .and_then(|query| picker::select_session(api, &query));
                let result = match picked {
                    Ok(Some(id)) if draft.is_empty() && materials.is_empty() => {
                        return Ok(Choice::Resume(id))
                    }
                    // A temporary visit must not turn a draft into a message to another study.
                    Ok(Some(id)) => super::join(api.clone(), &id, data_dir, drafts),
                    Ok(None) => Ok(()),
                    Err(err) => Err(err),
                };
                home = Home::open(api, &scope, project_label.as_deref())?;
                home.draft(draft, cursor);
                if let Err(err) = result {
                    home.note(&err.to_string());
                }
                continue;
            }
            "/clear" if arg.is_empty() => {
                materials.retain(|(id, _)| id.is_none());
                "Cleared materials added here.".into()
            }
            "/remove" => {
                if let Some(index) = arg
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| materials.iter().position(|(id, _)| *id == Some(n)))
                {
                    let (_, item) = materials.remove(index);
                    format!("Detached  {}", item.label().1)
                } else {
                    "Use /remove N with a numbered material.".into()
                }
            }
            "/reference" if arg.is_empty() => "Use /reference PATH, URI or URL.".into(),
            "/goal-file" | "/briefing" | "/sources-file" if arg.is_empty() => {
                format!("Use {name} PATH.")
            }
            _ if arg.contains(['\n', '\r', '\0']) => "Enter one location per command.".into(),
            "/goal-file" => match fs::read_to_string(arg) {
                Ok(text) if text.trim().is_empty() => format!("The goal in {arg} is empty."),
                Ok(text) => {
                    let mut text = display::plain(&text.replace("\r\n", "\n").replace('\r', "\n"));
                    if text.starts_with('/') {
                        text.insert(0, '/');
                    }
                    home.note(&format!("Loaded  {arg}"));
                    home.draft(text.chars().collect(), 0);
                    continue;
                }
                Err(err) => format!("Cannot read goal {arg}: {err}"),
            },
            "/reference" | "/briefing" | "/sources-file" => match Material::read(name, arg) {
                Ok(item) if materials.iter().any(|(_, old)| *old == item) => {
                    format!("Already attached  {arg}")
                }
                Ok(item) => {
                    materials.push((Some(next), item));
                    next += 1;
                    String::new()
                }
                Err(err) => err.to_string(),
            },
            _ => format!("Unknown command {name}. Use /help or start with // for a literal slash."),
        };
        home.note(&message);
    }
}
