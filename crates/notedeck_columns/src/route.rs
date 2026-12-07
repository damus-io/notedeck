use egui_nav::{Percent, ReturnType};
use nostrdb::Ndb;
use nostrdb_net::{NoteId, Pubkey};
use notedeck::{
    tr, Localization, NoteDetail, NoteZapTargetOwned, ReportTarget, RootNoteIdBuf, ScopedSubApi,
    WalletType,
};

use crate::{
    accounts::AccountsRoute,
    column::ColumnId,
    deeplink::DeepLinkId,
    onboarding::Onboarding,
    scoped_sub_owner_keys::{onboarding_owner_key, ThreadOwnerId},
    timeline::{kind::ColumnTitle, thread::Threads, ThreadSelection, TimelineCache, TimelineKind},
    ui::add_column::{AddAlgoRoute, AddColumnRoute},
    view_state::ViewState,
};

use tokenator::{ParseError, TokenParser, TokenSerializable, TokenWriter};

/// App routing. These describe different places you can go inside Notedeck.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum Route {
    Timeline(TimelineKind),
    Thread(ThreadSelection),
    Accounts(AccountsRoute),
    Reply(NoteId),
    Quote(NoteId),
    RepostDecision(NoteId),
    Relays,
    Settings,
    ComposeNote,
    AddColumn(AddColumnRoute),
    EditProfile(Pubkey),
    Support,
    NewDeck,
    Search,
    EditDeck(usize),
    Wallet(WalletType),
    CustomizeZapAmount(NoteZapTargetOwned),
    Following(Pubkey),
    FollowedBy(Pubkey),
    TosAcceptance,
    Welcome,
    Report(ReportTarget),
    NoteDetails(NoteDetail),
}

impl Route {
    pub fn timeline(timeline_kind: TimelineKind) -> Self {
        Route::Timeline(timeline_kind)
    }

    pub fn timeline_id(&self) -> Option<&TimelineKind> {
        if let Route::Timeline(tid) = self {
            Some(tid)
        } else {
            None
        }
    }

    pub fn relays() -> Self {
        Route::Relays
    }

    pub fn settings() -> Self {
        Route::Settings
    }

    pub fn thread(thread_selection: ThreadSelection) -> Self {
        Route::Thread(thread_selection)
    }

    pub fn profile(pubkey: Pubkey) -> Self {
        Route::Timeline(TimelineKind::profile(pubkey))
    }

    pub fn reply(replying_to: NoteId) -> Self {
        Route::Reply(replying_to)
    }

    pub fn quote(quoting: NoteId) -> Self {
        Route::Quote(quoting)
    }

    pub fn accounts() -> Self {
        Route::Accounts(AccountsRoute::Accounts)
    }

    pub fn add_account() -> Self {
        Route::Accounts(AccountsRoute::AddAccount)
    }

    pub fn serialize_tokens(&self, writer: &mut TokenWriter) {
        match self {
            Route::Timeline(timeline_kind) => timeline_kind.serialize_tokens(writer),
            Route::Thread(selection) => {
                writer.write_token("thread");

                if let Some(reply) = selection.selected_note {
                    writer.write_token("root");
                    writer.write_token(&NoteId::new(*selection.root_id.bytes()).hex());
                    writer.write_token("reply");
                    writer.write_token(&reply.hex());
                } else {
                    writer.write_token(&NoteId::new(*selection.root_id.bytes()).hex());
                }
            }
            Route::Accounts(routes) => routes.serialize_tokens(writer),
            Route::AddColumn(routes) => routes.serialize_tokens(writer),
            Route::Search => writer.write_token("search"),
            Route::Reply(note_id) => {
                writer.write_token("reply");
                writer.write_token(&note_id.hex());
            }
            Route::Quote(note_id) => {
                writer.write_token("quote");
                writer.write_token(&note_id.hex());
            }
            Route::EditDeck(ind) => {
                writer.write_token("deck");
                writer.write_token("edit");
                writer.write_token(&ind.to_string());
            }
            Route::EditProfile(pubkey) => {
                writer.write_token("profile");
                writer.write_token("edit");
                writer.write_token(&pubkey.hex());
            }
            Route::Relays => {
                writer.write_token("relay");
            }
            Route::Settings => {
                writer.write_token("settings");
            }
            Route::ComposeNote => {
                writer.write_token("compose");
            }
            Route::Support => {
                writer.write_token("support");
            }
            Route::NewDeck => {
                writer.write_token("deck");
                writer.write_token("new");
            }
            Route::Wallet(_) => {
                writer.write_token("wallet");
            }
            Route::CustomizeZapAmount(_) => writer.write_token("customize zap amount"),
            Route::RepostDecision(note_id) => {
                writer.write_token("repost_decision");
                writer.write_token(&note_id.hex());
            }
            Route::Following(pubkey) => {
                writer.write_token("following");
                writer.write_token(&pubkey.hex());
            }
            Route::FollowedBy(pubkey) => {
                writer.write_token("followed_by");
                writer.write_token(&pubkey.hex());
            }
            Route::TosAcceptance => {
                writer.write_token("tos");
            }
            Route::Welcome => {
                writer.write_token("welcome");
            }
            Route::Report(target) => {
                writer.write_token("report");
                writer.write_token(&target.pubkey.hex());
                if let Some(note_id) = &target.note_id {
                    writer.write_token(&note_id.hex());
                }
            }
            Route::NoteDetails(detail) => {
                writer.write_token("note_detail");
                match detail {
                    NoteDetail::Reactions(id) => {
                        writer.write_token("reactions");
                        writer.write_token(&id.hex());
                    }
                    NoteDetail::Reposts(id) => {
                        writer.write_token("reposts");
                        writer.write_token(&id.hex());
                    }
                    NoteDetail::Zaps(id) => {
                        writer.write_token("zaps");
                        writer.write_token(&id.hex());
                    }
                }
            }
        }
    }

    pub fn parse<'a>(
        parser: &mut TokenParser<'a>,
        deck_author: &Pubkey,
    ) -> Result<Self, ParseError<'a>> {
        let tlkind =
            parser.try_parse(|p| Ok(Route::Timeline(TimelineKind::parse(p, deck_author)?)));

        if tlkind.is_ok() {
            return tlkind;
        }

        TokenParser::alt(
            parser,
            &[
                |p| Ok(Route::Accounts(AccountsRoute::parse_from_tokens(p)?)),
                |p| Ok(Route::AddColumn(AddColumnRoute::parse_from_tokens(p)?)),
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("deck")?;
                        p.parse_token("edit")?;
                        let ind_str = p.pull_token()?;
                        let parsed_index = ind_str
                            .parse::<usize>()
                            .map_err(|_| ParseError::DecodeFailed)?;
                        Ok(Route::EditDeck(parsed_index))
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("profile")?;
                        p.parse_token("edit")?;
                        let pubkey = Pubkey::from_hex(p.pull_token()?)
                            .map_err(|_| ParseError::HexDecodeFailed)?;
                        Ok(Route::EditProfile(pubkey))
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("relay")?;
                        Ok(Route::Relays)
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("settings")?;
                        Ok(Route::Settings)
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("repost_decision")?;
                        let note_id = NoteId::from_hex(p.pull_token()?)
                            .map_err(|_| ParseError::HexDecodeFailed)?;
                        Ok(Route::RepostDecision(note_id))
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("quote")?;
                        Ok(Route::Quote(NoteId::new(tokenator::parse_hex_id(p)?)))
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("reply")?;
                        Ok(Route::Reply(NoteId::new(tokenator::parse_hex_id(p)?)))
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("compose")?;
                        Ok(Route::ComposeNote)
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("support")?;
                        Ok(Route::Support)
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("deck")?;
                        p.parse_token("new")?;
                        Ok(Route::NewDeck)
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("search")?;
                        Ok(Route::Search)
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("thread")?;
                        p.parse_token("root")?;

                        let root = tokenator::parse_hex_id(p)?;

                        p.parse_token("reply")?;

                        let selected = tokenator::parse_hex_id(p)?;

                        Ok(Route::Thread(ThreadSelection {
                            root_id: RootNoteIdBuf::new_unsafe(root),
                            selected_note: Some(NoteId::new(selected)),
                        }))
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("thread")?;
                        Ok(Route::Thread(ThreadSelection::from_root_id(
                            RootNoteIdBuf::new_unsafe(tokenator::parse_hex_id(p)?),
                        )))
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("following")?;
                        let pubkey = Pubkey::from_hex(p.pull_token()?)
                            .map_err(|_| ParseError::HexDecodeFailed)?;
                        Ok(Route::Following(pubkey))
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("followed_by")?;
                        let pubkey = Pubkey::from_hex(p.pull_token()?)
                            .map_err(|_| ParseError::HexDecodeFailed)?;
                        Ok(Route::FollowedBy(pubkey))
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("tos")?;
                        Ok(Route::TosAcceptance)
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("welcome")?;
                        Ok(Route::Welcome)
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("report")?;
                        let pubkey = Pubkey::from_hex(p.pull_token()?)
                            .map_err(|_| ParseError::HexDecodeFailed)?;
                        let note_id = p.pull_token().ok().and_then(|t| NoteId::from_hex(t).ok());
                        Ok(Route::Report(ReportTarget { pubkey, note_id }))
                    })
                },
                |p| {
                    p.parse_all(|p| {
                        p.parse_token("note_detail")?;
                        let kind = p.pull_token()?;
                        let note_id = NoteId::from_hex(p.pull_token()?)
                            .map_err(|_| ParseError::HexDecodeFailed)?;
                        let detail = match kind {
                            "reactions" => NoteDetail::Reactions(note_id),
                            "reposts" => NoteDetail::Reposts(note_id),
                            "zaps" => NoteDetail::Zaps(note_id),
                            _ => return Err(ParseError::DecodeFailed),
                        };
                        Ok(Route::NoteDetails(detail))
                    })
                },
            ],
        )
    }

    pub fn title(&self, i18n: &mut Localization) -> ColumnTitle<'_> {
        match self {
            Route::Timeline(kind) => kind.to_title(i18n),
            Route::Thread(_) => {
                ColumnTitle::formatted(tr!(i18n, "Thread", "Column title for note thread view"))
            }
            Route::Reply(_id) => {
                ColumnTitle::formatted(tr!(i18n, "Reply", "Column title for reply composition"))
            }
            Route::Quote(_id) => {
                ColumnTitle::formatted(tr!(i18n, "Quote", "Column title for quote composition"))
            }
            Route::Relays => {
                ColumnTitle::formatted(tr!(i18n, "Relays", "Column title for relay management"))
            }
            Route::Settings => {
                ColumnTitle::formatted(tr!(i18n, "Settings", "Column title for app settings"))
            }
            Route::Accounts(amr) => match amr {
                AccountsRoute::Accounts => ColumnTitle::formatted(tr!(
                    i18n,
                    "Accounts",
                    "Column title for account management"
                )),
                AccountsRoute::AddAccount => ColumnTitle::formatted(tr!(
                    i18n,
                    "Add Account",
                    "Column title for adding new account"
                )),
                AccountsRoute::Onboarding => ColumnTitle::formatted(tr!(
                    i18n,
                    "Onboarding",
                    "Column title for finding users to follow"
                )),
            },
            Route::ComposeNote => ColumnTitle::formatted(tr!(
                i18n,
                "Compose Note",
                "Column title for note composition"
            )),
            Route::AddColumn(c) => match c {
                AddColumnRoute::Base => ColumnTitle::formatted(tr!(
                    i18n,
                    "Add Column",
                    "Column title for adding new column"
                )),
                AddColumnRoute::Algo(r) => match r {
                    AddAlgoRoute::Base => ColumnTitle::formatted(tr!(
                        i18n,
                        "Add Algo Column",
                        "Column title for adding algorithm column"
                    )),
                    AddAlgoRoute::LastPerPubkey => ColumnTitle::formatted(tr!(
                        i18n,
                        "Add Last Notes Column",
                        "Column title for adding last notes column"
                    )),
                },
                AddColumnRoute::UndecidedNotification => ColumnTitle::formatted(tr!(
                    i18n,
                    "Add Notifications Column",
                    "Column title for adding notifications column"
                )),
                AddColumnRoute::ExternalNotification => ColumnTitle::formatted(tr!(
                    i18n,
                    "Add External Notifications Column",
                    "Column title for adding external notifications column"
                )),
                AddColumnRoute::Hashtag => ColumnTitle::formatted(tr!(
                    i18n,
                    "Add Hashtag Column",
                    "Column title for adding hashtag column"
                )),
                AddColumnRoute::UndecidedIndividual => ColumnTitle::formatted(tr!(
                    i18n,
                    "Subscribe to someone's notes",
                    "Column title for subscribing to individual user"
                )),
                AddColumnRoute::ExternalIndividual => ColumnTitle::formatted(tr!(
                    i18n,
                    "Subscribe to someone else's notes",
                    "Column title for subscribing to external user"
                )),
                AddColumnRoute::PeopleList => ColumnTitle::formatted(tr!(
                    i18n,
                    "Select a People List",
                    "Column title for selecting a people list"
                )),
                AddColumnRoute::CreatePeopleList => ColumnTitle::formatted(tr!(
                    i18n,
                    "Create People List",
                    "Column title for creating a people list"
                )),
            },
            Route::Support => {
                ColumnTitle::formatted(tr!(i18n, "Damus Support", "Column title for support page"))
            }
            Route::NewDeck => {
                ColumnTitle::formatted(tr!(i18n, "Add Deck", "Column title for adding new deck"))
            }
            Route::EditDeck(_) => {
                ColumnTitle::formatted(tr!(i18n, "Edit Deck", "Column title for editing deck"))
            }
            Route::EditProfile(_) => ColumnTitle::formatted(tr!(
                i18n,
                "Edit Profile",
                "Column title for profile editing"
            )),
            Route::Search => {
                ColumnTitle::formatted(tr!(i18n, "Search", "Column title for search page"))
            }
            Route::Wallet(_) => {
                ColumnTitle::formatted(tr!(i18n, "Wallet", "Column title for wallet management"))
            }
            Route::CustomizeZapAmount(_) => ColumnTitle::formatted(tr!(
                i18n,
                "Customize Zap Amount",
                "Column title for zap amount customization"
            )),
            Route::RepostDecision(_) => ColumnTitle::formatted(tr!(
                i18n,
                "Repost",
                "Column title for deciding the type of repost"
            )),
            Route::Following(_) => ColumnTitle::formatted(tr!(
                i18n,
                "Following",
                "Column title for users being followed"
            )),
            Route::FollowedBy(_) => {
                ColumnTitle::formatted(tr!(i18n, "Followed by", "Column title for followers"))
            }
            Route::TosAcceptance => ColumnTitle::formatted(tr!(
                i18n,
                "Terms of Service",
                "Column title for TOS acceptance screen"
            )),
            Route::Welcome => {
                ColumnTitle::formatted(tr!(i18n, "Welcome", "Column title for welcome screen"))
            }
            Route::Report(_) => {
                ColumnTitle::formatted(tr!(i18n, "Report", "Column title for report screen"))
            }
            Route::NoteDetails(detail) => match detail {
                NoteDetail::Reactions(_) => ColumnTitle::formatted(tr!(
                    i18n,
                    "Reactions",
                    "Column title for note reactions list"
                )),
                NoteDetail::Reposts(_) => ColumnTitle::formatted(tr!(
                    i18n,
                    "Reposts",
                    "Column title for note reposts list"
                )),
                NoteDetail::Zaps(_) => {
                    ColumnTitle::formatted(tr!(i18n, "Zaps", "Column title for note zaps list"))
                }
            },
        }
    }
}

/*
impl fmt::Display for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Route::Timeline(kind) => match kind {
                TimelineKind::List(ListKind::Contact(_pk)) => {
                    write!(f, "{}", i18n, "Home", "Display name for home feed"))
                }
                TimelineKind::Algo(AlgoTimeline::LastPerPubkey(ListKind::Contact(_))) => {
                    write!(
                        f,
                        "{}",
                        tr!(
                            "Last Per Pubkey (Contact)",
                            "Display name for last notes per contact"
                        )
                    )
                }
                TimelineKind::Notifications(_) => write!(
                    f,
                    "{}",
                    tr!("Notifications", "Display name for notifications")
                ),
                TimelineKind::Highlights(_) => write!(
                    f,
                    "{}",
                    tr!("Highlights", "Display name for highlights feed")
                ),
                TimelineKind::Universe => {
                    write!(f, "{}", tr!("Universe", "Display name for universe feed"))
                }
                TimelineKind::Generic(_) => {
                    write!(f, "{}", tr!("Custom", "Display name for custom timelines"))
                }
                TimelineKind::Search(_) => {
                    write!(f, "{}", tr!("Search", "Display name for search results"))
                }
                TimelineKind::Hashtag(ht) => write!(
                    f,
                    "{} ({})",
                    tr!("Hashtags", "Display name for hashtag feeds"),
                    ht.join(" ")
                ),
                TimelineKind::Profile(_id) => {
                    write!(f, "{}", tr!("Profile", "Display name for user profiles"))
                }
            },
            Route::Thread(_) => write!(f, "{}", tr!("Thread", "Display name for thread view")),
            Route::Reply(_id) => {
                write!(f, "{}", tr!("Reply", "Display name for reply composition"))
            }
            Route::Quote(_id) => {
                write!(f, "{}", tr!("Quote", "Display name for quote composition"))
            }
            Route::Relays => write!(f, "{}", tr!("Relays", "Display name for relay management")),
            Route::Settings => write!(f, "{}", tr!("Settings", "Display name for settings management")),
            Route::Accounts(amr) => match amr {
                AccountsRoute::Accounts => write!(
                    f,
                    "{}",
                    tr!("Accounts", "Display name for account management")
                ),
                AccountsRoute::AddAccount => write!(
                    f,
                    "{}",
                    tr!("Add Account", "Display name for adding account")
                ),
            },
            Route::ComposeNote => write!(
                f,
                "{}",
                tr!("Compose Note", "Display name for note composition")
            ),
            Route::AddColumn(_) => {
                write!(f, "{}", tr!("Add Column", "Display name for adding column"))
            }
            Route::Support => write!(f, "{}", tr!("Support", "Display name for support page")),
            Route::NewDeck => write!(f, "{}", tr!("Add Deck", "Display name for adding deck")),
            Route::EditDeck(_) => {
                write!(f, "{}", tr!("Edit Deck", "Display name for editing deck"))
            }
            Route::EditProfile(_) => write!(
                f,
                "{}",
                tr!("Edit Profile", "Display name for profile editing")
            ),
            Route::Search => write!(f, "{}", tr!("Search", "Display name for search page")),
            Route::Wallet(_) => {
                write!(f, "{}", tr!("Wallet", "Display name for wallet management"))
            }
            Route::CustomizeZapAmount(_) => write!(
                f,
                "{}",
                tr!("Customize Zap Amount", "Display name for zap customization")
            ),
        }
    }
}
*/

#[derive(Clone, Debug)]
pub struct SingletonRouter<R: Clone> {
    route: Option<R>,
    pub returning: bool,
    pub navigating: bool,
    pub after_action: Option<R>,
    pub split: egui_nav::Split,
}

impl<R: Clone> SingletonRouter<R> {
    pub fn route_to(&mut self, route: R, split: egui_nav::Split) {
        self.navigating = true;
        self.route = Some(route);
        self.split = split;
    }

    pub fn go_back(&mut self) {
        self.returning = true;
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn route(&self) -> &Option<R> {
        &self.route
    }
}

impl<R: Clone> Default for SingletonRouter<R> {
    fn default() -> Self {
        Self {
            route: None,
            returning: false,
            navigating: false,
            after_action: None,
            split: egui_nav::Split::PercentFromTop(Percent::new(35).expect("35 <= 100")),
        }
    }
}

enum RouteCleanup {
    Returned { return_type: ReturnType },
    Disposed { account_pk: Pubkey },
}

/// Centralized resource cleanup for popped routes.
/// This handles cleanup for routes with owned caches, subscriptions, or UI state.
#[allow(clippy::too_many_arguments)]
pub(crate) fn cleanup_popped_route(
    route: &Route,
    timeline_cache: &mut TimelineCache,
    threads: &mut Threads,
    onboarding: &mut Onboarding,
    view_state: &mut ViewState,
    ndb: &mut Ndb,
    scoped_subs: &mut ScopedSubApi,
    return_type: ReturnType,
    column_id: ColumnId,
) {
    cleanup_route(
        route,
        column_id,
        timeline_cache,
        threads,
        onboarding,
        view_state,
        ndb,
        scoped_subs,
        RouteCleanup::Returned { return_type },
    );
}

/// Release the subscription owned by one popped global deep-link entry.
///
/// Deep links can only own timeline or thread routes. Their identity is a
/// tagged thread owner, not a synthetic [`ColumnId`].
pub(crate) fn cleanup_deeplink_route(
    route: &Route,
    id: DeepLinkId,
    timeline_cache: &mut TimelineCache,
    threads: &mut Threads,
    ndb: &mut Ndb,
    scoped_subs: &mut ScopedSubApi,
) {
    match route {
        Route::Timeline(kind) => {
            let account_pk = scoped_subs.selected_account_pubkey();
            if let Err(err) = timeline_cache.pop_for_account(kind, account_pk, ndb, scoped_subs) {
                tracing::error!("popping deep-link timeline had an error: {err} for {kind:?}");
            }
        }
        Route::Thread(selection) => {
            threads.close(
                ndb,
                scoped_subs,
                selection,
                ReturnType::Click,
                ThreadOwnerId::DeepLink(id),
            );
        }
        _ => tracing::error!("deep-link cleanup received unsupported route: {route:?}"),
    }
}

/// Centralized resource cleanup for routes removed outside normal nav returns.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispose_removed_route(
    route: &Route,
    account_pk: Pubkey,
    column_id: ColumnId,
    timeline_cache: &mut TimelineCache,
    threads: &mut Threads,
    onboarding: &mut Onboarding,
    view_state: &mut ViewState,
    ndb: &mut Ndb,
    scoped_subs: &mut ScopedSubApi,
) {
    cleanup_route(
        route,
        column_id,
        timeline_cache,
        threads,
        onboarding,
        view_state,
        ndb,
        scoped_subs,
        RouteCleanup::Disposed { account_pk },
    );
}

#[allow(clippy::too_many_arguments)]
fn cleanup_route(
    route: &Route,
    column_id: ColumnId,
    timeline_cache: &mut TimelineCache,
    threads: &mut Threads,
    onboarding: &mut Onboarding,
    view_state: &mut ViewState,
    ndb: &mut Ndb,
    scoped_subs: &mut ScopedSubApi,
    cleanup: RouteCleanup,
) {
    match route {
        Route::Timeline(kind) => {
            let account_pk = match cleanup {
                RouteCleanup::Returned { .. } => scoped_subs.selected_account_pubkey(),
                RouteCleanup::Disposed { account_pk } => account_pk,
            };
            if let Err(err) = timeline_cache.pop_for_account(kind, account_pk, ndb, scoped_subs) {
                tracing::error!("popping timeline had an error: {err} for {:?}", kind);
            }
        }
        Route::Thread(selection) => match cleanup {
            RouteCleanup::Returned { return_type } => {
                threads.close(ndb, scoped_subs, selection, return_type, column_id);
            }
            RouteCleanup::Disposed { account_pk } => {
                threads.dispose_route_for_account(
                    ndb,
                    scoped_subs,
                    account_pk,
                    column_id,
                    selection,
                );
            }
        },
        Route::EditProfile(pk) => {
            view_state.pubkey_to_profile_state.remove(pk);
        }
        Route::Accounts(AccountsRoute::Onboarding) => {
            onboarding.end_onboarding(ndb);
            view_state.follow_packs = Default::default();
            let _ = scoped_subs.drop_owner(onboarding_owner_key(column_id));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use nostrdb_net::NoteId;
    use tokenator::{TokenParser, TokenWriter};

    use crate::{timeline::ThreadSelection, Route};
    use nostrdb_net::Pubkey;
    use notedeck::{NavStack, RootNoteIdBuf};

    #[test]
    fn test_thread_route_serialize() {
        let note_id_hex = "1c54e5b0c386425f7e017d9e068ddef8962eb2ce1bb08ed27e24b93411c12e60";
        let note_id = NoteId::from_hex(note_id_hex).unwrap();
        let data_str = format!("thread:{}", note_id_hex);
        let data = &data_str.split(":").collect::<Vec<&str>>();
        let mut token_writer = TokenWriter::default();
        let mut parser = TokenParser::new(data);
        let parsed = Route::parse(&mut parser, &Pubkey::new(*note_id.bytes())).unwrap();
        let expected = Route::Thread(ThreadSelection::from_root_id(RootNoteIdBuf::new_unsafe(
            *note_id.bytes(),
        )));
        parsed.serialize_tokens(&mut token_writer);
        assert_eq!(expected, parsed);
        assert_eq!(token_writer.str(), data_str);
    }

    #[test]
    fn click_back_collapses_overlay_and_pop_returns_retained_top_route() {
        let mut router = NavStack::new(vec![0]);
        router.route_to_overlaid(1);
        router.route_to_overlaid(2);

        assert_eq!(router.routes(), &[0, 1, 2]);
        router.go_back();
        assert_eq!(router.routes(), &[0, 2]);

        let removed = router.pop();

        assert_eq!(removed, Some(2));
        assert_eq!(router.routes(), &[0]);
    }

    #[test]
    fn direct_route_disposal_clears_pending_return_state_without_forwarding() {
        let mut router = NavStack::new(vec![0]);
        router.route_to(1);
        assert_eq!(router.go_back(), Some(0));
        assert!(router.returning());

        let removed = router.remove_top_route_for_disposal();

        assert_eq!(removed, Some(1));
        assert_eq!(router.routes(), &[0]);
        assert!(!router.returning());
        assert!(!router.navigating());
        assert!(!router.go_forward());
    }
}
