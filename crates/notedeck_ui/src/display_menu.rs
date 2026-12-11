//! A list's Display menu, like Linear's view options: a trigger button that
//! opens a popover of chips choosing how the list lays itself out.
//!
//! The menu knows nothing of what a list groups by. A grouping dimension is
//! any `Copy + PartialEq` value: the caller hands over every choice in menu
//! order and how each one is named, so Headway's issue list (grouped by
//! `headway::query::GroupBy`) and Dave's session list (grouped by its own
//! dimensions) share the widget without either depending on the other.

use notedeck::tokens::{RADIUS_PILL, SPACING_SM, SPACING_XS, STROKE_THIN};
use notedeck::ColorTheme;

/// How wide the popover grows before its chips wrap.
const MENU_MAX_WIDTH: f32 = 280.0;

/// The trigger a list puts in its header, labelled `label` (Headway's issue
/// list says `☰ Display`), and the popover it opens with `body` inside.
///
/// The trigger wears the theme's warning tint while `modified` (the list's
/// layout differs from its default), so a list laid out other than usual
/// says so; otherwise it sits in the secondary text colour. The popover
/// closes on a click outside it only, so several chips can be flipped in one
/// visit. Returns the trigger's response (a narrow list whose trigger is
/// only a glyph hangs its hover text and accessible name on it) and whether
/// the popover is open, so a caller can keep its own keys from acting under
/// it.
pub fn display_menu_ui(
    ui: &mut egui::Ui,
    theme: &ColorTheme,
    label: &str,
    modified: bool,
    body: impl FnOnce(&mut egui::Ui),
) -> DisplayMenuResponse {
    let text = if modified {
        egui::RichText::new(label).strong().color(theme.warning)
    } else {
        egui::RichText::new(label).color(theme.text_secondary)
    };
    let config = egui::containers::menu::MenuConfig::new()
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
    let menu = egui::containers::menu::MenuButton::new(text).config(config);
    let (trigger, open) = menu.ui(ui, |ui| {
        ui.set_max_width(MENU_MAX_WIDTH);
        body(ui);
    });
    DisplayMenuResponse {
        trigger,
        open: open.is_some(),
    }
}

/// What [`display_menu_ui`] reports back.
pub struct DisplayMenuResponse {
    /// The trigger button.
    pub trigger: egui::Response,
    /// The popover is open this frame.
    pub open: bool,
}

/// A section heading inside the Display menu ("Grouping", "Ordering"): small
/// muted text with a little room under it.
pub fn menu_heading_ui(ui: &mut egui::Ui, theme: &ColorTheme, text: &str) {
    ui.label(egui::RichText::new(text).small().color(theme.text_muted));
    ui.add_space(SPACING_XS);
}

/// One chip per entry of `choices`, wrapped, the one `value` holds selected;
/// a click picks it. `label` names a choice as the chip shows it. `id` keeps
/// one row of chips apart from another offering the same names (grouping and
/// sub-grouping). Returns whether a click changed `value`.
pub fn choice_chips_ui<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    value: &mut T,
    choices: &[T],
    label: impl Fn(T) -> &'static str,
    id: &str,
) -> bool {
    let mut changed = false;
    ui.push_id(id, |ui| {
        ui.horizontal_wrapped(|ui| {
            for &choice in choices {
                if ui
                    .selectable_label(*value == choice, label(choice))
                    .clicked()
                    && *value != choice
                {
                    *value = choice;
                    changed = true;
                }
            }
        });
    });
    changed
}

/// A two-level grouping's rows of the Display menu: "Grouping" over one chip
/// per dimension for `by`, then "Sub-grouping" over the same chips for `sub`
/// (see [`choice_chips_ui`]). `id_salt` keeps two lists' menus apart.
/// Returns whether either changed.
pub fn grouping_chips_ui<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    theme: &ColorTheme,
    grouping: GroupingChips<'_, T>,
    label: impl Fn(T) -> &'static str + Copy,
) -> bool {
    let GroupingChips {
        by,
        sub,
        choices,
        id_salt,
    } = grouping;
    ui.push_id(id_salt, |ui| {
        menu_heading_ui(ui, theme, "Grouping");
        let by_changed = choice_chips_ui(ui, by, choices, label, "grouping");
        ui.add_space(SPACING_SM);
        menu_heading_ui(ui, theme, "Sub-grouping");
        let sub_changed = choice_chips_ui(ui, sub, choices, label, "sub-grouping");
        by_changed || sub_changed
    })
    .inner
}

/// What [`grouping_chips_ui`] edits: a list's grouping and sub-grouping over
/// one set of dimensions.
pub struct GroupingChips<'a, T> {
    /// The top-level grouping.
    pub by: &'a mut T,
    /// The grouping inside each top-level group.
    pub sub: &'a mut T,
    /// Every dimension, in the order the chips offer them.
    pub choices: &'a [T],
    /// Scopes the chips' ids, so two lists' menus never share state.
    pub id_salt: &'a str,
}

/// A pill-shaped on/off chip, for a menu's toggles (a list's display
/// properties): filled with the elevated surface and in full text colour
/// when `on`, transparent and muted when off, outlined either way. The
/// caller flips its value on a click.
pub fn toggle_chip_ui(
    ui: &mut egui::Ui,
    theme: &ColorTheme,
    label: &str,
    on: bool,
) -> egui::Response {
    let (fill, text) = if on {
        (theme.surface_elevated, theme.text_primary)
    } else {
        (egui::Color32::TRANSPARENT, theme.text_muted)
    };
    let chip = egui::Button::new(egui::RichText::new(label).small().color(text))
        .fill(fill)
        .stroke(egui::Stroke::new(STROKE_THIN, theme.border_strong))
        .corner_radius(egui::CornerRadius::same(RADIUS_PILL as u8));
    ui.add(chip)
}

#[cfg(test)]
mod tests {
    use super::{display_menu_ui, grouping_chips_ui, GroupingChips};
    use egui_kittest::kittest::Queryable;
    use notedeck::ColorTheme;

    /// A list's dimension, standing in for Headway's or Dave's.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Dim {
        None,
        Color,
        Shape,
    }

    impl Dim {
        const ALL: [Dim; 3] = [Dim::None, Dim::Color, Dim::Shape];

        fn label(self) -> &'static str {
            match self {
                Dim::None => "No grouping",
                Dim::Color => "Color",
                Dim::Shape => "Shape",
            }
        }
    }

    struct State {
        by: Dim,
        sub: Dim,
        open: bool,
    }

    fn harness() -> egui_kittest::Harness<'static, State> {
        egui_kittest::Harness::new_ui_state(
            |ui, state: &mut State| {
                let theme = ColorTheme::current(ui.ctx());
                let modified = state.by != Dim::None;
                let (by, sub) = (&mut state.by, &mut state.sub);
                let menu = display_menu_ui(ui, &theme, "☰ Display", modified, |ui| {
                    grouping_chips_ui(
                        ui,
                        &theme,
                        GroupingChips {
                            by,
                            sub,
                            choices: &Dim::ALL,
                            id_salt: "test-list",
                        },
                        Dim::label,
                    );
                });
                state.open = menu.open;
            },
            State {
                by: Dim::None,
                sub: Dim::None,
                open: false,
            },
        )
    }

    /// Opening the menu shows both rows of chips; a sub-grouping chip sets
    /// only the sub-grouping, a grouping chip only the grouping, and the
    /// popover stays open across both clicks.
    #[test]
    fn chips_pick_grouping_and_sub_grouping_and_the_menu_stays_open() {
        let mut harness = harness();
        harness.run();
        assert!(!harness.state().open);

        harness.get_by_label("☰ Display").click();
        harness.run();
        assert!(harness.state().open, "the trigger opens the popover");
        harness.get_by_label("Sub-grouping");

        // Each label is offered twice: once per row, grouping first.
        let shapes: Vec<_> = harness.get_all_by_label("Shape").collect();
        assert_eq!(shapes.len(), 2, "one Shape chip per row");
        shapes[1].click();
        harness.run();
        assert_eq!(harness.state().sub, Dim::Shape);
        assert_eq!(harness.state().by, Dim::None);
        assert!(harness.state().open, "a chip click keeps the popover open");

        let colors: Vec<_> = harness.get_all_by_label("Color").collect();
        colors[0].click();
        harness.run();
        assert_eq!(harness.state().by, Dim::Color);
        assert_eq!(harness.state().sub, Dim::Shape);
        assert!(harness.state().open);
    }
}
