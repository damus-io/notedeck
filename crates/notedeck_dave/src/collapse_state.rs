use crate::grouping::Grouping;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// The session list's per-device view state: how it groups sessions, and
/// which host, project, cwd, card group and epic sections are collapsed.
///
/// Used by navigation (Ctrl+J/K, Ctrl+1-9, Ctrl+N/P) to skip sessions
/// hidden inside collapsed folders.
#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CollapseState {
    /// How the list groups sessions. Saved as the two-mode `"Folder"` /
    /// `"Group"` before it had two levels, which still loads (see
    /// [`Grouping`]).
    #[serde(default)]
    grouping: Grouping,
    hosts: HashSet<String>,
    /// Collapsed projects, stored as "hostname\0project_root" (see [`scoped_key`]).
    #[serde(default)]
    projects: HashSet<String>,
    /// Collapsed workspaces, stored as "hostname\0raw_cwd" (see [`scoped_key`]).
    cwds: HashSet<String>,
    /// Collapsed board sections, by
    /// [`OutlineGroup::key`](notedeck::OutlineGroup::key); the empty key is
    /// the "No card" group. Saved as `boards` (keyed by board slug, which is
    /// a board's group key) before it was generic, which still loads.
    #[serde(default, alias = "boards")]
    groups: HashSet<String>,
    /// Collapsed epic sections: epic card refs, by
    /// the key of the group they're listed under, so one epic listed under
    /// two groups folds in each separately. Nested rather than a joined key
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
    pub fn grouping(&self) -> Grouping {
        self.grouping
    }

    /// Group the list by `grouping`. Collapsed sections are kept across a
    /// change, so switching back finds them as they were.
    pub fn set_grouping(&mut self, grouping: Grouping) {
        self.grouping = grouping;
    }

    /// Collapse or expand the group keyed `group` (an
    /// [`OutlineGroup::key`](notedeck::OutlineGroup::key), or empty for
    /// "No card").
    pub fn toggle_group(&mut self, group: &str) {
        if !self.groups.remove(group) {
            self.groups.insert(group.to_string());
        }
    }

    pub fn is_group_collapsed(&self, group: &str) -> bool {
        self.groups.contains(group)
    }

    /// Collapse or expand the epic `epic` (a card ref) listed under the
    /// group keyed `group`.
    pub fn toggle_epic(&mut self, group: &str, epic: &str) {
        let epics = self.epics.entry(group.to_string()).or_default();
        if !epics.remove(epic) {
            epics.insert(epic.to_string());
        }
        if epics.is_empty() {
            self.epics.remove(group);
        }
    }

    pub fn is_epic_collapsed(&self, group: &str, epic: &str) -> bool {
        self.epics.get(group).is_some_and(|e| e.contains(epic))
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
    use super::CollapseState;
    use crate::grouping::{GroupBy, Grouping};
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
    fn grouping_and_groups_roundtrip_and_default_for_old_state() {
        let mut collapse = CollapseState::new();
        assert_eq!(collapse.grouping(), Grouping::PROJECT_WORKSPACE);
        collapse.set_grouping(Grouping::BOARD_EPIC);
        collapse.toggle_group("dave");

        let json = serde_json::to_string(&collapse).expect("serialize");
        let restored: CollapseState = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(restored.grouping(), Grouping::BOARD_EPIC);
        assert!(restored.is_group_collapsed("dave"));
        assert!(!restored.is_group_collapsed(""));

        // State saved before board grouping has neither field.
        let mut value = serde_json::to_value(&collapse).expect("serialize to value");
        let fields = value.as_object_mut().expect("state is an object");
        fields.remove("grouping");
        fields.remove("groups");
        let legacy: CollapseState = serde_json::from_value(value).expect("legacy state loads");
        assert_eq!(legacy.grouping(), Grouping::PROJECT_WORKSPACE);
        assert!(!legacy.is_group_collapsed("dave"));
    }

    /// State saved while the grouping was called `Board`, with its collapsed
    /// boards under `boards`, loads as Board / Epic with those groups
    /// collapsed: a board's slug is its group key. It saves back in the
    /// two-level form.
    #[test]
    fn state_saved_as_board_grouping_loads_as_board_epic() {
        let saved = r#"{"grouping":"Board","hosts":[],"cwds":[],"boards":["dave",""],"epics":{"dave":["headway:dave/subway-unusual-any"]}}"#;
        let restored: CollapseState = serde_json::from_str(saved).expect("board-era state loads");
        assert_eq!(restored.grouping(), Grouping::BOARD_EPIC);
        assert!(restored.is_group_collapsed("dave"));
        assert!(restored.is_group_collapsed(""));
        assert!(!restored.is_group_collapsed("ux"));
        assert!(restored.is_epic_collapsed("dave", "headway:dave/subway-unusual-any"));

        let json = serde_json::to_string(&restored).expect("serialize");
        assert!(
            json.contains(r#""grouping":{"by":"board","sub":"epic"}"#),
            "{json}"
        );
        assert!(json.contains(r#""groups":"#), "{json}");
    }

    /// State saved in folder grouping, the old default, loads as Project /
    /// Workspace with its folders still collapsed.
    #[test]
    fn state_saved_as_folder_grouping_loads_as_project_workspace() {
        let saved =
            r#"{"grouping":"Folder","hosts":["remote-a"],"cwds":["remote-a\u0000/srv/app"]}"#;
        let restored: CollapseState = serde_json::from_str(saved).expect("folder-era state loads");
        assert_eq!(restored.grouping(), Grouping::PROJECT_WORKSPACE);
        assert!(restored.is_host_collapsed("remote-a"));
        assert!(restored.is_cwd_collapsed("remote-a", Path::new("/srv/app")));
    }

    /// A pair other than the default survives a save.
    #[test]
    fn a_non_default_grouping_roundtrips() {
        let pair = Grouping {
            by: GroupBy::Host,
            sub: GroupBy::Project,
        };
        let mut collapse = CollapseState::new();
        collapse.set_grouping(pair);
        let json = serde_json::to_string(&collapse).expect("serialize");
        let restored: CollapseState = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(restored.grouping(), pair);
    }

    /// An epic folds under one group only, survives a save, and state saved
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
