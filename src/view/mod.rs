//! The **view** domain: the widget tree the editor renders each frame.
//!
//! [`render_editor`] is the component. It owns the reactive state (document, history, scroll,
//! blink, token cache), computes the read-model + the virtualized visible-line window into a
//! [`Frame`], then assembles the layers and panels. Each panel is split by concern into a
//! sibling module — [`overlays`] (the grid layers), [`gutter`], [`minimap`], [`sticky`] — and
//! shared chrome helpers live in [`chrome`]. This module keeps only the orchestration:
//! reactive setup, the read-model, the mouse gestures, and the final assembly.

mod annotations;
mod chrome;
mod commands;
mod completion;
mod markdown;
pub(crate) use completion::prefix_start as completion_prefix_start;
mod breadcrumbs;
mod decor;
mod diffview;
mod extensions;
mod gutter;
mod hierarchy;
mod inlay;
mod lsp;
mod minimap;
mod overlays;
mod peek;
mod ruler;
mod scrollbar;
mod search;
mod semantic;
mod smart_select;
mod sticky;
mod symbols;

use std::cell::RefCell;
use std::rc::Rc;

use pebbles::prelude::*;
use pebbles::render::ScrollHandle;
use ropey::Rope;

use crate::brackets::DEFAULT_BRACKETS;
use crate::commands::{EditCfg, apply_key, dispatch};
use crate::config::Props;
use crate::edit::{ChangeSet, Coalesce, EditorState, History, Selection, Selections, Transaction};
use crate::extensions::{Decoration, GutterMark, Snapshot};
use crate::geometry::*;
use crate::highlight::merge_tokens;
use crate::lang::Token;
use crate::theme::EditorTheme;

use chrome::status_bar;

/// The per-frame read-model shared by the view builders: geometry, the resolved document
/// snapshot, the selections, and the virtualized visible-line window. Pure values computed
/// once per render — no signals, so the builders are pure functions of it.
/// Runs a diff view's gutter hunk action `(hunk index, action index)`.
pub(crate) type HunkRun = Rc<dyn Fn(usize, usize)>;

pub(crate) struct Frame<'a> {
    pub(crate) p: &'a Props,
    pub(crate) theme: &'a EditorTheme,
    pub(crate) src: &'a str,
    /// The maintained line index of `src` (line starts, lengths, fold regions) — every
    /// byte <-> line/column query goes through it instead of scanning the text.
    pub(crate) li: &'a crate::lines::LineIndex,
    pub(crate) tokens: &'a [Token],
    pub(crate) sels: &'a Selections,
    /// Primary caret head byte, and whether the primary range has a selection.
    pub(crate) pcc: usize,
    pub(crate) has_primary_sel: bool,
    /// Primary caret line / column (for the current-line band + gutter active row).
    pub(crate) cl: usize,
    // grid geometry
    pub(crate) fs: f64,
    pub(crate) lh: f64,
    /// The configured monospace family + extra letter spacing (folded into `advance`).
    pub(crate) font_family: &'a str,
    pub(crate) font_weight: f32,
    pub(crate) letter_spacing: f64,
    pub(crate) line_px: f64,
    pub(crate) advance: f64,
    pub(crate) pad_l: f64,
    pub(crate) pad_t: f64,
    // document + window
    pub(crate) line_count: usize,
    pub(crate) content_h: f64,
    pub(crate) first_line: usize,
    pub(crate) last_line: usize,
    pub(crate) caret_on: bool,
    /// Blink phase `0..1` (drives smooth / phase / expand blinking).
    pub(crate) caret_phase: f64,
    /// Smooth-caret offset of the primary caret from its true spot (px).
    pub(crate) caret_offset: (f64, f64),
    /// Linked editing applies to this language.
    pub(crate) linked_editing_active: bool,
    /// Overtype mode is on (the caret draws as a block, VS Code `editor.overtypeCursorStyle`).
    pub(crate) overtype: bool,
    /// The colour-picker anchor (byte of the colour literal being edited).
    pub(crate) color_picker: Signal<Option<usize>>,
    /// The editor's focus node (popups hand focus back to it, see `popup_shield`).
    pub(crate) focus: pebbles::core::focus::FocusNode,
    /// The open change-peek hunk (gutter change bars set it).
    pub(crate) change_peek: Signal<Option<usize>>,
    /// Run diff hunk action `(hunk, action)` (the diff view's gutter buttons).
    pub(crate) hunk_run: Option<HunkRun>,
    /// Whether the editor currently holds keyboard focus (drives active vs inactive selection).
    pub(crate) focused: bool,
    /// Highlight other occurrences of the selected word (off while the find bar is open).
    pub(crate) highlight_word_matches: bool,
    /// The language service's highlights of the symbol under the caret (read / write /
    /// text); `None` uses the word-occurrence fallback.
    pub(crate) doc_highlights: Option<Vec<(usize, usize, crate::language::DocumentHighlightKind)>>,
    /// Long-line mode: the rendered column window `[c0, c1)` (see `LONG_LINE`).
    pub(crate) hclip: Option<(usize, usize)>,
    /// Gutter markers contributed by extensions (rendered as colored dots).
    pub(crate) ext_gutter_marks: &'a [GutterMark],
    /// Decorations' gutter icons: (line, icon).
    pub(crate) ext_gutter_icons: &'a [(usize, crate::extensions::GutterIcon)],
    /// Decorations' injected texts: (byte, text), in [`inlay::InlaySlots::injected`] order.
    pub(crate) injected: &'a [(usize, crate::extensions::InjectedText)],
    /// Decorations' text colours: byte ranges `[a, b)` and colour (later ones win).
    pub(crate) text_colors: &'a [(usize, usize, Color)],
    /// Every diagnostic (old and LSP), resolved to bytes and sorted.
    pub(crate) diags: Rc<Vec<lsp::Diag>>,
    /// The inactive tab stops of the live snippet (placeholder highlight).
    pub(crate) snippet_stops: Vec<(usize, usize)>,
    /// The language-service UI (the gutter's lightbulb).
    pub(crate) lsp: &'a lsp::Lsp,
    /// The fold display-map (buffer line ↔ display row).
    pub(crate) disp: &'a crate::fold::DisplayMap,
    /// Where each inlay hint sits (the space reserved for it in `disp`).
    pub(crate) inlay_slots: &'a inlay::InlaySlots,
    pub(crate) folds: Signal<std::collections::BTreeSet<usize>>,
    /// Inline diff against the base text (added lines / removed markers), if configured.
    pub(crate) diff: Option<&'a crate::diff::LineDiff>,
}

impl Frame<'_> {
    /// The (x, y) px of a buffer `(line, col)` in visual-row space — accounts for folding
    /// (collapsed rows) and soft wrap (a column past the wrap point drops to the next row).
    pub(crate) fn xy(&self, line: usize, col: usize) -> (f64, f64) {
        let (row, xcol) = self.disp.place(line, col);
        (
            self.pad_l + xcol as f64 * self.advance,
            self.pad_t + row as f64 * self.line_px,
        )
    }
    /// The caret x (px) of `col` on visual row `seg` (before any inlay hint at `col`).
    pub(crate) fn seg_x(&self, seg: &crate::fold::Row, col: usize) -> f64 {
        self.pad_l + self.disp.caret_xcol(seg, col) as f64 * self.advance
    }
    /// The x (px) where the char at `col` is drawn on `seg` (after any inlay hint at `col`).
    pub(crate) fn seg_char_x(&self, seg: &crate::fold::Row, col: usize) -> f64 {
        self.pad_l + self.disp.char_xcol(seg, col) as f64 * self.advance
    }
    /// `[cs, ce)` split at the inlay-hint columns inside it, so each piece draws contiguously.
    pub(crate) fn inlay_pieces(&self, line: usize, cs: usize, ce: usize) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut a = cs;
        for &(c, _) in self.disp.inlays_of(line) {
            if c > a && c < ce {
                out.push((a, c));
                a = c;
            }
        }
        out.push((a, ce));
        out
    }
    /// `[cs, ce)` split at inlay hints and around tabs (tab chars are left out: they draw as
    /// blank space reaching their tab stop), so each piece draws contiguously from
    /// `seg_char_x(piece.start)`.
    pub(crate) fn text_pieces(&self, line: usize, cs: usize, ce: usize) -> Vec<(usize, usize)> {
        let pieces = self.inlay_pieces(line, cs, ce);
        let tabs = self.li.tabs_of(line);
        if tabs.is_empty() {
            return pieces;
        }
        let mut out = Vec::new();
        for (a, b) in pieces {
            let mut s = a;
            for &t in tabs {
                let t = t as usize;
                if t < s || t >= b {
                    continue;
                }
                if t > s {
                    out.push((s, t));
                }
                s = t + 1;
            }
            if s < b {
                out.push((s, b));
            }
        }
        out
    }
    /// The width (px) of chars `[c0, c1)` of `line`: tabs span to their tab stop.
    pub(crate) fn cols_w(&self, line: usize, c0: usize, c1: usize) -> f64 {
        let (c0, c1) = (c0.min(c1), c1.max(c0));
        (self.li.vcol(line, c1) - self.li.vcol(line, c0)) as f64 * self.advance
    }
    /// The width (px) of the bytes `[a, b)` (cut at the first line end), tabs expanded.
    pub(crate) fn bytes_w(&self, a: usize, b: usize) -> f64 {
        let line = self.li.line_of(self.src, a);
        let b = b.min(crate::geometry::line_end(self.src, a));
        let (ca, cb) = (
            self.li.col_of(self.src, a),
            self.li.col_of(self.src, b.max(a)),
        );
        self.cols_w(line, ca, cb)
    }
    /// The x (px) of visual column `v` (tabs expanded) on `line`'s first row — for guides.
    pub(crate) fn vcol_x(&self, v: usize) -> f64 {
        self.pad_l + v as f64 * self.advance
    }
    /// The y (px) of a display row index.
    pub(crate) fn row_y(&self, row: usize) -> f64 {
        self.pad_t + row as f64 * self.line_px
    }
    /// The y (px) of a buffer line's FIRST visual row.
    pub(crate) fn y_of(&self, line: usize) -> f64 {
        self.xy(line, 0).1
    }
    /// The (x, y) px where the char at `(line, col)` is drawn: after any injected text or
    /// inlay hint at `col` (unlike [`xy`](Self::xy), the caret spot before it).
    pub(crate) fn char_xy(&self, line: usize, col: usize) -> (f64, f64) {
        let segs = self.segments(line);
        match segs
            .iter()
            .find(|(_, s)| s.start <= col && col < s.end.max(s.start + 1))
            .or(segs.last())
        {
            Some((row, seg)) => (self.seg_char_x(seg, col), self.row_y(*row)),
            None => self.xy(line, col),
        }
    }
    /// The visual rows `(row_index, Row)` that make up `line` (one unless soft-wrapped).
    pub(crate) fn segments(&self, line: usize) -> Vec<(usize, crate::fold::Row)> {
        let mut out = Vec::new();
        let mut i = self.disp.place(line, 0).0;
        while i < self.disp.rows() {
            let r = self.disp.row_at(i);
            if r.line != line {
                break;
            }
            if !r.gap {
                out.push((i, r));
            }
            i += 1;
        }
        out
    }
    /// Whether `line` is inside the rendered window AND not collapsed by a fold.
    pub(crate) fn line_visible(&self, line: usize) -> bool {
        (self.first_line..=self.last_line).contains(&line) && !self.disp.is_hidden(line)
    }
}

/// Rows the rendered window is quantized to: the visible-rows slice re-renders once per
/// `WINDOW_CHUNK` rows scrolled (it renders that many extra rows), not per scroll frame.
pub(crate) const WINDOW_CHUNK: usize = 8;
/// Extra rows rendered above and below the viewport.
const OVERSCAN: usize = 4;

/// `win_tokens`' cache entry: ((first, last, hclip, highlight tick, semantic id), text,
/// tokens).
type WinTokCache = (
    (usize, usize, Option<(usize, usize)>, u64, usize),
    Rc<String>,
    Option<String>,
    Rc<Vec<Token>>,
);

/// The caret's blink/animation state for one paint of the caret layer.
#[derive(Clone, Copy, Default)]
pub(crate) struct CaretView {
    pub(crate) on: bool,
    pub(crate) phase: f64,
    pub(crate) offset: (f64, f64),
}

/// An owned snapshot of the per-render read-model, shared (`Rc`) with the slice components
/// (visible rows, carets, gutter numbers, sticky headers, minimap, scrollbar). Each slice
/// re-renders on its own fine-grained signals (scroll row, blink phase) and builds a
/// [`Frame`] over its window from this — the editor component does not re-render for them.
pub(crate) struct FrameData {
    pub(crate) p: Rc<Props>,
    pub(crate) src: Rc<String>,
    pub(crate) li: Rc<crate::lines::LineIndex>,
    pub(crate) sels: Selections,
    pub(crate) pcc: usize,
    pub(crate) has_primary_sel: bool,
    pub(crate) cl: usize,
    pub(crate) fs: f64,
    pub(crate) lh: f64,
    pub(crate) line_px: f64,
    pub(crate) advance: f64,
    pub(crate) pad_l: f64,
    pub(crate) pad_t: f64,
    pub(crate) line_count: usize,
    pub(crate) content_h: f64,
    pub(crate) focused: bool,
    pub(crate) overtype: bool,
    pub(crate) linked_editing_active: bool,
    pub(crate) color_picker: Signal<Option<usize>>,
    pub(crate) focus: pebbles::core::focus::FocusNode,
    pub(crate) change_peek: Signal<Option<usize>>,
    /// Run diff hunk action `(hunk, action)` (the diff view's gutter buttons).
    pub(crate) hunk_run: Option<HunkRun>,
    pub(crate) highlight_word_matches: bool,
    pub(crate) doc_highlights: Option<Vec<(usize, usize, crate::language::DocumentHighlightKind)>>,
    pub(crate) ext_gutter_marks: Vec<GutterMark>,
    pub(crate) ext_gutter_icons: Vec<(usize, crate::extensions::GutterIcon)>,
    pub(crate) injected: Rc<Vec<(usize, crate::extensions::InjectedText)>>,
    pub(crate) text_colors: Vec<(usize, usize, Color)>,
    pub(crate) diags: Rc<Vec<lsp::Diag>>,
    pub(crate) snippet_stops: Vec<(usize, usize)>,
    pub(crate) lsp: lsp::Lsp,
    pub(crate) disp: Rc<crate::fold::DisplayMap>,
    pub(crate) inlay_slots: Rc<inlay::InlaySlots>,
    pub(crate) folds: Signal<std::collections::BTreeSet<usize>>,
    pub(crate) diff: Option<Rc<crate::diff::LineDiff>>,
}

impl FrameData {
    /// A [`Frame`] over buffer lines `first..=last`.
    pub(crate) fn frame<'a>(
        &'a self,
        first_line: usize,
        last_line: usize,
        tokens: &'a [Token],
        hclip: Option<(usize, usize)>,
        caret: CaretView,
    ) -> Frame<'a> {
        let p: &Props = &self.p;
        Frame {
            p,
            theme: &p.theme,
            src: &self.src,
            li: &self.li,
            tokens,
            sels: &self.sels,
            pcc: self.pcc,
            has_primary_sel: self.has_primary_sel,
            cl: self.cl,
            fs: self.fs,
            lh: self.lh,
            font_family: &p.font_family,
            font_weight: p.font_weight,
            letter_spacing: p.letter_spacing,
            line_px: self.line_px,
            advance: self.advance,
            pad_l: self.pad_l,
            pad_t: self.pad_t,
            line_count: self.line_count,
            content_h: self.content_h,
            first_line,
            last_line,
            caret_on: caret.on,
            caret_phase: caret.phase,
            caret_offset: caret.offset,
            focused: self.focused,
            overtype: self.overtype,
            linked_editing_active: self.linked_editing_active,
            color_picker: self.color_picker,
            focus: self.focus,
            change_peek: self.change_peek,
            hunk_run: self.hunk_run.clone(),
            highlight_word_matches: self.highlight_word_matches,
            doc_highlights: self.doc_highlights.clone(),
            diags: self.diags.clone(),
            lsp: &self.lsp,
            snippet_stops: self.snippet_stops.clone(),
            hclip,
            ext_gutter_marks: &self.ext_gutter_marks,
            ext_gutter_icons: &self.ext_gutter_icons,
            injected: &self.injected,
            text_colors: &self.text_colors,
            disp: &self.disp,
            inlay_slots: &self.inlay_slots,
            folds: self.folds,
            diff: self.diff.as_deref(),
        }
    }
}

/// The rendered buffer-line window for the scroll offset `top` (px): the viewport's rows
/// plus overscan, its start quantized to [`WINDOW_CHUNK`] rows (so the window — and the
/// slices keyed by it — only changes once per chunk scrolled). Without a fixed height the
/// whole document renders.
pub(crate) fn window_lines(fd: &FrameData, top: f64) -> (usize, usize) {
    let Some(h) = fd.p.height else {
        return (0, fd.line_count.saturating_sub(1));
    };
    let rows_total = fd.disp.rows();
    let top_row = ((top - fd.pad_t) / fd.line_px).floor().max(0.0) as usize;
    let q = top_row / WINDOW_CHUNK * WINDOW_CHUNK;
    let first_row = q.saturating_sub(OVERSCAN);
    let rows = (h / fd.line_px).ceil() as usize + WINDOW_CHUNK + OVERSCAN * 2;
    let last_row = (first_row + rows).min(rows_total.saturating_sub(1));
    (
        fd.disp.line_at_row(first_row),
        fd.disp.line_at_row(last_row),
    )
}

/// The caret's blink + smooth-glide state now (read by the caret slice only: the blink
/// loop ticks every frame while focused, so reading it here re-rendered the whole editor).
pub(crate) fn caret_view(
    fd: &FrameData,
    blink_loop: Signal<f64>,
    blink_stamp: Signal<f64>,
    blink: Blink,
    anim: &RefCell<CaretAnim>,
) -> CaretView {
    use crate::config::CursorBlinking as CB;
    let p: &Props = &fd.p;
    let phase = match p.cursor_blinking {
        CB::Smooth | CB::Phase | CB::Expand => {
            (blink_loop.get() - blink_stamp.get()).rem_euclid(1.0)
        }
        _ => 0.0,
    };
    let on = fd.focused && (p.cursor_blinking != CB::Blink || blink.visible());
    // Smooth caret animation: the primary caret glides from its previous spot over ~80 ms.
    let offset = {
        let mut a = anim.borrow_mut();
        let (tx, ty) = {
            let l = fd.li.line_of(&fd.src, fd.pcc);
            let c = fd.li.col_of(&fd.src, fd.pcc);
            let (row, xcol) = fd.disp.place(l, c);
            (
                fd.pad_l + xcol as f64 * fd.advance,
                fd.pad_t + row as f64 * fd.line_px,
            )
        };
        if !p.smooth_caret {
            (0.0, 0.0)
        } else {
            let now = std::time::Instant::now();
            if a.target != (tx, ty) {
                let shown = a.shown(now);
                *a = CaretAnim {
                    from: shown,
                    target: (tx, ty),
                    start: now,
                };
            }
            let (sx, sy) = a.shown(now);
            (sx - tx, sy - ty)
        }
    };
    CaretView { on, phase, offset }
}

/// A slice component: a small reactive boundary whose body is `build`. It re-renders when
/// a signal `build` reads changes (or when the editor re-renders and hands it a new body),
/// without re-rendering the editor around it — SolidJS-style fine-grained updates.
#[track_caller]
pub(crate) fn slice(name: &'static str, build: impl Fn() -> AnyWidget + 'static) -> AnyWidget {
    struct Slice(&'static str, Box<dyn Fn() -> AnyWidget>);
    fn render(s: &Slice) -> AnyWidget {
        let t = std::time::Instant::now();
        let w = (s.1)();
        crate::debug::record_slice(s.0, t.elapsed().as_secs_f64() * 1e3);
        w
    }
    component_props(render, Slice(name, Box::new(build))).into_widget()
}

/// A visible inline suggestion: candidates for caret byte `at`, showing `items[idx]`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InlineGhost {
    pub(crate) at: usize,
    pub(crate) items: Vec<String>,
    pub(crate) idx: usize,
}

/// Wrap an in-editor popup (colour picker, completion, hover, rename box, signature help,
/// block widget) so it owns the pointer over its area. The popups are layered inside the
/// editor's click area, and pointer-down / hover go to the topmost listener under the
/// pointer — without this, a press on a popup reached the editor, which took focus back
/// from the popup's field and moved the caret (and hovering it re-ran the editor hover).
/// A press that focused nothing inside the popup (a button, a lens, a swatch) hands focus
/// back to the editor instead, as VS Code keeps the editor focused around its widgets.
pub(crate) fn popup_shield(f: &Frame, child: impl IntoWidget) -> AnyWidget {
    let focus = f.focus;
    GestureDetector::new(child)
        .on_pointer_down(action_event(move |_| {
            // A field in the popup takes focus on the drag start, before this fires.
            if pebbles::core::focus::focus_signal().peek().is_none() {
                focus.request_focus();
            }
        }))
        .on_hover_move(action_event(|_| {}))
        .into_widget()
}

/// The editor's popup layer: one fixed slot per popup kind (an empty slot is a zero-size
/// placeholder), then the block widgets. It is a sibling ABOVE the editor's click area, at a
/// fixed index, so its elements — and a popup field's focus — survive rebuilds (unkeyed
/// children are matched by position; inside the grid stack, whose layer count changes with
/// editor state such as the caret layers coming and going with focus, a press rebuilt the
/// popup from scratch and dropped its field's focus). The fixed slots keep one popup's
/// position stable when another opens or closes.
fn popup_layer(slots: Vec<Option<AnyWidget>>, blocks: Vec<AnyWidget>) -> AnyWidget {
    let mut kids: Vec<AnyWidget> = slots
        .into_iter()
        .map(|s| {
            s.unwrap_or_else(|| {
                Positioned::new(SizedBox::shrink())
                    .left(0.0)
                    .top(0.0)
                    .into_widget()
            })
        })
        .collect();
    kids.extend(blocks);
    stack(kids)
        .fit(StackFit::Expand)
        .alignment(Alignment::TOP_LEFT)
        .into_widget()
}

/// The identifier (word chars) around byte `b`, if any.
pub(crate) fn word_range_at(src: &str, b: usize) -> Option<(usize, usize)> {
    let w = |c: char| c.is_alphanumeric() || c == '_';
    let b = crate::geometry::floor_char_boundary(src, b);
    let a = src[..b]
        .char_indices()
        .rev()
        .take_while(|&(_, c)| w(c))
        .last()
        .map_or(b, |(i, _)| i);
    let z = b + src[b..]
        .chars()
        .take_while(|&c| w(c))
        .map(char::len_utf8)
        .sum::<usize>();
    (a < z).then_some((a, z))
}

/// The vertical scroll target, jumping or (with smooth scrolling) animating.
#[derive(Clone)]
pub(crate) struct VScroll {
    pub(crate) handle: ScrollHandle,
    pub(crate) smooth: Option<Signal<f64>>,
    /// Where the last smooth scroll is heading (the base for the next wheel step while
    /// it is still in flight, so rapid deltas accumulate instead of restarting).
    pub(crate) goal: Rc<std::cell::Cell<f64>>,
}

impl VScroll {
    /// The offset a relative scroll starts from: the in-flight smooth-scroll goal, else
    /// the live offset.
    pub(crate) fn base(&self) -> f64 {
        match self.smooth {
            Some(y) if (y.peek() - self.goal.get()).abs() > 0.5 => self.goal.get(),
            _ => self.handle.offset(),
        }
    }

    /// Scroll to `t` immediately (cancelling any smooth scroll in flight) — touchpad
    /// deltas, which the OS already smooths (and continues with kinetic momentum).
    pub(crate) fn jump(&self, t: f64, scroll_top: Signal<f64>) {
        self.goal.set(t);
        if let Some(y) = self.smooth {
            pebbles::core::animation::animate_to(y, t, 0.0);
        }
        self.handle.scroll_to(t);
        scroll_top.set(t);
    }

    /// Scroll to `t`; `scroll_top` (the virtualization window) follows the real offset.
    pub(crate) fn to(&self, t: f64, scroll_top: Signal<f64>) {
        match self.smooth {
            Some(y) => {
                self.goal.set(t);
                y.set(self.handle.offset());
                pebbles::core::animation::animate_to(y, t, 0.125);
            }
            None => {
                self.handle.scroll_to(t);
                scroll_top.set(t);
            }
        }
    }
}

/// Smooth-caret animation state: glide from `from` to `target` starting at `start`.
pub(crate) struct CaretAnim {
    from: (f64, f64),
    target: (f64, f64),
    start: std::time::Instant,
}

impl Default for CaretAnim {
    fn default() -> Self {
        CaretAnim {
            from: (0.0, 0.0),
            target: (f64::NAN, f64::NAN),
            start: std::time::Instant::now(),
        }
    }
}

impl CaretAnim {
    const DURATION: f64 = 0.08;
    fn shown(&self, now: std::time::Instant) -> (f64, f64) {
        if self.target.0.is_nan() {
            return self.from;
        }
        let t = (now.duration_since(self.start).as_secs_f64() / Self::DURATION).min(1.0);
        let e = 1.0 - (1.0 - t) * (1.0 - t); // ease-out
        (
            self.from.0 + (self.target.0 - self.from.0) * e,
            self.from.1 + (self.target.1 - self.from.1) * e,
        )
    }
}

/// The editor component: wires reactive state, computes the [`Frame`], and assembles the
/// gutter, scrolling content (with overlays), sticky headers, minimap, and chrome.
pub(crate) fn render_editor(props: &Rc<Props>) -> AnyWidget {
    crate::debug::bump_render();
    let t = std::time::Instant::now();
    let w = render_editor_body(props);
    crate::debug::record_slice("editor", t.elapsed().as_secs_f64() * 1e3);
    w
}

fn render_editor_body(props: &Rc<Props>) -> AnyWidget {
    let prc = props.clone();
    let p: &Props = props;
    // Instrumentation: a render with NEW props was driven by the host re-rendering.
    let last_props = create_signal(Rc::new(std::cell::Cell::new(0usize))).peek();
    if last_props.replace(Rc::as_ptr(props) as usize) != Rc::as_ptr(props) as usize {
        crate::debug::record_slice("host", 0.0);
    }
    let code = p.code;
    // The document + selection live in one immutable-style state, mutated only by dispatching
    // transactions (see the `edit` module). `code` (the public `Signal<String>`) is kept in
    // sync so callers still bind to a plain string.
    let state = create_signal(EditorState::new(&code.peek()));
    // The undo stack: the host's per-document history when given (it outlives this view —
    // tab switches, remounts, split groups), else a view-local one.
    let shared = p.history.clone();
    let history = pebbles::core::create_signal_with(move || match shared {
        Some(h) => {
            let rc = h.0.clone();
            {
                let mut hist = rc.borrow_mut();
                let now = crate::edit::text_fingerprint(&code.peek());
                if hist.synced.is_some_and(|f| f != now) {
                    *hist = History::new(); // the text changed while detached: stale offsets
                }
                hist.synced = Some(now);
                hist.break_group(); // typing after a switch starts a new undo step
            }
            rc
        }
        None => Rc::new(RefCell::new(History::new())),
    });
    let goal = create_signal(0usize); // preserved column for Up/Down
    let blink_stamp = create_signal(0.0_f64); // loop time of the last edit/move — caret solid then
    let drag_anchor = create_signal::<Option<Offset>>(None); // pointer-down pos for column select
    // Text drag-and-drop: the source range armed on a press inside the selection, the live
    // drop byte during the drag, and whether an actual drag (vs a click) happened.
    let text_drag = create_signal::<Option<(usize, usize)>>(None);
    let drop_byte = create_signal::<Option<usize>>(None);
    let dragged = create_signal(false);
    let scroll_top = create_signal(0.0_f64); // live vertical scroll offset (drives virtualization)
    // Tokenization cache: (source, tokens). Re-tokenizes only when the text changes, so
    // scrolling (which re-renders the window) never re-parses the document.
    #[allow(clippy::type_complexity)]
    let token_cache: Signal<Rc<RefCell<(String, Rc<Vec<Token>>)>>> =
        create_signal(Rc::new(RefCell::new((String::new(), Rc::new(Vec::new())))));
    // Syntax fold-range cache: (parse version, ranges).
    #[allow(clippy::type_complexity)]
    // Folding-marker regions cache: (text, base regions id, merged regions).
    #[allow(clippy::type_complexity)]
    let marker_folds: Signal<Rc<RefCell<(String, usize, Option<Rc<Vec<(usize, usize)>>>)>>> =
        create_signal(Rc::new(RefCell::new((String::new(), 0, None))));
    let syntax_folds: Signal<Rc<RefCell<(u64, Option<Rc<Vec<(usize, usize)>>>)>>> =
        create_signal(Rc::new(RefCell::new((u64::MAX, None))));
    // Bracket-colorization prefix cache: (text before the window, bracket depth there).
    // Bracket depth checkpoints `(byte, depth)` for one text (by its `Rc` identity) and pair
    // set: a window's starting depth scans only from the nearest checkpoint, not from byte 0
    // (it re-scanned — and copied — the whole prefix on every window change while scrolling).
    #[allow(clippy::type_complexity)]
    let bracket_cache: Signal<Rc<RefCell<(usize, Vec<(char, char)>, Vec<(usize, i64)>)>>> =
        create_signal(Rc::new(RefCell::new((
            0usize,
            Vec::new(),
            vec![(0usize, 0_i64)],
        ))));
    // Incremental syntax session (tree-sitter languages), keyed by language name so a
    // language switch starts a fresh parse. Survives re-renders.
    #[allow(clippy::type_complexity)]
    let syntax: Signal<Rc<RefCell<Option<(String, Box<dyn crate::lang::SyntaxSession>)>>>> =
        create_signal(Rc::new(RefCell::new(None)));
    // Bumped by a scheduled frame while the syntax session reports `needs_more()` (a
    // budgeted tokenizer that did not reach the end of the window), so highlighting
    // continues in the background until the window is complete.
    let highlight_tick = create_signal(0u64);
    // The visible window's tokens: (window key, text, tokens) — see `win_tokens`.
    // A few windows, not one: the rows, the sticky headers and the minimap ask for
    // different windows every scroll frame, and a single entry made them evict each other
    // (a full re-highlight per slice per frame).
    // Session highlight blocks: ((parse version, text identity), block index → tokens).
    #[allow(clippy::type_complexity)]
    let hl_blocks: Signal<
        Rc<
            RefCell<(
                (u64, Rc<String>),
                std::collections::HashMap<usize, Rc<Vec<Token>>>,
            )>,
        >,
    > = create_signal(Rc::new(RefCell::new((
        (u64::MAX, Rc::new(String::new())),
        std::collections::HashMap::new(),
    ))));
    let win_tok_cache: Signal<Rc<RefCell<Vec<WinTokCache>>>> =
        create_signal(Rc::new(RefCell::new(Vec::new())));
    // Imperative scroll handles — drive caret-into-view autoscroll (only used when a fixed
    // `height` makes the editor a scroll viewport). Held in signals so they survive renders.
    let scroll = create_signal(ScrollHandle::new()).peek(); // vertical
    let hscroll = create_signal(ScrollHandle::new()).peek(); // horizontal
    // Smooth scrolling: programmatic vertical scrolls tween this signal, and an effect
    // drives the scroll handle from it.
    let smooth_y = create_signal(0.0_f64);
    let vscroll = VScroll {
        handle: scroll.clone(),
        smooth: p.smooth_scrolling.then_some(smooth_y),
        // Held in a signal so it survives renders (like the handles above).
        goal: create_signal(Rc::new(std::cell::Cell::new(0.0_f64))).peek(),
    };
    // Side-by-side diff: follow the other side's scroll offset.
    {
        let h = scroll.clone();
        let link = p.scroll_link;
        create_effect(move || {
            let Some(l) = link else { return };
            let y = l.get();
            if (h.offset() - y).abs() > 0.5 {
                h.scroll_to(y);
                scroll_top.set(y);
            }
        });
    }
    {
        let h = scroll.clone();
        let started = std::cell::Cell::new(false);
        create_effect(move || {
            let y = smooth_y.get();
            // Skip the initial run (no scroll requested yet).
            if !started.replace(true) {
                return;
            }
            h.scroll_to(y);
            scroll_top.set(y);
        });
    }
    let scroll_left = create_signal(0.0_f64); // live horizontal offset (clipping + the bar)
    let hbar = scrollbar::HBarState {
        hover: create_signal(false),
        grab: create_signal(None),
    };
    let vbar = scrollbar::HBarState {
        hover: create_signal(false),
        grab: create_signal(None),
    };
    let mmap = minimap::MinimapState {
        hover: create_signal(false),
        grab: create_signal(None),
    };
    let completion = create_signal::<Option<completion::Session>>(None); // autocomplete popup
    // `completion_overlay`: the content's window origin (from the last press) and whether
    // the popup is up in the window's passive layer (so a short editor doesn't clip it).
    let overlay_origin = create_signal::<Option<(f64, f64)>>(None);
    let overlay_shown = create_signal(false);
    // Stale-reply gates for completion / resolve requests (persist across re-renders).
    // The live snippet session (tab stops), if any.
    let snippet = create_signal::<Option<crate::snippet::SnippetSession>>(None);
    let completion_gates = create_signal((
        crate::language::RequestGate::new(),
        crate::language::RequestGate::new(),
    ));
    let hover_pos = create_signal::<Option<Offset>>(None); // pointer pos for hover tooltip
    // The line whose after-text annotation card is open (host `line_annotations`).
    let ann_hover = create_signal::<Option<usize>>(None);
    let preedit = create_signal(String::new()); // IME composition (preedit) text, shown at caret
    // Fold state: use the caller-bound signal (persists across mounts / tabs) if given, else a
    // private one. `create_signal` runs unconditionally so the hook order never churns.
    let internal_folds =
        create_signal::<std::collections::BTreeSet<usize>>(std::collections::BTreeSet::new());
    let folds = p.folds.unwrap_or(internal_folds);
    // The live wrap-column width, shared with the (once-created) autoscroll effect via interior
    // mutability so it can map the caret to its display row without a stale capture.
    let wrap_hold = create_signal(Rc::new(std::cell::Cell::new(0usize)));
    // Live (line_px, advance, content_h) for the once-created autoscroll effect.
    let metrics_hold = create_signal(Rc::new(std::cell::Cell::new((0.0_f64, 0.0_f64, 0.0_f64))));
    // Live top padding (code lenses widen it), for the scroll-row memos below.
    let pad_hold = create_signal(Rc::new(std::cell::Cell::new(10.0_f64)));
    // Fine-grained scroll: the scroll offset (`scroll_top`, fed by the scroll view every
    // frame) is read ONLY through these memos, by the small slice components that depend on
    // it (the visible rows, gutter numbers, sticky headers). The scroll view's render object
    // moves the content itself; this component never re-renders on scroll.
    //   `top_row`  — the display row at the viewport top (changes once per row scrolled);
    //   `win_q`    — that row quantized to WINDOW_CHUNK rows (the rendered window's key).
    let (top_row, win_q) = {
        let (mh, ph) = (metrics_hold.peek(), pad_hold.peek());
        let row_of = move |top: f64| -> usize {
            let line_px = mh.get().0;
            if line_px <= 0.0 {
                return 0;
            }
            ((top - ph.get()) / line_px).floor().max(0.0) as usize
        };
        let top_row = create_memo(move || row_of(scroll_top.get()));
        (top_row, create_memo(move || top_row.get() / WINDOW_CHUNK))
    };
    // The line index, updated by each edit's delta (see `crate::lines`), so a rebuild costs
    // the edited lines rather than the whole document. Shared with the autoscroll effect.
    // The current inlay widths, for the pointer mapping and autoscroll (outside the render).
    let inlay_hold = create_signal(Rc::new(RefCell::new(Rc::new(crate::fold::Inlays::new()))));
    // The last render's gap rows (block widgets) and host-hidden ranges (a diff view's
    // collapsed regions): pointer hit-testing and autoscroll map rows with them too.
    let rows_hold: Signal<Rc<RefCell<(Rc<Vec<usize>>, Rc<Vec<(usize, usize)>>)>>> =
        create_signal(Rc::new(RefCell::new(Default::default())));
    let line_cache = create_signal(Rc::new(RefCell::new(crate::lines::LineCache::default())));
    // Find/replace state.
    let find = search::State {
        open: create_signal(0u8),
        query: create_signal(String::new()),
        replace: create_signal(String::new()),
        case: create_signal(false),
        word: create_signal(false),
        regex: create_signal(false),
        idx: create_signal(0usize),
        scope: create_signal(None),
        preserve: create_signal(false),
        focus_query: create_signal(false),
        focus_replace: create_signal(false),
        refocus_query: create_signal(false),
    };
    let palette = extensions::Palette {
        open: create_signal(false),
        query: create_signal(String::new()),
        sel: create_signal(0usize),
        jumped: create_signal(None),
    };
    let focus = create_focus();
    // View-state toggles driven by editor commands: soft-wrap override (Alt+Z), font zoom
    // (Ctrl+= / Ctrl+-), soft-undo cursor history (Ctrl+U), smart-select stack, and the
    // pending strokes of a multi-stroke chord (Ctrl+K …).
    let wrap_override = create_signal::<Option<bool>>(None);
    let caret_anim = create_signal(Rc::new(RefCell::new(CaretAnim::default())));
    let color_picker = create_signal::<Option<usize>>(None);
    let change_peek = create_signal::<Option<usize>>(None); // open change-peek hunk index
    let mid_anchor = create_signal::<Option<Offset>>(None); // middle-button box-select anchor
    let inline = create_signal::<Option<InlineGhost>>(None); // inline (ghost-text) suggestion
    let tab_focus = create_signal(false); // Ctrl+M: Tab moves focus instead of indenting
    let overtype = create_signal(false); // Insert: overtype mode
    let color_draft = create_signal(String::new()); // colour-picker hex field
    let zoom = p.zoom.unwrap_or_else(|| create_signal(0.0_f64));
    let wheel_zoom = p.mouse_wheel_zoom;
    let cursor_hist = create_signal(Rc::new(RefCell::new(commands::CursorHistory::default())));
    let smart_stack = create_signal::<Vec<Selections>>(Vec::new());
    let pending_keys = create_signal::<Vec<crate::actions::Stroke>>(Vec::new());
    // Language-service UI state (hover, signature help, peek, rename, …).
    let lsp_hooks = lsp::hooks();
    let lsp_ctl = lsp::Lsp {
        svc: lsp::effective_service(p),
        uri: Rc::from(p.document_uri.as_str()),
        h: lsp_hooks,
        store: lsp_hooks.store.peek(),
        state,
        history,
        code,
        goal,
        hover_delay: p.hover_delay,
        diag_old: p.diagnostics,
        diag_lsp: p.lsp_diagnostics,
        on_open_link: p.on_open_link.clone(),
        focus,
        read_only: p.read_only,
        outline: p.outline,
        crumbs: Rc::new(breadcrumbs::Crumbs {
            enabled: p.breadcrumbs,
            path: Rc::new(p.breadcrumb_path.clone()),
            on_pick: p.on_breadcrumb_pick.clone(),
        }),
        inlay_default: p.inlay_hints_enabled,
        lens_default: p.code_lens,
        linked_on: p.linked_editing,
    };
    create_effect(move || {
        let st = state.get();
        cursor_hist.peek().borrow_mut().observe(&st);
    });
    // Go to Line jumps feed the navigation history.
    {
        let l = lsp_ctl.clone();
        create_effect(move || {
            if let Some(from) = palette.jumped.get() {
                l.record_jump(from);
                palette.jumped.set(None);
            }
        });
    }
    // Go to Symbol: live preview while moving through the `@` list; restore on cancel.
    {
        let l = lsp_ctl.clone();
        create_effect(move || {
            let open = palette.open.get();
            let q = palette.query.get();
            let sel = palette.sel.get();
            let _ = l.h.symbols.get();
            l.preview_symbol(open, &q, sel);
            if !open || !q.starts_with('#') {
                l.reset_workspace_symbols();
            }
        });
    }
    // Document highlights follow the caret (service-driven; the word fallback otherwise).
    {
        let l = lsp_ctl.clone();
        let on = p.occurrences_highlight;
        create_effect(move || {
            let _ = state.get();
            if on {
                l.request_highlights();
            }
            l.request_bulb();
            l.request_symbols();
            l.request_lenses();
            l.request_linked();
        });
    }

    // Two-way binding + collaboration stream. On any `code` change: if it came from OUTSIDE
    // (a remote/loader edit — `code != state.text()`), rebuild the doc and REMAP the carets
    // through the delta so a collaborator's edit never yanks the local cursor; then report the
    // minimal `Edit` to `on_edit` (with `remote` set). Local keystrokes keep `code ==
    // state.text()`, so `remote` is false and no rebuild happens.
    let on_edit = p.on_edit.clone();
    let shared_history = p.history.is_some();
    let prev_code = create_signal(code.peek());
    create_effect(move || {
        let new = code.get();
        let old = prev_code.peek();
        if new == old {
            return;
        }
        let delta = crate::collab::diff(&old, &new);
        let remote = new != state.peek().text();
        if remote {
            let cur = state.peek();
            let doc = Rope::from_str(&new);
            let sel = match &delta {
                Some(e) => {
                    let mapped: Vec<Selection> = cur
                        .selection
                        .ranges()
                        .iter()
                        .map(|r| {
                            Selection::range(
                                crate::collab::map_pos(r.anchor, e),
                                crate::collab::map_pos(r.head, e),
                            )
                        })
                        .collect();
                    Selections::new(mapped, cur.selection.primary_index()).clamped(&doc)
                }
                None => cur.selection.clamped(&doc),
            };
            state.set(EditorState {
                doc,
                selection: sel,
            });
        }
        if let (Some(cb), Some(e)) = (&on_edit, &delta) {
            cb(e, remote);
        }
        if shared_history {
            history.peek().borrow_mut().synced = Some(crate::edit::text_fingerprint(&new));
        }
        prev_code.set(new);
    });

    // Grab focus on mount if requested — but only ONCE, so it never steals focus back from a
    // child input (the find bar's query field) on later re-renders. The hook is created
    // UNCONDITIONALLY (the condition lives inside the effect) so the hook order never churns.
    let did_autofocus = create_signal(false);
    let want_focus = p.autofocus;
    create_effect(move || {
        if want_focus && !did_autofocus.peek() {
            focus.request_focus();
            did_autofocus.set(true);
        }
    });

    // Restore a saved scroll offset once on mount (persist/restore view state). Again the
    // signal + effect are UNCONDITIONAL (gated inside), so a per-render change in
    // `initial_scroll` can't shift this component's hook positions.
    let did_restore = create_signal(false);
    let init_scroll = p.initial_scroll;
    let scroll_restore = scroll.clone();
    create_effect(move || {
        if init_scroll > 0.0 && !did_restore.peek() {
            scroll_restore.scroll_to(init_scroll);
            scroll_top.set(init_scroll);
            did_restore.set(true);
        }
    });

    // Register the key handler (semantic edit commands from the framework).
    let read_only = p.read_only;
    // Indentation detection (once per mounted document, VS Code `detectIndentation`).
    let detected =
        create_signal(Rc::new(std::cell::OnceCell::<Option<(bool, usize)>>::new())).peek();
    let (insert_spaces, tab_size) = match p.detect_indentation {
        true => detected
            .get_or_init(|| crate::ops::detect_indentation(&code.peek()))
            // A tab-indented file keeps the configured tab size (VS Code: detection decides
            // tabs vs spaces; a tab's width is `editor.tabSize`).
            .map(|(sp, n)| if sp { (sp, n) } else { (false, p.tab_size) })
            .unwrap_or((p.insert_spaces, p.tab_size)),
        false => (p.insert_spaces, p.tab_size),
    };
    // Tab stops (`editor.tabSize`, or the detected indentation unit) for every geometry query.
    line_cache.peek().borrow_mut().set_tab_size(tab_size.max(1));
    // Publish the effective indentation to the host (its status bar).
    if let Some(c) = p.controller
        && c.indentation.peek() != (tab_size.max(1), insert_spaces)
    {
        c.indentation.set((tab_size.max(1), insert_spaces));
    }
    lsp_ctl
        .store
        .fmt
        .set(Some(crate::language::FormattingOptions {
            tab_size: tab_size.max(1) as u32,
            insert_spaces,
        }));
    let indent_unit: String = if insert_spaces {
        " ".repeat(tab_size)
    } else {
        "\t".to_string()
    };
    // Language-derived editing config (owned, so it can travel into the 'static handler).
    let cfg = Rc::new(EditCfg {
        tab: indent_unit.clone(),
        tab_size: tab_size.max(1),
        line_comment: match p.lang_cfg.as_ref().filter(|c| c.cfg.line_comment.is_some()) {
            Some(c) => c.cfg.line_comment.clone(),
            None => p
                .language
                .as_ref()
                .and_then(|l| l.line_comment().map(String::from)),
        },
        brackets: match p.lang_cfg.as_ref().filter(|c| !c.cfg.brackets.is_empty()) {
            Some(c) => crate::langconfig::char_pairs(&c.cfg.brackets),
            None => p
                .language
                .as_ref()
                .map(|l| l.brackets().to_vec())
                .unwrap_or_else(|| DEFAULT_BRACKETS.to_vec()),
        },
        auto_close: p.auto_close,
        lang_cfg: p.lang_cfg.clone(),
    });
    // Editor command environment (shared by the raw-key resolver and the palette).
    let eff_fs = (p.fs + zoom.get()).max(6.0);
    let ops_cfg = Rc::new(crate::ops::OpCfg {
        tab: indent_unit.clone(),
        tab_size: tab_size.max(1),
        line_comment: cfg.line_comment.clone(),
        block_comment: match p
            .lang_cfg
            .as_ref()
            .filter(|c| c.cfg.block_comment.is_some())
        {
            Some(c) => c.cfg.block_comment.clone(),
            None => p.language.as_ref().and_then(|l| {
                l.block_comment()
                    .map(|(a, b)| (a.to_string(), b.to_string()))
            }),
        },
        brackets: cfg.brackets.clone(),
    });
    let cmd_env = commands::Env {
        state,
        history,
        code,
        goal,
        folds,
        wrap: wrap_override,
        soft_wrap_default: p.soft_wrap,
        zoom,
        cursor_hist,
        smart_stack,
        syntax,
        find,
        palette,
        vscroll: vscroll.clone(),
        scroll_top,
        height: p.height,
        line_px: eff_fs * p.lh,
        read_only,
        diff_base: p.diff_base,
        diff_ignore_ws: p.diff_ignore_ws,
        ops: ops_cfg,
        line_cache,
        inline,
        tab_focus,
        overtype,
        lang_name: p
            .language
            .as_ref()
            .map_or_else(String::new, |l| l.name().to_string()),
        inline_provider: p.inline_suggestions.clone(),
        snippet,
        doc_uri: p.document_uri.clone(),
        lsp: lsp_ctl.clone(),
    };
    // The built-in intent runner, for `EditorController::run_builtin` (set below).
    type BuiltinRun = Rc<dyn Fn(KeyInput, bool) -> bool>;
    let builtin_run: Rc<RefCell<Option<BuiltinRun>>> = Rc::new(RefCell::new(None));
    // Raw-key command resolver: runs BEFORE the framework maps the key to an editing intent,
    // so editor chords (Alt+Up, Ctrl+Shift+K, Ctrl+K Ctrl+0, …) win over caret motion.
    {
        let table = Rc::new(crate::actions::key_table(&p.keymap));
        let host_table = Rc::new(crate::actions::host_table(&p.keymap));
        let host_cmds = Rc::new(p.keymap.host_commands.clone());
        let host_resolver = p.keymap.host_resolver.clone();
        let builtin_run = builtin_run.clone();
        let read_only = p.read_only;
        let env = cmd_env.clone();
        focus.on_key_event(Rc::new(move |ev: &pebbles::core::KeyEvent| {
            use pebbles::core::{KeyEventKind, KeyEventResult};
            if ev.kind == KeyEventKind::Up {
                return KeyEventResult::Ignored;
            }
            if completion.peek().is_some() || palette.open.peek() {
                return KeyEventResult::Ignored;
            }
            let Some(stroke) = crate::actions::stroke_of(ev) else {
                return KeyEventResult::Ignored;
            };
            // Any key closes a pointer hover (VS Code), commands included: F2 opened the
            // rename box under a hover still showing over it. Escape only closes it.
            if env.lsp.h.hover.peek().is_some() && !env.lsp.h.hover_sticky.peek() {
                env.lsp.hide_hover();
                if crate::actions::parse_chord("Escape").is_some_and(|c| c[0] == stroke) {
                    return KeyEventResult::Handled;
                }
            }
            // A focused breadcrumbs bar takes the arrows / Enter / Escape.
            if env.lsp.h.crumb_focus.peek().is_some() {
                let name = ["Left", "Right", "Enter", "Down", "Space", "Escape"]
                    .into_iter()
                    .find(|k| crate::actions::parse_chord(k).is_some_and(|c| c[0] == stroke));
                if env.lsp.crumb_key(name.unwrap_or("")) {
                    return KeyEventResult::Handled;
                }
            }
            // Signature help with overloads: Alt+Up / Alt+Down cycle them (over Move Line).
            if env.lsp.h.sig.peek().is_some() {
                for (chord, d) in [("Alt+Up", -1), ("Alt+Down", 1)] {
                    if crate::actions::parse_chord(chord).is_some_and(|c| c[0] == stroke)
                        && env.lsp.cycle_signature(d)
                    {
                        return KeyEventResult::Handled;
                    }
                }
            }
            // A bare modifier press never resolves or cancels a pending chord.
            let pending = pending_keys.peek();
            if let Some(r) = &host_resolver {
                let mut seq = pending.clone();
                seq.push(stroke);
                let st = state.peek();
                let ranges = st.selection.ranges();
                let cx = crate::keymap::HostKeyContext {
                    has_selection: ranges.iter().any(|s| !s.is_empty()),
                    has_multiple_selections: ranges.len() > 1,
                    read_only,
                    find_widget_visible: find.open.peek() > 0,
                };
                match (r.0)(&seq, &cx) {
                    crate::keymap::HostKey::Handled => {
                        pending_keys.set(Vec::new());
                        return KeyEventResult::Handled;
                    }
                    crate::keymap::HostKey::Pending => {
                        pending_keys.set(seq);
                        return KeyEventResult::Handled;
                    }
                    crate::keymap::HostKey::Command(cmd) => {
                        pending_keys.set(Vec::new());
                        return if commands::run(cmd, &env) {
                            KeyEventResult::Handled
                        } else {
                            KeyEventResult::Ignored
                        };
                    }
                    crate::keymap::HostKey::Builtin(b) => {
                        pending_keys.set(Vec::new());
                        let run = builtin_run.borrow().clone();
                        return if run.is_some_and(|run| run(b.key(), true)) {
                            KeyEventResult::Handled
                        } else {
                            KeyEventResult::Ignored
                        };
                    }
                    crate::keymap::HostKey::Intent(k) => {
                        pending_keys.set(Vec::new());
                        let run = builtin_run.borrow().clone();
                        return if run.is_some_and(|run| run(k, true)) {
                            KeyEventResult::Handled
                        } else {
                            KeyEventResult::Ignored
                        };
                    }
                    crate::keymap::HostKey::Ignored => {}
                }
            }
            let host = crate::actions::resolve(&host_table, &pending, &stroke);
            if let crate::actions::Resolved::Run(i) = host {
                pending_keys.set(Vec::new());
                (host_cmds[i].1.0)();
                return KeyEventResult::Handled;
            }
            let host_pending = host == crate::actions::Resolved::Pending;
            match crate::actions::resolve(&table, &pending, &stroke) {
                crate::actions::Resolved::Run(cmd) => {
                    pending_keys.set(Vec::new());
                    if commands::run(cmd, &env) {
                        KeyEventResult::Handled
                    } else {
                        KeyEventResult::Ignored
                    }
                }
                crate::actions::Resolved::Pending => {
                    let mut p = pending;
                    p.push(stroke);
                    pending_keys.set(p);
                    KeyEventResult::Handled
                }
                crate::actions::Resolved::None if host_pending => {
                    let mut p = pending;
                    p.push(stroke);
                    pending_keys.set(p);
                    KeyEventResult::Handled
                }
                crate::actions::Resolved::None => {
                    if pending.is_empty() {
                        KeyEventResult::Ignored
                    } else {
                        // An unbound second stroke cancels the chord (and is swallowed).
                        pending_keys.set(Vec::new());
                        KeyEventResult::Handled
                    }
                }
            }
        }));
    }
    {
        let cfg = cfg.clone();
        // The local completion source: the host's old-style provider, else word-based
        // suggestions (used when the language service does not do completion).
        let local = p.completion.clone().or_else(|| {
            p.word_based_suggestions.then(|| {
                match p.lang_cfg.as_ref().and_then(|c| c.word.clone()) {
                    Some(re) => completion::pattern_word_provider(re),
                    None => completion::word_provider(),
                }
            })
        });
        // Snippets (built-in for the language + the host's) join the completion list.
        let mut snips = p.snippets.clone();
        if p.builtin_snippets
            && let Some(l) = &p.language
        {
            snips.extend(crate::snippets::builtin_snippets(l.name()));
        }
        let unit = if p.insert_spaces {
            " ".repeat(p.tab_size)
        } else {
            "\t".to_string()
        };
        let snips = Rc::new(snips);
        let host = p.language_service.clone();
        let completer = Rc::new(completion::Completer {
            triggers: host
                .as_ref()
                .map(|h| h.completion_trigger_characters())
                .unwrap_or_else(|| p.completion_triggers.clone()),
            host,
            local: crate::snippets::with_snippets(local, snips.clone(), unit.clone()),
            snippets: crate::snippets::with_snippets(None, snips, unit),
            gate: completion_gates.peek().0,
            resolve_gate: completion_gates.peek().1,
            uri: p.document_uri.clone(),
            line_comment: p
                .language
                .as_ref()
                .and_then(|l| l.line_comment().map(str::to_string)),
        });
        let inline_provider = p.inline_suggestions.clone();
        let format_on_paste = p.format_on_paste;
        let format_on_type = p.format_on_type;
        let emmet_tab = p.emmet;
        let emmet_env = cmd_env.clone();
        let ro_exts = p.extensions.clone(); // for read-only-range veto
        let lsp_k = lsp_ctl.clone();
        // Register as a *code* editor so the shell routes Tab/Shift+Tab here (indent/outdent)
        // instead of moving focus. When the completion popup is open it intercepts navigation
        // keys; otherwise keys flow to the command engine, and typing re-queries completion.
        let keymap = p.keymap.clone();
        let linked_on = p.linked_editing
            && p.language.as_ref().is_some_and(|l| {
                matches!(
                    l.name(),
                    "HTML" | "XML" | "TSX" | "JavaScript" | "Markdown" | "Vue" | "Svelte"
                )
            });
        // The service's linked-editing ranges work in any language.
        let linked_any = p.linked_editing;
        let inner = move |k: KeyInput, via_binding: bool| -> bool {
            // A built-in whose default chord the host disabled is declined, so the key
            // bubbles to the app's shortcuts. (A host `Keymap::bind` chord still runs it.)
            if !via_binding
                && crate::keymap::BuiltinCommand::of_key(&k).is_some_and(|c| keymap.is_disabled(c))
            {
                return false;
            }
            // IME composition: a Preedit shows the in-progress (underlined) text at the caret;
            // it is NOT committed until an Insert (from Ime::Commit). Any other key ends the
            // composition (the commit Insert clears it here, then inserts the committed text).
            if let KeyInput::Preedit(s) = &k {
                preedit.set(s.clone());
                return true;
            }
            if !preedit.peek().is_empty() {
                preedit.set(String::new());
            }
            // Escape closes the problem peek (F8).
            if matches!(k, KeyInput::Escape) && lsp_k.close_problem() {
                return true;
            }
            // The peek view takes Up/Down/Enter/Escape while open.
            if lsp_k.peek_key(&k) || lsp_k.hier_key(&k) {
                return true;
            }
            // Any key closes the hover (Escape is consumed by it).
            if lsp_k.h.hover.peek().is_some() {
                lsp_k.hide_hover();
                if matches!(k, KeyInput::Escape) {
                    return true;
                }
            }
            // Emmet: Tab expands an abbreviation (VS Code `emmet.triggerExpansionOnTab`).
            if emmet_tab
                && !read_only
                && matches!(k, KeyInput::Indent)
                && completion.peek().is_none()
                && inline.peek().is_none()
                && snippet.peek().is_none()
                && commands::emmet_expand(&emmet_env)
            {
                return true;
            }
            // Tab focus mode (Ctrl+M): Tab / Shift+Tab bubble so focus traversal moves on.
            if tab_focus.peek() && matches!(k, KeyInput::Indent | KeyInput::Outdent) {
                return false;
            }
            // Overtype: typed text replaces the chars after each caret (never past the end
            // of its line); a selection is replaced as usual. One typing undo step.
            if overtype.peek()
                && !read_only
                && let KeyInput::Insert(t) = &k
                && !t.is_empty()
                && !t.contains('\n')
            {
                let st = state.peek();
                let text = st.text();
                let n = t.chars().count();
                let mut spans: Vec<(usize, usize)> = st
                    .selection
                    .ranges()
                    .iter()
                    .map(|r| {
                        if !r.is_empty() {
                            return (r.min(), r.max());
                        }
                        let mut e = r.head;
                        for c in text[r.head..].chars().take(n) {
                            if c == '\n' {
                                break;
                            }
                            e += c.len_utf8();
                        }
                        (r.head, e)
                    })
                    .collect();
                spans.sort_unstable();
                let mut delta = 0isize;
                let mut carets = Vec::new();
                for &(a, b) in &spans {
                    let at = (a as isize + delta) as usize + t.len();
                    carets.push(Selection::caret(at));
                    delta += t.len() as isize - (b - a) as isize;
                }
                let cs = ChangeSet::from_changes(
                    spans
                        .iter()
                        .map(|&(a, b)| crate::edit::Change {
                            from: a,
                            to: b,
                            insert: t.clone(),
                        })
                        .collect(),
                );
                let pi = st.selection.primary_index().min(carets.len() - 1);
                dispatch(
                    state,
                    history,
                    code,
                    Transaction::change_and_select(cs, Selections::new(carets, pi)),
                    Coalesce::Typing,
                );
                goal.set(crate::geometry::vcol_of(
                    &state.peek().text(),
                    state.peek().primary().head,
                    tab_size,
                ));
                return true;
            }
            // Inline (ghost-text) suggestion: Tab accepts, Escape dismisses, Alt+] / Alt+[
            // (raw commands) cycle; any other key closes it and may re-query below.
            if let Some(ghost) = inline.peek()
                && completion.peek().is_none()
            {
                match k {
                    KeyInput::Indent if !read_only => {
                        let text = ghost.items.get(ghost.idx).cloned().unwrap_or_default();
                        inline.set(None);
                        let at = state.peek().primary().head;
                        dispatch(
                            state,
                            history,
                            code,
                            Transaction::change_and_select(
                                ChangeSet::insert(at, text.clone()),
                                Selections::single(Selection::caret(at + text.len())),
                            ),
                            Coalesce::Never,
                        );
                        return true;
                    }
                    KeyInput::Escape => {
                        inline.set(None);
                        return true;
                    }
                    _ => inline.set(None),
                }
            }
            if let Some(open) = completion.peek() {
                match &k {
                    KeyInput::Move {
                        motion: Motion::Down,
                        ..
                    } => {
                        let mut s = completion.peek();
                        if let Some(sess) = &mut s {
                            sess.move_by(1);
                        }
                        completion.set(s);
                        completer.resolve_selected(completion);
                        return true;
                    }
                    KeyInput::Move {
                        motion: Motion::Up, ..
                    } => {
                        let mut s = completion.peek();
                        if let Some(sess) = &mut s {
                            sess.move_by(-1);
                        }
                        completion.set(s);
                        completer.resolve_selected(completion);
                        return true;
                    }
                    KeyInput::Enter | KeyInput::Indent => {
                        completion::accept(
                            state, history, code, goal, completion, &completer, snippet, true,
                        );
                        return true;
                    }
                    // A commit character accepts the item, then is typed as usual.
                    KeyInput::Insert(t)
                        if !read_only
                            && open
                                .current()
                                .is_some_and(|it| it.commit_characters.iter().any(|c| c == t)) =>
                    {
                        completion::accept(
                            state, history, code, goal, completion, &completer, snippet, false,
                        );
                    }
                    KeyInput::Escape => {
                        completion.set(None);
                        return true;
                    }
                    _ => {}
                }
            }
            // A live snippet: Tab / Shift+Tab move between its stops, Esc leaves it.
            if snippet.peek().is_some() {
                match k {
                    KeyInput::Indent | KeyInput::Outdent => {
                        let fwd = matches!(k, KeyInput::Indent);
                        if let Some(stop) = crate::snippet::jump(state, snippet, fwd) {
                            completion::open_choices(completion, &stop);
                        }
                        goal.set(crate::geometry::vcol_of(
                            &state.peek().text(),
                            state.peek().primary().head,
                            tab_size,
                        ));
                        return true;
                    }
                    KeyInput::Escape => {
                        snippet.set(None);
                        return true;
                    }
                    _ => {}
                }
            }
            match &k {
                // Find / replace: open the bar (it autofocuses its query field). Escape (while
                // the editor is focused) closes it.
                KeyInput::Find | KeyInput::Replace => {
                    // Seed the query from a single-line selection (or the word at the caret),
                    // and scope to a multi-line selection (VS Code `seedSearchStringFromSelection`
                    // + `autoFindInSelection: multiline`).
                    let st = state.peek();
                    let pr = st.primary();
                    let text = st.text();
                    if !pr.is_empty() {
                        let sel = &text[pr.min()..pr.max()];
                        if sel.contains('\n') {
                            find.scope.set(Some((pr.min(), pr.max())));
                        } else {
                            find.query.set(sel.to_string());
                            find.scope.set(None);
                        }
                    } else {
                        let (a, b) = word_at(&text, pr.head);
                        if b > a {
                            find.query.set(text[a..b].to_string());
                        }
                        find.scope.set(None);
                    }
                    find.idx.set(0);
                    find.open
                        .set(if matches!(k, KeyInput::Replace) { 2 } else { 1 });
                    find.focus_query.set(true);
                    pebbles::core::focus::set_focus(None);
                    return true;
                }
                KeyInput::Escape if find.open.peek() > 0 => {
                    find.open.set(0);
                    return true;
                }
                KeyInput::CommandPalette => {
                    palette.query.set(String::new());
                    palette.sel.set(0);
                    palette.open.set(true);
                    pebbles::core::focus::set_focus(None); // let the palette field autofocus
                    return true;
                }
                KeyInput::Escape if palette.open.peek() => {
                    palette.open.set(false);
                    return true;
                }
                KeyInput::TriggerCompletion => {
                    if !completer.has_source() {
                        return false; // no source: bubble
                    }
                    completer.request(state, completion, true, Default::default());
                    return true;
                }
                // F12: reveal the definition (several results open the peek).
                KeyInput::GoToDefinition => {
                    return lsp_k.navigate(lsp::Nav::Definition, false);
                }
                // Shift+Alt+F: format the document through the service (one undo step).
                KeyInput::Format => {
                    return lsp_k.format_document();
                }
                _ => {}
            }
            // Decide the completion follow-up from the key *before* it's consumed: typing an
            // identifier char re-queries; backspace re-queries only while open; anything else
            // dismisses.
            let follow_kind = match &k {
                KeyInput::Insert(_) => 1,
                KeyInput::Backspace | KeyInput::Delete => 2,
                _ => 0,
            };
            let follow = match &k {
                KeyInput::Insert(s)
                    if !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_') =>
                {
                    1
                }
                KeyInput::Insert(s) if completer.is_trigger(s) => 3,
                KeyInput::Backspace if completion.peek().is_some() => 2,
                _ => 0,
            };
            let typed_char = match &k {
                KeyInput::Insert(s) => Some(s.clone()),
                _ => None,
            };
            let is_escape = matches!(k, KeyInput::Escape);
            // Escape with nothing left to dismiss (no popup / peek / snippet above already
            // took it, no signature help, a single empty caret) is declined so it bubbles to
            // the app's shortcuts (VS Code: `editorHasSelection`/`hasMultipleSelections`-gated
            // Escape bindings, otherwise the key reaches the workbench).
            if is_escape && lsp_k.h.sig.peek().is_none() {
                let st = state.peek();
                if !st.selection.is_multi() && st.primary().is_empty() {
                    return false;
                }
            }
            // Read-only veto: if an editing key would touch a range an extension marked
            // read-only, drop it (checked against the primary selection/caret).
            let editing = matches!(
                &k,
                KeyInput::Insert(_)
                    | KeyInput::Backspace
                    | KeyInput::Delete
                    | KeyInput::DeleteWordBack
                    | KeyInput::DeleteWordForward
                    | KeyInput::Enter
                    | KeyInput::Indent
                    | KeyInput::Outdent
                    | KeyInput::Paste
                    | KeyInput::Cut
                    | KeyInput::ToggleComment
            );
            if editing && !ro_exts.is_empty() {
                let st = state.peek();
                let text = st.text();
                let pr = st.primary();
                let (a, b) = (pr.min(), pr.max());
                let snap = Snapshot::of(&text, &st.selection);
                let blocked = ro_exts.iter().any(|e| {
                    e.read_only
                        .as_ref()
                        .is_some_and(|f| f(&snap).iter().any(|&(lo, hi)| a <= hi && b >= lo))
                });
                if blocked {
                    return true;
                }
            }
            // Transaction filter: let extensions transform or veto a single-caret insert (e.g.
            // expand tabs, upper-case on type). Multi-cursor edits bypass it.
            if let KeyInput::Insert(text) = &k
                && ro_exts.iter().any(|e| e.edit_filter.is_some())
            {
                let st = state.peek();
                let sels = st.selection.clamped(&st.doc);
                if sels.ranges().len() == 1 {
                    let src = st.text();
                    let pr = sels.primary();
                    let (a, b) = (pr.min(), pr.max());
                    let snap = Snapshot::of(&src, &sels);
                    let mut edit = crate::collab::Edit {
                        from: a,
                        to: b,
                        insert: text.clone(),
                    };
                    let mut vetoed = false;
                    for e in ro_exts.iter().filter_map(|e| e.edit_filter.as_ref()) {
                        match e(&snap, &edit) {
                            Some(new) => edit = new,
                            None => {
                                vetoed = true;
                                break;
                            }
                        }
                    }
                    if vetoed {
                        return true;
                    }
                    if edit.from != a || edit.to != b || &edit.insert != text {
                        // The filter changed the edit — apply it directly (one undo step).
                        let caret = edit.from + edit.insert.len();
                        dispatch(
                            state,
                            history,
                            code,
                            Transaction::change_and_select(
                                ChangeSet::replace(edit.from, edit.to, edit.insert),
                                Selections::single(Selection::caret(caret)),
                            ),
                            Coalesce::Never,
                        );
                        goal.set(crate::geometry::vcol_of(
                            &state.peek().text(),
                            state.peek().primary().head,
                            tab_size,
                        ));
                        return true;
                    }
                }
            }
            // Linked editing (auto-rename tag): an edit inside a markup tag name is applied to
            // its partner tag's name too, as one transaction (a temporary second cursor).
            let linked_pair = if linked_any && !read_only {
                let st = state.peek();
                let sels = st.selection.clamped(&st.doc);
                let pr = sels.primary();
                let name_key = match &k {
                    KeyInput::Insert(t) => t
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ':' | '.')),
                    KeyInput::Backspace | KeyInput::Delete => true,
                    _ => false,
                };
                if name_key && !sels.is_multi() {
                    let text = st.text();
                    // The service's ranges first; the markup tag pair otherwise.
                    let groups: Option<Vec<(usize, usize)>> = lsp_k.linked_now().or_else(|| {
                        linked_on
                            .then(|| crate::scan_text::linked_tag_names(&text, pr.min()))
                            .flatten()
                            .map(|(a, b)| {
                                let mut v = vec![a, b];
                                v.sort();
                                v
                            })
                    });
                    groups
                        .and_then(|g| {
                            let here = *g.iter().find(|h| h.0 <= pr.min() && pr.max() <= h.1)?;
                            Some((here, g))
                        })
                        .filter(|(here, _)| {
                            !(matches!(k, KeyInput::Backspace)
                                && pr.is_empty()
                                && pr.head == here.0)
                        })
                        .filter(|(here, _)| {
                            !(matches!(k, KeyInput::Delete) && pr.is_empty() && pr.head == here.1)
                        })
                        .map(|(here, all)| {
                            let mirrors: Vec<Selection> = all
                                .iter()
                                .filter(|o| **o != here)
                                .map(|o| {
                                    let d = |p: usize| o.0 + (p - here.0);
                                    Selection::range(d(pr.anchor), d(pr.head))
                                })
                                .collect();
                            (pr, mirrors, all)
                        })
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((pr, mirrors, all)) = linked_pair {
                let cur = state.peek();
                let old_len = cur.doc.len_bytes();
                let mut sels = vec![pr];
                sels.extend(mirrors);
                sels.sort_by_key(|s| s.min());
                let idx = sels.iter().position(|s| *s == pr).unwrap_or(0);
                state.set(EditorState {
                    doc: cur.doc.clone(),
                    selection: Selections::new(sels, idx),
                });
                apply_key(k, state, history, code, goal, read_only, &cfg);
                let after = state.peek();
                let keep = after.selection.primary();
                state.set(EditorState {
                    doc: after.doc.clone(),
                    selection: Selections::single(keep),
                });
                if lsp_k.h.linked.peek().is_some() {
                    lsp_k.shift_linked(&all, old_len);
                }
            } else {
                let was_paste = matches!(k, KeyInput::Paste);
                let before = was_paste.then(|| state.peek().text());
                apply_key(k, state, history, code, goal, read_only, &cfg);
                // Format on paste: the pasted range (the whole document when the service
                // has no range formatting), a separate undo step after the paste.
                if let Some(old) = before
                    && format_on_paste
                    && !read_only
                {
                    let new = state.peek().text();
                    if let Some(e) = crate::collab::diff(&old, &new) {
                        lsp_k.format_range(e.from, e.from + e.insert.len());
                    }
                }
            }
            if editing {
                completer.gate.bump_version();
            }
            if completer.has_source() {
                use crate::language::{CompletionContext as Cx, CompletionTriggerKind as Tk};
                let open = completion.peek();
                let caret = state.peek().primary().head;
                match (follow, open) {
                    // Deleting back to the word start closes the popup.
                    (2, Some(s)) if caret <= s.anchor => {
                        completer.gate.cancel();
                        completion.set(None);
                    }
                    // An incomplete list re-queries the source as the word grows.
                    (1 | 2, Some(s)) if s.incomplete => completer.request(
                        state,
                        completion,
                        true,
                        Cx {
                            trigger_kind: Tk::TriggerForIncompleteCompletions,
                            trigger_character: None,
                        },
                    ),
                    // Otherwise the open list is filtered locally.
                    (1 | 2, Some(_)) => completion::refilter(state, completion),
                    (1, None) => completer.request(state, completion, false, Default::default()),
                    (3, _) => completer.request(
                        state,
                        completion,
                        true,
                        Cx {
                            trigger_kind: Tk::TriggerCharacter,
                            trigger_character: typed_char.clone(),
                        },
                    ),
                    _ => {
                        completer.gate.cancel();
                        completion.set(None);
                    }
                }
            }
            // Re-query inline suggestions after a typing edit.
            if let Some(ip) = &inline_provider
                && matches!(follow_kind, 1 | 2)
            {
                let cur = state.peek();
                let at = cur.primary().head;
                let items: Vec<String> = ip(&cur.text(), at)
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect();
                inline.set((!items.is_empty()).then_some(InlineGhost { at, items, idx: 0 }));
            }
            // Signature help: trigger characters open it; while open, edits/moves retrigger.
            if is_escape {
                lsp_k.close_signature();
            } else {
                lsp_k.signature_after_key(typed_char.as_deref());
            }
            // Format on type: the service's trigger characters (VS Code formatOnType).
            if format_on_type
                && !read_only
                && let Some(t) = typed_char.as_deref()
            {
                lsp_k.format_on_type(t);
            }
            true
        };
        // Every key runs with its edits recorded, so a live snippet session can map its tab
        // stops through them (and end when the caret leaves the snippet).
        let handle = Rc::new(move |k: KeyInput, via_binding: bool| -> bool {
            if snippet.peek().is_none() {
                return inner(k, via_binding);
            }
            let (handled, log) = crate::commands::record(|| inner(k, via_binding));
            crate::snippet::after_key(state, snippet, &log);
            handled
        });
        {
            let h = handle.clone();
            focus.register_code_editor_bubbling(Rc::new(move |k: KeyInput| h(k, false)));
            // Opt-ins for form-field editors (Gravel's expression fields): a Tab stop, and Tab leaves.
            if p.tab_stop {
                focus.join_focus_order();
            }
            if p.tab_moves_focus {
                focus.set_wants_tab(false);
            }
        }
        *builtin_run.borrow_mut() = Some(handle.clone());
        // Host-added chords for built-ins (`Keymap::bind`), active only while focused.
        for (chord, cmd) in p.keymap.bindings.iter().cloned() {
            let h = handle.clone();
            create_shortcut_if(&chord, move || focus.is_focused() && h(cmd.key(), true));
        }
    }

    // Extension event hooks (on_change / on_selection). The signal + effect are created
    // UNCONDITIONALLY (they no-op with no hooks) so toggling the extension set never churns
    // this component's hook order.
    let hook_exts = p.extensions.clone();
    let prev = create_signal(state.peek().text());
    create_effect(move || {
        let st = state.get();
        let text = st.text();
        let snap = Snapshot::of(&text, &st.selection);
        let changed = *prev.peek() != text;
        for e in &hook_exts {
            if changed && let Some(f) = &e.on_change {
                f(&snap);
            }
            if let Some(f) = &e.on_selection {
                f(&snap);
            }
        }
        if changed {
            prev.set(text);
        }
    });

    // Extension focus hook (unconditional, gated inside).
    let focus_exts = p.extensions.clone();
    create_effect(move || {
        let has = focus.is_focused();
        for e in &focus_exts {
            if let Some(f) = &e.on_focus {
                f(has);
            }
        }
    });

    // Extension keymap: bind each extension keybinding to its command while the editor is
    // focused (declined otherwise, so it falls through to other handlers / page scroll).
    for kb in p.extensions.iter().flat_map(|e| e.keys.iter()).cloned() {
        let key_exts = p.extensions.clone();
        create_shortcut_if(&kb.chord, move || {
            if !focus.is_focused() {
                return false;
            }
            let ctx = crate::extensions::EditContext {
                state,
                history,
                code,
                goal,
            };
            crate::extensions::run_command_by_id(&key_exts, &kb.command, &ctx);
            true
        });
    }

    // ---- host controller (EditorController) ----
    // Requests are applied HERE, in render (not in an effect): effects flush before the
    // reconciler runs, so an effect would let the OLD editor consume an "open at line" that
    // the host queued in the same handler that switched documents.
    let ctrl = p.controller;
    // Mirror the primary caret into the controller (unconditional hook; no-op without one).
    create_effect(move || {
        let st = state.get();
        let Some(c) = ctrl else { return };
        let text = st.text();
        let head = st.primary().head;
        let pos = (line_of(&text, head), col_of(&text, head));
        if c.cursor.peek() != pos {
            c.cursor.set(pos);
        }
        let v = crate::geometry::vcol_of(&text, head, tab_size);
        if c.visual_col.peek() != v {
            c.visual_col.set(v);
        }
    });
    if let Some(c) = ctrl {
        let reqs = c.requests.get();
        if !reqs.is_empty() {
            c.requests.set(Vec::new());
            let line_px = (p.fs + zoom.peek()).max(6.0) * p.lh;
            for r in reqs {
                let cur = state.peek();
                let text = cur.text();
                let at = |(l, col): (usize, usize)| byte_at(&text, l, col);
                let sel = match r {
                    crate::controller::Request::Cursor(l, col) => {
                        Some(Selections::single(Selection::caret(at((l, col)))))
                    }
                    crate::controller::Request::Select(a, h) => {
                        Some(Selections::single(Selection::range(at(a), at(h))))
                    }
                    crate::controller::Request::SelectMany(v) => Some(Selections::new(
                        v.into_iter()
                            .map(|(a, h)| Selection::range(at(a), at(h)))
                            .collect(),
                        0,
                    )),
                    crate::controller::Request::ScrollTo(line)
                    | crate::controller::Request::Reveal(line) => {
                        let center = matches!(r, crate::controller::Request::Reveal(_));
                        let li = line_cache.peek().borrow_mut().sync(&text);
                        let line = line.min(li.line_count().saturating_sub(1));
                        let wc = wrap_hold.peek().get();
                        let (gaps, hid) = rows_hold.peek().borrow().clone();
                        let row = if wc == 0
                            && folds.peek().is_empty()
                            && gaps.is_empty()
                            && hid.is_empty()
                        {
                            line
                        } else {
                            crate::fold::DisplayMap::for_index_hidden(
                                &li,
                                &folds.peek(),
                                wc,
                                if gaps.len() == li.line_count() {
                                    &gaps
                                } else {
                                    &[]
                                },
                                Default::default(),
                                &hid,
                            )
                            .place(line, 0)
                            .0
                        };
                        let y = 10.0 + row as f64 * line_px;
                        if center {
                            // VS Code's revealRangeInCenterIfOutsideViewport: a line already
                            // in view stays put; otherwise it lands mid-viewport.
                            let top = scroll_top.peek();
                            let vh = p.height.unwrap_or(0.0);
                            if vh > 0.0 && (y < top || y + line_px > top + vh) {
                                vscroll.to((y + line_px / 2.0 - vh / 2.0).max(0.0), scroll_top);
                            }
                        } else {
                            vscroll.to((y - line_px).max(0.0), scroll_top);
                        }
                        None
                    }
                    crate::controller::Request::Focus => {
                        focus.request_focus();
                        None
                    }
                    crate::controller::Request::Run(cmd) => {
                        commands::run(cmd, &cmd_env);
                        None
                    }
                    crate::controller::Request::Builtin(b) => {
                        let run = builtin_run.borrow().clone();
                        if let Some(run) = run {
                            run(b.key(), true);
                        }
                        None
                    }
                    crate::controller::Request::FormatForSave(t) => {
                        let ready = c.save_ready;
                        cmd_env
                            .lsp
                            .format_document_then(Box::new(move || ready.set(t)));
                        None
                    }
                    crate::controller::Request::ApplyEdits(edits) => {
                        cmd_env.lsp.apply_text_edits(&edits);
                        None
                    }
                    crate::controller::Request::Refresh(what) => {
                        cmd_env.lsp.refresh(what);
                        None
                    }
                    crate::controller::Request::InsertSnippet(body) => {
                        let sel = cur.primary();
                        // `\t` is one indent unit (as for completion snippets).
                        let body = body.replace('\t', &cfg.tab);
                        crate::snippet::insert(
                            state,
                            history,
                            code,
                            snippet,
                            sel.min(),
                            sel.max(),
                            &body,
                            Vec::new(),
                            &crate::snippet::InsertOpts {
                                uri: &p.document_uri,
                                line_comment: cfg.line_comment.as_deref(),
                                adjust_indent: true,
                            },
                        );
                        None
                    }
                };
                if let Some(sel) = sel {
                    let head = sel.primary().head;
                    state.set(EditorState {
                        doc: cur.doc.clone(),
                        selection: sel,
                    });
                    history.peek().borrow_mut().break_group();
                    goal.set(crate::geometry::vcol_of(&text, head, tab_size));
                }
            }
        }
    }

    // ---- read model ----
    let st = state.get();
    let src = st.text();
    let fs = eff_fs;
    let lh = p.lh;
    let line_px = fs * lh;
    // Letter spacing widens every cell; fold it into the advance so caret/click/selection math
    // stays exact and matches the rendered text (which gets the same letter_spacing).
    let advance = fs * p.advance_ratio + p.letter_spacing;
    let pad_l = 14.0;
    let theme = &p.theme;
    // Code lenses: a row above their line (line 0's lens widens the top padding).
    let host_lenses: Vec<crate::extensions::HostCodeLens> =
        if p.extensions.iter().any(|e| e.lenses.is_some()) {
            let snap = Snapshot::of(&src, &st.selection);
            p.extensions
                .iter()
                .filter_map(|e| e.lenses.as_ref())
                .flat_map(|f| f(&snap))
                .collect()
        } else {
            Vec::new()
        };
    let lens_ctx = crate::extensions::EditContext {
        state,
        history,
        code,
        goal,
    };
    let mut lens_rows = lsp_ctl.lens_rows(theme, fs, &src, host_lenses, lens_ctx);
    let top_lens = match lens_rows.first() {
        Some((0, _)) => Some(lens_rows.remove(0).1),
        _ => None,
    };
    let pad_t = 10.0 + if top_lens.is_some() { line_px } else { 0.0 };

    // All cursors/selections; the primary drives the current-line band + status line.
    let sels = st.selection.clamped(&st.doc);
    let primary = sels.primary();
    let (pcc, has_primary_sel) = (primary.head, !primary.is_empty());
    // Incremental parse (tree-sitter languages) BEFORE the line index, so syntax-derived
    // fold regions apply to this frame. Fold ranges walk the tree, so they are recomputed
    // only when the parse changed, and only up to SYNTAX_FOLD_MAX_BYTES (~20k lines;
    // indentation folding beyond that keeps huge files cheap).
    const SYNTAX_FOLD_MAX_BYTES: usize = 800_000;
    // VS Code `editor.maxTokenizationLineLength`: a document with a line longer than this
    // (minified code, data dumps) is not parsed; visible lines are tokenized one by one and
    // the over-long lines render as plain text — so typing on them stays cheap.
    const MAX_TOKENIZATION_LINE_LENGTH: usize = 20_000;
    let too_long =
        line_cache.peek().borrow_mut().sync(&src).max_cols() > MAX_TOKENIZATION_LINE_LENGTH;
    let syntax_regions: Option<Rc<Vec<(usize, usize)>>> =
        p.language.as_ref().filter(|_| !too_long).and_then(|l| {
            let cell = syntax.peek();
            let mut slot = cell.borrow_mut();
            let name = l.name().to_string();
            if slot.as_ref().is_none_or(|(n, _)| *n != name) {
                *slot = l.session().map(|s| (name, s));
            }
            let (_, sess) = slot.as_mut()?;
            sess.update(&src);
            if !p.folding || src.len() > SYNTAX_FOLD_MAX_BYTES {
                return None;
            }
            let fc = syntax_folds.peek();
            let mut fc = fc.borrow_mut();
            if fc.1.is_none() || fc.0 != sess.structure_version() {
                let r = sess.fold_ranges();
                *fc = (sess.structure_version(), Some(Rc::new(r)));
            }
            fc.1.clone().filter(|r| !r.is_empty())
        });
    // Language-configuration `folding.markers` regions join the syntax (or indentation)
    // regions; a marker region replaces another region with the same head.
    let syntax_regions = match &p.lang_cfg {
        Some(lc)
            if p.folding
                && lc.cfg.folding_markers.is_some()
                && src.len() <= SYNTAX_FOLD_MAX_BYTES =>
        {
            let cell = marker_folds.peek();
            let mut mc = cell.borrow_mut();
            let base_id = syntax_regions
                .as_ref()
                .map_or(0, |r| Rc::as_ptr(r) as usize);
            if mc.0 != src.as_str() || mc.1 != base_id || mc.2.is_none() {
                let marks = lc.marker_regions(&src);
                let mut merged: Vec<(usize, usize)> = match &syntax_regions {
                    Some(r) => r.to_vec(),
                    None => crate::lines::regions_of(&src),
                };
                merged.retain(|x| !marks.iter().any(|m| m.0 == x.0));
                merged.extend(marks);
                merged.sort_unstable();
                mc.0.clear();
                mc.0.push_str(&src);
                mc.1 = base_id;
                mc.2 = Some(Rc::new(merged));
            }
            mc.2.clone()
        }
        _ => syntax_regions,
    };
    let li = {
        let cell = line_cache.peek();
        let mut lc = cell.borrow_mut();
        lc.set_folding(p.folding);
        lc.sync(&src);
        lc.set_syntax_regions(syntax_regions.as_ref());
        let li = lc.sync(&src);
        // Line-anchored state follows edits that add/remove lines (VS Code keeps folds and
        // breakpoints on their text): shift folded heads (dropped when their line is
        // deleted) and breakpoints (collapsed onto the edit line).
        let shifts = lc.take_shifts();
        if !shifts.is_empty() {
            let map = |set: &std::collections::BTreeSet<usize>, keep: bool| {
                set.iter()
                    .filter_map(|&x| {
                        shifts
                            .iter()
                            .try_fold(x, |x, &sh| crate::lines::shift_line(x, sh, keep))
                    })
                    .collect::<std::collections::BTreeSet<usize>>()
            };
            let f = folds.peek();
            if !f.is_empty() {
                let nf = map(&f, false);
                if nf != f {
                    folds.set(nf);
                }
            }
            if let Some(bp) = p.breakpoints {
                let b = bp.peek();
                let nb = map(&b, true);
                if nb != b {
                    bp.set(nb);
                }
            }
            if let Some(bm) = p.breakpoint_marks {
                let b = bm.peek();
                if !b.is_empty() {
                    // Shift each mark; marks collapsing onto one line keep the first.
                    let mut nb = std::collections::BTreeMap::new();
                    for (&x, m) in &b {
                        if let Some(l) = shifts
                            .iter()
                            .try_fold(x, |x, &sh| crate::lines::shift_line(x, sh, true))
                        {
                            nb.entry(l).or_insert_with(|| m.clone());
                        }
                    }
                    if nb != b {
                        bm.set(nb);
                    }
                }
            }
        }
        li
    };
    let cl = li.line_of(&src, pcc);
    let cc = li.col_of(&src, pcc);
    let line_count = li.line_count();
    // ---- diagnostics: merged, resolved to bytes; counts published for the host ----
    let diags = Rc::new(lsp_ctl.diagnostics(&src, true));
    if let Some(sig) = p.problem_counts {
        let c = lsp::counts(&diags);
        if sig.peek() != c {
            sig.set(c);
        }
    }

    // Inline diff against the base (added lines + removed markers), recomputed reactively.
    let line_diff = p.diff_base.map(|base| {
        Rc::new(crate::diff::diff_lines_ws(
            &base.get(),
            &src,
            p.diff_ignore_ws,
        ))
    });

    // ---- folding + soft wrap: buffer-line ↔ visual-row map ----
    // The whole view renders in VISUAL-ROW space (folded lines collapse, wrapped lines split).
    // Reading `folds` re-renders on fold/unfold. Soft wrap needs the measured content width; it
    // settles one frame after mount (use_bounds is a tracked signal), and is 0 until then.
    let bounds = use_bounds();
    // The host gutter column (blame annotations): read here, so toggling it re-renders.
    let host_col: Option<Rc<crate::annotations::GutterAnnotations>> =
        p.gutter_annotations.and_then(|s| s.get()).map(Rc::new);
    let host_col_w = host_col.as_ref().map_or(0.0, |c| c.width);
    let gutter_w_est = if p.gutter {
        line_count.to_string().len().max(2) as f64 * advance
            + 22.0
            + 14.0
            + gutter::glyph_margin_w(p, line_px)
            + host_col_w
    } else {
        0.0
    };
    let wrap_cols =
        if wrap_override.get().unwrap_or(p.soft_wrap) && p.height.is_some() && bounds.width() > 1.0
        {
            // The wrap width is the text area: the viewport minus the gutter, the side panels and
            // the vertical scrollbar's strip (text never runs under the bar).
            // (The overview ruler is drawn inside the bar.)
            let side = if p.scrollbars { scrollbar::SIZE } else { 0.0 }
                + if p.minimap { 84.0 } else { 0.0 };
            (((bounds.width() - gutter_w_est - side - pad_l * 2.0) / advance).floor() as isize)
                .max(8) as usize
        } else {
            0
        };
    // A side-by-side diff with soft wrap: both sides wrap at the narrower width, so a line
    // shared by both wraps alike and the filler rows can align the rest.
    let wrap_cols = match p.diff_wrap_link {
        Some((link, side)) if wrap_cols > 0 => {
            if link.peek()[side] != wrap_cols {
                link.update(|l| l[side] = wrap_cols);
            }
            let r = match link.get()[1 - side] {
                0 => wrap_cols,
                other => wrap_cols.min(other),
            };
            r
        }
        _ => wrap_cols,
    };
    // Extension block widgets (full-width widgets on reserved rows below a line). Collect them
    // and the per-line gap-row counts BEFORE the map so it can reserve the space.
    let block_snap = Snapshot::of(&src, &sels);
    // Extension decorations + gutter markers, recomputed from the current snapshot each
    // render (here, before the display map: injected before / after text reserves columns).
    let (ext_decos_early, ext_gutter_marks): (Vec<Decoration>, Vec<GutterMark>) =
        if p.extensions.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let decos: Vec<Decoration> = p
                .extensions
                .iter()
                .filter_map(|e| e.decorations.as_ref())
                .flat_map(|f| f(&block_snap))
                .map(|mut d| {
                    let n = src.len();
                    d.range = (d.range.0.min(n), d.range.1.min(n).max(d.range.0.min(n)));
                    d
                })
                .collect();
            let marks = p
                .extensions
                .iter()
                .filter_map(|e| e.gutter.as_ref())
                .flat_map(|f| f(&block_snap))
                .collect();
            (decos, marks)
        };
    // Decoration hover messages for the hover (range, markdown).
    lsp_ctl.set_decoration_hovers(
        ext_decos_early
            .iter()
            .filter_map(|d| d.hover.clone().map(|h| (d.range, h)))
            .collect(),
    );
    let mut block_widgets: Vec<crate::extensions::BlockWidget> = p
        .extensions
        .iter()
        .filter_map(|e| e.block.as_ref())
        .flat_map(|f| f(&block_snap))
        .filter(|b| b.line < line_count)
        .collect();
    // Ghost text: the inline suggestion (or the completion preview) at the caret. The first
    // line overlays at the caret; further lines reserve rows below (a block widget).
    let ghost_text: Option<String> = match (inline.get(), completion.get()) {
        (Some(g), None) if g.at == primary.head => g.items.get(g.idx).cloned(),
        (_, Some(sess)) if p.suggest_preview => sess.items.get(sess.selected).and_then(|it| {
            let typed = &src[sess.anchor.min(primary.head)..primary.head];
            it.new_text()
                .strip_prefix(typed)
                .filter(|rest| !rest.is_empty() && !rest.contains('$'))
                .map(str::to_string)
        }),
        _ => None,
    };
    if let Some(g) = &ghost_text {
        let extra: Vec<&str> = g.split('\n').skip(1).collect();
        if !extra.is_empty() {
            let caret_line = li.line_of(&src, primary.head);
            let lines: Vec<AnyWidget> = extra
                .iter()
                .map(|l| {
                    text(l.to_string())
                        .size(eff_fs as f32)
                        .line_height(p.lh as f32)
                        .font_family(p.font_family.clone())
                        .color(p.theme.ghost_text)
                        .into_widget()
                })
                .collect();
            block_widgets.push(crate::extensions::BlockWidget {
                line: caret_line,
                height: extra.len() as f64 * eff_fs * p.lh,
                widget: column(lines)
                    .main_axis_size(MainAxisSize::Min)
                    .into_widget(),
            });
        }
    }
    // The diff view's gutter hunk buttons (Stage / Revert / Unstage Change): resolved
    // against the hunks at click time.
    let hunk_run: Option<HunkRun> = match p.diff_base {
        Some(base) if !p.diff_hunk_actions.is_empty() => {
            let actions = Rc::new(p.diff_hunk_actions.clone());
            let ws = p.diff_ignore_ws;
            Some(Rc::new(move |hi: usize, ai: usize| {
                let text = state.peek().text();
                let base_text = base.peek();
                let d = crate::diff::diff_lines_ws(&base_text, &text, ws);
                let (Some(h), Some(a)) = (d.hunks.get(hi), actions.get(ai)) else {
                    return;
                };
                match &a.run {
                    crate::config::DiffHunkRun::Revert => {
                        let (from, to, ins) = crate::diff::revert_hunk(&base_text, &text, h);
                        dispatch(
                            state,
                            history,
                            code,
                            Transaction::change_and_select(
                                ChangeSet::replace(from, to, ins),
                                Selections::single(Selection::caret(from.min(text.len()))),
                            ),
                            Coalesce::Never,
                        );
                    }
                    crate::config::DiffHunkRun::Host(f) => {
                        let cur: String = text
                            .split('\n')
                            .skip(h.cur.start)
                            .take(h.cur.len())
                            .collect::<Vec<_>>()
                            .join("\n");
                        f(h, &cur);
                    }
                }
            }) as HunkRun)
        }
        _ => None,
    };
    // The change peek (gutter change-bar click) is an internal block widget.
    if let (Some(d), Some(base)) = (line_diff.as_ref(), p.diff_base) {
        let cx = peek::PeekCtx {
            peek: change_peek,
            state,
            history,
            code,
            base,
            on_stage: p.on_stage_hunk.clone(),
            theme: &p.theme,
            fs: eff_fs,
            line_px: eff_fs * p.lh,
            font_family: &p.font_family,
        };
        if let Some(b) = peek::block(&cx, d, &src)
            && b.line < line_count
        {
            block_widgets.push(b);
        }
    }
    // The language-service peek (definitions / references) is an internal block widget.
    if let Some(b) = lsp_ctl.peek_block(&p.theme, eff_fs, eff_fs * p.lh, &p.font_family)
        && b.line < line_count
    {
        block_widgets.push(b);
    }
    // Code lenses above their line = a row below the previous line.
    for (line, w) in lens_rows {
        if line < line_count {
            block_widgets.push(crate::extensions::BlockWidget {
                line: line - 1,
                height: line_px,
                widget: w,
            });
        }
    }
    // The call / type hierarchy peek.
    if let Some(b) = lsp_ctl.hier_block(&p.theme, eff_fs * p.lh)
        && b.line < line_count
    {
        block_widgets.push(b);
    }
    // The problem peek (F8 / Shift+F8) below the problem's line.
    if let Some(b) = lsp_ctl.problem_block(&p.theme, eff_fs, eff_fs * p.lh, &src, &diags)
        && b.line < line_count
    {
        block_widgets.push(b);
    }
    // Diff editor (side-by-side / inline): word highlights, removed rows, filler rows.
    let diff_parts = diffview::parts(p, &src, eff_fs, line_px, wrap_cols);
    let diff_hidden: Vec<(usize, usize)> = diff_parts
        .hidden
        .iter()
        .copied()
        .filter(|&(a, _)| a < line_count)
        .map(|(a, b)| (a, b.min(line_count - 1)))
        .collect();
    block_widgets.extend(
        diff_parts
            .blocks
            .into_iter()
            .filter(|b| b.line < line_count),
    );
    let mut block_gaps = Vec::new();
    if !block_widgets.is_empty() {
        block_gaps = vec![0usize; line_count];
        for b in &block_widgets {
            // (A hair under a whole row stays that row: `n * line_px / line_px` can land
            // a rounding error above `n`.)
            block_gaps[b.line] += (b.height / line_px - 1e-6).ceil().max(1.0) as usize;
        }
    }
    // Inlay hints reserve columns in the display map (host hints + language-service hints).
    let injected = Rc::new(extensions::injected_texts(&ext_decos_early));
    let inlay_slots = Rc::new({
        let props = p.inlay_hints.map(|s| s.get()).unwrap_or_default();
        let lsp_hints = if lsp_ctl.inlays_on() {
            lsp_ctl.h.inlays.get()
        } else {
            Rc::new(Vec::new())
        };
        inlay::slots(&src, &li, &props, &lsp_hints, &injected)
    });
    inlay_hold.peek().replace(inlay_slots.map.clone());
    let disp = std::rc::Rc::new(crate::fold::DisplayMap::for_index_hidden(
        &li,
        &folds.get(),
        wrap_cols,
        &block_gaps,
        inlay_slots.map.clone(),
        &diff_hidden,
    ));
    rows_hold
        .peek()
        .replace((Rc::new(block_gaps.clone()), Rc::new(diff_hidden.clone())));
    let display_rows = disp.rows();
    let content_h = display_rows as f64 * line_px + pad_t * 2.0;
    wrap_hold.peek().set(wrap_cols); // publish to the autoscroll effect
    metrics_hold.peek().set((line_px, advance, content_h));
    let focused = focus.is_focused();

    pad_hold.peek().set(pad_t);
    // The editor component's own window is the whole document: everything scroll-dependent
    // (the visible rows, gutter numbers, sticky headers, minimap, scrollbar) is a `slice`
    // keyed by the scroll memos (`win_q`, `top_row`), so scrolling never re-renders this.
    let (first_line, last_line) = (0usize, line_count.saturating_sub(1));

    // Pointer → byte, fold/wrap-aware: the y maps to a VISUAL row, then to its buffer line +
    // column span. When nothing is folded or wrapped this is the plain identity mapping (fast
    // path). Copy closure (captures only signals + f64s), reused by every pointer handler.
    let p2b = move |text: &str, pos: Offset| -> usize {
        let row = (((pos.y - pad_t) / line_px).floor().max(0.0)) as usize;
        let xcol = (((pos.x - pad_l) / advance).round().max(0.0)) as usize;
        let nlines = text.split('\n').count().max(1);
        let fset = folds.peek();
        let inl = inlay_hold.peek().borrow().clone();
        let (gaps, hid) = rows_hold.peek().borrow().clone();
        let li = line_cache.peek().borrow_mut().sync(text);
        if wrap_cols == 0
            && fset.is_empty()
            && inl.is_empty()
            && gaps.is_empty()
            && hid.is_empty()
            && !li.has_tabs()
        {
            return byte_at(text, row.min(nlines - 1), xcol);
        }
        let gaps: &[usize] = if gaps.len() == li.line_count() {
            &gaps
        } else {
            &[]
        };
        let map = crate::fold::DisplayMap::for_index_hidden(&li, &fset, wrap_cols, gaps, inl, &hid);
        let xf = ((pos.x - pad_l) / advance).max(0.0);
        let (line, col) = map.hit(row, xf, |l| li.char_lens().get(l).copied().unwrap_or(0));
        byte_at(text, line, col)
    };

    // ---- caret blink ----
    // A 0.5s phase that ticks ONLY while focused, reset to solid on any edit or caret move
    // (the effect below), so the caret is steady while you work.
    // `blink` (the default on/off) is a 500 ms timer (Flutter's caret half-period): the
    // shell sleeps between toggles. Only the shaped styles (smooth/phase/expand) need a
    // per-frame phase, so only they run the loop; `solid` runs neither.
    use crate::config::CursorBlinking as CB;
    let shaped = matches!(p.cursor_blinking, CB::Smooth | CB::Phase | CB::Expand);
    let blink_loop = create_loop_while(focused && shaped, 0.5);
    let blink = create_blink(focused && p.cursor_blinking == CB::Blink, 0.5);
    create_effect(move || {
        let _ = state.get();
        blink_stamp.set(blink_loop.peek());
        blink.restart();
    });
    // The blink phase is read only by the caret slice (`caret_view`), never here.

    // ---- autoscroll ----
    // Keep the primary caret in view on every edit/move (only when a fixed height makes the
    // editor a scroll viewport). `scroll_top` (the signal the scroll view feeds) is the
    // source of truth; we set it optimistically so the virtualized window follows now, then
    // command the scroll view to match. Only moves when the caret is off-screen.
    let vscroll_a = vscroll.clone();
    let hscroll_a = hscroll.clone();
    if let Some(vh) = p.height {
        create_effect(move || {
            let st = state.get();
            // Live metrics (font zoom changes them after this effect was created).
            let (line_px, advance, content_h) = metrics_hold.peek().get();
            let text = st.text();
            let head = st.primary().head;
            let li = line_cache.peek().borrow_mut().sync(&text);
            let line = li.line_of(&text, head);
            let col = li.col_of(&text, head);
            // The caret's DISPLAY row (fold/wrap-aware), so autoscroll targets the right place.
            let wc = wrap_hold.peek().get();
            let inl = inlay_hold.peek().borrow().clone();
            let (gaps, hid) = rows_hold.peek().borrow().clone();
            let (drow, xcol) = if wc == 0
                && folds.peek().is_empty()
                && inl.is_empty()
                && gaps.is_empty()
                && hid.is_empty()
                && !li.has_tabs()
            {
                (line, col)
            } else {
                let gaps: &[usize] = if gaps.len() == li.line_count() {
                    &gaps
                } else {
                    &[]
                };
                crate::fold::DisplayMap::for_index_hidden(&li, &folds.peek(), wc, gaps, inl, &hid)
                    .place(line, col)
            };
            let top = pad_t + drow as f64 * line_px;
            let bottom = top + line_px;
            let cur = scroll_top.peek();
            let margin = line_px;
            let target = if top < cur + margin {
                Some((top - margin).max(0.0))
            } else if bottom > cur + vh - margin {
                Some((bottom - vh + margin).max(0.0))
            } else {
                None
            };
            if let Some(t) = target {
                vscroll_a.to(t.min((content_h - vh).max(0.0)), scroll_top);
            }
            let x = pad_l + xcol as f64 * advance;
            hscroll_a.ensure_visible(x, x + advance, advance * 4.0);
        });
    }

    // ---- the visible window's tokens (+ long-line clip), per window ----
    // Called by the slices (visible rows, sticky headers, minimap) with their window; the
    // result is cached per (window, highlight tick, semantic tokens) so slices sharing a
    // window share the work. Built once per editor render (a new document = a new cache).
    let src_rc: Rc<String> = Rc::new(src.clone());
    let win_tokens: Rc<dyn Fn(usize, usize) -> (Option<(usize, usize)>, Rc<Vec<Token>>)> = {
        let (src_rc, li_rc, prc, lsp_ctl) =
            (src_rc.clone(), li.clone(), prc.clone(), lsp_ctl.clone());
        let hscroll_t = hscroll.clone();
        let disp = disp.clone();
        let bounds_w = bounds.width();
        let brackets = cfg.brackets.clone();
        // Survives re-renders (a host re-render or a non-text change hits it); the text is
        // part of the key.
        let cache = win_tok_cache.peek();
        Rc::new(move |first_line: usize, last_line: usize| {
            let t0 = std::time::Instant::now();
            let src: &String = &src_rc;
            let li: &crate::lines::LineIndex = &li_rc;
            let p: &Props = &prc;
            let cfg_brackets = &brackets;
            // ---- long lines: horizontal virtualization ----
            // When a visible line is longer than LONG_LINE columns (minified files) and soft wrap is
            // off, only a column window around the horizontal scroll position (and the caret) is
            // tokenized and rendered, so per-frame cost doesn't grow with the line length.
            const LONG_LINE: usize = 4000;
            let hclip: Option<(usize, usize)> = if wrap_cols == 0
                && (first_line..=last_line)
                    .any(|l| li.char_lens().get(l).copied().unwrap_or(0) > LONG_LINE)
            {
                let view_cols = ((bounds_w.max(800.0)) / advance).ceil() as usize;
                let margin = 128usize;
                let sl_col = ((scroll_left.get().max(hscroll_t.offset()) - pad_l) / advance)
                    .max(0.0) as usize;
                let mut c0 = sl_col.saturating_sub(margin);
                let mut c1 = sl_col + view_cols + margin;
                if cc < c0 || cc >= c1 {
                    // The caret moved off the scrolled window (autoscroll lands next frame).
                    c0 = cc.saturating_sub(view_cols + margin);
                    c1 = cc + margin;
                }
                Some((c0, c1))
            } else {
                None
            };
            // Byte ranges of the visible text: one span for the window, or per-line column-clipped
            // spans in long-line mode.
            let vis_ranges: Vec<(usize, usize)> = match hclip {
                None => vec![(
                    li.line_start_of(first_line),
                    line_end(&src, li.line_start_of(last_line)),
                )],
                Some((c0, c1)) => (first_line..=last_line)
                    .filter(|&l| !disp.is_hidden(l))
                    .map(|l| {
                        let len = li.char_lens().get(l).copied().unwrap_or(0);
                        (
                            li.byte_at(&src, l, c0.min(len)),
                            li.byte_at(&src, l, c1.min(len)),
                        )
                    })
                    .collect(),
            };
            let lsp_sem = lsp_ctl.semantic_for(src);
            let key = (
                first_line,
                last_line,
                hclip,
                highlight_tick.get(),
                lsp_sem.as_ref().map_or(0, |r| Rc::as_ptr(r) as usize),
            );
            let lang = p.language.as_ref().map(|l| l.name().to_string());
            if let Some((_, _, _, t)) = cache.borrow().iter().find(|(k, text, lg, _)| {
                *k == key
                    && *lg == lang
                    && (Rc::ptr_eq(text, &src_rc) || text.as_str() == src.as_str())
            }) {
                return (hclip, t.clone());
            }
            // ---- tokens (cached lexical + semantic overlay) ----
            // Large-file mode: past a line threshold, tokenize ONLY the visible window (lazily, each
            // render) and rebase to absolute offsets, instead of the whole document — so a 100k-line
            // file re-highlights in screenful-sized work per edit/scroll. Tradeoff: a multi-line
            // construct (string/comment) that opens above the window may mis-color at the top edge.
            const LARGE_FILE_LINES: usize = 5000;
            // Incremental parser path (tree-sitter): one session per editor, re-parsed incrementally
            // on change and queried for the visible window (plus a margin) only.
            let session_tokens: Option<Rc<Vec<Token>>> =
                p.language.as_ref().filter(|_| !too_long).and_then(|l| {
                    let cell = syntax.peek();
                    let mut slot = cell.borrow_mut();
                    let name = l.name().to_string();
                    if slot.as_ref().is_none_or(|(n, _)| *n != name) {
                        *slot = l.session().map(|s| (name, s));
                    }
                    let (_, sess) = slot.as_mut()?;
                    if hclip.is_some() {
                        let mut v = Vec::new();
                        for &(a, b) in &vis_ranges {
                            if b > a {
                                v.extend(sess.highlight_range(&src, a..b));
                            }
                        }
                        schedule_highlight_continuation(sess.as_ref(), highlight_tick);
                        return Some(Rc::new(v));
                    }
                    // Highlight in fixed 64-line blocks, cached per parse (VS Code tokenizes a
                    // line once per version): scrolling re-queries only blocks it hasn't seen,
                    // where a fresh window ± margin query per scroll step cost ~10 ms.
                    const BLOCK: usize = 64;
                    sess.update(&src);
                    let ver = sess.version();
                    let cell = hl_blocks.peek();
                    let mut bc = cell.borrow_mut();
                    if bc.0.0 != ver || !Rc::ptr_eq(&bc.0.1, &src_rc) {
                        // An edit keeps the blocks wholly above its first changed byte (their
                        // offsets and highlighting stand); a new parse of the same text keeps
                        // none (the tree landed).
                        let old = bc.0.1.clone();
                        let keep_lines = if old.as_bytes() == src.as_bytes() {
                            if bc.0.0 == ver { usize::MAX } else { 0 }
                        } else if bc.0.0 == u64::MAX {
                            0
                        } else {
                            let at = old
                                .bytes()
                                .zip(src.bytes())
                                .take_while(|(a, b)| a == b)
                                .count();
                            li.line_of(&src, at.min(src.len()))
                        };
                        bc.1.retain(|&b, _| (b + 1) * BLOCK <= keep_lines);
                        bc.0 = (ver, src_rc.clone());
                    }
                    let last = line_count.saturating_sub(1);
                    // Blocks highlighted off-thread since the last window (same parse only).
                    for (b, t) in sess.take_prefetched() {
                        bc.1.entry(b).or_insert_with(|| Rc::new(t));
                    }
                    let block_range = |b: usize| {
                        let lo = li.line_start_of(b * BLOCK);
                        let hi = line_end(&src, li.line_start_of(((b + 1) * BLOCK - 1).min(last)));
                        lo..hi
                    };
                    let mut toks = Vec::new();
                    for b in first_line / BLOCK..=last_line.min(last) / BLOCK {
                        let block = match bc.1.get(&b) {
                            Some(t) => t.clone(),
                            None => {
                                let t = Rc::new(sess.highlight_range(&src, block_range(b)));
                                // An unfinished highlight (a parse still landing) isn't final.
                                if !sess.needs_more() {
                                    bc.1.insert(b, t.clone());
                                }
                                t
                            }
                        };
                        toks.extend(block.iter().cloned());
                    }
                    // Highlight the blocks around the window on a background thread, so a
                    // scroll revealing one finds it cached (a 64-line block costs ~2 ms: it
                    // was every p99 scroll frame).
                    if !sess.needs_more() {
                        let (b0, b1) = (first_line / BLOCK, last_line.min(last) / BLOCK);
                        let want: Vec<(usize, std::ops::Range<usize>)> = (b0.saturating_sub(2)
                            ..=(b1 + 3).min(last / BLOCK))
                            .filter(|b| !bc.1.contains_key(b))
                            .map(|b| (b, block_range(b)))
                            .collect();
                        sess.prefetch(&src, want);
                    }
                    schedule_highlight_continuation(sess.as_ref(), highlight_tick);
                    Some(Rc::new(toks))
                });
            // Subscribe this render to continuation ticks (see `highlight_tick`).
            let tokens: Rc<Vec<Token>> = if let Some(t) = session_tokens {
                t
            } else if too_long {
                // Line-by-line over the visible window, skipping the over-long lines.
                let mut toks = Vec::new();
                if let Some(l) = p.language.as_ref() {
                    for line in first_line..=last_line.min(line_count.saturating_sub(1)) {
                        if li.line_char_len(line) > MAX_TOKENIZATION_LINE_LENGTH {
                            continue;
                        }
                        let ls = li.line_start_of(line);
                        let le = line_end(&src, ls);
                        toks.extend(l.highlight(&src[ls..le]).into_iter().map(|t| Token {
                            start: t.start + ls,
                            ..t
                        }));
                    }
                }
                Rc::new(toks)
            } else if line_count > LARGE_FILE_LINES {
                let ls = li.line_start_of(first_line);
                let le = line_end(&src, li.line_start_of(last_line));
                let win = &src[ls..le];
                let toks: Vec<Token> = p
                    .language
                    .as_ref()
                    .map(|l| l.highlight(win))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|t| Token {
                        start: t.start + ls,
                        ..t
                    })
                    .collect();
                Rc::new(toks)
            } else {
                let cell = token_cache.peek();
                let mut c = cell.borrow_mut();
                if c.0 != *src {
                    let toks = Rc::new(
                        p.language
                            .as_ref()
                            .map(|l| l.highlight(&src))
                            .unwrap_or_default(),
                    );
                    *c = (src.clone(), toks);
                }
                c.1.clone()
            };
            // Semantic tokens: the language service's (full / delta / range), then any host-pushed
            // tokens (`CodeEditor::semantic_tokens`) on top.
            let tokens: Rc<Vec<Token>> = match lsp_sem {
                Some(sem) if !sem.is_empty() => Rc::new(merge_tokens(&tokens, &sem)),
                _ => tokens,
            };
            let tokens: Rc<Vec<Token>> = match p.semantic {
                Some(sig) => {
                    let sem = sig.get();
                    if sem.is_empty() {
                        tokens
                    } else {
                        Rc::new(merge_tokens(&tokens, &sem))
                    }
                }
                None => tokens,
            };
            // Bracket-pair colorization over the rendered window: depth at the window start comes
            // from a cached prefix scan (re-scanned only when the text above the window changes).
            let color_pairs: Vec<(char, char)> = match &p.lang_cfg {
                Some(c) if c.cfg.colorized_bracket_pairs.is_some() => c.colorized(),
                _ => cfg_brackets.clone(),
            };
            let tokens: Rc<Vec<Token>> = if p.bracket_pair_colorization {
                let lo = vis_ranges.first().map_or(0, |r| r.0);
                let cell = bracket_cache.peek();
                let mut c = cell.borrow_mut();
                let text_id = Rc::as_ptr(&src_rc) as usize;
                if c.0 != text_id || c.1 != color_pairs {
                    *c = (text_id, color_pairs.clone(), vec![(0, 0)]);
                }
                let at_cp = c.2.partition_point(|&(b, _)| b <= lo) - 1;
                let (cp, cp_depth) = c.2[at_cp];
                let mut depth =
                    crate::highlight::bracket_depth_from(cp_depth, &src[cp..lo], &color_pairs);
                if lo > cp {
                    c.2.insert(at_cp + 1, (lo, depth));
                    if c.2.len() > 256 {
                        c.2.remove(1);
                    }
                }
                let mut at = lo;
                let mut br = Vec::new();
                for &(a, b) in &vis_ranges {
                    if a > at {
                        // Skipped (clipped) text between ranges still nests.
                        depth =
                            crate::highlight::bracket_depth_from(depth, &src[at..a], &color_pairs);
                    }
                    let part =
                        crate::highlight::bracket_tokens(&src, a, b, depth, &color_pairs, &tokens);
                    depth = crate::highlight::bracket_depth_from(depth, &src[a..b], &color_pairs);
                    br.extend(part);
                    at = b;
                }
                Rc::new(crate::highlight::overlay_split(&tokens, &br))
            } else {
                tokens
            };

            {
                let mut c = cache.borrow_mut();
                // A new text invalidates every window; keep the 4 most recent otherwise.
                c.retain(|(_, text, _, _)| {
                    Rc::ptr_eq(text, &src_rc) || text.as_str() == src.as_str()
                });
                if c.len() >= 4 {
                    c.remove(0);
                }
                c.push((key, src_rc.clone(), lang, tokens.clone()));
            }
            crate::debug::record_slice("tokens", t0.elapsed().as_secs_f64() * 1e3);
            (hclip, tokens)
        })
    };

    // ---- extension contributions for this frame ----
    // Decorations + gutter markers are recomputed from the current snapshot each render.
    let mut ext_decos = ext_decos_early;
    ext_decos.extend(diff_parts.decos);
    // The call-stack lines (VS Code's stack frame highlights).
    if let Some(sf) = p.stack_frame_lines {
        for l in sf.get() {
            if l.line < line_count {
                let at = li.line_start_of(l.line);
                ext_decos.push(Decoration::line(
                    (at, at),
                    if l.top {
                        gutter::FRAME_TOP_BG
                    } else {
                        gutter::FRAME_OTHER_BG
                    },
                ));
            }
        }
    }
    // Overview-ruler marks of decorations that ask for one (merge conflicts), one per line
    // touched (capped so a huge range stays cheap).
    let ext_ruler: Vec<ruler::Mark> = ext_decos
        .iter()
        .filter_map(|d| d.style.overview_ruler.map(|c| (d.range, c)))
        .flat_map(|((a, b), c)| {
            let (l0, l1) = (
                li.line_of(&src, a.min(src.len())),
                li.line_of(&src, b.min(src.len())),
            );
            (l0..=l1.max(l0)).take(4000).map(move |l| (l, c, 4u8))
        })
        .collect();
    // Ctrl/Cmd+hover: underline the link or the symbol with a definition under the pointer
    // (the Ctrl+click target), as VS Code does.
    // (`hover_pos` is read only while Ctrl/Cmd is held: a plain pointer move must not
    // re-render the editor.)
    if (pebbles::core::keyboard::ctrl_held() || pebbles::core::keyboard::meta_held())
        && let Some(pos) = hover_pos.get()
    {
        let b = p2b(&src, pos);
        let ls = line_start(&src, b);
        let le = line_end(&src, ls);
        let link = crate::scan_text::find_links(&src[ls..le])
            .into_iter()
            .find(|&(a, z)| ls + a <= b && b <= ls + z)
            .map(|(a, z)| (ls + a, ls + z));
        let target = link.or_else(|| {
            lsp_ctl
                .h
                .link
                .get()
                .filter(|&(a, z)| a <= b && b <= z && z <= src.len())
        });
        if let Some(r) = target {
            ext_decos.push(Decoration::underline(r, theme.accent));
        }
    }

    // ---- the read-model the view builders share ----
    let fd = Rc::new(FrameData {
        p: prc.clone(),
        src: src_rc.clone(),
        li: li.clone(),
        sels: sels.clone(),
        pcc,
        has_primary_sel,
        cl,
        fs,
        lh,
        line_px,
        advance,
        pad_l,
        pad_t,
        line_count,
        content_h,
        focused,
        overtype: overtype.get(),
        linked_editing_active: p.linked_editing
            && p.language.as_ref().is_some_and(|l| {
                matches!(
                    l.name(),
                    "HTML" | "XML" | "TSX" | "JavaScript" | "Markdown" | "Vue" | "Svelte"
                )
            }),
        color_picker,
        focus,
        change_peek,
        hunk_run,
        highlight_word_matches: find.open.get() == 0,
        doc_highlights: lsp_ctl.h.highlights.get(),
        ext_gutter_marks: ext_gutter_marks.clone(),
        ext_gutter_icons: ext_decos
            .iter()
            .filter_map(|d| {
                d.gutter_icon
                    .clone()
                    .map(|g| (li.line_of(&src, d.range.0.min(src.len())), g))
            })
            .collect(),
        injected: injected.clone(),
        text_colors: ext_decos
            .iter()
            .filter_map(|d| d.style.color.map(|c| (d.range.0, d.range.1, c)))
            .filter(|(a, b, _)| b > a)
            .collect(),
        diags: diags.clone(),
        lsp: lsp_ctl.clone(),
        disp: disp.clone(),
        inlay_slots: inlay_slots.clone(),
        folds,
        diff: line_diff.clone(),
        snippet_stops: snippet
            .get()
            .map(|sn| {
                sn.stops
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != sn.current)
                    .flat_map(|(_, st)| st.ranges.iter().copied())
                    .collect()
            })
            .unwrap_or_default(),
    });
    // The component's own frame: the whole document, no tokens (it builds only the
    // caret-anchored pieces — popups, blocks, ghost text; the rows are the slices').
    let no_tokens: Vec<Token> = Vec::new();
    let frame = fd.frame(
        first_line,
        last_line,
        &no_tokens,
        None,
        CaretView::default(),
    );

    // Overlay layers on the monospace grid (current-line, rulers, guides, selection, bracket
    // match, text, whitespace, carets), plus the completion popup when open.
    // Find matches for the current query/options (only while the bar is open) — highlighted
    // below and driven by the find bar's navigation/replace actions.
    let search_matches: Vec<(usize, usize)> = if find.open.get() > 0 {
        // Read the option signals so a toggle re-runs the search.
        let (q, _, _, _, scope) = (
            find.query.get(),
            find.case.get(),
            find.word.get(),
            find.regex.get(),
            find.scope.get(),
        );
        if q.is_empty() {
            Vec::new()
        } else {
            crate::search::in_scope(crate::search::find_all(&src, &q, &find.options()), scope)
        }
    } else {
        Vec::new()
    };

    let ruler_matches = search_matches.clone();
    // Caret-anchored layers the component owns (the rows + carets are slices, below).
    let mut layers: Vec<AnyWidget> = Vec::new();
    if let Some(w) = top_lens {
        layers.push(
            Positioned::new(container().height(line_px).child(w))
                .left(pad_l)
                .right(0.0)
                .top(10.0)
                .into_widget(),
        );
    }
    // Interactive popups go to `popup_layer` (fixed slots above every grid layer), not
    // `layers`; see there.
    let mut picker_slot: Vec<AnyWidget> = Vec::new();
    decor::color_picker(&frame, &mut picker_slot, state, history, code, color_draft);
    let mut blocks: Vec<AnyWidget> = Vec::new();
    if let Some(g) = &ghost_text {
        let first = g.split('\n').next().unwrap_or("");
        let l = li.line_of(&src, primary.head);
        if !first.is_empty() && frame.line_visible(l) {
            let (x, y) = frame.xy(l, li.col_of(&src, primary.head));
            layers.push(
                Positioned::new(
                    text_rich(vec![
                        span(first.to_string())
                            .size(fs as f32)
                            .font_family(p.font_family.as_str())
                            .color(theme.ghost_text),
                    ])
                    .line_height(lh as f32),
                )
                .left(x)
                .top(y)
                .into_widget(),
            );
        }
    }
    // Extension block widgets: render each on its reserved gap rows below the line.
    if !block_widgets.is_empty() {
        let mut used: std::collections::HashMap<usize, f64> = std::collections::HashMap::new();
        for bw in block_widgets {
            if let Some(grow) = disp.gap_row_of(bw.line) {
                let off = used.entry(bw.line).or_insert(0.0);
                let y = frame.row_y(grow) + *off;
                *off += bw.height;
                blocks.push(
                    Positioned::new(popup_shield(
                        &frame,
                        container().height(bw.height).child(bw.widget),
                    ))
                    .left(pad_l)
                    .right(0.0)
                    .top(y)
                    .into_widget(),
                );
            }
        }
    }
    let mut completion_slot = None;
    match (
        completion.peek(),
        p.completion_overlay
            .then(|| overlay_origin.peek())
            .flatten(),
    ) {
        (Some(sess), Some((ox, oy))) => {
            let (w, x, y) = completion::popup_parts(&sess, &frame);
            // Flips above the caret line / shifts left when the list would pass the window edge.
            pebbles::widgets::show_passive_flip(w, ox + x, oy + y, oy + y - 2.0 - frame.line_px);
            overlay_shown.set(true);
        }
        (Some(sess), None) => completion_slot = Some(completion::popup(&sess, &frame)),
        (None, _) => {
            if overlay_shown.peek() {
                pebbles::widgets::hide_passive();
                overlay_shown.set(false);
            }
        }
    }
    // Hover (service-driven, shown after the pointer dwells or by Ctrl+K Ctrl+I).
    let hover_slot = lsp_ctl.hover_layer(&frame);
    // The inline rename box (F2).
    let rename_slot = lsp_ctl.rename_layer(&frame);
    // Signature help: a panel just above the caret line while typing a call.
    let sig_slot = lsp_ctl.sig_layer(&frame);
    // IME composition: the in-progress preedit text, tinted + underlined at the caret.
    let pre = preedit.get();
    if !pre.is_empty() {
        let (x, y) = frame.xy(cl, cc);
        let w = (pre.chars().count() as f64 * advance).max(2.0);
        layers.push(
            Positioned::new(
                container()
                    .width(w)
                    .height(line_px)
                    .decoration(BoxDecoration::new().color(theme.selection)),
            )
            .left(x)
            .top(y)
            .into_widget(),
        );
        layers.push(
            Positioned::new(
                text(pre)
                    .size(fs as f32)
                    .line_height(lh as f32)
                    .font_family(&p.font_family)
                    .color(theme.foreground)
                    .underline(),
            )
            .left(x)
            .top(y)
            .into_widget(),
        );
    }
    // Touch selection handles: draggable knobs at the selection ends (opt-in). Dragging a
    // handle moves that endpoint (the other stays anchored).
    if p.selection_handles && has_primary_sel {
        let (lo, hi) = (primary.min(), primary.max());
        for (byte, is_end) in [(lo, false), (hi, true)] {
            let ln = li.line_of(&src, byte);
            if !frame.line_visible(ln) {
                continue;
            }
            let hx = frame.xy(ln, li.col_of(&src, byte)).0 - 7.0;
            let hy = frame.y_of(ln) + line_px - 3.0;
            // The OTHER endpoint stays fixed while this handle drags.
            let fixed = if is_end { lo } else { hi };
            let handle = GestureDetector::new(
                container().width(14.0).height(14.0).decoration(
                    BoxDecoration::new()
                        .color(theme.caret)
                        .radius(BorderRadius::all(7.0)),
                ),
            )
            .cursor(Cursor::Grab)
            .on_pan_update(action_event(move |e| {
                let cur = state.peek();
                let text = cur.text();
                let b = p2b(&text, e.position);
                state.set(EditorState {
                    doc: cur.doc.clone(),
                    selection: Selections::single(Selection::range(fixed, b)),
                });
                goal.set(crate::geometry::vcol_of(&text, b, tab_size));
            }));
            layers.push(Positioned::new(handle).left(hx).top(hy).into_widget());
        }
    }
    // Text drag-and-drop: a drop caret at the target byte while dragging a selection.
    if let Some(d) = drop_byte.get() {
        let d = d.min(src.len());
        let (x, y) = frame.xy(li.line_of(&src, d), li.col_of(&src, d));
        layers.push(
            Positioned::new(
                container()
                    .width(2.0)
                    .height(line_px)
                    .decoration(BoxDecoration::new().color(theme.caret)),
            )
            .left(x)
            .top(y)
            .into_widget(),
        );
    }
    // Host end-of-line annotations (inline blame): their own slice, so a new annotation
    // (the caret moved) re-renders only this layer.
    let after_text = match p.line_annotations {
        Some(sig) => {
            let fd = fd.clone();
            slice("after-text", move || {
                let anns = sig.get();
                if anns.is_empty() {
                    return container().into_widget();
                }
                let _ = win_q.get();
                let (first, last) = window_lines(&fd, scroll_top.peek());
                let frame = fd.frame(first, last, &[], None, CaretView::default());
                annotations::after_text_layer(&frame, &anns, ann_hover)
            })
        }
        None => container().into_widget(),
    };
    let popups = popup_layer(
        vec![
            picker_slot.pop(),
            completion_slot,
            hover_slot,
            rename_slot,
            sig_slot,
        ],
        blocks,
    );
    // The visible rows: a slice keyed by the quantized scroll window (`win_q`). Scrolling
    // re-renders only this, once per WINDOW_CHUNK rows; the scroll view's render object
    // moves the content in between.
    let rows_slice = {
        let (fd, win_tokens) = (fd.clone(), win_tokens.clone());
        let ext_decos = Rc::new(ext_decos);
        let matches = Rc::new(search_matches.clone());
        let find_idx = find.idx;
        slice("rows", move || {
            let _ = win_q.get();
            let (first, last) = window_lines(&fd, scroll_top.peek());
            // Inlay hints / semantic tokens follow the viewport and the document version.
            fd.lsp.request_inlays(first, last);
            fd.lsp.request_semantic(first, last);
            let (hclip, tokens) = win_tokens(first, last);
            let frame = fd.frame(first, last, &tokens, hclip, CaretView::default());
            let mut layers = overlays::build(&frame, &ext_decos);
            if !matches.is_empty() {
                let cur = find_idx.peek().min(matches.len() - 1);
                layers.extend(search::match_layers(&frame, &matches, cur));
            }
            stack(layers)
                .fit(StackFit::Expand)
                .alignment(Alignment::TOP_LEFT)
                .into_widget()
        })
    };
    // The carets: a slice reading the blink phase (ticks every frame while focused).
    let caret_slice = {
        let fd = fd.clone();
        let anim = caret_anim.peek();
        slice("carets", move || {
            let cv = caret_view(&fd, blink_loop, blink_stamp, blink, &anim);
            let frame = fd.frame(0, fd.line_count.saturating_sub(1), &[], None, cv);
            let mut layers = Vec::new();
            overlays::carets(&frame, &mut layers);
            stack(layers)
                .fit(StackFit::Expand)
                .alignment(Alignment::TOP_LEFT)
                .into_widget()
        })
    };
    let grid = stack(vec![
        rows_slice,
        stack(layers)
            .fit(StackFit::Expand)
            .alignment(Alignment::TOP_LEFT)
            .into_widget(),
        caret_slice,
    ])
    .fit(StackFit::Expand)
    .alignment(Alignment::TOP_LEFT);

    // ---- mouse: click to place caret, drag to select, Alt-click to add a cursor ----
    let hit = move |pos: Offset, extend: bool, add: bool| {
        let cur = state.peek();
        let text = cur.text();
        let b = p2b(&text, pos);
        let next = if add {
            cur.selection.pushed(Selection::caret(b))
        } else if extend {
            let anchor = cur.selection.primary().anchor.min(text.len());
            Selections::single(Selection::range(anchor, b))
        } else {
            Selections::single(Selection::caret(b))
        };
        state.set(EditorState {
            doc: cur.doc.clone(),
            selection: next,
        });
        goal.set(crate::geometry::vcol_of(&text, b, tab_size));
        // A click/drag ends any typing run, so the next keystroke starts a new undo step.
        history.peek().borrow_mut().break_group();
    };
    // If `pos` falls inside the primary (non-empty) selection, return that range — used to arm
    // a text drag-and-drop instead of starting a new selection.
    let sel_range_at = move |pos: Offset| -> Option<(usize, usize)> {
        let cur = state.peek();
        let pr = cur.selection.primary();
        let (a, b) = (pr.min(), pr.max());
        if a == b {
            return None;
        }
        let text = cur.text();
        let byte = p2b(&text, pos);
        (byte >= a && byte <= b).then_some((a, b))
    };
    // Drop the dragged range `(a,b)` at byte `dst` — move it (or copy with Ctrl held), as one
    // undo step, leaving the moved text selected. No-op if dropped inside the source.
    let drop_text = move |a: usize, b: usize, dst: usize, copy: bool| {
        let cur = state.peek();
        let text = cur.text();
        if b > text.len() || a >= b {
            return;
        }
        let slice = text[a..b].to_string();
        let (new, cs, ce) = if copy {
            let mut s = String::with_capacity(text.len() + slice.len());
            s.push_str(&text[..dst]);
            s.push_str(&slice);
            s.push_str(&text[dst..]);
            (s, dst, dst + slice.len())
        } else {
            if dst > a && dst < b {
                return; // dropped inside the source — nothing to do
            }
            let without = format!("{}{}", &text[..a], &text[b..]);
            let adj = if dst >= b { dst - (b - a) } else { dst };
            let mut s = String::with_capacity(text.len());
            s.push_str(&without[..adj]);
            s.push_str(&slice);
            s.push_str(&without[adj..]);
            (s, adj, adj + slice.len())
        };
        dispatch(
            state,
            history,
            code,
            Transaction::change_and_select(
                ChangeSet::replace(0, text.len(), new),
                Selections::single(Selection::range(cs, ce)),
            ),
            Coalesce::Never,
        );
        goal.set(crate::geometry::vcol_of(
            &state.peek().text(),
            state.peek().primary().head,
            tab_size,
        ));
    };
    // Double-click selects the word under the pointer (new single selection).
    let word_select = move |pos: Offset| {
        let cur = state.peek();
        let text = cur.text();
        let b = p2b(&text, pos);
        let (s, e) = word_at(&text, b);
        state.set(EditorState {
            doc: cur.doc.clone(),
            selection: Selections::single(Selection::range(s, e)),
        });
        goal.set(crate::geometry::vcol_of(&text, e, tab_size));
        history.peek().borrow_mut().break_group();
    };
    // Triple-click selects the whole line under the pointer (including its newline).
    let line_select = move |pos: Offset| {
        let cur = state.peek();
        let text = cur.text();
        let b = p2b(&text, pos);
        let s = line_start(&text, b);
        let le = line_end(&text, b);
        let e = if le < text.len() {
            next_char(&text, le)
        } else {
            le
        };
        state.set(EditorState {
            doc: cur.doc.clone(),
            selection: Selections::single(Selection::range(s, e)),
        });
        goal.set(crate::geometry::vcol_of(&text, e, tab_size));
        history.peek().borrow_mut().break_group();
    };
    // Column (rectangular) selection: Shift+Alt+drag makes one caret/range per row.
    let column_select = move |from: Offset, to: Offset| {
        let cur = state.peek();
        let text = cur.text();
        let (la, ca) = pos_to_grid(&text, from, pad_l, pad_t, advance, line_px);
        let (lb, cb) = pos_to_grid(&text, to, pad_l, pad_t, advance, line_px);
        let (l0, l1) = (la.min(lb), la.max(lb));
        let rows: Vec<Selection> = (l0..=l1)
            .map(|line| {
                Selection::range(
                    crate::geometry::byte_at_vcol(&text, line, ca, tab_size),
                    crate::geometry::byte_at_vcol(&text, line, cb, tab_size),
                )
            })
            .collect();
        let pi = if lb >= la { rows.len() - 1 } else { 0 };
        state.set(EditorState {
            doc: cur.doc.clone(),
            selection: Selections::new(rows, pi),
        });
        goal.set(cb);
        history.peek().borrow_mut().break_group();
    };

    // With a fixed height, bound the content to the widest line so it can overflow and scroll
    // horizontally (the gutter stays fixed, outside the horizontal scroll). Without a height
    // the editor grows to content. Soft wrap disables horizontal overflow (lines fit the width).
    // The horizontal viewport: the editor minus the gutter, the side panels and the
    // vertical scrollbar's strip (the text keeps clear of the bar).
    let h_view = (bounds.width()
        - gutter_w_est
        - if p.minimap { 84.0 } else { 0.0 }
        - 1.0
        - if p.scrollbars { scrollbar::SIZE } else { 0.0 })
    .max(0.0);
    let content_w = if wrap_cols > 0 {
        None
    } else {
        p.height.map(|_| {
            let max_cols = li.max_vcols();
            // At least the viewport width, so clicks (and block widgets such as the change
            // peek) right of short lines still land on the content.
            (pad_l * 2.0 + max_cols as f64 * advance).max(h_view)
        })
    };
    // The popups' box fills at least the viewport: popups anchored to a short document
    // (colour picker, completion, hover, …) sit below the last line, and hit testing never
    // reaches a child outside its parent's bounds (as Flutter). The click area itself stays
    // the text's height, so the empty viewport below a short document claims no presses
    // (a host overlay drawn there keeps them). The scroll extent is unchanged: the box only
    // grows when the document is shorter than the viewport.
    let box_h = content_h.max(p.height.unwrap_or(0.0));
    let sized = |h: f64, child: AnyWidget| match content_w {
        Some(w) => container().width(w).height(h).child(child).into_widget(),
        None => container().height(h).child(child).into_widget(),
    };
    let content_box = sized(content_h, grid.into_widget());
    // Per-plugin pointer handlers: notify each extension's on_click with the byte under the
    // press. (The editor's own hit-testing above already placed the caret.)
    let click_exts = p.extensions.clone();
    let click_link = p.on_open_link.clone();
    let click_lsp = lsp_ctl.clone();
    // The text surface shows the I-beam (VS Code / JetBrains); Ctrl/Cmd+hover over a
    // resolved link or definition shows the hand. Without an explicit cursor the tappable
    // detector fell back to the framework's clickable-control cursor (the hand).
    let text_cursor = if lsp_ctl.h.link.get().is_some() {
        Cursor::Pointer
    } else {
        Cursor::Text
    };
    let click_area = GestureDetector::new(content_box)
        .cursor(text_cursor)
        .on_pointer_down(action_event(move |e| {
            focus.request_focus();
            overlay_origin.set(Some((e.global.x - e.position.x, e.global.y - e.position.y)));
            let alt = pebbles::core::keyboard::alt_held();
            let shift = pebbles::core::keyboard::shift_held();
            drag_anchor.set(Some(e.position)); // remember where a drag begins
            dragged.set(false);
            if shift && alt {
                // Shift+Alt starts a column drag — don't place/add a caret on the press.
                text_drag.set(None);
            } else if !shift && !alt && sel_range_at(e.position).is_some() {
                // Press inside the selection: arm a text drag; keep the selection (a drag moves
                // it, a plain click collapses it — handled in on_pan_end / on_tap).
                text_drag.set(sel_range_at(e.position));
            } else {
                text_drag.set(None);
                hit(e.position, shift, alt);
            }
            // Ctrl/Cmd+click: open a link under the pointer, else go to definition.
            let ctrl = pebbles::core::keyboard::ctrl_held() || pebbles::core::keyboard::meta_held();
            if ctrl && !shift && !alt {
                let cur = state.peek();
                let text = cur.text();
                let b = p2b(&text, e.position);
                let ls = line_start(&text, b);
                let line = &text[ls..line_end(&text, ls)];
                let link = crate::scan_text::find_links(line)
                    .into_iter()
                    .find(|&(a, z)| ls + a <= b && b <= ls + z)
                    .map(|(a, z)| line[a..z].to_string());
                match (link, &click_link) {
                    (Some(url), Some(open)) => open(&url),
                    _ => {
                        click_lsp.navigate_at(b, lsp::Nav::Definition, false);
                    }
                }
            }
            if click_exts.iter().any(|x| x.on_click.is_some()) {
                let cur = state.peek();
                let text = cur.text();
                let b = p2b(&text, e.position);
                let snap = Snapshot::of(&text, &cur.selection);
                for x in &click_exts {
                    if let Some(f) = &x.on_click {
                        f(&snap, b);
                    }
                }
            }
        }))
        .on_pan_start(action_event(move |e| drag_anchor.set(Some(e.position))))
        .on_pan_update(action_event(move |e| {
            let alt = pebbles::core::keyboard::alt_held();
            let shift = pebbles::core::keyboard::shift_held();
            if text_drag.peek().is_some() {
                // Dragging the selection: track the drop point (a drop caret renders at it).
                dragged.set(true);
                let text = state.peek().text();
                drop_byte.set(Some(p2b(&text, e.position)));
            } else if shift && alt {
                let from = drag_anchor.peek().unwrap_or(e.position);
                column_select(from, e.position);
            } else {
                hit(e.position, true, false);
            }
        }))
        .on_pan_end(action_event(move |e| {
            if let Some((a, b)) = text_drag.peek() {
                if dragged.peek() {
                    let text = state.peek().text();
                    let dst = p2b(&text, e.position);
                    let copy = pebbles::core::keyboard::ctrl_held()
                        || pebbles::core::keyboard::meta_held();
                    drop_text(a, b, dst, copy);
                } else {
                    hit(e.position, false, false); // a press+release with no real drag → collapse
                }
                text_drag.set(None);
                drop_byte.set(None);
                dragged.set(false);
            }
        }))
        .on_tap(action_event(move |e| {
            // A click inside the selection (no drag) collapses it to the caret.
            if text_drag.peek().is_some() {
                hit(e.position, false, false);
                text_drag.set(None);
                drop_byte.set(None);
            }
        }))
        // Middle-button drag: column (box) selection, as VS Code.
        .on_tertiary_tap_down(action_event(move |e| mid_anchor.set(Some(e.position))))
        .on_tertiary_tap_up(action_event(move |e| {
            if let Some(a) = mid_anchor.peek() {
                column_select(a, e.position);
                mid_anchor.set(None);
            }
        }))
        // Ctrl+wheel: font zoom (VS Code `editor.mouseWheelZoom`).
        .on_pointer_signal(move |ev| {
            if wheel_zoom && pebbles::core::keyboard::ctrl_held() {
                let z = zoom.peek() + if ev.delta.y < 0.0 { 1.0 } else { -1.0 };
                zoom.set(z.clamp(-8.0, 40.0));
                true
            } else {
                false
            }
        })
        .on_double_tap(action_event(move |e| word_select(e.position)))
        .on_triple_tap(action_event(move |e| line_select(e.position)))
        .on_hover_move(action_event({
            let l = lsp_ctl.clone();
            move |e| {
                hover_pos.set(Some(e.position));
                let text = state.peek().text();
                let b = p2b(&text, e.position);
                if pebbles::core::keyboard::ctrl_held() || pebbles::core::keyboard::meta_held() {
                    l.request_link(b);
                } else if l.h.link.peek().is_some() {
                    l.h.link.set(None);
                }
                l.pointer_moved(b, e.position);
            }
        }))
        .on_hover_exit(action({
            let l = lsp_ctl.clone();
            move || {
                hover_pos.set(None);
                l.pointer_left();
            }
        }));

    // Horizontal scroll: wrap the content (not the gutter) so long lines scroll sideways
    // while the line numbers stay put. Only when the editor is a bounded viewport.
    // The popup layer over the click area (a sibling, in the same content coordinates).
    let click_area = sized(
        box_h,
        stack(vec![
            click_area.into_widget(),
            sized(box_h, after_text),
            sized(box_h, popups),
        ])
        .fit(StackFit::Loose)
        .alignment(Alignment::TOP_LEFT)
        .into_widget(),
    );
    let content_area: AnyWidget = if content_w.is_some() {
        // Its own bar would sit under the document's last line (this view is the vertical
        // viewport's content), so the editor draws the horizontal bar pinned to the viewport.
        SingleChildScrollView::horizontal(click_area)
            .controller(hscroll.clone())
            .hide_scrollbar()
            .on_scroll(move |n| {
                if (scroll_left.peek() - n.metrics.pixels).abs() > 0.01 {
                    scroll_left.set(n.metrics.pixels);
                }
            })
            .into_widget()
    } else {
        click_area
    };

    // Gutter to the left of the (horizontally-scrolling) content.
    // The gutter's cells follow the scroll window like the rows (their own slice).
    // The breakpoint area's menu sits OUTSIDE the scroll slice (it re-rendered with every
    // scroll frame inside it); the slice hands it the window's glyph-margin rows.
    let mark_rows: gutter::MarkRows = Default::default();
    let numbers = {
        let fd = fd.clone();
        let rows = mark_rows.clone();
        slice("gutter", move || {
            let _ = win_q.get();
            let (first, last) = window_lines(&fd, scroll_top.peek());
            let frame = fd.frame(first, last, &[], None, CaretView::default());
            gutter::numbers(&frame, &rows)
        })
    };
    let numbers = gutter::breakpoint_menu(&frame, numbers, mark_rows);
    let host_cells = host_col.map(|col| {
        let fd = fd.clone();
        let w = col.width;
        (
            w,
            slice("gutter-host", move || {
                let _ = win_q.get();
                let (first, last) = window_lines(&fd, scroll_top.peek());
                let frame = fd.frame(first, last, &[], None, CaretView::default());
                annotations::gutter_cells(&frame, &col)
            }),
        )
    });
    let body = gutter::wrap(&frame, content_area, numbers, host_cells);

    // Right-click menu driving the same edit commands as the keyboard.
    let body: AnyWidget = if p.context_menu {
        // The editor's own items, merged with the host's (`context_menu_items`) by group.
        let ro = read_only;
        let ctx_now = move || {
            let cur = state.peek();
            let text = cur.text();
            let pr = cur.selection.primary();
            crate::annotations::menu_context(&text, pr.anchor, pr.head, ro)
        };
        let edit_item = |label: &str, order: i32, key: KeyInput| {
            let c = cfg.clone();
            crate::annotations::EditorMenuItem::new("9_cutcopypaste", label, move |_| {
                apply_key(key.clone(), state, history, code, goal, read_only, &c)
            })
            .order(order)
        };
        // A read-only editor can't cut or paste (VS Code greys them).
        let mut items = vec![
            edit_item("Cut", 1, KeyInput::Cut).enabled(!read_only),
            edit_item("Copy", 2, KeyInput::Copy),
            edit_item("Paste", 3, KeyInput::Paste).enabled(!read_only),
        ];
        let mut all = edit_item("Select All", 1, KeyInput::SelectAll);
        all.group = "9z_select".into();
        items.push(all);
        if let Some(host) = &p.context_menu_items {
            // The state at build time, from the line index (no scan: this runs per render).
            let pr = st.selection.primary();
            let (a, b) = (pr.min().min(src.len()), pr.max().min(src.len()));
            let head = pr.head.min(src.len());
            let end = if b > a && src.as_bytes().get(b - 1) == Some(&b'\n') {
                b - 1
            } else {
                b
            };
            let ctx = crate::annotations::MenuContext {
                caret: (li.line_of(&src, head), li.col_of(&src, head)),
                selected_lines: (a != b).then(|| (li.line_of(&src, a), li.line_of(&src, end))),
                selected_text: src.get(a..b).unwrap_or_default().to_string(),
                read_only: ro,
            };
            items.extend(host(&ctx));
        }
        let mut menu = context_menu(body).width(240.0);
        for row in crate::annotations::arrange(items) {
            match row {
                None => menu = menu.separator(),
                Some(it) => {
                    let run = it.run.clone();
                    let mut mi = menu_item(it.label.clone())
                        .disabled(!it.enabled)
                        .on_select(move || run(&ctx_now()));
                    if let Some(k) = &it.shortcut {
                        mi = mi.shortcut(k.clone());
                    }
                    menu = menu.item(mi);
                }
            }
        }
        menu.into_widget()
    } else {
        body
    };

    // With a fixed height the editor scrolls within a viewport (with sticky headers + an
    // optional minimap); without one it grows to its content (inline snippets).
    let code_area: AnyWidget = match p.height {
        Some(h) => {
            let on_scroll_cb = p.on_scroll.clone();
            let scroll_link = p.scroll_link;
            // VS Code `scrollBeyondLastLine`: room for the last line to reach the top. It is
            // part of the scroll extent, so the thumb measures it too.
            let beyond = if p.scroll_beyond_last_line {
                (h - line_px - pad_t).max(0.0)
            } else {
                0.0
            };
            let extent = content_h + beyond;
            // The vertical bar is a sibling right of the text (and minimap): no strip reserved.
            let body = container()
                .padding(EdgeInsets::only(0.0, 0.0, 0.0, beyond))
                .child(body)
                .into_widget();
            let scroller = scroll_view(body)
                .hide_scrollbar() // the editor draws the one vertical bar (far right)
                .controller(scroll.clone())
                // Re-render the visible window as the viewport scrolls, and report the offset so
                // the caller can persist/restore it (view state).
                .on_scroll(move |n| {
                    scroll_top.set(n.metrics.pixels);
                    if let Some(l) = scroll_link
                        && (l.peek() - n.metrics.pixels).abs() > 0.5
                    {
                        l.set(n.metrics.pixels);
                    }
                    if let Some(cb) = &on_scroll_cb {
                        cb(n.metrics.pixels);
                    }
                })
                .into_widget();
            let jump_v = vscroll.clone();
            let on_jump: Rc<dyn Fn(usize, f64)> = Rc::new(move |at: usize, t: f64| {
                let cur = state.peek();
                state.set(EditorState {
                    doc: cur.doc.clone(),
                    selection: Selections::single(Selection::caret(at)),
                });
                jump_v.to(t.min(jump_v.handle.max()), scroll_top);
            });
            // Sticky headers: a slice on the scroll ROW (`top_row`), not the pixel offset.
            let sticky_panel = {
                let (fd, win_tokens) = (fd.clone(), win_tokens.clone());
                slice("sticky", move || {
                    let _ = top_row.get();
                    if !fd.p.sticky_scroll {
                        return container().height(0.0).into_widget();
                    }
                    let (first, last) = window_lines(&fd, scroll_top.peek());
                    let (hclip, tokens) = win_tokens(first, last);
                    let frame = fd.frame(first, last, &tokens, hclip, CaretView::default());
                    sticky::panel(&frame, scroll_top, scroll_left, on_jump.clone())
                })
            };
            let scroller = sticky::overlay(scroller, sticky_panel);
            // One tree shape whether or not the horizontal bar shows (a long line scrolling
            // into the window toggles it): switching between `scroller` and a stack
            // re-parented the vertical scroll view, remounting it at offset 0.
            // The horizontal bar reads `scroll_left`: its own slice, so a sideways scroll
            // never re-renders the editor (whether it shows doesn't depend on the offset).
            let hb = content_w
                .filter(|&cw| p.scrollbars && h_view > 0.0 && cw > h_view + 0.5)
                .map(|cw| {
                    let (fd, hs) = (fd.clone(), hscroll.clone());
                    slice("hbar", move || {
                        scrollbar::horizontal(
                            &fd.p.theme,
                            hs.clone(),
                            scroll_left,
                            cw,
                            h_view,
                            hbar,
                        )
                        .unwrap_or_else(|| container().into_widget())
                    })
                });
            let hb_h = if hb.is_some() { scrollbar::SIZE } else { 0.0 };
            let scroller = stack(vec![
                scroller,
                Positioned::new(hb.unwrap_or_else(|| container().into_widget()))
                    .left(if p.gutter { gutter_w_est } else { 0.0 })
                    .right(0.0)
                    .bottom(0.0)
                    .height(hb_h)
                    .into_widget(),
            ])
            .fit(StackFit::Expand)
            .into_widget();
            // VS Code: text | minimap | ONE vertical bar at the right edge, the overview
            // ruler drawn in its track.
            let mut parts: Vec<AnyWidget> = vec![expanded(scroller).into_widget()];
            // The minimap and the vertical bar follow the pixel offset: each is its own
            // slice (reading `scroll_top`), never this component.
            if p.minimap {
                let (fd, win_tokens, scroll) = (fd.clone(), win_tokens.clone(), scroll.clone());
                parts.push(slice("minimap", move || {
                    let _ = win_q.get();
                    let (first, last) = window_lines(&fd, scroll_top.peek());
                    let (hclip, tokens) = win_tokens(first, last);
                    let frame = fd.frame(first, last, &tokens, hclip, CaretView::default());
                    minimap::panel(&frame, scroll.clone(), scroll_top, extent, mmap)
                        .unwrap_or_else(|| container().into_widget())
                }));
            }
            let track: Option<Rc<dyn Fn(&mut Canvas<'_>)>> = ruler::track(
                &frame,
                ruler::marks(&frame, &ruler_matches, &ext_ruler),
                extent,
            )
            .map(|t| Rc::from(t) as Rc<dyn Fn(&mut Canvas<'_>)>);
            if p.scrollbars {
                let (fd, scroll) = (fd.clone(), scroll.clone());
                parts.push(slice("vbar", move || {
                    let track = track.clone().map(|t| {
                        Box::new(move |cv: &mut Canvas<'_>| t(cv)) as scrollbar::TrackPainter
                    });
                    let theme = &fd.p.theme;
                    scrollbar::vertical(
                        theme,
                        scroll.clone(),
                        scroll_top,
                        extent,
                        h,
                        vbar,
                        track,
                        theme.background,
                    )
                }));
            }
            let inner: AnyWidget = row(parts)
                .cross_axis_alignment(CrossAxisAlignment::Start)
                .into_widget();
            // A wheel notch scrolls by lines (3 per notch, as VS Code / the OS default),
            // through the smooth-scrolling setting, over the text, minimap and bar alike;
            // trackpad pixels and Shift+wheel (horizontal) go to the scroll views as they are.
            let wheel_v = vscroll.clone();
            let inner = GestureDetector::new(inner)
                .on_pointer_signal(move |ev| {
                    let pebbles::render::ScrollUnit::Lines(l) = ev.unit else {
                        return false;
                    };
                    if pebbles::core::keyboard::shift_held() || l.x != 0.0 || l.y == 0.0 {
                        return false;
                    }
                    // Rapid deltas accumulate onto the in-flight goal (restarting from the
                    // lagging displayed offset each time dropped almost all of them).
                    let base = wheel_v.base();
                    let t = (base + l.y * 3.0 * line_px).clamp(0.0, wheel_v.handle.max());
                    if (t - base).abs() < 1e-3 {
                        return false; // at the edge: let an outer view scroll
                    }
                    // A fractional line delta is a touchpad (X11 smooth scrolling): the
                    // OS already smooths it, so follow it 1:1; whole notches animate.
                    if l.y.fract().abs() > 1e-6 {
                        wheel_v.jump(t, scroll_top);
                    } else {
                        wheel_v.to(t, scroll_top);
                    }
                    true
                })
                .into_widget();
            container()
                .height(h)
                .decoration(BoxDecoration::new().color(theme.background))
                .child(inner)
                .into_widget()
        }
        None => container()
            .decoration(BoxDecoration::new().color(theme.background))
            .child(body)
            .into_widget(),
    };

    // Overlay the find/replace bar (top-right) when open.
    let code_area: AnyWidget = if find.open.get() > 0 {
        let bar = search::bar(
            find,
            search_matches,
            state,
            history,
            code,
            goal,
            focus,
            theme,
        );
        stack(children![code_area, bar]).into_widget()
    } else {
        code_area
    };

    // Overlay the command palette (all extension commands) when open.
    let pal_query = if palette.open.get() {
        palette.query.get()
    } else {
        String::new()
    };
    let code_area: AnyWidget = if palette.open.get() && pal_query.starts_with('@') {
        let _ = lsp_ctl.h.symbols.get();
        let ctx = crate::extensions::EditContext {
            state,
            history,
            code,
            goal,
        };
        let commands = lsp_ctl.symbol_commands(&pal_query);
        let pal = extensions::palette(palette, commands, ctx, focus, theme);
        stack(children![code_area, pal]).into_widget()
    } else if palette.open.get() && pal_query.starts_with('#') {
        lsp_ctl.request_workspace_symbols(&pal_query);
        let _ = lsp_ctl.h.ws_symbols.get();
        let ctx = crate::extensions::EditContext {
            state,
            history,
            code,
            goal,
        };
        let commands = lsp_ctl.workspace_symbol_commands();
        let pal = extensions::palette(palette, commands, ctx, focus, theme);
        stack(children![code_area, pal]).into_widget()
    } else if palette.open.get() {
        // Built-in editor commands first (each runnable from the palette), then extensions'.
        let mut commands: Vec<crate::extensions::Command> = crate::actions::EditorCommand::ALL
            .iter()
            .map(|&c| {
                let env = cmd_env.clone();
                let chords = p.keymap.chords_for(c);
                let title = match chords.first() {
                    Some(k) => format!("{}  ({k})", c.title()),
                    None => c.title().to_string(),
                };
                crate::extensions::Command::new(c.id(), title, move |_| {
                    commands::run(c, &env);
                })
            })
            .collect();
        commands.extend(p.extensions.iter().flat_map(|e| e.commands.iter().cloned()));
        let ctx = crate::extensions::EditContext {
            state,
            history,
            code,
            goal,
        };
        let pal = extensions::palette(palette, commands, ctx, focus, theme);
        stack(children![code_area, pal]).into_widget()
    } else {
        code_area
    };

    // The rename preview dialog (edits across files, accepted per file).
    let code_area: AnyWidget = match lsp_ctl.preview_layer(theme, &p.font_family) {
        Some(d) => stack(children![code_area, d]).into_widget(),
        None => code_area,
    };

    // The breadcrumb dropdown (a palette of the segment's siblings / children).
    let code_area: AnyWidget = if lsp_ctl.h.crumb_menu.open.get() {
        let ctx = crate::extensions::EditContext {
            state,
            history,
            code,
            goal,
        };
        let menu = extensions::palette(
            lsp_ctl.h.crumb_menu,
            lsp_ctl.open_crumb_commands(),
            ctx,
            focus,
            theme,
        );
        stack(children![code_area, menu]).into_widget()
    } else {
        code_area
    };

    // The code-action menu (Ctrl+. / the lightbulb), a palette of the actions.
    let code_area: AnyWidget = if lsp_ctl.h.menu.open.get() {
        let ctx = crate::extensions::EditContext {
            state,
            history,
            code,
            goal,
        };
        let menu = extensions::palette(lsp_ctl.h.menu, lsp_ctl.menu_commands(), ctx, focus, theme);
        stack(children![code_area, menu]).into_widget()
    } else {
        code_area
    };

    // ---- chrome: optional title/status bar above the code area ----
    // The editor renders FLAT by design — just its background, no rounded corners and no
    // border. Any frame (radius, border, shadow, card) is the caller's to add by wrapping the
    // editor, so it drops cleanly into any design.
    let lang_name = p
        .language
        .as_ref()
        .map(|l| l.name().to_string())
        .unwrap_or_else(|| "Plain Text".into());
    let mut col: Vec<AnyWidget> = Vec::new();
    if let Some(t) = &p.title {
        col.push(status_bar(t, &lang_name, cl + 1, li.vcol(cl, cc) + 1, theme).into_widget());
        col.push(
            container()
                .height(1.0)
                .decoration(BoxDecoration::new().color(theme.border))
                .into_widget(),
        );
    }
    if p.breadcrumbs {
        col.push(lsp_ctl.breadcrumb_bar(theme));
    }
    col.push(code_area);

    let body = container().color(theme.background).child(
        column(col)
            .cross_axis_alignment(CrossAxisAlignment::Stretch)
            .main_axis_size(MainAxisSize::Min),
    );

    // Accessibility: expose the editor as a multiline text input with the document as its
    // value, so screen readers announce it (name + role + content).
    semantics(SemanticsRole::TextInput, p.a11y_label.clone(), body)
        .value(src.clone())
        .into_widget()
}

/// When `sess` stopped short of its requested range ([`SyntaxSession::needs_more`]),
/// schedule a zero-delay timer that bumps `tick` — a signal the render reads — so the next
/// frame re-requests the window and the session continues where it left off.
fn schedule_highlight_continuation(sess: &dyn crate::lang::SyntaxSession, tick: Signal<u64>) {
    if sess.needs_more() {
        pebbles::core::animation::set_timeout(
            tick.raw_id() ^ 0x484c_5f43_4f4e_5400,
            0.0,
            move || {
                // The editor may have unmounted before the timer fired.
                if let Some(t) = tick.try_peek() {
                    tick.set(t.wrapping_add(1));
                }
            },
        );
    }
}
