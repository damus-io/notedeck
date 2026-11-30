//! The value types a board and its cards are described in: scalar [`Field`]s
//! and their typed values ([`Priority`], [`Date`]), the column definitions and
//! the terminal-column rule, and the [`BoardCoord`] owner+slug identity.

use nostrdb_net::Pubkey;

use super::kinds::KIND_BOARD;

/// A single-value scalar overlay on a card. Each [`Field`] is carried as a
/// kind-1985 NIP-32 label in its own `L` namespace with one `l` value, resolved
/// latest-authorised-wins exactly like the subject overlay ([`build_field`](super::build_field),
/// [`FieldEdit`](super::FieldEdit)). Publishing an empty (or, for priority, `"none"`) value clears
/// the field.
///
/// This is deliberately only for *single scalar* fields — multi-valued concerns
/// (labels, a set) and entity references (a parent relation, a board placement)
/// keep their own mechanisms rather than being forced through here. The plumbing
/// (builder, parse, reducer overlay, activity row) is generic over the field;
/// each field's *value type* and rendering stay typed at the edges, landing in a
/// typed [`CardView`](super::CardView) field (e.g. [`CardView::priority`](super::CardView::priority), [`CardView::due`](super::CardView::due),
/// [`CardView::estimate`](super::CardView::estimate)).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Field {
    Priority,
    Due,
    Estimate,
}

impl Field {
    /// The NIP-32 `L` namespace that carries this field on a kind-1985 label.
    pub(super) fn namespace(self) -> &'static str {
        match self {
            Field::Priority => "#priority",
            Field::Due => "#due",
            Field::Estimate => "#estimate",
        }
    }

    /// The field carried by an `L` namespace, or `None` if it isn't a scalar
    /// field namespace (e.g. `#subject`/`#t`, which are handled separately).
    pub(super) fn from_namespace(ns: &str) -> Option<Field> {
        match ns {
            "#priority" => Some(Field::Priority),
            "#due" => Some(Field::Due),
            "#estimate" => Some(Field::Estimate),
            _ => None,
        }
    }

    /// A human label for the field, used in the activity timeline and JSON.
    pub fn label(self) -> &'static str {
        match self {
            Field::Priority => "priority",
            Field::Due => "due",
            Field::Estimate => "estimate",
        }
    }
}

/// A card's priority. Ordered least-to-most urgent so a "sort by priority"
/// descends from [`Priority::Urgent`]; [`Priority::None`] (the default, "no
/// priority") sorts last, matching Linear. Carried as the [`Field::Priority`]
/// scalar overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    /// No priority set — the default when a card has never been prioritised.
    #[default]
    None,
    Low,
    Medium,
    High,
    Urgent,
}

impl Priority {
    /// The stable wire/JSON string for this priority.
    pub fn as_str(self) -> &'static str {
        match self {
            Priority::None => "none",
            Priority::Low => "low",
            Priority::Medium => "medium",
            Priority::High => "high",
            Priority::Urgent => "urgent",
        }
    }

    /// Parse a priority from its wire string (case-insensitive). `"med"` is
    /// accepted as an alias for `"medium"`. Unknown values (and `"none"`) map to
    /// [`Priority::None`], so a malformed overlay reads as "no priority" rather
    /// than failing the fold.
    pub fn parse(s: &str) -> Priority {
        match s.trim().to_ascii_lowercase().as_str() {
            "urgent" => Priority::Urgent,
            "high" => Priority::High,
            "medium" | "med" => Priority::Medium,
            "low" => Priority::Low,
            _ => Priority::None,
        }
    }
}

/// A calendar day — the value type of the [`Field::Due`] due-date overlay. Day
/// granularity (not an instant): a due date is "the 30th", independent of
/// timezone. Fields are ordered year→month→day so the derived `Ord` is
/// chronological, which is exactly the sort the list view wants. Rendered and
/// parsed as ISO `YYYY-MM-DD`, which also happens to sort lexicographically the
/// same way, so the wire form sorts correctly too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

impl Date {
    /// Parse an ISO `YYYY-MM-DD` date, validating the month and the day against
    /// that month's length (leap years included). `None` for anything malformed
    /// or out of range, so a junk overlay reads as "no due date".
    pub fn parse(s: &str) -> Option<Date> {
        let (y, rest) = s.trim().split_once('-')?;
        let (m, d) = rest.split_once('-')?;
        let year: i32 = y.parse().ok()?;
        let month: u8 = m.parse().ok()?;
        let day: u8 = d.parse().ok()?;
        if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
            return None;
        }
        Some(Date { year, month, day })
    }

    /// The calendar day it is now where this host is: the day a due date is
    /// compared against, since a card is due "on the 30th" wherever its
    /// reader stands.
    pub fn today_local() -> Date {
        Date::of_naive(chrono::Local::now().date_naive())
    }

    /// The UTC calendar day `unix` (seconds) falls on. A frozen test clock
    /// reads through this, so a snapshot's "today" is the same on every host
    /// whatever its timezone (see [`crate::fmt::today`]).
    pub fn of_unix_utc(unix: u64) -> Date {
        let at = chrono::DateTime::from_timestamp(i64::try_from(unix).unwrap_or(i64::MAX), 0)
            .unwrap_or_default();
        Date::of_naive(at.date_naive())
    }

    /// How many days from `self` to `later`: `0` on the same day, negative
    /// when `later` comes first. What a due date's urgency is measured in.
    pub fn days_until(self, later: Date) -> i64 {
        match (self.naive(), later.naive()) {
            (Some(from), Some(to)) => (to - from).num_days(),
            // Only a hand-built out-of-range Date lands here; order it anyway.
            _ => match self.cmp(&later) {
                std::cmp::Ordering::Less => 1,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => -1,
            },
        }
    }

    /// The day `days` after this one (before it, when negative): the detail
    /// pane's "Tomorrow" and "Next week" picks. A hand-built out-of-range
    /// date, or a sum past chrono's range, comes back unchanged.
    pub fn plus_days(self, days: i64) -> Date {
        self.naive()
            .and_then(|day| day.checked_add_signed(chrono::TimeDelta::try_days(days)?))
            .map_or(self, Date::of_naive)
    }

    /// The chrono day this is, `None` for a hand-built out-of-range one.
    fn naive(self) -> Option<chrono::NaiveDate> {
        chrono::NaiveDate::from_ymd_opt(self.year, self.month.into(), self.day.into())
    }

    /// The `Date` of a chrono day.
    fn of_naive(day: chrono::NaiveDate) -> Date {
        use chrono::Datelike;
        Date {
            year: day.year(),
            month: day.month() as u8,
            day: day.day() as u8,
        }
    }
}

impl std::fmt::Display for Date {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// Days in `month` of `year` (1-indexed month), honouring leap years for
/// February. Used to validate [`Date::parse`].
fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Sentinel placement column id meaning the card has been removed from the
/// board. A card whose latest *authorised* placement points here is dropped by
/// the reducer. This is a reversible "tombstone" (re-place the card to restore
/// it) rather than a NIP-09 deletion, which keeps removal under the same
/// authority/latest-wins rules as every other placement.
pub const COL_DELETED: &str = "__deleted__";

/// Sentinel placement column id meaning the card has been *archived*: taken off
/// the active board but kept (and recoverable) rather than tombstoned. A card
/// whose latest *authorised* placement points here is collected onto
/// [`BoardView::archived`](super::BoardView::archived) instead of a column. The archive placement also
/// carries a `from` tag (the column it was archived from) so a restore lands the
/// card back where it was — see [`build_archive_placement`](super::build_archive_placement). Like `COL_DELETED`
/// this keeps archival under the same authority/latest-wins rules as any
/// placement.
pub const COL_ARCHIVED: &str = "__archived__";

/// A column definition as carried on the board event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnDef {
    pub id: String,
    pub name: String,
    /// A *terminal* column is a "done" column: a card sitting here counts as
    /// finished — it clears its dependents, drops out of the ready frontier, and
    /// renders as done. A board may mark several (e.g. both `In Review` and
    /// `Done`). When a board marks *none* — every board authored before this flag
    /// existed — its last column is treated as terminal, preserving the original
    /// positional behaviour. See [`column_is_terminal`].
    pub terminal: bool,
}

impl ColumnDef {
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            terminal: false,
        }
    }

    /// Mark this column terminal (a "done" column). Builder sugar for the
    /// default-board definition and column-editing call sites.
    pub fn terminal(mut self) -> Self {
        self.terminal = true;
        self
    }
}

/// Whether the column `col_id` is *terminal* on a board whose columns are given,
/// in order, as `(id, terminal)` pairs.
///
/// A terminal column is one where a card counts as done: it clears its
/// dependents, leaves the [`crate::traversal`] ready frontier, and renders as
/// done. Terminal columns are marked explicitly on the board definition
/// ([`ColumnDef::terminal`]). A board that marks *none* — every board created
/// before the flag existed — falls back to treating its **last** column as
/// terminal, which is exactly the original positional `columns.last()` rule and
/// so needs no migration.
///
/// Single pass, no allocation: safe to call from per-frame render paths.
pub fn column_is_terminal<'a>(
    columns: impl IntoIterator<Item = (&'a str, bool)>,
    col_id: &str,
) -> bool {
    let mut any_marked = false;
    let mut target_marked = false;
    let mut last_is_target = false;
    for (id, terminal) in columns {
        if terminal {
            any_marked = true;
            target_marked |= id == col_id;
        }
        last_is_target = id == col_id;
    }
    if any_marked {
        target_marked
    } else {
        last_is_target
    }
}

/// The addressable identity of a board: its owner plus its slug — i.e. the nostr
/// coordinate `30619:<owner-hex>:<slug>`.
///
/// A board is `(owner, slug)`, never a bare slug: two owners can each have a board
/// with the same slug (your "roadmap" and a teammate's shared "roadmap"), so the
/// selection, switcher, and saved-preference layers key on this coordinate rather
/// than the slug alone. It is also the `#a`-tag value that anchors a board's cards,
/// and the key `fold_shared_board` gathers every member's events under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardCoord {
    /// The board owner's pubkey — the author of its kind-30619 definition. Raw
    /// bytes (not [`Pubkey`]) to match `BoardView::author` / `IssueEvent::board_author`
    /// and avoid conversions at the many construction sites.
    pub owner: [u8; 32],
    /// The board's slug: the `d`-tag identifier of its definition.
    pub slug: String,
}

impl BoardCoord {
    /// Construct from an owner pubkey and slug.
    pub fn new(owner: [u8; 32], slug: impl Into<String>) -> Self {
        Self {
            owner,
            slug: slug.into(),
        }
    }

    /// Render as the coordinate string `30619:<owner-hex>:<slug>`.
    pub fn coordinate(&self) -> String {
        board_address(&Pubkey::new(self.owner), &self.slug)
    }

    /// Parse a `30619:<owner-hex>:<slug>` coordinate. `None` if the kind prefix
    /// isn't [`KIND_BOARD`] or the owner segment isn't valid hex.
    pub fn parse(addr: &str) -> Option<BoardCoord> {
        let mut parts = addr.splitn(3, ':');
        let kind = parts.next()?;
        if kind != KIND_BOARD.to_string() {
            return None;
        }
        let owner_hex = parts.next()?;
        let slug = parts.next()?;
        let owner = *Pubkey::from_hex(owner_hex).ok()?.bytes();
        Some(BoardCoord::new(owner, slug))
    }
}

/// The structured review metadata one review record ([`KIND_REVIEW`](super::KIND_REVIEW))
/// carries: which commit finished a card, and where a reviewer can find it.
///
/// Every field is optional and maps 1:1 onto a tag of the same name (see
/// [`ReviewFields::tags`]); an absent field is an absent tag. It is both the
/// write input ([`build_review`](super::build_review),
/// `store::BoardAction::AddReview`) and the read output
/// ([`ReviewEvent::fields`](super::ReviewEvent::fields),
/// [`ReviewView::fields`](super::ReviewView::fields)), so the field list lives in
/// exactly one place.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReviewFields {
    /// The commit's full sha (40-hex for SHA-1 repos).
    pub commit: Option<String>,
    /// The commit subject line.
    pub title: Option<String>,
    /// The branch the commit was made on.
    pub branch: Option<String>,
    /// The hostname of the machine that recorded the commit.
    pub host: Option<String>,
    /// The repo toplevel on `host` (`git rev-parse --show-toplevel`).
    pub path: Option<String>,
    /// Repo identity: the root commit sha, the same across every clone and
    /// worktree, so any host can find its own checkout of the same repo.
    pub repo: Option<String>,
    /// The agentic session that did the work, as `agentium:<word-id>`.
    pub agentium: Option<String>,
    /// URL of the explainer page published for the work.
    pub explainer: Option<String>,
    /// URL where a build of this commit is deployed, to open and try it.
    pub deploy: Option<String>,
    /// An explicit fetch URL for the commit, overriding the host-derived one.
    pub remote: Option<String>,
}

/// One review field as it goes on the wire: its tag name and its value, `None`
/// when the record leaves it unset. Yielded by [`ReviewFields::tags`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReviewTag<'a> {
    /// The wire tag name, e.g. `"commit"`.
    pub name: &'static str,
    /// The field's value, if the record has one.
    pub value: Option<&'a str>,
}

impl<'a> ReviewTag<'a> {
    /// A field named `name` holding `value`.
    const fn new(name: &'static str, value: Option<&'a str>) -> Self {
        Self { name, value }
    }
}

impl ReviewFields {
    /// Every field paired with its wire tag name, in wire order. The one place
    /// the tag names are spelled: the builder writes from it, the JSON renders
    /// from it and [`ReviewFields::slot_mut`] parses into the same names.
    pub fn tags(&self) -> [ReviewTag<'_>; 10] {
        [
            ReviewTag::new("commit", self.commit.as_deref()),
            ReviewTag::new("title", self.title.as_deref()),
            ReviewTag::new("branch", self.branch.as_deref()),
            ReviewTag::new("host", self.host.as_deref()),
            ReviewTag::new("path", self.path.as_deref()),
            ReviewTag::new("repo", self.repo.as_deref()),
            ReviewTag::new("agentium", self.agentium.as_deref()),
            ReviewTag::new("explainer", self.explainer.as_deref()),
            ReviewTag::new("deploy", self.deploy.as_deref()),
            ReviewTag::new("remote", self.remote.as_deref()),
        ]
    }

    /// The field stored under wire tag `name`, or `None` for a tag that isn't a
    /// review field (e.g. the `e` card reference). Inverse of [`ReviewFields::tags`].
    pub(super) fn slot_mut(&mut self, name: &str) -> Option<&mut Option<String>> {
        Some(match name {
            "commit" => &mut self.commit,
            "title" => &mut self.title,
            "branch" => &mut self.branch,
            "host" => &mut self.host,
            "path" => &mut self.path,
            "repo" => &mut self.repo,
            "agentium" => &mut self.agentium,
            "explainer" => &mut self.explainer,
            "deploy" => &mut self.deploy,
            "remote" => &mut self.remote,
            _ => return None,
        })
    }
}

/// The most a review source's text may weigh **as it goes on the wire**: its
/// JSON-escaped length, not its raw length, so a file dense with quotes or
/// control characters can't slip past the cap and then fail to seal.
///
/// The bound comes from sealing. A sealed board wraps the event twice, and each
/// layer is NIP-44 v2, whose plaintext limit is 65535 bytes: the outer layer
/// carries the inner one base64-encoded (4/3) and padded (up to ~1/8 more), so
/// the rumor itself must stay near 42 KiB. 32 KiB of content leaves the tags and
/// signature room under that, and is several times a typical explainer source.
pub const MAX_REVIEW_SOURCE_BYTES: usize = 32 * 1024;

/// What a review source is for, carried as its `role` tag so a reader picks the
/// file it wants without parsing names: the explainer page's source, or the
/// literate walk through the commit's code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ReviewSourceRole {
    /// The explainer's Markdown source (`<word-id>.md`): what, why, how.
    Explainer,
    /// The code walk (`<word-id>.code.md`): prose citing the commit's hunks.
    Code,
}

impl ReviewSourceRole {
    /// The `role` tag value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explainer => "explainer",
            Self::Code => "code",
        }
    }

    /// Read a `role` tag value; `None` for one this version doesn't know.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "explainer" => Some(Self::Explainer),
            "code" => Some(Self::Code),
            _ => None,
        }
    }
}

/// One review source to write: what it is for, its file name and its text.
/// The input to [`build_review_source`](super::build_review_source) and
/// `store::BoardAction::AddReviewSources`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewSource {
    pub role: ReviewSourceRole,
    /// The file name, e.g. `juice-road-castle.code.md`.
    pub name: String,
    pub text: String,
}

/// Why a review source can't be built
/// ([`build_review_source`](super::build_review_source)). Nothing is truncated:
/// a source over the cap is refused whole, so the writer can say which file and
/// by how much.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewSourceError {
    /// The name is empty or isn't a bare file name (it holds a `/` or `\\`, or
    /// is `.`/`..`). A source is named for the file a book binds, not a path.
    BadName { name: String },
    /// The text, JSON-escaped, is `bytes` long, over
    /// [`MAX_REVIEW_SOURCE_BYTES`].
    TooLarge { name: String, bytes: usize },
}

impl std::fmt::Display for ReviewSourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadName { name } => {
                write!(f, "review source name {name:?} is not a bare file name")
            }
            Self::TooLarge { name, bytes } => write!(
                f,
                "review source {name} is {bytes} bytes on the wire, over the \
                 {MAX_REVIEW_SOURCE_BYTES}-byte cap"
            ),
        }
    }
}

impl std::error::Error for ReviewSourceError {}

impl ReviewSourceError {
    /// Check that `name` is a bare file name and `text` fits
    /// [`MAX_REVIEW_SOURCE_BYTES`] once JSON-escaped.
    pub fn check(name: &str, text: &str) -> Result<(), Self> {
        let bare = !name.is_empty() && !name.contains(['/', '\\']) && name != "." && name != "..";
        if !bare {
            return Err(Self::BadName {
                name: name.to_owned(),
            });
        }
        // The escaped string's quotes are part of the wire form too.
        let bytes = serde_json::to_string(text).map_or(usize::MAX, |s| s.len());
        if bytes > MAX_REVIEW_SOURCE_BYTES {
            return Err(Self::TooLarge {
                name: name.to_owned(),
                bytes,
            });
        }
        Ok(())
    }
}

/// Which side of a diff a review comment's line numbers count: the new file
/// (added and context lines) or the old one (deleted lines). gitworkshop's
/// inline comments spell the old side as a third `del` element on the `line`
/// tag; the new side has none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LineSide {
    #[default]
    New,
    Old,
}

/// Where in a commit an inline review comment points, in gitworkshop's tag
/// shape: `["f", path]`, `["c", commit]` and `["line", "a"|"a-b"(, "del")]`.
/// Built by [`build_review_comment`](super::build_review_comment) and read back
/// by the parser, so the tag names live in those two places only.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ReviewLocation {
    /// The file, as the diff names it (the new path, or the old one for a
    /// deleted file).
    pub path: String,
    /// The commit the lines were added or removed in.
    pub commit: String,
    /// First and last line (1-based, inclusive) on [`side`](Self::side).
    pub start: u32,
    pub end: u32,
    pub side: LineSide,
}

impl ReviewLocation {
    /// The `line` tag's value: `"42"` for one line, `"42-48"` for a range.
    pub fn line_value(&self) -> String {
        if self.start == self.end {
            self.start.to_string()
        } else {
            format!("{}-{}", self.start, self.end)
        }
    }

    /// Parse a `line` tag's value (`"42"` or `"42-48"`) into first and last
    /// line, in order. `None` for anything else, a zero line included.
    pub(super) fn parse_lines(value: &str) -> Option<LineRange> {
        let (a, b): (u32, u32) = match value.split_once('-') {
            Some((a, b)) => (a.trim().parse().ok()?, b.trim().parse().ok()?),
            None => {
                let n: u32 = value.trim().parse().ok()?;
                (n, n)
            }
        };
        (a > 0 && b > 0).then(|| LineRange {
            start: a.min(b),
            end: a.max(b),
        })
    }
}

/// First and last line of a span, 1-based and inclusive, as a `line` tag or a
/// `--line` flag spells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LineRange {
    /// The first line.
    pub start: u32,
    /// The last line, never before [`start`](Self::start).
    pub end: u32,
}

/// The addressable coordinate of a board: `30619:<author-hex>:<board-id>`. Thin
/// formatting helper; see [`BoardCoord`] for the owner+slug identity type.
pub fn board_address(author: &Pubkey, board_id: &str) -> String {
    format!("{KIND_BOARD}:{}:{board_id}", author.hex())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostrdb_net::FullKeypair;

    /// Today is a real calendar day, the one this host's clock is on, and
    /// prints as a due date does.
    #[test]
    fn today_local_is_the_hosts_calendar_day() {
        let today = Date::today_local();
        assert_eq!(Date::parse(&today.to_string()), Some(today));
        let chrono_today = chrono::Local::now().format("%Y-%m-%d").to_string();
        // Midnight may pass between the two reads.
        assert!(
            today.to_string() <= chrono_today,
            "{today} vs {chrono_today}"
        );
    }

    /// Day counts cross month and year ends, and run negative backwards.
    #[test]
    fn days_until_counts_calendar_days() {
        let day = |s| Date::parse(s).unwrap();
        assert_eq!(day("2026-11-30").days_until(day("2026-11-30")), 0);
        assert_eq!(day("2026-11-30").days_until(day("2026-12-06")), 6);
        assert_eq!(day("2026-12-31").days_until(day("2027-01-01")), 1);
        assert_eq!(day("2026-12-06").days_until(day("2026-11-30")), -6);
        assert_eq!(day("2024-02-28").days_until(day("2024-03-01")), 2);
    }

    /// Adding days rolls months and years, and undoes itself.
    #[test]
    fn plus_days_rolls_over() {
        let day = |s| Date::parse(s).unwrap();
        assert_eq!(day("2026-11-30").plus_days(1), day("2026-12-01"));
        assert_eq!(day("2026-12-31").plus_days(7), day("2027-01-07"));
        assert_eq!(day("2026-03-01").plus_days(-1), day("2026-02-28"));
        assert_eq!(day("2026-11-30").plus_days(0), day("2026-11-30"));
    }

    /// A unix instant reads as its UTC day: 1_700_000_000 is
    /// 2023-11-14T22:13:20Z.
    #[test]
    fn of_unix_utc_is_the_utc_day() {
        assert_eq!(
            Date::of_unix_utc(1_700_000_000),
            Date::parse("2023-11-14").unwrap()
        );
        assert_eq!(Date::of_unix_utc(0), Date::parse("1970-01-01").unwrap());
    }

    #[test]
    fn board_coord_round_trips_and_rejects_other_kinds() {
        let kp = FullKeypair::generate();
        let coord = BoardCoord::new(*kp.pubkey.bytes(), "roadmap");

        // coordinate() matches the legacy board_address formatting exactly.
        assert_eq!(coord.coordinate(), board_address(&kp.pubkey, "roadmap"));

        // Round-trips back to the same owner + slug.
        let parsed = BoardCoord::parse(&coord.coordinate()).expect("parse own coordinate");
        assert_eq!(parsed, coord);

        // A slug containing ':' survives (splitn keeps the tail intact).
        let odd = BoardCoord::new(*kp.pubkey.bytes(), "a:b:c");
        assert_eq!(BoardCoord::parse(&odd.coordinate()), Some(odd));

        // Non-30619 kinds and malformed owners are rejected.
        assert!(BoardCoord::parse(&format!("30620:{}:roadmap", kp.pubkey.hex())).is_none());
        assert!(BoardCoord::parse("30619:not-hex:roadmap").is_none());
        assert!(BoardCoord::parse("roadmap").is_none());
    }

    #[test]
    fn priority_parses_and_orders() {
        assert_eq!(Priority::parse("Urgent"), Priority::Urgent);
        assert_eq!(Priority::parse(" high "), Priority::High);
        assert_eq!(Priority::parse("med"), Priority::Medium);
        assert_eq!(Priority::parse("none"), Priority::None);
        assert_eq!(Priority::parse("nonsense"), Priority::None);
        // "no priority" sorts below every real priority (Linear ordering).
        assert!(Priority::None < Priority::Low);
        assert!(Priority::Low < Priority::Urgent);
        assert_eq!(Priority::High.as_str(), "high");
    }

    #[test]
    fn date_parses_and_orders() {
        assert_eq!(
            Date::parse("2026-07-30"),
            Some(Date {
                year: 2026,
                month: 7,
                day: 30
            })
        );
        assert_eq!(Date::parse("2024-02-29").map(|d| d.day), Some(29)); // leap
        assert_eq!(Date::parse("2026-02-29"), None); // not a leap year
        assert_eq!(Date::parse("2026-13-01"), None); // bad month
        assert_eq!(Date::parse("nonsense"), None);
        assert!(Date::parse("2026-01-31") < Date::parse("2026-02-01"));
        assert_eq!(Date::parse("2026-07-30").unwrap().to_string(), "2026-07-30");
    }

    /// The terminal predicate: an explicitly-marked column wins, and a board with
    /// no marks falls back to its last column (the pre-flag positional rule).
    #[test]
    fn column_is_terminal_marks_and_fallback() {
        // No column marked → only the last column is terminal.
        let unmarked = [("todo", false), ("review", false), ("done", false)];
        assert!(!column_is_terminal(unmarked.iter().copied(), "todo"));
        assert!(!column_is_terminal(unmarked.iter().copied(), "review"));
        assert!(column_is_terminal(unmarked.iter().copied(), "done"));

        // Explicit marks → exactly the marked columns, and the last column is no
        // longer implicitly terminal.
        let marked = [
            ("todo", false),
            ("review", true),
            ("done", true),
            ("cancelled", false),
        ];
        assert!(!column_is_terminal(marked.iter().copied(), "todo"));
        assert!(column_is_terminal(marked.iter().copied(), "review"));
        assert!(column_is_terminal(marked.iter().copied(), "done"));
        // A non-terminal *last* column (the `cancelled`-append case that broke the
        // positional rule) stays non-terminal because other columns are marked.
        assert!(!column_is_terminal(marked.iter().copied(), "cancelled"));

        // Unknown column id is never terminal.
        assert!(!column_is_terminal(marked.iter().copied(), "missing"));
        // Empty board: nothing is terminal.
        assert!(!column_is_terminal(std::iter::empty(), "done"));
    }
}
