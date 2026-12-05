//! Session permission rules that keep a draft's agent to its draft, and
//! telling which paths are the draft.
//!
//! opencode layers a session's rules over its agent's, and the last rule
//! whose action and resource match wins; anything unmatched asks, which
//! [`crate::Agent`] rejects. A path inside the session's directory or
//! project is matched relative to the directory, any other by its absolute
//! path, both lexically: `/var` and `/private/var` differ on macOS, so
//! both forms are allowed.

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

/// One permission rule: `effect` for `action` on resources matching
/// `resource`, where `*` matches anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub action: String,
    pub resource: String,
    pub effect: Effect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Allow,
    Deny,
    Ask,
}

impl Rule {
    pub fn new(action: &str, resource: &str, effect: Effect) -> Self {
        Self {
            action: action.to_owned(),
            resource: resource.to_owned(),
            effect,
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        let effect = match self.effect {
            Effect::Allow => "allow",
            Effect::Deny => "deny",
            Effect::Ask => "ask",
        };
        json!({"action": self.action, "resource": self.resource, "effect": effect})
    }
}

/// Actions a draft's agent never takes. A wholly denied action's tools are
/// left out of the model's tool list.
///
/// - `edit` covers the edit, write and patch tools; the draft is allowed
///   after.
/// - `execute` is Code Mode, which runs scripts that call the other tools.
/// - `subagent` starts agents with rules of their own.
/// - `question` waits for answers nobody gives.
/// - `cd` moves the session to another directory.
/// - `automation_*`, `machine_*` and `opencode_*` schedule runs, reach
///   other machines and change opencode's own sessions. The worktree tools
///   of `opencode_*` ask for `edit` instead, so they stay listed, but the
///   `edit` denial refuses them.
/// - `generate_*` makes images and videos.
const DENIED: &[&str] = &[
    "edit",
    "execute",
    "subagent",
    "question",
    "cd",
    "automation_*",
    "machine_*",
    "opencode_*",
    "generate_*",
];

/// The rules for a session in `cwd` whose agent may edit only `draft`:
/// the actions above are denied, then edits of the draft and access to its
/// directory allowed. Shell commands stay open, as with the other
/// backends; [`DraftPaths`] tells the writes that changed the draft.
pub fn draft_rules(draft: &Path, cwd: &Path) -> Vec<Rule> {
    let mut rules: Vec<Rule> = DENIED
        .iter()
        .map(|action| Rule::new(action, "*", Effect::Deny))
        .collect();
    let paths = DraftPaths::new(draft, cwd);
    for resource in paths.resources() {
        rules.push(Rule::new("edit", &resource, Effect::Allow));
    }
    for dir in paths.absolute.iter().filter_map(|path| path.parent()) {
        let resource = format!("{}/*", slashed(dir));
        if !rules.iter().any(|rule| rule.resource == resource) {
            rules.push(Rule::new("external_directory", &resource, Effect::Allow));
        }
    }
    rules
}

/// The forms of a draft's path, to tell when a tool's path is the draft.
#[derive(Debug, Clone)]
pub struct DraftPaths {
    cwd: PathBuf,
    /// As given and with its directory's symlinks resolved, without
    /// duplicates.
    absolute: Vec<PathBuf>,
}

impl DraftPaths {
    pub fn new(draft: &Path, cwd: &Path) -> Self {
        let given = normalize(&cwd.join(draft));
        let mut absolute = vec![given.clone()];
        if let (Some(dir), Some(name)) = (given.parent(), given.file_name())
            && let Ok(dir) = dir.canonicalize()
        {
            let canonical = dir.join(name);
            if canonical != given {
                absolute.push(canonical);
            }
        }
        Self {
            cwd: normalize(cwd),
            absolute,
        }
    }

    /// Whether `path`, absolute or relative to the session's directory, is
    /// the draft.
    pub fn is_draft(&self, path: &str) -> bool {
        if path.is_empty() {
            return false;
        }
        let path = normalize(&self.cwd.join(path));
        if self.absolute.contains(&path) {
            return true;
        }
        // Symlinks the given form doesn't share, such as `/tmp`.
        match (path.parent().map(Path::canonicalize), path.file_name()) {
            (Some(Ok(dir)), Some(name)) => self.absolute.contains(&dir.join(name)),
            _ => false,
        }
    }

    /// The resources opencode may name the draft by: each absolute form and
    /// its path relative to the session's directory.
    fn resources(&self) -> Vec<String> {
        let mut resources = Vec::new();
        for path in &self.absolute {
            let absolute = slashed(path);
            let relative = relative(path, &self.cwd).map(|path| slashed(&path));
            for resource in [Some(absolute), relative].into_iter().flatten() {
                if !resources.contains(&resource) {
                    resources.push(resource);
                }
            }
        }
        resources
    }
}

/// `path` with `.` and `..` resolved lexically.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `path` relative to `base`, with `..` where it leaves it; none when they
/// share no root.
fn relative(path: &Path, base: &Path) -> Option<PathBuf> {
    let path: Vec<_> = path.components().collect();
    let base: Vec<_> = base.components().collect();
    if path.first() != base.first() {
        return None;
    }
    let shared = path.iter().zip(&base).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in shared..base.len() {
        out.push("..");
    }
    for component in &path[shared..] {
        out.push(component);
    }
    Some(out)
}

/// opencode writes resources with forward slashes on every platform.
fn slashed(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resources(rules: &[Rule], action: &str, effect: Effect) -> Vec<String> {
        rules
            .iter()
            .filter(|rule| rule.action == action && rule.effect == effect)
            .map(|rule| rule.resource.clone())
            .collect()
    }

    #[test]
    fn a_draft_outside_the_directory_is_allowed_by_absolute_path() {
        let rules = draft_rules(
            Path::new("/no/such/store/d1/draft.md"),
            Path::new("/no/such/repo"),
        );
        assert_eq!(rules[0], Rule::new("edit", "*", Effect::Deny));
        assert_eq!(
            resources(&rules, "edit", Effect::Allow),
            ["/no/such/store/d1/draft.md", "../store/d1/draft.md"]
        );
        assert_eq!(
            resources(&rules, "external_directory", Effect::Allow),
            ["/no/such/store/d1/*"]
        );
        // Denials come before the allowances, which win as the last match.
        let last_deny = rules
            .iter()
            .rposition(|r| r.effect == Effect::Deny)
            .unwrap();
        let first_allow = rules
            .iter()
            .position(|r| r.effect == Effect::Allow)
            .unwrap();
        assert!(last_deny < first_allow);
    }

    #[test]
    fn a_draft_inside_the_directory_is_allowed_relative_to_it() {
        let rules = draft_rules(Path::new("docs/draft.md"), Path::new("/no/such/repo"));
        assert_eq!(
            resources(&rules, "edit", Effect::Allow),
            ["/no/such/repo/docs/draft.md", "docs/draft.md"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_directories_allow_both_forms() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().canonicalize().unwrap().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let rules = draft_rules(&link.join("draft.md"), Path::new("/no/such/repo"));
        let allowed = resources(&rules, "edit", Effect::Allow);
        assert!(allowed.contains(&slashed(&link.join("draft.md"))));
        assert!(allowed.contains(&slashed(&real.join("draft.md"))));
        let paths = DraftPaths::new(&link.join("draft.md"), Path::new("/no/such/repo"));
        assert!(paths.is_draft(real.join("draft.md").to_str().unwrap()));
        assert!(paths.is_draft(link.join("./x/../draft.md").to_str().unwrap()));
        assert!(!paths.is_draft(real.join("other.md").to_str().unwrap()));
    }

    #[test]
    fn relative_tool_paths_resolve_against_the_directory() {
        let paths = DraftPaths::new(
            Path::new("/no/such/store/draft.md"),
            Path::new("/no/such/repo"),
        );
        assert!(paths.is_draft("../store/draft.md"));
        assert!(paths.is_draft("/no/such/store/draft.md"));
        assert!(!paths.is_draft("draft.md"));
        assert!(!paths.is_draft(""));
    }
}
