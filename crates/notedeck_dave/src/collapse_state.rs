use crate::grouping::{GroupBy, Grouping};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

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

    // The per-level accessors below serve the folder (host → project →
    // workspace) and card (board → epic) trees the list still draws. Each
    // reads and writes the generic set under the same key the legacy
    // migration gives that level (see [`SavedCollapseState`]), so a fold
    // made now is still folded once the list draws the generic section
    // tree, which deletes these. Unlike [`is_section_collapsed`], they build
    // their key on every call.

    /// Collapse or expand the host `hostname` ("" for this machine): its
    /// Host section.
    pub fn toggle_host(&mut self, hostname: &str) {
        self.toggle_section(&host_key(hostname));
    }

    pub fn is_host_collapsed(&self, hostname: &str) -> bool {
        self.is_section_collapsed(&host_key(hostname))
    }

    /// Collapse or expand the project rooted at `root`: its Project
    /// section. Not scoped by `hostname`, as the default Project /
    /// Workspace grouping has no host level, so the same root on two hosts
    /// folds together.
    pub fn toggle_project(&mut self, _hostname: &str, root: &Path) {
        self.toggle_section(&project_key(root));
    }

    pub fn is_project_collapsed(&self, _hostname: &str, root: &Path) -> bool {
        self.is_section_collapsed(&project_key(root))
    }

    /// Collapse or expand the workspace `cwd` on `hostname`: its Workspace
    /// section under the Host section, the scope the folder tree has in
    /// hand (it doesn't pass the project root).
    pub fn toggle_cwd(&mut self, hostname: &str, cwd: &Path) {
        self.toggle_section(&host_cwd_key(hostname, cwd));
    }

    pub fn is_cwd_collapsed(&self, hostname: &str, cwd: &Path) -> bool {
        self.is_section_collapsed(&host_cwd_key(hostname, cwd))
    }

    /// Collapse or expand the group keyed `group` (an
    /// [`OutlineGroup::key`](notedeck::OutlineGroup::key), or empty for
    /// "No card"): its Board section.
    pub fn toggle_group(&mut self, group: &str) {
        self.toggle_section(&section_key(GroupBy::Board, group));
    }

    pub fn is_group_collapsed(&self, group: &str) -> bool {
        self.is_section_collapsed(&section_key(GroupBy::Board, group))
    }

    /// Collapse or expand the epic `epic` (a card ref) listed under the
    /// group keyed `group`: its Epic section inside that Board section.
    pub fn toggle_epic(&mut self, group: &str, epic: &str) {
        self.toggle_section(&epic_key(group, epic));
    }

    pub fn is_epic_collapsed(&self, group: &str, epic: &str) -> bool {
        self.is_section_collapsed(&epic_key(group, epic))
    }
}

/// A Host section's key.
fn host_key(hostname: &str) -> String {
    section_key(GroupBy::Host, hostname)
}

/// A Project section's key.
fn project_key(root: &Path) -> String {
    section_key(GroupBy::Project, &root.to_string_lossy())
}

/// A Workspace section's key inside a Host section: the folder tree's
/// host-scoped workspace fold.
fn host_cwd_key(hostname: &str, cwd: &Path) -> String {
    sub_section_key(
        &host_key(hostname),
        GroupBy::Workspace,
        &cwd.to_string_lossy(),
    )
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
    use std::path::Path;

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

    #[test]
    fn toggle_cwd_only_hides_that_cwd() {
        let mut collapse = CollapseState::new();

        assert!(!collapse.is_cwd_collapsed("remote-a", Path::new("/srv/app")));

        collapse.toggle_cwd("remote-a", Path::new("/srv/app"));

        assert!(collapse.is_cwd_collapsed("remote-a", Path::new("/srv/app")));
        assert!(!collapse.is_cwd_collapsed("remote-a", Path::new("/srv/other")));
        assert!(!collapse.is_cwd_collapsed("remote-b", Path::new("/srv/app")));

        collapse.toggle_cwd("remote-a", Path::new("/srv/app"));

        assert!(!collapse.is_cwd_collapsed("remote-a", Path::new("/srv/app")));
    }

    /// The folder tree's accessors land on the generic keys: a project is
    /// its Project section on every host, a workspace its Workspace section
    /// under its Host.
    #[test]
    fn folder_accessors_use_section_keys() {
        let mut collapse = CollapseState::new();
        collapse.toggle_host("remote-a");
        collapse.toggle_project("remote-a", Path::new("/srv/repo"));
        collapse.toggle_cwd("remote-a", Path::new("/srv/app"));

        let host = section_key(GroupBy::Host, "remote-a");
        assert!(collapse.is_section_collapsed(&host));
        assert!(collapse.is_section_collapsed(&section_key(GroupBy::Project, "/srv/repo")));
        assert!(collapse.is_section_collapsed(&sub_section_key(
            &host,
            GroupBy::Workspace,
            "/srv/app"
        )));
        // The default grouping has no host level, so neither does a project.
        assert!(collapse.is_project_collapsed("remote-b", Path::new("/srv/repo")));
        // A cwd equal to the project root is a separate axis from the project.
        assert!(!collapse.is_cwd_collapsed("remote-a", Path::new("/srv/repo")));
    }

    /// The card tree's accessors land on the generic keys: a group is its
    /// Board section, an epic its Epic section under that.
    #[test]
    fn card_accessors_use_section_keys() {
        let epic = "headway:dave/subway-unusual-any";
        let mut collapse = CollapseState::new();
        collapse.toggle_group("");
        collapse.toggle_epic("dave", epic);

        let none = section_key(GroupBy::Board, "");
        assert!(collapse.is_section_collapsed(&none));
        let dave = section_key(GroupBy::Board, "dave");
        assert!(!collapse.is_section_collapsed(&dave));
        assert!(collapse.is_section_collapsed(&sub_section_key(&dave, GroupBy::Epic, epic)));
        assert!(collapse.is_epic_collapsed("dave", epic));
        assert!(!collapse.is_epic_collapsed("ux", epic));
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

    /// The grouping survives a save, and a state saved with neither the
    /// grouping nor any fold loads as the default.
    #[test]
    fn grouping_roundtrips_and_defaults_for_old_state() {
        let mut collapse = CollapseState::new();
        assert_eq!(collapse.grouping(), Grouping::PROJECT_WORKSPACE);
        collapse.set_grouping(Grouping::BOARD_EPIC);
        collapse.toggle_group("dave");

        let json = serde_json::to_string(&collapse).expect("serialize");
        let restored: CollapseState = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(restored.grouping(), Grouping::BOARD_EPIC);
        assert!(restored.is_group_collapsed("dave"));
        assert!(!restored.is_group_collapsed(""));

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
        assert!(restored.is_group_collapsed("dave"));
        assert!(restored.is_group_collapsed(""));
        assert!(!restored.is_group_collapsed("ux"));
        let dave = section_key(GroupBy::Board, "dave");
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
        assert!(restored.is_project_collapsed("remote-a", Path::new("/srv/repo")));
        assert!(restored.is_cwd_collapsed("remote-a", Path::new("/srv/app")));
        let host_workspace = sub_section_key(
            &section_key(GroupBy::Host, "remote-a"),
            GroupBy::Workspace,
            "/srv/app",
        );
        assert!(restored.is_section_collapsed(&host_workspace));
        assert_eq!(restored.sections.len(), 3, "nothing else folds");
    }

    /// State saved before projects existed (hosts and cwds only) loads
    /// with its hosts and cwds folded and no project.
    #[test]
    fn deserializes_legacy_state_without_projects_field() {
        let saved = r#"{"hosts":["remote-a"],"cwds":["remote-a\u0000/srv/app"]}"#;
        let restored: CollapseState =
            serde_json::from_str(saved).expect("legacy collapse state should deserialize");
        assert!(restored.is_host_collapsed("remote-a"));
        assert!(restored.is_cwd_collapsed("remote-a", Path::new("/srv/app")));
        assert!(!restored.is_project_collapsed("remote-a", Path::new("/srv/app")));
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

    /// An epic folds under one group only, survives a save, and unfolding
    /// it leaves nothing behind.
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

        collapse.toggle_epic("dave", epic);
        assert!(!collapse.is_epic_collapsed("dave", epic));
        assert!(
            collapse == CollapseState::new(),
            "unfolding leaves no entry"
        );
    }
}
