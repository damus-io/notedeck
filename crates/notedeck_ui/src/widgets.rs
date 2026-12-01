use crate::anim::{AnimationHelper, ICON_EXPANSION_MULTIPLE};
use crate::icons::search_icon;
use egui::{emath::GuiRounding, Align, CornerRadius, Label, Pos2, RichText, Stroke, TextEdit};
use notedeck::tokens::{
    CLOSE_BUTTON_SIZE, CLOSE_GLYPH_SIZE, COPIED_ACK_SECS, COPY_BUTTON_SIZE, COPY_GLYPH_SIZE,
    EYEBROW_SIZE, EYEBROW_TRACKING, RADIUS_MD, RADIUS_PILL, RADIUS_SM, SPACING_SM, SPACING_XS,
    STROKE_MEDIUM, STROKE_THIN,
};
use notedeck::{ColorTheme, InlineChrome, NotedeckTextStyle};

pub fn x_button(rect: egui::Rect) -> impl egui::Widget {
    move |ui: &mut egui::Ui| -> egui::Response {
        let max_width = rect.width();
        let helper = AnimationHelper::new_from_rect(ui, "user_search_close", rect);

        let fill_color = ui.visuals().text_color();

        let radius = max_width / (2.0 * ICON_EXPANSION_MULTIPLE);

        let painter = ui.painter();
        let ppp = ui.ctx().pixels_per_point();
        let nw_edge = helper
            .scale_pos_from_center(Pos2::new(-radius, radius))
            .round_to_pixel_center(ppp);
        let se_edge = helper
            .scale_pos_from_center(Pos2::new(radius, -radius))
            .round_to_pixel_center(ppp);
        let sw_edge = helper
            .scale_pos_from_center(Pos2::new(-radius, -radius))
            .round_to_pixel_center(ppp);
        let ne_edge = helper
            .scale_pos_from_center(Pos2::new(radius, radius))
            .round_to_pixel_center(ppp);

        let line_width = helper.scale_1d_pos(2.0);

        painter.line_segment([nw_edge, se_edge], Stroke::new(line_width, fill_color));
        painter.line_segment([ne_edge, sw_edge], Stroke::new(line_width, fill_color));

        helper.take_animation_response()
    }
}

/// Button styled in the Notedeck theme
pub fn styled_button_toggleable(
    text: &str,
    fill_color: egui::Color32,
    enabled: bool,
) -> impl egui::Widget + '_ {
    move |ui: &mut egui::Ui| -> egui::Response {
        let painter = ui.painter();
        let text_color = if ui.visuals().dark_mode {
            egui::Color32::WHITE
        } else {
            egui::Color32::BLACK
        };

        let galley = painter.layout(
            text.to_owned(),
            NotedeckTextStyle::Button.get_font_id(ui.ctx()),
            text_color,
            ui.available_width(),
        );

        let size = galley.rect.expand2(egui::vec2(16.0, SPACING_SM)).size();
        let mut button = egui::Button::new(galley).corner_radius(RADIUS_MD);

        if !enabled {
            button = button
                .sense(egui::Sense::focusable_noninteractive())
                .fill(ui.visuals().noninteractive().bg_fill)
                .stroke(ui.visuals().noninteractive().bg_stroke);
        } else {
            button = button.fill(fill_color);
        }

        let mut resp = ui.add_sized(size, button);

        if !enabled {
            resp = resp.on_hover_cursor(egui::CursorIcon::NotAllowed);
        }

        resp
    }
}

/// Get appropriate background color for active side panel icon button
pub fn side_panel_active_bg(ui: &egui::Ui) -> egui::Color32 {
    ColorTheme::current(ui.ctx()).interactive_hover
}

/// Get appropriate tint color for side panel icons to ensure visibility
pub fn side_panel_icon_tint(ui: &egui::Ui) -> egui::Color32 {
    ColorTheme::current(ui.ctx()).text_primary
}

/// Returns a styled Frame for search input boxes with rounded corners.
pub fn search_input_frame(ctx: &egui::Context) -> egui::Frame {
    let theme = ColorTheme::current(ctx);
    egui::Frame {
        inner_margin: egui::Margin::symmetric(SPACING_SM as i8, 0),
        outer_margin: egui::Margin::ZERO,
        corner_radius: CornerRadius::same(RADIUS_PILL as u8),
        shadow: Default::default(),
        fill: theme.surface_secondary,
        stroke: Stroke::new(STROKE_THIN, theme.border_default),
    }
}

/// The standard height for search input boxes.
pub const SEARCH_INPUT_HEIGHT: f32 = 34.0;

/// A styled search input box with rounded corners and search icon.
pub fn search_input_box<'a>(query: &'a mut String, hint_text: &'a str) -> impl egui::Widget + 'a {
    move |ui: &mut egui::Ui| -> egui::Response {
        ui.horizontal(|ui| {
            search_input_frame(ui.ctx())
                .show(ui, |ui| {
                    ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(SPACING_SM, 0.0);

                        ui.add(search_icon(notedeck::tokens::ICON_SM, SEARCH_INPUT_HEIGHT));

                        let response = ui.add_sized(
                            [ui.available_width(), SEARCH_INPUT_HEIGHT],
                            TextEdit::singleline(query)
                                .hint_text(RichText::new(hint_text).weak())
                                .frame(
                                    egui::Frame::NONE.inner_margin(egui::Margin::symmetric(0, 8)),
                                ),
                        );
                        response.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::Role::TextInput, true, hint_text)
                        });
                        response
                    })
                    .inner
                })
                .inner
        })
        .response
    }
}

/// Height of the leading icon as a fraction of the text row it sits in.
///
/// Roughly the cap height of the body font: a glyph that fills the whole row
/// reads as a badge stuck onto the line, where one sized to the capitals beside
/// it reads as part of the word.
const INLINE_ICON_RATIO: f32 = 0.65;

/// A compact inline reference: a leading icon and one line of text on a rounded
/// tint. The shape a [`KindRenderer`](notedeck::KindRenderer) draws for
/// [`RenderContext::Inline`](notedeck::RenderContext::Inline), spliced into a row
/// of flowing prose.
///
/// Sized to **sit in the line rather than on it**: the chip is one text row tall
/// plus its own outline, so the enclosing `horizontal_wrapped` row barely grows
/// around it and the chip's text lands on the prose baseline either side. Its
/// breathing room above and below is the leading the row already carries, which
/// is why the vertical inner margin is zero — any more and the chip would push
/// the line apart.
///
/// It also owns the two things that make a widget safe to place mid-paragraph, so
/// no renderer has to rediscover them:
///
/// - It is **one line**, always. The label names its wrap mode instead of
///   inheriting one, so a long title ellipsizes rather than folding the chip into
///   a tall block — and an ambient `style.wrap_mode` (a `StripBuilder` cell sets
///   one, and hosts sometimes override that in turn) can't reach inside it.
/// - It **breaks the row** when it wouldn't fit in what's left of the current
///   one. egui wraps text mid-row for you, but a widget is placed at the cursor
///   and has to fit into whatever remains; a chip measures itself first so it can
///   move to the next row like a word too long for the line, instead of
///   ellipsizing away to nothing with an empty row waiting below. Wider than a
///   whole row, it truncates — breaking can't help there.
///
/// Given less room than its text needs (a width-capped parent), the title
/// ellipsizes and the full text shows on hover.
///
/// `icon` paints the leading glyph into a square of the size it is handed. The
/// returned response covers the whole chip and senses nothing beyond hover, so
/// callers add their own [`Sense`](egui::Sense) and hover feedback.
///
/// `chrome` is the surface's [`InlineChrome`] hint (a renderer passes its
/// request's along): [`Pill`](InlineChrome::Pill) draws the tint and outline,
/// [`Bare`](InlineChrome::Bare) only the icon and text, flush with the text
/// either side.
pub fn inline_chip(
    ui: &mut egui::Ui,
    theme: &ColorTheme,
    text: &str,
    chrome: InlineChrome,
    icon: impl FnOnce(&mut egui::Ui, f32),
) -> egui::Response {
    let frame = chip_frame(theme, chrome);
    let slot = IconSlot::new(ui);
    // `item_spacing` in `chip_contents_ui` puts one gap between icon and text,
    // and `total_margin` covers the frame's own margins, so the chip's width is
    // derived from what actually draws it.
    let width = frame.total_margin().sum().x
        + slot.size
        + SPACING_XS
        + text_width(ui, text, &egui::TextStyle::Body);
    break_row_unless_fits(ui, width);

    let response = chip_contents_ui(ui, frame, slot, icon, |ui| {
        // Not selectable: a selectable label senses clicks and drags of its
        // own, which would take them from under a chip drawn inert over a
        // surface that means something by a click.
        ui.add(
            Label::new(RichText::new(text).color(theme.text_primary))
                .wrap_mode(egui::TextWrapMode::Truncate)
                .selectable(false),
        );
    });

    // An ellipsized label would show its full text on hover by itself, but the
    // caller's click sense on the whole chip sits above it, so the chip carries
    // the hover instead. Built only while hovered, so nothing is formatted per
    // frame.
    if response.rect.width() + 1.0 < width {
        response.on_hover_ui(|ui| {
            ui.label(text);
        })
    } else {
        response
    }
}

/// [`inline_chip`] with its text slot drawn by `body` rather than a label — for
/// a chip whose title is another widget, such as another entity's own chip
/// (an agentium session titled with its headway card's ref).
///
/// `inline_chip` measures its text before drawing so it can break the row first,
/// but a widget can't be measured without drawing it. So this one goes by the
/// width `body` drew **last frame**, kept in egui's memory under `id_salt`
/// (made unique within `ui`, via [`Ui::make_persistent_id`](egui::Ui::make_persistent_id)), and asks egui to redo the pass when that width
/// changes — the frame laid out on a stale width is never shown. A body that
/// filled all the room it had may have been cut short, so it is remembered as a
/// little wider than it drew; the next pass breaks the row for it, and from the
/// start of a row it gets the whole width. It settles within a pass or two of
/// the body changing, and draws as plain [`inline_chip`] does from then on.
///
/// There is no hover text for a cut-short body: the chip doesn't know what the
/// body was saying. A body that truncates itself (a nested chip) shows its own.
pub fn inline_chip_with(
    ui: &mut egui::Ui,
    theme: &ColorTheme,
    id_salt: impl egui::AsIdSalt,
    chrome: InlineChrome,
    icon: impl FnOnce(&mut egui::Ui, f32),
    body: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let frame = chip_frame(theme, chrome);
    let slot = IconSlot::new(ui);
    let id = ui.make_persistent_id(id_salt);
    let remembered = ui.data(|d| d.get_temp::<BodyWidth>(id));
    // Nothing remembered yet (the chip's first pass): assume the body is
    // empty, so the chip stays put and this pass measures it.
    let body_width = remembered.map_or(0.0, |w| w.0);
    // The extra point keeps a body that fits from being drawn with less than
    // a point to spare, which would read below as "filled the room, maybe cut
    // short" and break the row on the next pass for no reason.
    let width = frame.total_margin().sum().x + slot.size + SPACING_XS + body_width + 1.0;
    break_row_unless_fits(ui, width);

    let mut drawn = BodyWidth(0.0);
    let response = chip_contents_ui(ui, frame, slot, icon, |ui| {
        let room = ui.available_width();
        let start = ui.cursor().min.x;
        body(ui);
        let width = (ui.min_rect().max.x - start).max(0.0);
        drawn = if width + 0.5 >= room {
            BodyWidth(width + 1.0)
        } else {
            BodyWidth(width)
        };
    });

    // Written only on a change, so a settled chip touches no memory.
    if remembered.is_none_or(|w| (w.0 - drawn.0).abs() > 0.5) {
        ui.data_mut(|d| d.insert_temp(id, drawn));
        ui.ctx().request_discard("inline chip body changed width");
    }
    response
}

/// The width an [`inline_chip_with`] body drew on its last pass, as kept in
/// egui's memory.
#[derive(Clone, Copy)]
struct BodyWidth(f32);

/// The frame around an inline chip for `chrome`: the pill, or nothing.
fn chip_frame(theme: &ColorTheme, chrome: InlineChrome) -> egui::Frame {
    match chrome {
        // Padding on the sides only. The outline is the one thing that costs
        // height — a stroke sits outside the content — but `surface_elevated`
        // is the page color in the light theme, so without it the chip would be
        // invisible there.
        InlineChrome::Pill => egui::Frame::new()
            .fill(theme.surface_elevated)
            .corner_radius(CornerRadius::same(RADIUS_SM as u8))
            .stroke(Stroke::new(STROKE_THIN, theme.border_default))
            .inner_margin(egui::Margin::symmetric(SPACING_XS as i8, 0)),
        // Nothing to set it apart: the surface already frames it.
        _ => egui::Frame::new(),
    }
}

/// The square an inline chip's icon is drawn into, inside a slot one text row
/// tall.
#[derive(Clone, Copy)]
struct IconSlot {
    /// The text row's height: the slot's height, and the chip's.
    row_height: f32,
    /// The icon's side.
    size: f32,
}

impl IconSlot {
    fn new(ui: &egui::Ui) -> Self {
        let row_height = ui.text_style_height(&egui::TextStyle::Body);
        Self {
            row_height,
            size: (row_height * INLINE_ICON_RATIO).round(),
        }
    }
}

/// Draw an inline chip's contents in `frame`: the icon in its slot, then
/// `body`, one gap apart. Returns the response covering the whole chip.
fn chip_contents_ui(
    ui: &mut egui::Ui,
    frame: egui::Frame,
    slot: IconSlot,
    icon: impl FnOnce(&mut egui::Ui, f32),
    body: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    frame
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = SPACING_XS;
                // Center the icon in a slot as tall as the text row. Placed
                // straight into the row it lands on the cap band instead — level
                // with the capitals, but visibly high in a chip whose lower half
                // is the descender space the icon has no use for.
                ui.allocate_ui_with_layout(
                    egui::vec2(slot.size, slot.row_height),
                    egui::Layout::left_to_right(Align::Center),
                    |ui| icon(ui, slot.size),
                );
                body(ui);
            })
        })
        .response
}

/// Width `text` occupies on one line in `style`'s font.
///
/// Sums glyph advances rather than laying the text out: `Fonts::layout_no_wrap`
/// needs an owned `String` (galleys are cached by their content), an allocation
/// every frame for every widget on screen. egui shapes text with harfrust, so a
/// galley also carries each glyph pair's GPOS kerning, which this leaves out: a
/// string with kerned pairs can measure a little off here. The chip only uses it
/// to decide whether to break the row first, where that much doesn't matter.
fn text_width(ui: &egui::Ui, text: &str, style: &egui::TextStyle) -> f32 {
    let font = style.resolve(ui.style());
    ui.fonts_mut(|f| text.chars().map(|c| f.glyph_width(&font, c)).sum())
}

/// Start a fresh row when a widget `width` wide wouldn't fit in what is left of
/// the current one.
///
/// Measures against [`Ui::available_rect_before_wrap`](egui::Ui::available_rect_before_wrap),
/// *not* `available_width`: in a wrapping layout the latter reports the full row
/// on the grounds that a widget can always wrap to the next one (`Layout::available_size`),
/// which is exactly the question being asked here.
///
/// No-ops outside a wrapping layout, and at the start of a row, where breaking
/// would only leave a blank line above the widget.
fn break_row_unless_fits(ui: &mut egui::Ui, width: f32) {
    if !ui.layout().main_wrap() || ui.cursor().min.x <= ui.max_rect().min.x {
        return;
    }
    if width > ui.available_rect_before_wrap().width() {
        ui.end_row();
    }
}

#[cfg(test)]
mod tests {
    use super::inline_chip;
    use notedeck::{ColorTheme, InlineChrome};

    /// The chip each chrome draws for the same text and icon, as its rect.
    fn chip_rect(chrome: InlineChrome) -> egui::Rect {
        let mut rect = egui::Rect::NOTHING;
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            let theme = ColorTheme::current(ui.ctx());
            rect = inline_chip(ui, &theme, "Fix the parser", chrome, |ui, size| {
                ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
            })
            .rect;
        });
        harness.run();
        drop(harness);
        rect
    }

    /// `Bare` drops the pill's padding and outline, so the chip is exactly as
    /// wide as the pill's contents and one text row tall, where `Pill` adds
    /// its frame around the same contents.
    #[test]
    fn bare_chrome_draws_the_contents_without_the_pill() {
        let pill = chip_rect(InlineChrome::Pill);
        let bare = chip_rect(InlineChrome::Bare);
        let frame = egui::Frame::new()
            .stroke(egui::Stroke::new(
                notedeck::tokens::STROKE_THIN,
                egui::Color32::BLACK,
            ))
            .inner_margin(egui::Margin::symmetric(
                notedeck::tokens::SPACING_XS as i8,
                0,
            ))
            .total_margin()
            .sum();
        assert!(
            (pill.width() - bare.width() - frame.x).abs() < 0.5,
            "pill {} wide, bare {} wide: the difference should be the frame's {}",
            pill.width(),
            bare.width(),
            frame.x
        );
        assert!(
            pill.height() > bare.height(),
            "the pill's outline should make it taller than the bare chip"
        );
    }
}

/// An eyebrow: a small muted all-caps label over a block it names, like the
/// "COMMIT" and "EXPLAINER" over the two columns of Headway's wide review
/// pane. [`EYEBROW_SIZE`] text, tracked out by [`EYEBROW_TRACKING`], in the
/// theme's muted text colour.
///
/// The caller writes `text` in capitals, so a frame never uppercases it and
/// allocates.
pub fn eyebrow_label(ui: &mut egui::Ui, theme: &ColorTheme, text: &str) -> egui::Response {
    let text = RichText::new(text)
        .size(EYEBROW_SIZE)
        .extra_letter_spacing(EYEBROW_TRACKING)
        .color(theme.text_muted);
    ui.add(Label::new(text).selectable(false))
}

/// A small close button laid out in the current row: a thin x
/// ([`CLOSE_GLYPH_SIZE`] across, [`STROKE_MEDIUM`]) in a
/// [`CLOSE_BUTTON_SIZE`] square, for closing a tab or a chip.
///
/// Quiet at rest so it doesn't outweigh the label beside it: the x is in the
/// weak text colour with nothing behind it. Hovered, the x takes the full text
/// colour over a rounded `weak_bg_fill` square, the same backdrop the chrome's
/// back and forward buttons use; pressed, the backdrop deepens. No grow
/// animation, unlike [`x_button`]. Doesn't allocate.
pub fn close_button(ui: &mut egui::Ui) -> egui::Response {
    let size = egui::Vec2::splat(CLOSE_BUTTON_SIZE);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    if !ui.is_rect_visible(rect) {
        return response;
    }

    let visuals = ui.visuals();
    let backdrop = if response.is_pointer_button_down_on() {
        Some(visuals.widgets.active.weak_bg_fill)
    } else if response.hovered() {
        Some(visuals.widgets.hovered.weak_bg_fill)
    } else {
        None
    };
    let color = if backdrop.is_some() {
        visuals.text_color()
    } else {
        visuals.weak_text_color()
    };

    let painter = ui.painter();
    if let Some(fill) = backdrop {
        painter.rect_filled(rect, RADIUS_SM, fill);
    }

    let ppp = ui.ctx().pixels_per_point();
    let center = rect.center().round_to_pixel_center(ppp);
    let half = CLOSE_GLYPH_SIZE / 2.0;
    let stroke = Stroke::new(STROKE_MEDIUM, color);
    painter.line_segment(
        [
            center + egui::vec2(-half, -half),
            center + egui::vec2(half, half),
        ],
        stroke,
    );
    painter.line_segment(
        [
            center + egui::vec2(-half, half),
            center + egui::vec2(half, -half),
        ],
        stroke,
    );

    response
}

/// When a [`copy_ref_button`] last copied, in `egui` input time, kept in the
/// button's temp data while its check mark shows.
#[derive(Clone, Copy)]
struct CopiedAt(f64);

/// The standard button for copying a reference (`agentium:<word-id>`,
/// `headway:<board>/<word-id>`, a `nostr:` URI) to the clipboard, laid out in
/// the current row: a painted share-style glyph, a box with an arrow out of its
/// top, in a [`COPY_BUTTON_SIZE`] square.
///
/// Quiet at rest like [`close_button`]: the glyph in the weak text colour with
/// nothing behind it; hovered, the full text colour over a rounded
/// `weak_bg_fill`. A click copies `text` and, for [`COPIED_ACK_SECS`], draws a
/// check mark in the theme's success colour instead of the glyph, so the copy
/// is acknowledged where the pointer is. Hovering shows `text` itself, so what
/// will be copied is never a guess. Its accessible name is "Copy `text`".
///
/// Copy `text` once and lend it every frame: the button takes `&str` and only
/// allocates on the click that copies (and in the tooltip and accessibility
/// tree, which are built only when shown).
pub fn copy_ref_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let (_, rect) = ui.allocate_space(egui::Vec2::splat(COPY_BUTTON_SIZE));
    copy_ref_button_at(ui, rect, text)
}

/// [`copy_ref_button`] drawn at `rect` (a [`COPY_BUTTON_SIZE`] square) rather
/// than laid out in the row: for a button that comes and goes over something
/// already drawn, like a hovered list row's. It takes no layout room and no
/// auto id, so the widgets after it keep their ids whether it shows or not.
pub fn copy_ref_button_at(ui: &mut egui::Ui, rect: egui::Rect, text: &str) -> egui::Response {
    // Keyed by what it copies rather than by its place in the layout, so the
    // check mark stays with its reference when the widgets around it come and
    // go (a row's hover-only button).
    let id = ui.scope_id().with(("copy_ref_button", text));
    let response = ui
        .interact(rect, id, egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);

    let now = ui.input(|i| i.time);
    if response.clicked() {
        ui.ctx().copy_text(text.to_owned());
        ui.data_mut(|d| d.insert_temp(id, CopiedAt(now)));
    }
    let copied_at = ui.data(|d| d.get_temp::<CopiedAt>(id));
    let copied_for = copied_at
        .map(|CopiedAt(at)| now - at)
        .filter(|age| *age < COPIED_ACK_SECS);
    match copied_for {
        Some(age) => ui
            .ctx()
            .request_repaint_after_secs((COPIED_ACK_SECS - age) as f32),
        None if copied_at.is_some() => ui.data_mut(|d| d.remove::<CopiedAt>(id)),
        None => {}
    }

    ui.ctx().accesskit_node_builder(id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(format!("Copy {text}"));
    });
    let response = response.on_hover_ui(|ui| {
        ui.label(RichText::new(text).monospace());
    });

    if !ui.is_rect_visible(rect) {
        return response;
    }
    let visuals = ui.visuals();
    let backdrop = if response.is_pointer_button_down_on() {
        Some(visuals.widgets.active.weak_bg_fill)
    } else if response.hovered() {
        Some(visuals.widgets.hovered.weak_bg_fill)
    } else {
        None
    };
    let painter = ui.painter();
    if let Some(fill) = backdrop {
        painter.rect_filled(rect, RADIUS_SM, fill);
    }
    let center = rect
        .center()
        .round_to_pixel_center(ui.ctx().pixels_per_point());
    if copied_for.is_some() {
        let color = ColorTheme::current(ui.ctx()).success;
        paint_check_mark(painter, center, COPY_GLYPH_SIZE, color);
    } else {
        let color = if backdrop.is_some() {
            visuals.text_color()
        } else {
            visuals.weak_text_color()
        };
        paint_share_glyph(painter, center, COPY_GLYPH_SIZE, color);
    }

    response
}

/// Paint the share-style glyph [`copy_ref_button`] draws, `size` tall and
/// centered on `center`: an open-topped box with an arrow rising out of its
/// middle. Straight segments rather than a path, so it allocates nothing.
pub fn paint_share_glyph(painter: &egui::Painter, center: Pos2, size: f32, color: egui::Color32) {
    let s = size / 12.0;
    let p = |x: f32, y: f32| center + egui::vec2(x * s, y * s);
    let stroke = Stroke::new(STROKE_MEDIUM, color);
    // The box: its top edge broken around the arrow's shaft.
    let (left, right, top, bottom) = (-4.5, 4.5, -1.0, 6.0);
    painter.line_segment([p(-1.75, top), p(left, top)], stroke);
    painter.line_segment([p(left, top), p(left, bottom)], stroke);
    painter.line_segment([p(left, bottom), p(right, bottom)], stroke);
    painter.line_segment([p(right, bottom), p(right, top)], stroke);
    painter.line_segment([p(right, top), p(1.75, top)], stroke);
    // The arrow: a shaft from the box's middle up past its top, and its head.
    painter.line_segment([p(0.0, 2.5), p(0.0, -6.0)], stroke);
    painter.line_segment([p(-2.5, -3.5), p(0.0, -6.0)], stroke);
    painter.line_segment([p(2.5, -3.5), p(0.0, -6.0)], stroke);
}

/// Paint a check mark `size` across centered on `center`: a copy button's
/// acknowledgement.
fn paint_check_mark(painter: &egui::Painter, center: Pos2, size: f32, color: egui::Color32) {
    let s = size / 12.0;
    let p = |x: f32, y: f32| center + egui::vec2(x * s, y * s);
    let stroke = Stroke::new(STROKE_MEDIUM * 1.25, color);
    painter.line_segment([p(-4.5, 0.5), p(-1.5, 3.5)], stroke);
    painter.line_segment([p(-1.5, 3.5), p(4.5, -3.5)], stroke);
}
