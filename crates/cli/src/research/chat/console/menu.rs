use super::{clip, paint, Tone};

pub(super) type Entry = (&'static str, &'static str);

const HOME: &[Entry] = &[
    ("/resume", "Find and open a study"),
    ("/projects", "Choose a project for this study"),
    ("/project-new ", "Create and select a project"),
    ("/goal-file ", "Load a research objective from a file"),
    ("/reference ", "Link a server path, workspace URI or URL"),
    ("/briefing ", "Copy a local file or directory"),
    ("/sources-file ", "Attach Knowledge or Universe selections"),
    ("/status", "Check the latest study"),
    ("/remove ", "Remove an attached item by number"),
    ("/clear", "Remove materials added here"),
    ("/help", "Show examples"),
    ("/exit", "Return to the shell"),
];

const RECIPIENTS: &[Entry] = &[
    ("/to all", "Default routing"),
    ("/to Spirit", "Spirit"),
    ("/to Agent1", "Orchestrator"),
    ("/to Agent2", "Constructor"),
    ("/to Agent3", "Actuator"),
    ("/to Agent4", "Preceptor"),
];

const CHAT: &[Entry] = &[
    ("/status", "See progress and active tasks"),
    ("/study", "Open the live research overview"),
    ("/progress", "Read the saved progress and next steps"),
    ("/views", "All views and resources (F1)"),
    ("/observe", "Ask Copilot outside the main chat"),
    ("/sessions", "Browse and open studies"),
    ("/projects", "Choose or create a project"),
    ("/knowledge", "Search sources"),
    ("/extensions", "Browse session extensions"),
    ("/env", "Inspect execution environments"),
    ("/schedules", "Inspect scheduled tasks"),
    ("/goal", "Read the full research objective"),
    ("/revise", "Edit the current research objective"),
    ("/steps", "Review recent steps"),
    ("/activity", "Expand or fold tools and file lists (F5)"),
    ("/decisions", "See questions awaiting your answer"),
    ("/results", "Open the results browser"),
    ("/outputs", "Read published or current files (/outputs 2 1 [current] [--offset N])"),
    ("/files", "Browse this study's files"),
    ("/budget", "Check steps and token use"),
    ("/history", "Read earlier messages"),
    ("/jobs", "See commands and their execution IDs"),
    ("/trace", "Inspect saved tool calls (F6)"),
    ("/tool ", "Inspect by number or Turn file and call number"),
    ("/input ", "Read original JSON from the first Turn or an Inputs file"),
    ("/new", "Start another study"),
    ("/switch", "Open another study"),
    ("/answer ", "Reply to a question by number"),
    (
        "/choose ",
        "Select options and add notes to a group of questions",
    ),
    ("/to ", "Choose a recipient or send to all"),
    ("/pause", "Pause research"),
    ("/resume", "Continue paused research"),
    ("/start", "Start a research loop"),
    ("/cancel", "Stop research"),
    ("/retry", "Continue the current reply"),
    ("/retry-step", "Retry an interrupted step or handoff"),
    ("/pending", "List unconfirmed messages"),
    ("/retry-send", "Resend a saved message"),
    ("/discard-send ", "Remove a saved message by ID"),
    ("/help", "All commands and shortcuts"),
    ("/exit", "Detach from this study"),
];

#[derive(Default)]
pub(super) struct Menu {
    pub index: usize,
    pub hidden: bool,
}

impl Menu {
    pub fn options(&self, home: bool, text: &[char]) -> Vec<Entry> {
        if self.hidden || text.first() != Some(&'/') || text.len() > 16 {
            return Vec::new();
        }
        let prefix: String = text.iter().collect();
        // Keep the first menu short. A typed prefix searches the complete set,
        // including recovery commands. Legacy aliases still work when typed in full.
        if !home && prefix == "/" {
            return CHAT
                .iter()
                .copied()
                .filter(|(name, _)| {
                    matches!(
                        *name,
                        "/views" | "/observe" | "/outputs" | "/files" | "/history" | "/help"
                    )
                })
                .collect();
        }
        if !home && prefix.starts_with("/to ") {
            let name = prefix[4..].trim_start().to_ascii_lowercase();
            return RECIPIENTS
                .iter()
                .copied()
                .filter(|(s, label)| {
                    s[4..].to_ascii_lowercase().starts_with(&name)
                        || label.to_ascii_lowercase().starts_with(&name)
                })
                .collect();
        }
        if prefix.contains(char::is_whitespace) {
            return Vec::new();
        }
        let commands = if home { HOME } else { CHAT };
        let mut matches: Vec<_> = commands
            .iter()
            .copied()
            .filter(|(s, _)| s.starts_with(&prefix))
            .collect();
        matches.sort_by_key(|(command, _)| command.trim_end() != prefix);
        matches
    }

    pub fn rows(&self, items: &[Entry], width: usize, count: usize) -> Vec<String> {
        if count == 0 || items.is_empty() {
            return vec![];
        }
        let first = (self.index + 1).saturating_sub(count);
        items
            .iter()
            .enumerate()
            .skip(first)
            .take(count)
            .map(|(i, (key, description))| {
                let active = i == self.index;
                let marker = if active { "›" } else { " " };
                let name = key.trim_end();
                let key = format!(" {marker} {name:<16}");
                let tone = if active { Tone::Selected } else { Tone::Accent };
                if width < 32 {
                    return paint(tone, clip(key.trim_end(), width));
                }
                let explanation = clip(description, width.saturating_sub(key.chars().count()));
                if active {
                    paint(tone, format!("{key}{explanation}"))
                } else {
                    paint(tone, key) + &paint(Tone::Muted, explanation)
                }
            })
            .collect()
    }
}

#[test]
fn short_menu_preserves_direct_access_to_all_commands() {
    let menu = Menu::default();
    let common = menu.options(false, &['/']);
    assert_eq!(common.len(), 6);
    assert!(common.iter().any(|(key, _)| *key == "/help"));
    assert!(common.iter().all(|(key, _)| !changes_study(key)));
    assert!(menu
        .options(false, &['/', 'r', 'e'])
        .iter()
        .any(|(key, _)| *key == "/retry-step"));
    assert!(menu.options(false, &['/', 'p', 'a', 'r']).is_empty());
}

pub(super) fn changes_study(command: &str) -> bool {
    matches!(
        command,
        "/cancel" | "/pause" | "/resume" | "/start" | "/retry" | "/retry-step" | "/retry-send"
    )
}

#[test]
fn complete_commands_take_precedence_over_longer_matches() {
    let menu = Menu::default();
    for (home, commands) in [(true, HOME), (false, CHAT)] {
        for entry in commands {
            let typed: Vec<_> = entry.0.trim_end().chars().collect();
            assert_eq!(menu.options(home, &typed).first(), Some(entry));
        }
    }
}
