mod app;
//mod camera;
mod error;
//mod note;
//mod block;
pub mod accounts;
pub mod actionbar;
pub mod app_creation;
mod app_style;
mod args;
mod bar_search;
pub mod column;
mod deck_state;
mod decks;
pub mod deeplink;
mod draft;
mod key_parsing;
pub mod login_manager;
mod media_upload;
mod nav;
pub mod nfilter;
pub mod nostr_events;
pub mod nostr_tools;
mod note_renderer;
mod onboarding;
pub mod options;
mod post;
mod profile;
mod repost;
mod route;
mod scoped_sub_owner_keys;
mod search;
mod support;
mod test_data;
pub mod timeline;
mod timeline_loader;
mod toolbar;
pub mod ui;
mod view_state;

#[cfg(test)]
#[macro_use]
mod test_utils;

pub mod storage;

pub use app::Damus;
pub use deeplink::{ColumnsNavToken, DeepLink};
pub use error::Error;
pub use note_renderer::NoteKindRenderer;
pub use route::Route;

pub type Result<T> = std::result::Result<T, error::Error>;
