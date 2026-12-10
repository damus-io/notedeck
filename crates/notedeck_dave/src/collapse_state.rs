use crate::grouping::{GroupBy, Grouping};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// The session list's per-device view state: how it groups sessions, and
/// which of its sections are collapsed.
///
/// A section is named by a key ([`section_key`] for a top-level section,
/// [`sub_section_key`] for one inside it) that works for any [`Grouping`]
/// pair, so a section folds on its own and stays folded across restarts.
///
/// Used by navigation (Ctrl+J/K, Ctrl+1-9, Ctrl+N/P) to skip sessions
/// hidden inside collapsed sections.
#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(from = "SavedCollapseState")]
pub struct CollapseState {
    /// How the list groups sessions. Saved as the two-mode `"Folder"` /
    /// `"Group"` before it had two levels, which still loads (see
    /// [`Grouping`]).
    grouping: Grouping,
    /// The keys of the collapsed sections. One set for every grouping pair:
    /// a top-level key doesn't depend on the sub-grouping, so a folded
    /// section stays folded while the sub-grouping changes, and switching
    /// grouping back finds the old folds as they were.
    sections: HashSet<String>,
}

/// The key of the top-level section holding the sessions whose `by` value
/// is `value`: a host name, project root, cwd, group key, epic ref, or ""
/// for the "none of these" bucket (no card, no epic, the local host).
///
/// It doesn't name the sub-grouping, so folding "Project notedeck" holds
/// whatever the sections inside it are. Values never contain a NUL (paths
/// and refs can't), so the `\0`-joined key can't collide with another's.
pub fn section_key(by: GroupBy, value: &str) -> String {
    format!("{}\0{}", by.name(), value)
}

/// The key of the section inside the one keyed `parent` holding the
/// sessions whose `sub` value is `value`. Scoped by the parent's key, so
/// the same workspace or epic listed under two parents folds in each
/// separately.
pub fn sub_section_key(parent: &str, sub: GroupBy, value: &str) -> String {
    format!("{}\0{}\0{}", parent, sub.name(), value)
}

impl CollapseState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Collapse or expand the section keyed `key` (see [`section_key`] and
    /// [`sub_section_key`]).
    pub fn toggle_section(&mut self, key: &str) {
        if !self.sections.remove(key) {
            self.sections.insert(key.to_string());
        }
    }

    /// Whether the section keyed `key` is collapsed. Allocates nothing, so
    /// a render can ask with keys built once per regroup.
    pub fn is_section_collapsed(&self, key: &str) -> bool {
        self.sections.contains(key)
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
}

/// A Host section's key.
fn host_key(hostname: &str) -> String {
    section_key(GroupBy::Host, hostname)
}

/// An Epic section's key inside a Board section.
fn epic_key(group: &str, epic: &str) -> String {
    sub_section_key(&section_key(GroupBy::Board, group), GroupBy::Epic, epic)
}

/// Every form [`CollapseState`] was saved in: the current `sections`, and
/// the per-level sets it replaced, each mapped onto a section key on load.
/// Only the current form is written back.
#[derive(Deserialize, Default)]
#[serde(default)]
struct SavedCollapseState {
    grouping: Grouping,
    sections: HashSet<String>,
    /// Collapsed hosts → their Host section.
    hosts: HashSet<String>,
    /// Collapsed projects as "hostname\0project_root" → the root's Project
    /// section, unscoped by host: the default grouping has no host level.
    projects: HashSet<String>,
    /// Collapsed workspaces as "hostname\0cwd" → the cwd's Workspace
    /// section inside its Host section. The cwd's project root isn't saved
    /// and can't be derived without asking git, so these don't land under
    /// a Project section: under the default Project / Workspace grouping
    /// they come back unfolded (one click each), and only Host / Workspace
    /// finds them folded. A guessed root could fold the wrong workspace.
    cwds: HashSet<String>,
    /// Collapsed card groups → their Board section. Saved as `boards`
    /// (keyed by board slug, which is a board's group key) before it was
    /// generic.
    #[serde(alias = "boards")]
    groups: HashSet<String>,
    /// Collapsed epics by the group they're listed under → their Epic
    /// section inside that group's Board section.
    epics: HashMap<String, HashSet<String>>,
}

/// A legacy host-scoped key, "hostname\0path", split in two.
struct ScopedKey<'a> {
    host: &'a str,
    path: &'a str,
}

impl<'a> ScopedKey<'a> {
    /// Split `key` at its first NUL; a key with none is all path, on this
    /// machine.
    fn parse(key: &'a str) -> Self {
        let (host, path) = key.split_once('\0').unwrap_or(("", key));
        Self { host, path }
    }
}

impl From<SavedCollapseState> for CollapseState {
    fn from(saved: SavedCollapseState) -> Self {
        let SavedCollapseState {
            grouping,
            mut sections,
            hosts,
            projects,
            cwds,
            groups,
            epics,
        } = saved;
        sections.extend(hosts.iter().map(|h| host_key(h)));
        sections.extend(
            projects
                .iter()
                .map(|key| section_key(GroupBy::Project, ScopedKey::parse(key).path)),
        );
        sections.extend(cwds.iter().map(|key| {
            let ScopedKey { host, path } = ScopedKey::parse(key);
            sub_section_key(&host_key(host), GroupBy::Workspace, path)
        }));
        sections.extend(groups.iter().map(|g| section_key(GroupBy::Board, g)));
        for (group, folded) in &epics {
            sections.extend(folded.iter().map(|e| epic_key(group, e)));
        }
        Self { grouping, sections }
    }
}

#[cfg(test)]
mod tests {
    use super::{section_key, sub_section_key, CollapseState};
    use crate::grouping::{GroupBy, Grouping};

    /// The Board section keyed `group`.
    fn board(group: &str) -> String {
        section_key(GroupBy::Board, group)
    }

    /// The Workspace section `cwd` inside the Host section `host`.
    fn host_cwd(host: &str, cwd: &str) -> String {
        sub_section_key(&section_key(GroupBy::Host, host), GroupBy::Workspace, cwd)
    }

    /// The keys of every field a saved state carries, to check what's
    /// written.
    fn saved_fields(collapse: &CollapseState) -> Vec<String> {
        let value = serde_json::to_value(collapse).expect("serialize to value");
        let mut fields: Vec<String> = value
            .as_object()
            .expect("state is an object")
            .keys()
            .cloned()
            .collect();
        fields.sort();
        fields
    }

    /// A top-level section and a sub-section fold on their own and survive
    /// a save.
    #[test]
    fn sections_toggle_and_roundtrip() {
        let project = section_key(GroupBy::Project, "/home/me/dev/x");
        let workspace = sub_section_key(&project, GroupBy::Workspace, "/home/me/dev/x-wt");
        assert_eq!(project, "project\0/home/me/dev/x");
        assert_eq!(
            workspace,
            "project\0/home/me/dev/x\0workspace\0/home/me/dev/x-wt"
        );

        let mut collapse = CollapseState::new();
        collapse.toggle_section(&project);
        assert!(collapse.is_section_collapsed(&project));
        assert!(!collapse.is_section_collapsed(&workspace));
        collapse.toggle_section(&workspace);

        let json = serde_json::to_string(&collapse).expect("serialize");
        let restored: CollapseState = serde_json::from_str(&json).expect("deserialize");
        assert!(restored.is_section_collapsed(&project));
        assert!(restored.is_section_collapsed(&workspace));
        assert_eq!(saved_fields(&restored), ["grouping", "sections"]);

        collapse.toggle_section(&project);
        collapse.toggle_section(&workspace);
        assert!(
            collapse == CollapseState::new(),
            "unfolding leaves no entry"
        );
    }

    /// One sub value listed under two parents folds under each separately,
    /// and a top-level key doesn't depend on the sub-grouping.
    #[test]
    fn a_sub_section_folds_under_its_parent_only() {
        let alpha = section_key(GroupBy::Board, "alpha");
        let beta = section_key(GroupBy::Board, "beta");
        let epic = "headway:alpha/subway-unusual-any";
        let mut collapse = CollapseState::new();
        collapse.toggle_section(&sub_section_key(&alpha, GroupBy::Epic, epic));
        assert!(collapse.is_section_collapsed(&sub_section_key(&alpha, GroupBy::Epic, epic)));
        assert!(!collapse.is_section_collapsed(&sub_section_key(&beta, GroupBy::Epic, epic)));
        // The same value as a top-level section is a different section.
        assert!(!collapse.is_section_collapsed(&section_key(GroupBy::Epic, epic)));
        // Nor does a Board section fold the same value as a Project.
        collapse.toggle_section(&alpha);
        assert!(!collapse.is_section_collapsed(&section_key(GroupBy::Project, "alpha")));
    }

    /// The grouping survives a save, and a state saved with neither the
    /// grouping nor any fold loads as the default.
    #[test]
    fn grouping_roundtrips_and_defaults_for_old_state() {
        let mut collapse = CollapseState::new();
        assert_eq!(collapse.grouping(), Grouping::PROJECT_WORKSPACE);
        collapse.set_grouping(Grouping::BOARD_EPIC);
        collapse.toggle_section(&board("dave"));

        let json = serde_json::to_string(&collapse).expect("serialize");
        let restored: CollapseState = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(restored.grouping(), Grouping::BOARD_EPIC);
        assert!(restored.is_section_collapsed(&board("dave")));
        assert!(!restored.is_section_collapsed(&board("")));

        // The oldest state: hosts and cwds only.
        let legacy: CollapseState =
            serde_json::from_str(r#"{"hosts":[],"cwds":[]}"#).expect("legacy state loads");
        assert!(legacy == CollapseState::new());
        let empty: CollapseState = serde_json::from_str("{}").expect("empty state loads");
        assert!(empty == CollapseState::new());
    }

    /// State saved while the grouping was called `Board`, with its collapsed
    /// boards under `boards`, loads as Board / Epic with those groups and
    /// epics folded: a board's slug is its group key. It saves back in the
    /// generic form only.
    #[test]
    fn state_saved_as_board_grouping_loads_as_board_epic() {
        let saved = r#"{"grouping":"Board","hosts":[],"cwds":[],"boards":["dave",""],"epics":{"dave":["headway:dave/subway-unusual-any"]}}"#;
        let restored: CollapseState = serde_json::from_str(saved).expect("board-era state loads");
        assert_eq!(restored.grouping(), Grouping::BOARD_EPIC);
        assert!(restored.is_section_collapsed(&board("dave")));
        assert!(restored.is_section_collapsed(&board("")));
        assert!(!restored.is_section_collapsed(&board("ux")));
        let dave = board("dave");
        assert!(restored.is_section_collapsed(&sub_section_key(
            &dave,
            GroupBy::Epic,
            "headway:dave/subway-unusual-any"
        )));

        let json = serde_json::to_string(&restored).expect("serialize");
        assert!(
            json.contains(r#""grouping":{"by":"board","sub":"epic"}"#),
            "{json}"
        );
        assert_eq!(saved_fields(&restored), ["grouping", "sections"]);
        let reloaded: CollapseState = serde_json::from_str(&json).expect("reload");
        assert!(reloaded == restored);
    }

    /// State saved by the folder tree, the old default, loads as Project /
    /// Workspace: hosts as Host sections, projects as Project sections on
    /// any host, and cwds as Workspace sections under their Host — not
    /// under a project, whose root wasn't saved.
    #[test]
    fn state_saved_as_folder_grouping_loads_as_project_workspace() {
        let saved = r#"{"grouping":"Folder","hosts":["remote-a"],"projects":["remote-b\u0000/srv/repo"],"cwds":["remote-a\u0000/srv/app"],"groups":[],"epics":{}}"#;
        let restored: CollapseState = serde_json::from_str(saved).expect("folder-era state loads");
        assert_eq!(restored.grouping(), Grouping::PROJECT_WORKSPACE);
        assert!(restored.is_section_collapsed(&section_key(GroupBy::Host, "remote-a")));
        assert!(restored.is_section_collapsed(&section_key(GroupBy::Project, "/srv/repo")));
        assert!(restored.is_section_collapsed(&host_cwd("remote-a", "/srv/app")));
        assert_eq!(restored.sections.len(), 3, "nothing else folds");
    }

    /// State saved before projects existed (hosts and cwds only) loads
    /// with its hosts and cwds folded and no project.
    #[test]
    fn deserializes_legacy_state_without_projects_field() {
        let saved = r#"{"hosts":["remote-a"],"cwds":["remote-a\u0000/srv/app"]}"#;
        let restored: CollapseState =
            serde_json::from_str(saved).expect("legacy collapse state should deserialize");
        assert!(restored.is_section_collapsed(&section_key(GroupBy::Host, "remote-a")));
        assert!(restored.is_section_collapsed(&host_cwd("remote-a", "/srv/app")));
        assert!(!restored.is_section_collapsed(&section_key(GroupBy::Project, "/srv/app")));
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
}
