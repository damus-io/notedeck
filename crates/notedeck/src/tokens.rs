//! Centralized design tokens for the Notedeck design system.
//!
//! All spacing, sizing, radius, and stroke values used across notedeck
//! apps should reference these tokens instead of using magic numbers.

// --- Spacing ---

/// Extra-small spacing (4px)
pub const SPACING_XS: f32 = 4.0;
/// Small spacing (8px)
pub const SPACING_SM: f32 = 8.0;
/// Medium spacing (12px)
pub const SPACING_MD: f32 = 12.0;
/// Large spacing (16px)
pub const SPACING_LG: f32 = 16.0;
/// Extra-large spacing (24px)
pub const SPACING_XL: f32 = 24.0;
/// Double extra-large spacing (32px)
pub const SPACING_XXL: f32 = 32.0;

// --- Corner Radius ---

/// Small corner radius (4px) — subtle rounding for cards, inputs
pub const RADIUS_SM: f32 = 4.0;
/// Medium corner radius (8px) — buttons, panels
pub const RADIUS_MD: f32 = 8.0;
/// Large corner radius (12px) — modals, dialogs
pub const RADIUS_LG: f32 = 12.0;
/// Pill corner radius (18px) — search bars, tags, pills
pub const RADIUS_PILL: f32 = 18.0;

// --- Stroke Widths ---

/// Thin stroke (1.0px) — borders, dividers
pub const STROKE_THIN: f32 = 1.0;
/// Medium stroke (1.5px) — icons, emphasis borders
pub const STROKE_MEDIUM: f32 = 1.5;
/// Thick stroke (2.0px) — active states, heavy emphasis
pub const STROKE_THICK: f32 = 2.0;

// --- Icon Sizes ---

/// Small icon (16px) — inline icons, search icon
pub const ICON_SM: f32 = 16.0;
/// Medium icon (24px) — toolbar, nav icons
pub const ICON_MD: f32 = 24.0;
/// Large icon (32px) — feature icons, empty states
pub const ICON_LG: f32 = 32.0;

// --- Close Button ---

/// A small close button's square (18px) — the x on a tab or a chip
pub const CLOSE_BUTTON_SIZE: f32 = 18.0;
/// The x glyph inside it (8px across), drawn at [`STROKE_MEDIUM`]
pub const CLOSE_GLYPH_SIZE: f32 = 8.0;

// --- Copy Button ---

/// A copy-ref button's square (18px), the same as a [`CLOSE_BUTTON_SIZE`] so
/// the two sit together in a row
pub const COPY_BUTTON_SIZE: f32 = 18.0;
/// The share-style glyph inside it (12px tall), drawn at [`STROKE_MEDIUM`]
pub const COPY_GLYPH_SIZE: f32 = 12.0;
/// How long a copy button shows its check mark after a copy, in seconds
pub const COPIED_ACK_SECS: f64 = 1.5;

// --- Profile Picture Sizes ---

/// Small profile pic (24px) — inline mentions, compact lists
pub const PFP_SM: f32 = 24.0;
/// Medium profile pic (38px) — note headers, timelines
pub const PFP_MD: f32 = 38.0;
/// Large profile pic (48px) — profile cards, dialogs
pub const PFP_LG: f32 = 48.0;
/// Extra-large profile pic (80px) — profile pages, settings
pub const PFP_XL: f32 = 80.0;

// --- Button Heights ---

/// Small button height (28px) — compact actions
pub const BUTTON_SM: f32 = 28.0;
/// Medium button height (34px) — standard actions
pub const BUTTON_MD: f32 = 34.0;
/// Large button height (44px) — primary CTAs, touch targets
pub const BUTTON_LG: f32 = 44.0;

// --- Opacity ---

/// Disabled state opacity
pub const OPACITY_DISABLED: f32 = 0.38;
/// Secondary/muted content opacity
pub const OPACITY_MUTED: f32 = 0.6;
/// Overlay backdrop opacity
pub const OPACITY_OVERLAY: f32 = 0.5;

// --- Animation ---

/// Default animation speed for hover/interaction transitions
pub const ANIM_SPEED: f32 = 0.05;
/// Icon expansion multiple on hover
pub const ICON_EXPANSION_MULTIPLE: f32 = 1.2;

// --- Frame Margin ---

/// Default frame margin
pub const FRAME_MARGIN: f32 = 8.0;

// --- Chart ---

/// Bar chart row height
pub const CHART_ROW_HEIGHT: f32 = 20.0;
/// Gap between bar chart rows
pub const CHART_ROW_GAP: f32 = 4.0;
/// Sparkline height
pub const SPARKLINE_HEIGHT: f32 = 18.0;

// --- Typography ---

/// Eyebrow text size (11px): the small all-caps label over a block it names
/// ("COMMIT", "EXPLAINER"); see `notedeck_ui::eyebrow_label`.
pub const EYEBROW_SIZE: f32 = 11.0;
/// Eyebrow letter spacing: 0.08em of [`EYEBROW_SIZE`], so its capitals read
/// as a label rather than as shouted words.
pub const EYEBROW_TRACKING: f32 = 0.08 * EYEBROW_SIZE;

// --- Status Colors ---
//
// Linear's status-circle colors, shared so one meaning has one color across
// apps: Headway paints its column status icons with them and Dave paints its
// session activity with them. Deliberately theme-independent.

/// In progress: Linear's started yellow. Headway's early middle columns
/// (In Progress); Dave's working sessions.
pub const STATUS_IN_PROGRESS: egui::Color32 = egui::Color32::from_rgb(0xF2, 0xC9, 0x4C);

/// Ready for review: Linear's late-started green. Headway's late middle columns
/// (In Review); Dave's done sessions, whose finished turn awaits the user.
pub const STATUS_IN_REVIEW: egui::Color32 = egui::Color32::from_rgb(0x4C, 0xB7, 0x82);

/// Done: Linear's completed indigo. Headway's final column.
pub const STATUS_DONE: egui::Color32 = egui::Color32::from_rgb(0x5E, 0x6A, 0xD2);

/// Urgent: Linear's urgent-priority amber. Headway's urgent priority box;
/// Dave's sessions that need the user's input.
pub const STATUS_URGENT: egui::Color32 = egui::Color32::from_rgb(0xF2, 0x99, 0x4A);

// --- Color Palette ---

/// Chart color palette — 10 visually distinct, modern muted tones
pub const PALETTE: [egui::Color32; 10] = [
    egui::Color32::from_rgb(99, 102, 241), // indigo
    egui::Color32::from_rgb(16, 185, 129), // emerald
    egui::Color32::from_rgb(245, 158, 11), // amber
    egui::Color32::from_rgb(139, 92, 246), // violet
    egui::Color32::from_rgb(236, 72, 153), // pink
    egui::Color32::from_rgb(6, 182, 212),  // cyan
    egui::Color32::from_rgb(251, 146, 60), // orange
    egui::Color32::from_rgb(34, 197, 94),  // green
    egui::Color32::from_rgb(168, 85, 247), // purple
    egui::Color32::from_rgb(59, 130, 246), // blue
];
