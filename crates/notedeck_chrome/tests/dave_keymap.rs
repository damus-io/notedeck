//! Dave's normal-mode keys in the shipped keymap: Dave reads no bare keys of
//! its own in normal mode, so every `dave.*` binding in `default_keymap.toml`
//! must name a UI tool the real Dave advertises, which the host's registry
//! routes to Dave.
//!
//! What each key then does is Dave's own tests' business
//! (`notedeck_dave`'s `ui/keybindings.rs` tests run chrome's engine on this
//! keymap ahead of Dave, and check each binding calls its tool from its pane
//! and Dave takes the call).

#![cfg(feature = "dave")]

use std::collections::BTreeSet;

use notedeck::{App, AppId, ToolOwner};
use notedeck_chrome::keymap::DEFAULT_KEYMAP;
use notedeck_chrome::{Chrome, NotedeckApp};
use notedeck_dave::Dave;
use notedeck_testing::TestHost;

/// Dave's UI tools that read rather than act, for a macro step to hand on;
/// no key is bound to them.
const READ_ONLY_TOOLS: [&str; 1] = ["dave_session_issue"];

/// Dave's UI tools that act but take arguments a key can't supply, so the
/// chrome's socket calls them (`nd spawn` sends `dave_spawn_session` a `cwd`);
/// no key is bound to them.
const SOCKET_TOOLS: [&str; 1] = [notedeck_dave::SPAWN_SESSION];

/// Dave's UI tools for what the session list's Display menu picks, for an
/// agent or a macro to call. A key could bind one with a `by`, but the
/// shipped keymap binds none.
const MENU_TOOLS: [&str; 2] = ["dave_list_group", "dave_list_subgroup"];

/// The scopes Dave reports in normal mode, by pane (`ui_tools::key_scopes`).
const DAVE_SCOPES: [&str; 4] = ["dave.chat", "dave.sessions", "dave.normal", "dave.scene"];

/// One Dave `[[bind]]` of the shipped keymap, as written.
#[derive(Debug)]
struct Binding {
    scope: String,
    tool: String,
}

/// The shipped keymap's Dave bindings as written.
fn dave_bindings() -> Vec<Binding> {
    let table: toml::Table = DEFAULT_KEYMAP.parse().expect("the default keymap is TOML");
    let binds = table["bind"].as_array().expect("[[bind]] entries");
    binds
        .iter()
        .filter_map(|bind| {
            let scope = bind["scope"].as_str()?;
            if !scope.starts_with("dave") {
                return None;
            }
            let tool = bind.get("tool")?.as_str()?;
            Some(Binding {
                scope: scope.to_owned(),
                tool: tool.to_owned(),
            })
        })
        .collect()
}

/// Every Dave binding is in a scope Dave reports, and names a UI tool the
/// host's registry gives to Dave; between them they bind every tool Dave
/// advertises, except the read-only, socket-only and Display-menu ones.
#[test]
fn every_dave_binding_names_a_dave_tool() {
    let mut host = TestHost::new();
    let dave = {
        let ctx = host.app_context();
        Dave::new(None, ctx.ndb.clone(), ctx.waker.clone(), ctx.path)
    };
    let notedeck = host.notedeck();
    let advertised: BTreeSet<String> = dave
        .ui_tools()
        .iter()
        .map(|spec| spec.name().to_owned())
        .filter(|name| !READ_ONLY_TOOLS.contains(&name.as_str()))
        .filter(|name| !SOCKET_TOOLS.contains(&name.as_str()))
        .filter(|name| !MENU_TOOLS.contains(&name.as_str()))
        .collect();
    let mut chrome = Chrome::new_headless_with_apps(
        notedeck,
        [NotedeckApp::Other("dave".to_owned(), Box::new(dave))],
    );
    // As the host does: the registry follows the running apps.
    let update = App::take_tool_update(&mut chrome).expect("the running set changed");
    notedeck.apply_tool_update(update);

    let bindings = dave_bindings();
    assert!(bindings.len() > 30, "Dave's keymap is in: {bindings:?}");
    let ctx = notedeck.app_context();
    let mut bound = BTreeSet::new();
    for Binding { scope, tool } in bindings {
        assert!(
            DAVE_SCOPES.contains(&scope.as_str()),
            "{scope} isn't a scope Dave reports"
        );
        let owner = ctx.registries.tools.ui_owner(&tool);
        assert!(
            matches!(owner, Some(ToolOwner::App(id)) if id == AppId(0)),
            "{scope} binds {tool}, which isn't Dave's UI tool ({owner:?})"
        );
        bound.insert(tool);
    }
    assert_eq!(bound, advertised, "every Dave UI tool that acts has a key");
}
