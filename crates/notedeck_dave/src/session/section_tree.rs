//! The session list's sections for any [`Grouping`] pair: one generic
//! two-level tree, built in the grouping cache (see
//! [`SessionManager::section_tree`](super::SessionManager::section_tree))
//! and rebuilt only when the sessions, their cards or the grouping change.
//!
//! A top-level [`Section`] holds the sessions sharing one
//! [`Grouping::by`] value (a host, project, workspace, board, epic or
//! status), and
//! when there is a sub-grouping, its sessions split again by
//! [`Grouping::effective_sub`]'s. The rows at the bottom are lineage
//! entries (see [`lineage::walk`](super::lineage::walk)) placed by their
//! anchor, each followed by what nests under it, as a workspace's are.
//!
//! What a header looks like is data on the section ([`Header`]), so the
//! list and its keyboard navigation read one flag and can't disagree about
//! which sections fold.

use super::{
    anchor_sort_key, card_group, display_cwd, entry_epic, lineage, push_entry, ChainSpan,
    ChatSession, ListRow, RowRun, RowsMut, SessionId,
};
use crate::agent_status::AgentStatus;
use crate::card_titles::CardTitles;
use crate::collapse_state::{section_key, sub_section_key};
use crate::grouping::{GroupBy, Grouping};
use std::collections::{HashMap, HashSet};

/// A Host section's label for the sessions saved with no host.
const LOCAL_LABEL: &str = "Local";

/// A Board section's label for the sessions with no card, or whose card
/// lives in no group.
const NO_CARD_LABEL: &str = "No card";

/// An Epic section's label for the sessions whose card is no subissue.
const NO_EPIC_LABEL: &str = "No epic";

/// Every agent session of the list, in its sections. Chats aren't in it:
/// they list after it, ungrouped.
///
/// Ungrouped ([`GroupBy::None`]), it is one [`Header::Hidden`] section
/// holding every row, so a flat list needs no case of its own.
#[derive(Clone, Default)]
pub struct SectionTree {
    /// The top-level sections in draw order. A section with no sessions is
    /// never built.
    pub sections: Vec<Section>,
}

impl SectionTree {
    /// Every session in the tree, in draw order, ignoring collapse.
    pub fn all_session_ids(&self) -> impl Iterator<Item = SessionId> + '_ {
        self.sections.iter().flat_map(Section::all_session_ids)
    }
}

/// How a section's header is drawn, and whether it can fold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Header {
    /// A header that folds the section.
    Shown,
    /// No header: the section's one row draws in its place, naming the
    /// section's [`label`](Section::label) (a workspace's cwd) on the row,
    /// as the build writes it into the row's
    /// [`elsewhere`](super::ListRow::elsewhere). Can't fold, as there's
    /// nothing to fold it by.
    Inline,
    /// No header: the section's rows draw flush in its parent's place. Can't
    /// fold. The ungrouped list, a project's only workspace when it sits at
    /// the project root (nothing to tell apart), and the "No card" / "No
    /// epic" sub-section, whose rows list after the named ones as the board
    /// grouping always drew them.
    Hidden,
}

impl Header {
    /// Whether the section has a header to fold it by, so a saved fold of
    /// its key hides its rows.
    pub fn folds(self) -> bool {
        self == Header::Shown
    }
}

/// The sessions sharing one value of [`by`](Self::by), as a header and its
/// rows, or as a header and the sub-sections that split them again.
#[derive(Clone)]
pub struct Section {
    /// The dimension this level groups by.
    pub by: GroupBy,
    /// The sessions' shared value: a host name, project root, cwd, group
    /// key, epic ref or status ([`AgentStatus::as_str`]), as the section's [`collapse_key`](Self::collapse_key)
    /// names it. Empty for the "none of these" bucket (no card, no epic) and
    /// for sessions saved with no host.
    pub value: String,
    /// The header text: "Local" or the host, a project's slug, a
    /// workspace's home-abbreviated cwd, a board's title or "No card", an
    /// epic's title (its ref until that's looked up) or "No epic", or a
    /// status's [`label`](AgentStatus::label).
    pub label: String,
    /// The header's own glyph in place of the dimension's icon: a board's
    /// emoji.
    pub glyph: Option<String>,
    /// Text drawn at the header's end: an epic's subissue progress,
    /// `done/total`.
    pub trailing: Option<String>,
    /// The key its fold is saved under
    /// ([`section_key`](crate::collapse_state::section_key) for a top-level
    /// section, [`sub_section_key`](crate::collapse_state::sub_section_key)
    /// under its parent's for a sub-section), built once per regroup so a
    /// frame asks [`CollapseState`](crate::collapse_state::CollapseState)
    /// without allocating.
    pub collapse_key: String,
    /// How its header draws.
    pub header: Header,
    /// The sections splitting its sessions by the sub-grouping, in draw
    /// order. Empty when there is no sub-grouping; then its sessions are in
    /// [`rows`](Self::rows), which is otherwise empty.
    pub subsections: Vec<Section>,
    /// Its rows when it has no sub-sections.
    pub rows: Rows,
}

impl Section {
    /// Every session in the section, in draw order, ignoring collapse.
    pub fn all_session_ids(&self) -> impl Iterator<Item = SessionId> + '_ {
        self.rows
            .session_ids
            .iter()
            .chain(self.subsections.iter().flat_map(|s| &s.rows.session_ids))
            .copied()
    }
}

/// One section's rows: every session listed in it, in draw order, each
/// top-level session or chain followed by what nests under it.
#[derive(Clone, Default)]
pub struct Rows {
    pub session_ids: Vec<SessionId>,
    /// Where each of [`session_ids`](Self::session_ids) is drawn, parallel to it.
    pub rows: Vec<ListRow>,
    /// The successor chains among [`session_ids`](Self::session_ids), in order.
    pub chains: Vec<ChainSpan>,
}

impl Rows {
    /// Its rows, as the list draws them.
    pub fn row_run(&self) -> RowRun<'_> {
        RowRun {
            session_ids: &self.session_ids,
            rows: &self.rows,
            chains: &self.chains,
        }
    }

    fn rows_mut(&mut self) -> RowsMut<'_> {
        RowsMut {
            session_ids: &mut self.session_ids,
            rows: &mut self.rows,
            chains: &mut self.chains,
        }
    }
}

/// What a build reads from the manager.
pub(super) struct Sources<'a> {
    pub sessions: &'a HashMap<SessionId, ChatSession>,
    pub titles: &'a CardTitles,
}

/// The lineage entries by anchor (see [`lineage::walk`]), which a build
/// moves into the rows as it places each one.
type Entries = HashMap<SessionId, lineage::Entry>;

impl SectionTree {
    /// Build the tree for `grouping` from the entries anchored at `anchors`
    /// (in any order: sections and rows are sorted here), taking each entry
    /// out of `entries` as its section's rows are filled. An anchor is in
    /// one section only, so an entry is read by the sections before its own
    /// and moved once.
    pub(super) fn build(
        grouping: Grouping,
        anchors: &[SessionId],
        src: &Sources<'_>,
        mut entries: Entries,
    ) -> Self {
        let mut joined = HashSet::new();
        if !grouping.is_grouped() {
            let mut flat = Section::empty(GroupBy::None, Header::Hidden);
            let scope = Scope::default();
            fill_rows(&mut flat.rows, anchors, scope, &joined, src, &mut entries);
            return Self {
                sections: vec![flat],
            };
        }
        let sub = grouping.effective_sub();
        let mut sections = Vec::new();
        for top in buckets(grouping.by, anchors, src, &entries, &mut joined) {
            let collapse_key = section_key(grouping.by, &top.value);
            let scope = Scope::default().with(grouping.by, &top.value);
            let mut section = top.section(grouping.by, collapse_key);
            if sub == GroupBy::None {
                let rows = &mut section.rows;
                fill_rows(rows, &top.anchors, scope, &joined, src, &mut entries);
            } else {
                for inner in buckets(sub, &top.anchors, src, &entries, &mut joined) {
                    let key = sub_section_key(&section.collapse_key, sub, &inner.value);
                    let mut subsection = inner.section(sub, key);
                    let scope = scope.with(sub, &inner.value);
                    let rows = &mut subsection.rows;
                    fill_rows(rows, &inner.anchors, scope, &joined, src, &mut entries);
                    section.subsections.push(subsection);
                }
            }
            sections.push(section);
        }
        for section in &mut sections {
            section.header = top_header(section);
            let flat = is_flat_project(section);
            for subsection in &mut section.subsections {
                subsection.header = sub_header(subsection, flat);
                name_inline_row(subsection);
            }
            name_inline_row(section);
        }
        Self { sections }
    }
}

impl Section {
    /// A section with no value, label or rows yet.
    fn empty(by: GroupBy, header: Header) -> Self {
        Self {
            by,
            value: String::new(),
            label: String::new(),
            glyph: None,
            trailing: None,
            collapse_key: section_key(by, ""),
            header,
            subsections: Vec::new(),
            rows: Rows::default(),
        }
    }
}

/// A top-level section's header: a lone session's workspace draws inline,
/// every other grouped section folds.
fn top_header(section: &Section) -> Header {
    if is_lone_workspace(section) {
        return Header::Inline;
    }
    Header::Shown
}

/// A sub-section's header. `flat_project` says its parent is a project
/// whose only workspace is its root, which needs no workspace header.
fn sub_header(section: &Section, flat_project: bool) -> Header {
    if flat_project || is_none_bucket(section.by, &section.value) {
        return Header::Hidden;
    }
    if is_lone_workspace(section) {
        return Header::Inline;
    }
    Header::Shown
}

/// Name an [`Header::Inline`] section's cwd on its one row, in place of the
/// header it doesn't draw: `host:cwd` when the row already named a host
/// (a remote session with no host level above it), else the cwd.
fn name_inline_row(section: &mut Section) {
    if section.header != Header::Inline {
        return;
    }
    let Some(row) = section.rows.rows.first_mut() else {
        return;
    };
    row.elsewhere = Some(match row.elsewhere.take() {
        Some(host) => format!("{host}:{}", section.label),
        None => section.label.clone(),
    });
}

/// A workspace section holding one session and nothing under it: drawn as
/// that session's row naming its cwd, with no folder to fold.
fn is_lone_workspace(section: &Section) -> bool {
    section.by == GroupBy::Workspace
        && section.subsections.is_empty()
        && section.rows.session_ids.len() == 1
}

/// A project section split by workspace whose only workspace is the
/// project's root: the common single-checkout case, drawn with no
/// workspace header. A worktree, or a workspace in a subdirectory, keeps
/// its header so its path reads.
fn is_flat_project(section: &Section) -> bool {
    let [only] = section.subsections.as_slice() else {
        return false;
    };
    section.by == GroupBy::Project && only.by == GroupBy::Workspace && only.value == section.value
}

/// Whether `value` is `by`'s "none of these" bucket: no card, or no epic.
/// A host saved empty is this machine, not a none bucket.
fn is_none_bucket(by: GroupBy, value: &str) -> bool {
    value.is_empty() && matches!(by, GroupBy::Board | GroupBy::Epic)
}

/// The sessions of one section, before it has rows: what its header says,
/// and the anchors of the entries that list in it.
struct Bucket {
    value: String,
    label: String,
    glyph: Option<String>,
    trailing: Option<String>,
    anchors: Vec<SessionId>,
}

impl Bucket {
    /// The section this bucket heads, with no rows yet.
    fn section(&self, by: GroupBy, collapse_key: String) -> Section {
        Section {
            by,
            value: self.value.clone(),
            label: self.label.clone(),
            glyph: self.glyph.clone(),
            trailing: self.trailing.clone(),
            collapse_key,
            header: Header::Shown,
            subsections: Vec::new(),
            rows: Rows::default(),
        }
    }

    /// A bucket for `value` headed as `by` heads it, with no anchors yet.
    fn new(by: GroupBy, value: String, session: &ChatSession, src: &Sources<'_>) -> Self {
        let mut bucket = Self {
            label: String::new(),
            glyph: None,
            trailing: None,
            anchors: Vec::new(),
            value,
        };
        match by {
            GroupBy::None => {}
            GroupBy::Host if bucket.value.is_empty() => bucket.label = LOCAL_LABEL.to_owned(),
            GroupBy::Host => bucket.label = bucket.value.clone(),
            GroupBy::Project => bucket.label = session.project_slug().into_owned(),
            GroupBy::Workspace => bucket.label = display_cwd(session),
            GroupBy::Board => match card_group(session, src.titles) {
                Some(group) => {
                    bucket.label = group.label.clone();
                    bucket.glyph = group.emoji.clone();
                }
                None => bucket.label = NO_CARD_LABEL.to_owned(),
            },
            GroupBy::Epic if bucket.value.is_empty() => bucket.label = NO_EPIC_LABEL.to_owned(),
            GroupBy::Status => {
                bucket.label = session.status().label().to_owned();
            }
            GroupBy::Epic => {
                let epic = bucket.value.as_str();
                bucket.label = src.titles.get(epic).unwrap_or(epic).to_owned();
                bucket.trailing = src
                    .titles
                    .parts(epic)
                    .map(|p| format!("{}/{}", p.done, p.total));
            }
        }
        bucket
    }
}

/// The value of `by` the entry anchored at `session` lists under. Not
/// [`GroupBy::Epic`]'s, which depends on its neighbours (see [`buckets`]).
fn value_of(by: GroupBy, session: &ChatSession, src: &Sources<'_>) -> String {
    let workspace = session.workspace();
    match by {
        GroupBy::None | GroupBy::Epic => String::new(),
        GroupBy::Host => workspace.host.to_owned(),
        GroupBy::Project => workspace.project_root.to_string_lossy().into_owned(),
        GroupBy::Workspace => workspace.cwd.to_string_lossy().into_owned(),
        GroupBy::Board => card_group(session, src.titles)
            .map(|g| g.key.clone())
            .unwrap_or_default(),
        GroupBy::Status => session.status().as_str().to_owned(),
    }
}

/// Split `anchors` into `by`'s buckets, sorted as the list draws them.
///
/// An entry lists under its epic (a chain's, or its card's parent; see
/// [`entry_epic`]). One on an epic's own card, with no epic of its own,
/// joins that epic's bucket when the epic has one among `anchors`, so an
/// epic's setup session sits with its work; it is added to `joined`, which
/// sorts it first among the bucket's rows.
fn buckets(
    by: GroupBy,
    anchors: &[SessionId],
    src: &Sources<'_>,
    entries: &Entries,
    joined: &mut HashSet<SessionId>,
) -> Vec<Bucket> {
    let epic_of = |anchor: SessionId| entry_epic(src.sessions, entries, src.titles, anchor);
    let epics: HashSet<&str> = match by {
        GroupBy::Epic => anchors.iter().filter_map(|&a| epic_of(a)).collect(),
        _ => HashSet::new(),
    };
    let mut buckets: Vec<Bucket> = Vec::new();
    for &anchor in anchors {
        let Some(session) = src.sessions.get(&anchor) else {
            continue;
        };
        let value = if by == GroupBy::Epic {
            let own_card = session
                .details
                .card_ref(src.titles)
                .filter(|card| epics.contains(card));
            match epic_of(anchor) {
                Some(epic) => epic.to_owned(),
                None => match own_card {
                    Some(card) => {
                        joined.insert(anchor);
                        card.to_owned()
                    }
                    None => String::new(),
                },
            }
        } else {
            value_of(by, session, src)
        };
        match buckets.iter_mut().find(|b| b.value == value) {
            Some(bucket) => bucket.anchors.push(anchor),
            None => {
                let mut bucket = Bucket::new(by, value, session, src);
                bucket.anchors.push(anchor);
                buckets.push(bucket);
            }
        }
    }
    buckets.sort_by(|a, b| {
        is_none_bucket(by, &a.value)
            .cmp(&is_none_bucket(by, &b.value))
            .then_with(|| a.rank(by).cmp(&b.rank(by)))
            .then_with(|| a.sort_text(by).cmp(b.sort_text(by)))
            .then_with(|| a.value.cmp(&b.value))
    });
    buckets
}

impl Bucket {
    /// Where `by` ranks this section before any text is compared: a
    /// status's [`attention_rank`](crate::agent_status::AgentStatus::attention_rank),
    /// so the sessions wanting the user list first; `0` for every other
    /// dimension, which sorts by [`sort_text`](Self::sort_text) alone.
    fn rank(&self, by: GroupBy) -> usize {
        if by != GroupBy::Status {
            return 0;
        }
        AgentStatus::from_status_str(&self.value).map_or(usize::MAX, AgentStatus::attention_rank)
    }

    /// What `by`'s sections sort by after the none bucket goes last: the
    /// label (a project's slug, a workspace's shown cwd, a board's title),
    /// or the value (a host name, with this machine's empty one first; an
    /// epic's ref).
    fn sort_text(&self, by: GroupBy) -> &str {
        match by {
            GroupBy::Project | GroupBy::Workspace | GroupBy::Board => &self.label,
            GroupBy::None | GroupBy::Host | GroupBy::Epic | GroupBy::Status => &self.value,
        }
    }
}

/// What the levels above a row say about where it runs, so the row names
/// only the rest (see [`elsewhere`]).
#[derive(Clone, Copy, Default)]
struct Scope<'a> {
    /// The host, when Host is a level.
    host: Option<&'a str>,
    /// The cwd, when Workspace is a level.
    cwd: Option<&'a str>,
}

impl<'a> Scope<'a> {
    /// This scope, inside a `by` section whose value is `value`.
    fn with(self, by: GroupBy, value: &'a str) -> Self {
        match by {
            GroupBy::Host => Self {
                host: Some(value),
                ..self
            },
            GroupBy::Workspace => Self {
                cwd: Some(value),
                ..self
            },
            _ => self,
        }
    }
}

/// Where `session` runs, as its row names it inside `scope`: its host when
/// that isn't the section's (or, with no host level, when it's remote), and
/// its cwd when Workspace is a level and it isn't the section's, as for a
/// child listed under a session in another worktree. `None` when the levels
/// above say it all.
fn elsewhere(session: &ChatSession, scope: Scope<'_>) -> Option<String> {
    let host = session.details.hostname.as_str();
    let other_host = match scope.host {
        Some(section_host) => host != section_host,
        None => session.is_remote() && !host.is_empty(),
    };
    let Some(section_cwd) = scope.cwd else {
        return other_host.then(|| host.to_owned());
    };
    let other_cwd = session.workspace().cwd.to_string_lossy() != section_cwd;
    match (other_host, other_cwd) {
        (false, false) => None,
        (true, false) => Some(host.to_owned()),
        (false, true) => Some(display_cwd(session)),
        (true, true) => Some(format!("{host}:{}", display_cwd(session))),
    }
}

/// Move the entries anchored at `anchors` out of `entries` into `rows`:
/// those that `joined` an epic's bucket on its own card first, then by
/// [`anchor_sort_key`], each followed by what nests under it.
fn fill_rows(
    rows: &mut Rows,
    anchors: &[SessionId],
    scope: Scope<'_>,
    joined: &HashSet<SessionId>,
    src: &Sources<'_>,
    entries: &mut Entries,
) {
    let mut sorted = anchors.to_vec();
    let key = |anchor: &SessionId| anchor_sort_key(src.sessions, entries, src.titles, *anchor);
    sorted.sort_by(|a, b| {
        (!joined.contains(a))
            .cmp(&!joined.contains(b))
            .then_with(|| key(a).cmp(key(b)))
            .then(a.cmp(b))
    });
    for anchor in sorted {
        let Some(entry) = entries.remove(&anchor) else {
            continue;
        };
        push_entry(rows.rows_mut(), entry, |id| {
            elsewhere(src.sessions.get(&id)?, scope)
        });
    }
}
