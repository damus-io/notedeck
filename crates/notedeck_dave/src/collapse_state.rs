use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// How the session list groups agent sessions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionGrouping {
    /// Host → project → workspace (cwd): where each session runs.
    #[default]
    Folder,
    /// The headway board each session's card is on, then the sessions with
    /// no card.
    Board,
}

/// The session list's per-device view state: how it groups sessions, and
/// which host, project, cwd and board groups are collapsed.
///
/// Used by navigation (Ctrl+J/K, Ctrl+1-9, Ctrl+N/P) to skip sessions
/// hidden inside collapsed folders.
#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CollapseState {
    /// How the list groups sessions.
    #[serde(default)]
    grouping: SessionGrouping,
    hosts: HashSet<String>,
    /// Collapsed projects, stored as "hostname\0project_root" (see [`scoped_key`]).
    #[serde(default)]
    projects: HashSet<String>,
    /// Collapsed workspaces, stored as "hostname\0raw_cwd" (see [`scoped_key`]).
    cwds: HashSet<String>,
    /// Collapsed boards in [`SessionGrouping::Board`], by slug; the empty
    /// slug is the "No card" group.
    #[serde(default)]
    boards: HashSet<String>,
    /// Collapsed epics in [`SessionGrouping::Board`]: epic card refs, by
    /// the slug of the board they're listed under, so one epic listed under
    /// two boards folds in each separately. Nested rather than a joined key
    /// so a lookup allocates nothing.
    #[serde(default)]
    epics: HashMap<String, HashSet<String>>,
}

/// A host-scoped path key ("hostname\0path"), used for both project roots and
/// cwds so a path collapsed on one host doesn't collapse the same path on
/// another. A plain `String` avoids allocating a tuple on every lookup.
fn scoped_key(hostname: &str, path: &Path) -> String {
    format!("{}\0{}", hostname, path.display())
}

impl CollapseState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn toggle_host(&mut self, hostname: &str) {
        if !self.hosts.remove(hostname) {
            self.hosts.insert(hostname.to_string());
        }
    }

    pub fn toggle_project(&mut self, hostname: &str, root: &Path) {
        let key = scoped_key(hostname, root);
        if !self.projects.remove(&key) {
            self.projects.insert(key);
        }
    }

    pub fn toggle_cwd(&mut self, hostname: &str, cwd: &Path) {
        let key = scoped_key(hostname, cwd);
        if !self.cwds.remove(&key) {
            self.cwds.insert(key);
        }
    }

    /// How the list groups sessions.
    pub fn grouping(&self) -> SessionGrouping {
        self.grouping
    }

    /// Group the list by `grouping`. Each mode keeps its own collapsed groups.
    pub fn set_grouping(&mut self, grouping: SessionGrouping) {
        self.grouping = grouping;
    }

    /// Collapse or expand the board `board` (a slug, or empty for "No card").
    pub fn toggle_board(&mut self, board: &str) {
        if !self.boards.remove(board) {
            self.boards.insert(board.to_string());
        }
    }

    pub fn is_board_collapsed(&self, board: &str) -> bool {
        self.boards.contains(board)
    }

    /// Collapse or expand the epic `epic` (a card ref) listed under the
    /// board `board`.
    pub fn toggle_epic(&mut self, board: &str, epic: &str) {
        let epics = self.epics.entry(board.to_string()).or_default();
        if !epics.remove(epic) {
            epics.insert(epic.to_string());
        }
        if epics.is_empty() {
            self.epics.remove(board);
        }
    }

    pub fn is_epic_collapsed(&self, board: &str, epic: &str) -> bool {
        self.epics.get(board).is_some_and(|e| e.contains(epic))
    }

    pub fn is_host_collapsed(&self, hostname: &str) -> bool {
        self.hosts.contains(hostname)
    }

    pub fn is_project_collapsed(&self, hostname: &str, root: &Path) -> bool {
        self.projects.contains(&scoped_key(hostname, root))
    }

    pub fn is_cwd_collapsed(&self, hostname: &str, cwd: &Path) -> bool {
        self.cwds.contains(&scoped_key(hostname, cwd))
    }
}

#[cfg(test)]
mod tests {
    use super::{CollapseState, SessionGrouping};
    use std::path::Path;

    #[test]
    fn toggle_cwd_only_hides_that_cwd() {
        let mut collapse = CollapseState::new();

        assert!(!collapse.is_cwd_collapsed("remote-a", Path::new("/srv/app")));

        collapse.toggle_cwd("remote-a", Path::new("/srv/app"));

        assert!(collapse.is_cwd_collapsed("remote-a", Path::new("/srv/app")));
        assert!(!collapse.is_cwd_collapsed("remote-a", Path::new("/srv/other")));

        collapse.toggle_cwd("remote-a", Path::new("/srv/app"));

        assert!(!collapse.is_cwd_collapsed("remote-a", Path::new("/srv/app")));
    }

    #[test]
    fn project_and_cwd_collapse_are_independent() {
        let mut collapse = CollapseState::new();
        collapse.toggle_project("remote-a", Path::new("/srv/repo"));

        assert!(collapse.is_project_collapsed("remote-a", Path::new("/srv/repo")));
        // Same path on another host stays open (host-scoped keys).
        assert!(!collapse.is_project_collapsed("remote-b", Path::new("/srv/repo")));
        // A cwd equal to the project root is a separate axis from the project.
        assert!(!collapse.is_cwd_collapsed("remote-a", Path::new("/srv/repo")));
    }

    #[test]
    fn host_collapse_does_not_clear_project_or_cwd_state() {
        let mut collapse = CollapseState::new();
        collapse.toggle_cwd("remote-a", Path::new("/srv/app"));
        collapse.toggle_project("remote-a", Path::new("/srv/repo"));

        collapse.toggle_host("remote-a");
        assert!(collapse.is_host_collapsed("remote-a"));

        collapse.toggle_host("remote-a");
        assert!(!collapse.is_host_collapsed("remote-a"));
        // Inner collapse state survives a host collapse/expand round-trip.
        assert!(collapse.is_cwd_collapsed("remote-a", Path::new("/srv/app")));
        assert!(collapse.is_project_collapsed("remote-a", Path::new("/srv/repo")));
    }

    #[test]
    fn serde_roundtrip_preserves_hosts_projects_and_cwds() {
        let mut collapse = CollapseState::new();
        collapse.toggle_host("remote-a");
        collapse.toggle_project("remote-b", Path::new("/srv/repo"));
        collapse.toggle_cwd("remote-b", Path::new("/srv/api"));

        let json = serde_json::to_string(&collapse).expect("collapse state should serialize");
        let restored: CollapseState =
            serde_json::from_str(&json).expect("collapse state should deserialize");

        assert!(restored.is_host_collapsed("remote-a"));
        assert!(restored.is_project_collapsed("remote-b", Path::new("/srv/repo")));
        assert!(restored.is_cwd_collapsed("remote-b", Path::new("/srv/api")));
        assert!(!restored.is_cwd_collapsed("remote-b", Path::new("/srv/other")));
    }

    #[test]
    fn grouping_and_boards_roundtrip_and_default_for_old_state() {
        let mut collapse = CollapseState::new();
        assert_eq!(collapse.grouping(), SessionGrouping::Folder);
        collapse.set_grouping(SessionGrouping::Board);
        collapse.toggle_board("dave");

        let json = serde_json::to_string(&collapse).expect("serialize");
        let restored: CollapseState = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(restored.grouping(), SessionGrouping::Board);
        assert!(restored.is_board_collapsed("dave"));
        assert!(!restored.is_board_collapsed(""));

        // State saved before board grouping has neither field.
        let mut value = serde_json::to_value(&collapse).expect("serialize to value");
        let fields = value.as_object_mut().expect("state is an object");
        fields.remove("grouping");
        fields.remove("boards");
        let legacy: CollapseState = serde_json::from_value(value).expect("legacy state loads");
        assert_eq!(legacy.grouping(), SessionGrouping::Folder);
        assert!(!legacy.is_board_collapsed("dave"));
    }

    /// An epic folds under one board only, survives a save, and state saved
    /// before epics loads with none folded.
    #[test]
    fn epics_fold_per_board_and_roundtrip() {
        let epic = "headway:dave/subway-unusual-any";
        let mut collapse = CollapseState::new();
        collapse.toggle_epic("dave", epic);
        assert!(collapse.is_epic_collapsed("dave", epic));
        assert!(!collapse.is_epic_collapsed("ux", epic));

        let json = serde_json::to_string(&collapse).expect("serialize");
        let restored: CollapseState = serde_json::from_str(&json).expect("deserialize");
        assert!(restored.is_epic_collapsed("dave", epic));

        let mut value = serde_json::to_value(&collapse).expect("serialize to value");
        value.as_object_mut().expect("object").remove("epics");
        let legacy: CollapseState = serde_json::from_value(value).expect("legacy state loads");
        assert!(!legacy.is_epic_collapsed("dave", epic));

        collapse.toggle_epic("dave", epic);
        assert!(!collapse.is_epic_collapsed("dave", epic));
        assert!(
            collapse == CollapseState::new(),
            "unfolding leaves no entry"
        );
    }

    #[test]
    fn deserializes_legacy_state_without_projects_field() {
        // Pre-project persisted state has no `projects` key. Emulate it by
        // serializing current state and dropping that field, then reload.
        let mut collapse = CollapseState::new();
        collapse.toggle_host("remote-a");
        collapse.toggle_cwd("remote-a", Path::new("/srv/app"));
        let mut value: serde_json::Value =
            serde_json::to_value(&collapse).expect("serialize to value");
        value
            .as_object_mut()
            .expect("state is an object")
            .remove("projects");

        let restored: CollapseState =
            serde_json::from_value(value).expect("legacy collapse state should deserialize");
        assert!(restored.is_host_collapsed("remote-a"));
        assert!(restored.is_cwd_collapsed("remote-a", Path::new("/srv/app")));
        assert!(!restored.is_project_collapsed("remote-a", Path::new("/srv/app")));
    }
}
