//! Hand a URL to the native app that claims its scheme, when one is
//! installed. egui's `open_url` can't: on macOS it hands every URL to the
//! default browser, so a `boris://` link would land in Safari.

/// Whether an installed app claims `url`'s scheme. Asks LaunchServices (the
/// lookup `open` makes), so it finds the app wherever it lives once macOS
/// has registered it. Opens nothing. Off macOS there is no lookup yet, and
/// the answer is `false`.
pub fn has_native_handler(url: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::url(url).is_some_and(|url| {
            objc2_app_kit::NSWorkspace::sharedWorkspace()
                .URLForApplicationToOpenURL(&url)
                .is_some()
        })
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = url;
        false
    }
}

/// Open `url` in the native app that claims its scheme, or return `false`
/// without opening anything when none does, so the caller can fall back to
/// a web link.
pub fn open_in_native_app(url: &str) -> bool {
    if !has_native_handler(url) {
        return false;
    }

    #[cfg(target_os = "macos")]
    {
        macos::url(url)
            .is_some_and(|url| objc2_app_kit::NSWorkspace::sharedWorkspace().openURL(&url))
    }

    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use objc2::rc::Retained;
    use objc2_foundation::{NSString, NSURL};

    /// `url` as an `NSURL`, or `None` if it doesn't parse as one.
    pub(super) fn url(url: &str) -> Option<Retained<NSURL>> {
        NSURL::URLWithString(&NSString::from_str(url))
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// The lookup finds the app macOS has for a scheme, and nothing for one
    /// no app claims. Asks LaunchServices only; opens nothing.
    #[test]
    fn handler_lookup_tells_claimed_schemes_from_unclaimed() {
        assert!(has_native_handler("https://example.com"));
        assert!(!has_native_handler(
            "notedeck-test-unclaimed-scheme://nothing"
        ));
        assert!(!open_in_native_app(
            "notedeck-test-unclaimed-scheme://nothing"
        ));
    }
}
