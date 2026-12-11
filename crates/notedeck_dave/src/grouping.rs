//! How the session list gathers its rows: a [`Grouping`] of two
//! [`GroupBy`] levels, like headway's issue list, and the migration of the
//! two-mode `SessionGrouping` it replaced.

use serde::{Deserialize, Serialize};

/// One dimension the session list can gather sessions under — the
/// Display menu's "Grouping" and "Sub-grouping" choices. Written by its
/// [`name`](Self::name) in saved state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupBy {
    /// No groups: one flat list.
    None,
    /// By the host the session runs on.
    Host,
    /// By the project (repository root) the session works in.
    #[default]
    Project,
    /// By the session's workspace: its cwd, one per worktree.
    Workspace,
    /// By the group the session's card lives in (a headway card's board,
    /// see [`notedeck::Outline::group`]), "No card" last.
    Board,
    /// By the epic the session's card is a subissue of.
    Epic,
    /// By the session's [`AgentStatus`](crate::agent_status::AgentStatus),
    /// the one most in want of the user first (see
    /// [`AgentStatus::BY_ATTENTION`](crate::agent_status::AgentStatus::BY_ATTENTION)).
    /// A session moves section as its status changes.
    Status,
}

impl GroupBy {
    /// Every dimension, in the order a menu offers them.
    pub const ALL: [GroupBy; 7] = [
        GroupBy::None,
        GroupBy::Host,
        GroupBy::Project,
        GroupBy::Workspace,
        GroupBy::Board,
        GroupBy::Epic,
        GroupBy::Status,
    ];

    /// The dimension's written name: the serde form, and what
    /// [`FromStr`](std::str::FromStr) reads.
    pub fn name(self) -> &'static str {
        match self {
            GroupBy::None => "none",
            GroupBy::Host => "host",
            GroupBy::Project => "project",
            GroupBy::Workspace => "workspace",
            GroupBy::Board => "board",
            GroupBy::Epic => "epic",
            GroupBy::Status => "status",
        }
    }

    /// The dimension's name for a person, as a menu shows it.
    pub fn label(self) -> &'static str {
        match self {
            GroupBy::None => "No grouping",
            GroupBy::Host => "Host",
            GroupBy::Project => "Project",
            GroupBy::Workspace => "Workspace",
            GroupBy::Board => "Board",
            GroupBy::Epic => "Epic",
            GroupBy::Status => "Status",
        }
    }
}

impl std::fmt::Display for GroupBy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// A name that is no [`GroupBy`]'s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownGroupBy(pub String);

impl std::fmt::Display for UnknownGroupBy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown grouping `{}` (expected one of ", self.0)?;
        for (i, by) in GroupBy::ALL.iter().enumerate() {
            let sep = if i == 0 { "" } else { ", " };
            write!(f, "{sep}{by}")?;
        }
        f.write_str(")")
    }
}

impl std::error::Error for UnknownGroupBy {}

impl std::str::FromStr for GroupBy {
    type Err = UnknownGroupBy;

    /// A dimension by its [`name`](GroupBy::name), ignoring case and
    /// surrounding space, plus the synonyms people write: `cwd` and
    /// `worktree` for workspace, `group` for board, empty for none.
    fn from_str(s: &str) -> Result<GroupBy, UnknownGroupBy> {
        let name = s.trim().to_ascii_lowercase();
        let alias = match name.as_str() {
            "cwd" | "worktree" => "workspace",
            "group" => "board",
            "" | "no" => "none",
            other => other,
        };
        GroupBy::ALL
            .into_iter()
            .find(|by| by.name() == alias)
            .ok_or(UnknownGroupBy(s.trim().to_string()))
    }
}

/// How the session list gathers its rows: under [`by`](Self::by)'s
/// sections, each split again by [`sub`](Self::sub)'s. The default is
/// Project / Workspace.
///
/// Loads from the form it saves (`{"by":"project","sub":"workspace"}`) and
/// from the two-mode grouping saved before it (see [`SavedGrouping`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "SavedGrouping")]
pub struct Grouping {
    /// The top-level sections.
    pub by: GroupBy,
    /// The sections inside each top-level one. Ignored while
    /// [`by`](Self::by) is [`GroupBy::None`] or the same as it.
    pub sub: GroupBy,
}

impl Default for Grouping {
    fn default() -> Self {
        Self::PROJECT_WORKSPACE
    }
}

impl Grouping {
    /// The default: projects, each split by workspace — roughly the old
    /// folder grouping, less the host level.
    pub const PROJECT_WORKSPACE: Grouping = Grouping {
        by: GroupBy::Project,
        sub: GroupBy::Workspace,
    };

    /// Boards, each split by epic: the old board grouping.
    pub const BOARD_EPIC: Grouping = Grouping {
        by: GroupBy::Board,
        sub: GroupBy::Epic,
    };

    /// Whether the list is grouped at all.
    pub fn is_grouped(self) -> bool {
        self.by != GroupBy::None
    }

    /// Whether either level that applies groups by `by` (never true of
    /// [`GroupBy::None`]): the list then reads what `by` reads, so a change
    /// to it must regroup.
    pub fn uses(self, by: GroupBy) -> bool {
        by != GroupBy::None && (self.by == by || self.effective_sub() == by)
    }

    /// The sub-grouping that applies: [`sub`](Self::sub), unless the list
    /// isn't grouped or `sub` repeats [`by`](Self::by).
    pub fn effective_sub(self) -> GroupBy {
        if self.is_grouped() && self.sub != self.by {
            self.sub
        } else {
            GroupBy::None
        }
    }
}

/// Every form a [`Grouping`] was saved in. `untagged` tries them in order:
/// the struct only matches an object, the legacy mode only a string.
#[derive(Deserialize)]
#[serde(untagged)]
enum SavedGrouping {
    /// The current form, `{"by":..,"sub":..}`; a missing level takes the
    /// default's.
    Pair(SavedPair),
    /// The two-mode `SessionGrouping` saved before grouping had two levels.
    Legacy(LegacyGrouping),
}

/// [`Grouping`]'s own fields, each defaulting on its own.
#[derive(Deserialize)]
#[serde(default)]
struct SavedPair {
    by: GroupBy,
    sub: GroupBy,
}

impl Default for SavedPair {
    fn default() -> Self {
        let Grouping { by, sub } = Grouping::default();
        Self { by, sub }
    }
}

/// The session list's grouping before it had two levels.
#[derive(Deserialize)]
enum LegacyGrouping {
    /// Host → project → workspace; loads as Project / Workspace.
    Folder,
    /// By the session card's group; loads as Board / Epic. Saved as
    /// `Board` before it was generic.
    #[serde(alias = "Board")]
    Group,
}

impl From<SavedGrouping> for Grouping {
    fn from(saved: SavedGrouping) -> Self {
        match saved {
            SavedGrouping::Pair(SavedPair { by, sub }) => Grouping { by, sub },
            SavedGrouping::Legacy(LegacyGrouping::Folder) => Grouping::PROJECT_WORKSPACE,
            SavedGrouping::Legacy(LegacyGrouping::Group) => Grouping::BOARD_EPIC,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{GroupBy, Grouping};

    /// Every dimension reads back from its written name, in any case, and
    /// the synonyms land where the card says.
    #[test]
    fn group_by_from_str_roundtrips_every_name() {
        for by in GroupBy::ALL {
            assert_eq!(by.name().parse::<GroupBy>(), Ok(by));
            assert_eq!(by.name().to_uppercase().parse::<GroupBy>(), Ok(by));
            let json = serde_json::to_string(&by).expect("serialize");
            assert_eq!(json, format!("\"{}\"", by.name()));
        }
        assert_eq!("cwd".parse::<GroupBy>(), Ok(GroupBy::Workspace));
        assert_eq!(" worktree ".parse::<GroupBy>(), Ok(GroupBy::Workspace));
        assert_eq!("group".parse::<GroupBy>(), Ok(GroupBy::Board));
        assert_eq!("".parse::<GroupBy>(), Ok(GroupBy::None));
        assert!("state".parse::<GroupBy>().is_err());
    }

    /// The sub-grouping drops out with no grouping, or when it repeats it.
    #[test]
    fn effective_sub_ignores_a_repeat_or_no_grouping() {
        assert_eq!(Grouping::default().effective_sub(), GroupBy::Workspace);
        let repeat = Grouping {
            by: GroupBy::Host,
            sub: GroupBy::Host,
        };
        assert_eq!(repeat.effective_sub(), GroupBy::None);
        let flat = Grouping {
            by: GroupBy::None,
            sub: GroupBy::Epic,
        };
        assert_eq!(flat.effective_sub(), GroupBy::None);
    }

    /// A grouping uses a dimension on either level that applies, and never
    /// uses None.
    #[test]
    fn uses_reads_both_levels_that_apply() {
        let status_project = Grouping {
            by: GroupBy::Status,
            sub: GroupBy::Project,
        };
        assert!(status_project.uses(GroupBy::Status));
        assert!(status_project.uses(GroupBy::Project));
        let project_status = Grouping {
            by: GroupBy::Project,
            sub: GroupBy::Status,
        };
        assert!(project_status.uses(GroupBy::Status));
        assert!(!Grouping::default().uses(GroupBy::Status));
        let flat = Grouping {
            by: GroupBy::None,
            sub: GroupBy::Status,
        };
        assert!(!flat.uses(GroupBy::Status), "an ignored sub-grouping");
        assert!(!flat.uses(GroupBy::None));
    }

    /// The saved form is the two names, and a pair round-trips; a level
    /// missing from saved state takes the default's.
    #[test]
    fn grouping_saves_as_names_and_roundtrips() {
        let pair = Grouping {
            by: GroupBy::Host,
            sub: GroupBy::Epic,
        };
        let json = serde_json::to_string(&pair).expect("serialize");
        assert_eq!(json, r#"{"by":"host","sub":"epic"}"#);
        assert_eq!(serde_json::from_str::<Grouping>(&json).ok(), Some(pair));

        let only_by: Grouping = serde_json::from_str(r#"{"by":"board"}"#).expect("loads");
        assert_eq!(
            only_by,
            Grouping {
                by: GroupBy::Board,
                sub: GroupBy::Workspace
            }
        );
    }

    /// The two-mode grouping's saved names load as the pairs they drew.
    #[test]
    fn legacy_modes_load_as_their_pairs() {
        for (saved, pair) in [
            (r#""Folder""#, Grouping::PROJECT_WORKSPACE),
            (r#""Group""#, Grouping::BOARD_EPIC),
            (r#""Board""#, Grouping::BOARD_EPIC),
        ] {
            assert_eq!(
                serde_json::from_str::<Grouping>(saved).ok(),
                Some(pair),
                "{saved}"
            );
        }
        assert!(serde_json::from_str::<Grouping>(r#""Status""#).is_err());
    }
}
