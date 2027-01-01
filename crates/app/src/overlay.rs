//! The transparent, always-on-top caption overlay window.
//!
//! A click-through window that shows the current caption (and optionally its
//! translation) in a box anchored to the bottom centre. Words are only ever added,
//! each sliding in once; when a block is full it scrolls up by a line. When click-through is off the box can be dragged and
//! the window resized from its edges.

use crate::color::with_alpha;
use crate::fonts::caption_family;
use eframe::egui::viewport::ResizeDirection;
use eframe::egui::{
    self, pos2, vec2, Color32, Context, CursorIcon, FontId, Galley, Id, PointerButton, Rect, Sense,
    Ui, ViewportBuilder, ViewportCommand, ViewportId,
};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use unicaptions_core::settings::{OverlayWindowState, SettingsStore};
use unicaptions_core::{CaptionEvent, CaptionWord, Track};

const OUTER_MARGIN: f32 = 12.0;
const PAD_X: f32 = 18.0;
const PAD_Y: f32 = 10.0;
const CORNER_RADIUS: u8 = 10;
const TRANSLATION_SCALE: f32 = 0.85;
const TRANSLATION_GAP: f32 = 4.0;
const RESIZE_BAND: f32 = 8.0;
/// A new word fades in and slides up from the bottom of its line over this long.
const WORD_ANIM: Duration = Duration::from_millis(220);
/// Words that arrive together appear this long after each other...
const WORD_STAGGER: Duration = Duration::from_millis(70);
/// ...but the last of them at most this much later than the first.
const MAX_STAGGER: Duration = Duration::from_millis(350);
/// Scrolling up by one line takes this long.
const SCROLL_ANIM: Duration = Duration::from_millis(250);
/// Safety limit; normally words are dropped as soon as they scroll out of sight.
const MAX_WORDS: usize = 2000;
/// How far (as a fraction of the line height) a new word starts below its place.
const WORD_SLIDE: f32 = 0.8;
const OUTLINE_COLOR: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 150);

pub fn overlay_viewport_id() -> ViewportId {
    ViewportId::from_hash_of("unicaptions-overlay")
}

struct Runtime {
    /// Last click-through state we told the OS about.
    passthrough: Option<bool>,
    tracker_unset: bool,
    chrome_stripped: bool,
    workspaces_done: bool,
    tracker: crate::window_state::Tracker,
}

/// A word on screen (or about to be).
#[derive(Debug, Clone)]
struct ShownWord {
    word: CaptionWord,
    /// When it starts to slide in. Words that arrive together get increasing
    /// times, so they still appear one after the other.
    born: Instant,
}

impl ShownWord {
    /// 0 = not visible yet, 1 = settled.
    fn progress(&self, now: Instant) -> f32 {
        ease(now.saturating_duration_since(self.born), WORD_ANIM)
    }
}

/// Ease-out from 0 to 1 over `duration`.
fn ease(age: Duration, duration: Duration) -> f32 {
    let t = (age.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

fn add_words(track: &mut Vec<ShownWord>, words: &[CaptionWord], now: Instant) {
    let gap = WORD_STAGGER.min(MAX_STAGGER / words.len().max(1) as u32);
    let mut born = match track.last() {
        // Still revealing earlier words: queue up behind them, within reason.
        Some(last) => (last.born + gap).clamp(now, now + MAX_STAGGER),
        None => now,
    };
    for word in words {
        let word = word.clone();
        track.push(ShownWord { word, born });
        born += gap;
    }
    let excess = track.len().saturating_sub(MAX_WORDS);
    track.drain(..excess);
}

/// The visible caption. It only ever grows until it is cleared, which is what
/// keeps it from flickering; see [`unicaptions_core::CaptionEvent`].
#[derive(Default)]
struct CaptionState {
    original: Vec<ShownWord>,
    translation: Vec<ShownWord>,
    /// Time of the latest clear; words of earlier sessions come too late.
    cleared_at: u128,
}

impl CaptionState {
    fn apply(&mut self, event: &CaptionEvent, now: Instant) {
        match event {
            CaptionEvent::Clear { at } => {
                self.original.clear();
                self.translation.clear();
                self.cleared_at = self.cleared_at.max(*at);
            }
            CaptionEvent::Append {
                track,
                session,
                words,
            } => {
                if *session < self.cleared_at {
                    return;
                }
                let track = match track {
                    Track::Original => &mut self.original,
                    Track::Translation => &mut self.translation,
                };
                add_words(track, words, now);
            }
        }
    }
}

/// State shared between the main window (which receives engine events) and the
/// overlay viewport (which paints them).
pub struct OverlayShared {
    caption: Mutex<CaptionState>,
    store: Arc<SettingsStore>,
    window_file: PathBuf,
    runtime: Mutex<Runtime>,
}

impl OverlayShared {
    pub fn new(store: Arc<SettingsStore>, window_file: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            caption: Mutex::new(CaptionState::default()),
            store,
            window_file,
            runtime: Mutex::new(Runtime {
                passthrough: None,
                tracker_unset: true,
                chrome_stripped: false,
                workspaces_done: false,
                tracker: crate::window_state::Tracker::default(),
            }),
        })
    }

    pub fn apply(&self, event: &CaptionEvent) {
        if let Ok(mut st) = self.caption.lock() {
            st.apply(event, Instant::now());
        }
    }
}

/// Declares the overlay viewport. Call every frame from the main window.
pub fn show(ctx: &Context, shared: &Arc<OverlayShared>, initial: OverlayWindowState) {
    if let Ok(mut rt) = shared.runtime.lock() {
        if rt.tracker_unset {
            rt.tracker = crate::window_state::Tracker::new(Some(initial));
            rt.tracker_unset = false;
        }
    }
    let shared = shared.clone();
    ctx.show_viewport_deferred(
        overlay_viewport_id(),
        viewport_builder(initial),
        move |ui, _class| render(ui, &shared),
    );
}

pub fn viewport_builder(state: OverlayWindowState) -> ViewportBuilder {
    ViewportBuilder::default()
        .with_title(crate::platform::OVERLAY_TITLE)
        .with_position(pos2(state.x, state.y))
        .with_inner_size(vec2(state.width, state.height))
        .with_min_inner_size(vec2(240.0, 70.0))
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top()
        .with_taskbar(false)
        .with_mouse_passthrough(true)
        .with_active(false)
        .with_resizable(true)
        // macOS: a shadow around a transparent window leaves ghosting artifacts.
        .with_has_shadow(false)
}

// ---- pure helpers ------------------------------------------------------------

/// The eight invisible resize handles along the window edges.
pub fn resize_hotspots(full: Rect) -> [(Rect, ResizeDirection, CursorIcon); 8] {
    let b = RESIZE_BAND;
    let (l, r, t, bt) = (full.left(), full.right(), full.top(), full.bottom());
    let corner = |x: f32, y: f32| Rect::from_min_size(pos2(x, y), vec2(b, b));
    [
        (
            corner(l, t),
            ResizeDirection::NorthWest,
            CursorIcon::ResizeNorthWest,
        ),
        (
            corner(r - b, t),
            ResizeDirection::NorthEast,
            CursorIcon::ResizeNorthEast,
        ),
        (
            corner(l, bt - b),
            ResizeDirection::SouthWest,
            CursorIcon::ResizeSouthWest,
        ),
        (
            corner(r - b, bt - b),
            ResizeDirection::SouthEast,
            CursorIcon::ResizeSouthEast,
        ),
        (
            Rect::from_min_max(pos2(l + b, t), pos2(r - b, t + b)),
            ResizeDirection::North,
            CursorIcon::ResizeNorth,
        ),
        (
            Rect::from_min_max(pos2(l + b, bt - b), pos2(r - b, bt)),
            ResizeDirection::South,
            CursorIcon::ResizeSouth,
        ),
        (
            Rect::from_min_max(pos2(l, t + b), pos2(l + b, bt - b)),
            ResizeDirection::West,
            CursorIcon::ResizeWest,
        ),
        (
            Rect::from_min_max(pos2(r - b, t + b), pos2(r, bt - b)),
            ResizeDirection::East,
            CursorIcon::ResizeEast,
        ),
    ]
}

/// Breaks words into lines. Filling lines front to back means that adding a word
/// can never move an earlier one. `widths` has one entry per word.
fn wrap(words: &[ShownWord], widths: &[f32], space: f32, max_width: f32) -> Vec<Range<usize>> {
    let mut lines: Vec<Range<usize>> = Vec::new();
    let mut x = 0.0;
    for (i, (ShownWord { word, .. }, width)) in words.iter().zip(widths).enumerate() {
        let gap = if word.glued { 0.0 } else { space };
        // Punctuation that belongs to the previous word stays with it.
        let attached = word.glued && !word.text.chars().any(char::is_alphanumeric);
        let fits = attached || x + gap + width <= max_width;
        match lines.last_mut() {
            Some(line) if fits && !word.new_line => {
                line.end = i + 1;
                x += gap + width;
            }
            _ => {
                lines.push(i..i + 1);
                x = *width;
            }
        }
    }
    lines
}

/// A word at its final place, relative to the top left of its block.
struct PlacedWord {
    galley: Arc<Galley>,
    x: f32,
    /// 0 = not visible yet, 1 = settled.
    progress: f32,
}

struct Line {
    /// Top of the line relative to the top of the block; changes while scrolling.
    y: f32,
    /// Width of the background: follows the words as they appear.
    width: f32,
    words: Vec<PlacedWord>,
}

/// One laid-out track (original or translation) at a fixed offset inside the box.
struct Block {
    lines: Vec<Line>,
    line_height: f32,
    /// Distance from the top of the text area (inside the padding).
    y: f32,
    height: f32,
}

/// Height of one text row for `font`.
fn row_height(ctx: &Context, font: FontId) -> f32 {
    let two_rows = ctx.fonts_mut(|f| {
        f.layout_no_wrap("Ag\nAg".to_string(), font, Color32::WHITE)
            .size()
            .y
    });
    two_rows / 2.0
}

/// How a track is drawn.
struct TrackStyle {
    font: FontId,
    color: Color32,
    uppercase: bool,
    width: f32,
    max_lines: usize,
}

/// Lays a track out, showing its last `max_lines` lines. When a line is added to a
/// full block, everything scrolls up smoothly; lines that are out of sight for
/// good are removed from `words`.
fn layout_track(
    ctx: &Context,
    words: &mut Vec<ShownWord>,
    style: &TrackStyle,
    now: Instant,
) -> Vec<Line> {
    let galley = |text: &str| {
        let text = apply_case(text, style.uppercase);
        ctx.fonts_mut(|f| f.layout_no_wrap(text, style.font.clone(), style.color))
    };
    // A space on its own measures as nothing, so measure it between letters.
    let space = galley("a a").size().x - galley("aa").size().x;
    let mut galleys: Vec<_> = words.iter().map(|w| galley(&w.word.text)).collect();
    let widths: Vec<f32> = galleys.iter().map(|g| g.size().x).collect();
    let mut lines = wrap(words, &widths, space, style.width);

    // Each line beyond the limit scrolls the block up by one line.
    let mut scroll = 0.0;
    let mut gone = 0;
    for line in lines.iter().skip(style.max_lines) {
        let age = now.saturating_duration_since(words[line.start].born);
        if age >= SCROLL_ANIM {
            gone += 1;
        } else {
            scroll += ease(age, SCROLL_ANIM);
        }
    }
    if gone > 0 {
        // Cutting at the start of a line leaves the other line breaks in place.
        let first = lines[gone].start;
        words.drain(..first);
        galleys.drain(..first);
        lines.drain(..gone);
        for line in &mut lines {
            *line = line.start - first..line.end - first;
        }
    }

    let line_height = row_height(ctx, style.font.clone());
    lines
        .into_iter()
        .enumerate()
        .map(|(row, range)| {
            let (mut x, mut width) = (0.0, 0.0);
            let mut placed = Vec::new();
            for i in range.clone() {
                let size = galleys[i].size().x;
                if i > range.start && !words[i].word.glued {
                    x += space;
                }
                let progress = words[i].progress(now);
                width += (x + size - width) * progress;
                placed.push(PlacedWord {
                    galley: galleys[i].clone(),
                    x,
                    progress,
                });
                x += size;
            }
            Line {
                y: (row as f32 - scroll) * line_height,
                width,
                words: placed,
            }
        })
        .collect()
}

/// What would be drawn, computed without painting (testable).
struct Layout {
    blocks: Vec<Block>,
    box_size: egui::Vec2,
}

/// Applies the "uppercase" caption option.
fn apply_case(text: &str, uppercase: bool) -> String {
    if uppercase {
        text.to_uppercase()
    } else {
        text.to_string()
    }
}

/// Lays the caption out in a box whose size never depends on the text: it is as
/// wide as the window allows and as tall as `max_lines` rows (plus the same for
/// the translation when it is, or is about to be, shown). Text is left-aligned
/// and starts at a fixed spot, so new words only extend the line.
fn compute_layout(
    ctx: &Context,
    caption: &mut CaptionState,
    style: &unicaptions_core::settings::CaptionStyle,
    window_width: f32,
    reserve_translation: bool,
    now: Instant,
) -> Option<Layout> {
    let show_original = style.show_original;
    let show_translation =
        style.show_translation && (reserve_translation || !caption.translation.is_empty());
    let has_text = (show_original && !caption.original.is_empty())
        || (show_translation && !caption.translation.is_empty());
    if !has_text {
        return None;
    }

    let width = (window_width - 2.0 * OUTER_MARGIN - 2.0 * PAD_X).max(60.0);
    let size = style.font_size.max(6.0);
    let color = with_alpha(&style.text_color, [255, 255, 255], 1.0);
    let max_lines = style.max_lines.max(1) as usize;
    let tracks = [
        (show_original, &mut caption.original, size, color),
        (
            show_translation,
            &mut caption.translation,
            size * TRANSLATION_SCALE,
            color.gamma_multiply(TRANSLATION_SCALE),
        ),
    ];

    // Space is reserved for each part that is (or will be) shown, whether or not
    // it has text yet, so nothing shifts when the translation arrives.
    let mut blocks: Vec<Block> = Vec::new();
    let mut y = 0.0f32;
    for (_, words, size, color) in tracks.into_iter().filter(|t| t.0) {
        let track_style = TrackStyle {
            font: FontId::new(size, caption_family()),
            color,
            uppercase: style.uppercase,
            width,
            max_lines,
        };
        let line_height = row_height(ctx, track_style.font.clone());
        let height = line_height * max_lines as f32;
        if !blocks.is_empty() {
            y += TRANSLATION_GAP;
        }
        blocks.push(Block {
            lines: layout_track(ctx, words, &track_style, now),
            line_height,
            y,
            height,
        });
        y += height;
    }
    Some(Layout {
        box_size: vec2(width + 2.0 * PAD_X, y + 2.0 * PAD_Y),
        blocks,
    })
}

// ---- rendering -----------------------------------------------------------------

fn render(ui: &mut Ui, shared: &OverlayShared) {
    let ctx = ui.ctx().clone();
    let settings = shared.store.get();
    let now = Instant::now();
    let full = ui.max_rect();
    let (layout, animating) = match shared.caption.lock() {
        Ok(mut caption) => {
            let layout = compute_layout(
                &ctx,
                &mut caption,
                &settings.caption_style,
                full.width(),
                settings.translation_enabled,
                now,
            );
            let newest = [&caption.original, &caption.translation]
                .into_iter()
                .filter_map(|t| t.last())
                .map(|w| w.born)
                .max();
            let busy = WORD_ANIM.max(SCROLL_ANIM);
            (layout, newest.is_some_and(|born| now < born + busy))
        }
        Err(_) => (None, false),
    };

    // Windows draws a shadow/border/rounded frame around undecorated windows;
    // remove it (retried until the native window exists).
    if let Ok(mut rt) = shared.runtime.lock() {
        if !rt.chrome_stripped {
            rt.chrome_stripped = crate::platform::strip_overlay_chrome();
        }
        if !rt.workspaces_done {
            rt.workspaces_done = crate::platform::follow_workspaces();
        }
    }

    // With no caption visible there is nothing to grab or click, so the window
    // must be click-through regardless of the user's preference; otherwise the
    // invisible window would still eat clicks over its whole area.
    let want_passthrough = layout.is_none() || settings.click_through;
    if let Ok(mut rt) = shared.runtime.lock() {
        if rt.passthrough != Some(want_passthrough) {
            ctx.send_viewport_cmd(ViewportCommand::MousePassthrough(want_passthrough));
            rt.passthrough = Some(want_passthrough);
        }
    }

    if let Some(layout) = layout {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                let style = &settings.caption_style;
                paint_caption(ui, &ctx, style, &layout, full, !want_passthrough);
            });
    }
    // Keep drawing frames while words are appearing.
    if animating {
        ctx.request_repaint();
    }

    if let Ok(mut rt) = shared.runtime.lock() {
        crate::window_state::track(&ctx, &mut rt.tracker, &shared.window_file);
    }
}

fn paint_caption(
    ui: &mut Ui,
    ctx: &Context,
    style: &unicaptions_core::settings::CaptionStyle,
    layout: &Layout,
    full: Rect,
    interactive: bool,
) {
    let box_rect = Rect::from_min_size(
        pos2(
            full.center().x - layout.box_size.x / 2.0,
            full.bottom() - OUTER_MARGIN - layout.box_size.y,
        ),
        layout.box_size,
    );
    let bg = with_alpha(&style.background_color, [0, 0, 0], style.background_opacity);

    for block in &layout.blocks {
        let origin = box_rect.min + vec2(PAD_X, PAD_Y + block.y);
        // Lines scroll out of sight at the edge of the block.
        let area = Rect::from_min_size(
            pos2(box_rect.left(), origin.y),
            vec2(box_rect.width(), block.height),
        );
        for line in block.lines.iter().filter(|l| l.width > 0.0) {
            let row = Rect::from_min_size(
                origin + vec2(-PAD_X, line.y),
                vec2(line.width + 2.0 * PAD_X, block.line_height),
            );
            // The background hugs the words: one bar per line, growing to the right.
            ui.painter().with_clip_rect(area).rect_filled(
                row,
                egui::CornerRadius::same(CORNER_RADIUS),
                bg,
            );
            // New words rise from the bottom of their line and fade in.
            let line_area = Rect::from_x_y_ranges(area.x_range(), row.y_range());
            let painter = ui.painter().with_clip_rect(area.intersect(line_area));
            for word in line.words.iter().filter(|w| w.progress > 0.0) {
                let slide = (1.0 - word.progress) * WORD_SLIDE * block.line_height;
                let at = origin + vec2(word.x, line.y + slide);
                let text = |at: egui::Pos2| {
                    egui::epaint::TextShape::new(at, word.galley.clone(), Color32::WHITE)
                        .with_opacity_factor(word.progress)
                };
                if style.outline {
                    for (dx, dy) in [(1.0, 1.0), (-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0)] {
                        painter
                            .add(text(at + vec2(dx, dy)).with_override_text_color(OUTLINE_COLOR));
                    }
                }
                painter.add(text(at));
            }
        }
    }

    if interactive {
        let drag = ui.interact(
            box_rect,
            Id::unique("overlay-drag"),
            Sense::click_and_drag(),
        );
        if drag.hovered() || drag.dragged() {
            ctx.set_cursor_icon(CursorIcon::Grab);
        }
        if drag.drag_started_by(PointerButton::Primary) {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
        for (i, (rect, dir, cursor)) in resize_hotspots(full).into_iter().enumerate() {
            let r = ui.interact(rect, Id::unique(("overlay-resize", i)), Sense::drag());
            if r.hovered() || r.dragged() {
                ctx.set_cursor_icon(cursor);
            }
            if r.drag_started_by(PointerButton::Primary) {
                ctx.send_viewport_cmd(ViewportCommand::BeginResize(dir));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fonts::{apply_caption_font, FontCatalog};
    use eframe::egui::Vec2;
    use unicaptions_core::settings::CaptionStyle;

    #[test]
    fn hotspots_cover_the_edges_without_overlap() {
        let full = Rect::from_min_size(pos2(0.0, 0.0), vec2(900.0, 160.0));
        let spots = resize_hotspots(full);
        assert_eq!(spots.len(), 8);
        for (i, (a, _, _)) in spots.iter().enumerate() {
            assert!(full.contains_rect(*a), "hotspot {i} outside window");
            for (j, (b, _, _)) in spots.iter().enumerate().skip(i + 1) {
                assert!(
                    !a.intersects(*b) || a.intersect(*b).area() < 0.01,
                    "{i} overlaps {j}"
                );
            }
        }
    }

    fn headless_ctx() -> Context {
        let ctx = Context::default();
        apply_caption_font(&ctx, &FontCatalog::empty(), "Inter", 600);
        ctx
    }

    fn append(track: Track, session: u128, text: &str) -> CaptionEvent {
        CaptionEvent::Append {
            track,
            session,
            words: text
                .split(' ')
                .map(|w| CaptionWord {
                    text: w.trim_start_matches('\n').into(),
                    glued: false,
                    new_line: w.starts_with('\n'),
                })
                .collect(),
        }
    }

    /// A caption with `text` and a translation, both long settled.
    fn caption(text: &str, translation: &str, now: Instant) -> CaptionState {
        let mut st = CaptionState::default();
        let before = now - Duration::from_secs(60);
        for (track, text) in [(Track::Original, text), (Track::Translation, translation)] {
            if !text.is_empty() {
                st.apply(&append(track, 1, text), before);
            }
        }
        st
    }

    fn lay_out(
        st: &mut CaptionState,
        style: &CaptionStyle,
        width: f32,
        reserve: bool,
        now: Instant,
    ) -> Option<Layout> {
        let ctx = headless_ctx();
        let mut out = None;
        crate::testutil::run_pass(&ctx, egui::RawInput::default(), |ui| {
            out = compute_layout(ui.ctx(), st, style, width, reserve, now);
        });
        out
    }

    fn box_size(text: &str, translation: &str, style: &CaptionStyle, reserve: bool) -> Vec2 {
        let now = Instant::now();
        let mut st = caption(text, translation, now);
        lay_out(&mut st, style, 900.0, reserve, now)
            .unwrap()
            .box_size
    }

    /// The text of each line of a block.
    fn line_texts(block: &Block) -> Vec<String> {
        block
            .lines
            .iter()
            .map(|l| {
                let words: Vec<&str> = l.words.iter().map(|w| w.galley.text()).collect();
                words.join(" ")
            })
            .collect()
    }

    fn numbered(range: std::ops::RangeInclusive<usize>) -> String {
        let words: Vec<String> = range.map(|i| format!("word{i}")).collect();
        words.join(" ")
    }

    #[test]
    fn no_text_has_no_layout() {
        let now = Instant::now();
        let style = CaptionStyle::default();
        let mut st = CaptionState::default();
        assert!(lay_out(&mut st, &style, 900.0, true, now).is_none());
        let none = CaptionStyle {
            show_original: false,
            show_translation: false,
            ..style
        };
        let mut st = caption("Hello", "Hola", now);
        assert!(lay_out(&mut st, &none, 900.0, true, now).is_none());
    }

    #[test]
    fn the_box_size_depends_on_the_settings_but_not_on_the_text() {
        let style = CaptionStyle::default();
        let small = box_size("Hi", "", &style, false);
        assert_eq!(small, box_size(&numbered(1..=80), "", &style, false));
        // room for the translation is reserved before it arrives
        let both = box_size("Hi", "", &style, true);
        assert!(both.y > small.y);
        assert_eq!(both, box_size("Hi", "Hola", &style, true));
        let hidden = CaptionStyle {
            show_translation: false,
            ..style.clone()
        };
        assert_eq!(small, box_size("Hi", "Hola", &hidden, true));
        let six = CaptionStyle {
            max_lines: 6,
            ..style
        };
        assert!(box_size("Hi", "", &six, false).y > 2.0 * small.y);
    }

    #[test]
    fn uppercase_applies_to_both_tracks() {
        assert_eq!(apply_case("zażółć gęślą", true), "ZAŻÓŁĆ GĘŚLĄ");
        let now = Instant::now();
        let style = CaptionStyle {
            uppercase: true,
            ..CaptionStyle::default()
        };
        let mut st = caption("dzień dobry", "good morning", now);
        let l = lay_out(&mut st, &style, 900.0, true, now).unwrap();
        assert_eq!(line_texts(&l.blocks[0]), ["DZIEŃ DOBRY"]);
        assert_eq!(line_texts(&l.blocks[1]), ["GOOD MORNING"]);
    }

    /// The reason for the whole design: adding words, for as long as you like,
    /// never animates or moves a word that is already on screen.
    #[test]
    fn only_new_words_are_animated_however_long_the_caption_gets() {
        let style = CaptionStyle::default();
        let start = Instant::now();
        let mut st = CaptionState::default();
        let mut before: Vec<(String, f32)> = Vec::new();
        for i in 1..=300u32 {
            let now = start + Duration::from_secs(u64::from(i));
            // what was on screen a moment ago has settled
            if i > 1 {
                let l = lay_out(&mut st, &style, 900.0, false, now).unwrap();
                let words = l.blocks[0].lines.iter().flat_map(|l| &l.words);
                assert!(words.clone().all(|w| w.progress == 1.0), "word {i}");
                before = words.map(|w| (w.galley.text().into(), w.x)).collect();
            }
            st.apply(&append(Track::Original, 1, &format!("word{i}")), now);
            let now = now + Duration::from_millis(20);
            let l = lay_out(&mut st, &style, 900.0, false, now).unwrap();
            let words: Vec<_> = l.blocks[0].lines.iter().flat_map(|l| &l.words).collect();
            let (new, old) = words.split_last().unwrap();
            assert_eq!(new.galley.text(), format!("word{i}"));
            assert!(new.progress < 1.0);
            assert!(old.iter().all(|w| w.progress == 1.0), "word {i}");
            let old: Vec<(String, f32)> =
                old.iter().map(|w| (w.galley.text().into(), w.x)).collect();
            assert_eq!(old, before, "word {i} moved another word");
        }
        assert!(st.original.len() < 60, "old lines must be dropped");
    }

    #[test]
    fn words_arriving_together_appear_one_after_the_other() {
        let now = Instant::now();
        let mut st = CaptionState::default();
        st.apply(&append(Track::Original, 1, "one two three"), now);
        let at = now + WORD_STAGGER + WORD_STAGGER / 2;
        let progress: Vec<f32> = st.original.iter().map(|w| w.progress(at)).collect();
        assert!(
            progress[0] > progress[1] && progress[1] > 0.0,
            "{progress:?}"
        );
        assert_eq!(progress[2], 0.0);
        // but even a flood of words is revealed soon
        st.apply(&append(Track::Original, 1, &numbered(1..=200)), now);
        let done = now + 3 * MAX_STAGGER + WORD_ANIM;
        assert!(st.original.iter().all(|w| w.progress(done) == 1.0));
    }

    #[test]
    fn a_full_block_scrolls_up_smoothly() {
        let style = CaptionStyle::default();
        let now = Instant::now();
        let mut st = caption("one \ntwo", "", now);
        st.apply(&append(Track::Original, 1, "\nthree"), now);
        let mut top = |ms| {
            let at = now + Duration::from_millis(ms);
            let l = lay_out(&mut st, &style, 900.0, false, at).unwrap();
            let three = l.blocks[0].lines.last().unwrap().y / l.blocks[0].line_height;
            (l.blocks[0].lines.len(), three)
        };
        assert_eq!(top(0), (3, 2.0), "starts below the block");
        let (lines, middle) = top(SCROLL_ANIM.as_millis() as u64 / 3);
        assert!(lines == 3 && middle > 1.0 && middle < 2.0, "{middle}");
        assert_eq!(top(5_000), (2, 1.0), "ends on the last line");
    }

    #[test]
    fn lines_hug_their_words_and_fit_the_window() {
        let now = Instant::now();
        let style = CaptionStyle::default();
        let mut st = caption(&numbered(1..=40), "", now);
        let l = lay_out(&mut st, &style, 700.0, false, now).unwrap();
        let lines = &l.blocks[0].lines;
        assert_eq!(lines.len(), 2);
        assert!(line_texts(&l.blocks[0])[1].ends_with("word40"));
        for line in lines {
            let last = line.words.last().unwrap();
            assert!((line.width - last.x - last.galley.size().x).abs() < 0.1);
            assert!(line.width + 2.0 * PAD_X <= l.box_size.x);
            assert_eq!(line.words[0].x, 0.0, "lines start at the left edge");
        }
    }

    #[test]
    fn sentences_start_new_lines_and_punctuation_stays_with_its_word() {
        let now = Instant::now();
        let word = |text: &str, glued, new_line| ShownWord {
            word: CaptionWord {
                text: text.into(),
                glued,
                new_line,
            },
            born: now,
        };
        let words = [
            word("a", false, false),
            word("b", false, false),
            word(".", true, false),
            word("c", false, true),
        ];
        // "a b" fills the line exactly; the full stop must not wrap alone
        let lines = wrap(&words, &[10.0, 10.0, 4.0, 10.0], 5.0, 25.0);
        assert_eq!(lines, [0..3, 3..4]);
        // CJK text has no spaces, but wraps anywhere
        let cjk = [word("字", true, false), word("幕", true, false)];
        assert_eq!(wrap(&cjk, &[10.0, 10.0], 5.0, 15.0), [0..1, 1..2]);
        assert_eq!(wrap(&cjk, &[10.0, 10.0], 5.0, 20.0).len(), 1);
    }

    #[test]
    fn words_from_before_a_clear_come_too_late() {
        let now = Instant::now();
        let mut st = CaptionState::default();
        st.apply(&append(Track::Original, 10, "old sentence"), now);
        st.apply(&CaptionEvent::Clear { at: 30 }, now);
        st.apply(&append(Track::Translation, 10, "vieja frase"), now);
        assert!(st.original.is_empty() && st.translation.is_empty());
        st.apply(&append(Track::Translation, 30, "nueva"), now);
        assert_eq!(st.translation.len(), 1);
    }

    #[test]
    fn render_runs_headless_with_and_without_text() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(dir.path().join("s.json"));
        let shared = OverlayShared::new(store, dir.path().join("w.json"));
        let ctx = headless_ctx();
        let frame = || {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(900.0, 160.0))),
                ..Default::default()
            };
            crate::testutil::run_pass(&ctx, input, |ui| render(ui, &shared));
        };
        frame();
        for text in ["A caption", "字 幕"] {
            shared.apply(&append(Track::Original, 0, text));
            shared.apply(&append(Track::Translation, 0, text));
            frame();
        }
        // click-through is forced on while there is no text
        shared.apply(&CaptionEvent::Clear { at: 1 });
        frame();
        assert_eq!(shared.runtime.lock().unwrap().passthrough, Some(true));
    }
}
