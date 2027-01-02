//! The stacked overlay layers painted on the monospace grid, in z-order: current-line
//! band, rulers, indent guides, selection rects, bracket-match boxes, the highlighted text,
//! whitespace markers, and the carets. All are positioned by exact grid arithmetic and
//! clipped to the visible-line window; this builder is a pure function of the [`Frame`].

use std::rc::Rc;

use pebbles::prelude::*;

use crate::brackets::{DEFAULT_BRACKETS, find_bracket_match};
use crate::geometry::line_end;
use crate::highlight::{Runs, slice_tokens};
use crate::view::Frame;
use crate::view::chrome::{band, with_alpha};

/// Build every overlay layer for the current frame, bottom to top.
/// `decos` (extension decorations) paint under the selection and the text, as VS Code's
/// decoration backgrounds do.
pub(crate) fn build(f: &Frame, decos: &[crate::extensions::Decoration]) -> Vec<AnyWidget> {
    let mut layers: Vec<AnyWidget> = Vec::new();
    diff_bands(f, &mut layers);
    current_line(f, &mut layers);
    f.lsp.preview_layers(f, &mut layers);
    rulers(f, &mut layers);
    indent_guides(f, &mut layers);
    crate::view::decor::active_indent_guide(f, &mut layers);
    crate::view::decor::bracket_pair_guide(f, &mut layers);
    if !decos.is_empty() {
        layers.extend(crate::view::extensions::decoration_layers(f, decos));
    }
    word_occurrences(f, &mut layers);
    crate::view::decor::occurrences(f, &mut layers);
    crate::view::decor::snippet_placeholders(f, &mut layers);
    selection(f, &mut layers);
    bracket_match(f, &mut layers);
    crate::view::decor::linked_editing(f, &mut layers);
    code_text(f, &mut layers);
    crate::view::decor::unicode(f, &mut layers);
    crate::view::decor::links(f, &mut layers);
    crate::view::decor::color_swatches(f, &mut layers, f.color_picker);
    crate::view::decor::fold_badges(f, &mut layers);
    inlay_hints(f, &mut layers);
    crate::view::extensions::injected_layers(f, &mut layers);
    f.lsp.inlay_layers(f, &mut layers);
    diagnostics(f, &mut layers);
    whitespace(f, &mut layers);
    // Carets are their own slice (`carets`), so the blink never rebuilds these layers.
    layers
}

/// Inline-diff bands: a green full-width band on each added line's rows, and a red 2px marker
/// at the top of a line where base lines were deleted.
fn diff_bands(f: &Frame, layers: &mut Vec<AnyWidget>) {
    // Only a diff view paints the bands: a plain editor's `diff_base` feeds the gutter's
    // change bars (VS Code's dirty diff), which leave the text background alone.
    if !(f.p.inline_diff || f.p.diff_align) {
        return;
    }
    let Some(d) = f.diff else { return };
    for line in f.first_line..=f.last_line {
        if f.disp.is_hidden(line) {
            continue;
        }
        if d.added.get(line).copied().unwrap_or(false) {
            for (row, _) in f.segments(line) {
                layers.push(band(f.row_y(row), f.line_px, f.theme.diff_added));
            }
        }
        if d.removed_before.contains(&line) {
            layers.push(band(f.y_of(line), 2.0, f.theme.diff_removed));
        }
    }
    if d.removed_at_end && f.line_visible(f.line_count.saturating_sub(1)) {
        let last = f.line_count.saturating_sub(1);
        layers.push(band(
            f.y_of(last) + f.line_px - 2.0,
            2.0,
            f.theme.diff_removed,
        ));
    }
}

/// The current-line highlight band (primary caret's line, only when it has no selection).
fn current_line(f: &Frame, layers: &mut Vec<AnyWidget>) {
    if f.p.current_line && !f.has_primary_sel && f.line_visible(f.cl) {
        for (row, _) in f.segments(f.cl) {
            layers.push(band(f.row_y(row), f.line_px, f.theme.current_line));
        }
    }
}

/// Thin full-height vertical rulers at the configured print-margin columns.
fn rulers(f: &Frame, layers: &mut Vec<AnyWidget>) {
    for &rc in &f.p.rulers {
        layers.push(
            Positioned::new(
                container()
                    .width(1.0)
                    .height(f.content_h)
                    .decoration(BoxDecoration::new().color(f.theme.ruler)),
            )
            .left(f.pad_l + rc as f64 * f.advance)
            .top(0.0)
            .into_widget(),
        );
    }
}

/// A faint vertical line at each indent level inside a visible line's leading whitespace.
fn indent_guides(f: &Frame, layers: &mut Vec<AnyWidget>) {
    if !f.p.indent_guides {
        return;
    }
    let step = f.p.tab_size.max(1);
    for line in f.first_line..=f.last_line {
        if f.disp.is_hidden(line) {
            continue;
        }
        let ls = f.li.line_start_of(line);
        let le = line_end(f.src, ls);
        let lead = f.src[ls..le]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .count();
        // Guides sit at tab stops in VISUAL columns (a leading tab is `tab_size` wide).
        let lead = f.li.vcol(line, lead);
        // VS Code draws a guide at every indent level the line is indented past, from column 0.
        let mut gcol = 0;
        while gcol < lead {
            layers.push(
                Positioned::new(
                    container()
                        .width(1.0)
                        .height(f.line_px)
                        .decoration(BoxDecoration::new().color(f.theme.indent_guide)),
                )
                .left(f.pad_l + gcol as f64 * f.advance)
                .top(f.y_of(line))
                .into_widget(),
            );
            gcol += step;
        }
    }
}

/// Faintly box every OTHER occurrence of the selected word in the visible window — the
/// "highlight matches of the selection" feature. Only when a single-line word (≥2 chars) is
/// selected and the find bar is closed.
fn word_occurrences(f: &Frame, layers: &mut Vec<AnyWidget>) {
    if !f.highlight_word_matches {
        return;
    }
    let sel = f.sels.primary();
    if sel.is_empty() {
        return;
    }
    let (lo, hi) = (sel.min(), sel.max());
    let word = &f.src[lo..hi];
    if word.len() < 2 || word.chars().any(|c| c.is_whitespace()) {
        return;
    }
    let color = with_alpha(f.theme.gutter_active_fg, 0.18);
    let window_start = f.li.line_start_of(f.first_line);
    let window_end = line_end(f.src, f.li.line_start_of(f.last_line));
    let mut from = window_start;
    while let Some(rel) = f.src[from..window_end].find(word) {
        let start = from + rel;
        from = start + word.len();
        if start == lo {
            continue; // skip the actual selection
        }
        let line = f.li.line_of(f.src, start);
        if !f.line_visible(line) {
            continue;
        }
        let (x, y) = f.xy(line, f.li.col_of(f.src, start));
        let w = f.bytes_w(start, start + word.len());
        layers.push(
            Positioned::new(
                container().width(w).height(f.line_px).decoration(
                    BoxDecoration::new()
                        .color(color)
                        .radius(BorderRadius::all(2.0)),
                ),
            )
            .left(x)
            .top(y)
            .into_widget(),
        );
    }
}

/// Selection rectangles — one set per non-empty range (multi-cursor), clipped to the window.
fn selection(f: &Frame, layers: &mut Vec<AnyWidget>) {
    let color = if f.focused {
        f.theme.selection
    } else {
        f.theme.selection_inactive
    };
    for r in f.sels.ranges() {
        let (lo, hi) = (r.min(), r.max());
        if lo == hi {
            continue;
        }
        let (la, ca) = (f.li.line_of(f.src, lo), f.li.col_of(f.src, lo));
        let (lb, cb) = (f.li.line_of(f.src, hi), f.li.col_of(f.src, hi));
        for line in la.max(f.first_line)..=lb.min(f.last_line) {
            if f.disp.is_hidden(line) {
                continue;
            }
            let start_col = if line == la { ca } else { 0 };
            let end_col = if line == lb {
                cb
            } else {
                f.li.line_char_len(line)
            };
            let extend_nl = line != lb; // hint the wrapped newline on the line's last segment
            let segs = f.segments(line);
            let last = segs.len().saturating_sub(1);
            for (idx, (row, seg)) in segs.into_iter().enumerate() {
                let s = start_col.max(seg.start);
                let e = end_col.min(seg.end);
                let is_last = idx == last;
                if e < s || (e == s && !(extend_nl && is_last)) {
                    continue;
                }
                let x = if e > s {
                    f.seg_char_x(&seg, s)
                } else {
                    f.seg_x(&seg, s)
                };
                let mut w = (f.seg_x(&seg, e) - x).max(0.0);
                if extend_nl && is_last {
                    w += f.advance;
                }
                layers.push(
                    Positioned::new(
                        container()
                            .width(w.max(2.0))
                            .height(f.line_px)
                            .decoration(BoxDecoration::new().color(color)),
                    )
                    .left(x)
                    .top(f.row_y(row))
                    .into_widget(),
                );
            }
        }
    }
}

/// Box the bracket adjacent to the collapsed primary caret and its match (visible window).
fn bracket_match(f: &Frame, layers: &mut Vec<AnyWidget>) {
    if !f.p.match_brackets || f.has_primary_sel {
        return;
    }
    let brs =
        f.p.language
            .as_ref()
            .map(|l| l.brackets())
            .unwrap_or(DEFAULT_BRACKETS);
    if let Some((a, b)) = find_bracket_match(f.src, brs, f.pcc) {
        for pos in [a, b] {
            let l = f.li.line_of(f.src, pos);
            if f.line_visible(l) {
                let (x, y) = f.xy(l, f.li.col_of(f.src, pos));
                layers.push(
                    Positioned::new(
                        container()
                            .width(f.advance)
                            .height(f.line_px)
                            .decoration(BoxDecoration::new().color(f.theme.matching_bracket)),
                    )
                    .left(x)
                    .top(y)
                    .into_widget(),
                );
            }
        }
    }
}

/// The highlighted text of the visible window, rendered one rich-text per VISUAL row — so
/// folded lines aren't drawn and a wrapped line's segments each land on their own row. Tokens
/// are sliced per segment.
/// A piece of a row's text, drawn again only when something of it changed: a keystroke changes one row, and the others keep their
/// shaped text as it is.
#[derive(PartialEq)]
struct RowText {
    runs: Runs,
    fs: f64,
    family: Rc<str>,
    weight: f32,
    lh: f32,
    spacing: f32,
}

fn row_text(p: &RowText) -> AnyWidget {
    crate::debug::record_slice("row", 0.0);
    text_rich(p.runs.spans(p.fs, &p.family, p.weight))
        .line_height(p.lh)
        .letter_spacing(p.spacing)
        .into_widget()
}

fn code_text(f: &Frame, layers: &mut Vec<AnyWidget>) {
    let family: Rc<str> = Rc::from(f.font_family);
    for line in f.first_line..=f.last_line {
        if f.disp.is_hidden(line) {
            continue;
        }
        for (row, seg) in f.segments(line) {
            // Long-line mode renders only the clipped column window of the row.
            let (cs, ce) = match f.hclip {
                Some((c0, c1)) => (seg.start.max(c0).min(seg.end), seg.end.min(c1)),
                None => (seg.start, seg.end),
            };
            // One run per piece between inlay hints and tabs (tabs are blank space up to
            // their tab stop; the next piece starts there).
            for (a, b) in text_pieces_colored(f, line, cs, ce) {
                // Byte range of this piece's char span [a, b).
                let bs = f.li.byte_at(f.src, line, a);
                let be = f.li.byte_at(f.src, line, b);
                if be <= bs {
                    continue;
                }
                // A decoration's text colour over the piece (later decorations win).
                let over = f
                    .text_colors
                    .iter()
                    .rev()
                    .find(|&&(x, y, _)| x <= bs && be <= y)
                    .map(|&(_, _, c)| c);
                let toks = slice_tokens(f.tokens, bs, be);
                let text = RowText {
                    runs: Runs::new(&f.src[bs..be], &toks, f.theme, over),
                    fs: f.fs,
                    family: family.clone(),
                    weight: f.font_weight,
                    lh: f.lh as f32,
                    spacing: f.letter_spacing as f32,
                };
                layers.push(
                    Positioned::new(pebbles::core::component_memo(row_text, text))
                        .left(f.seg_char_x(&seg, a))
                        .top(f.row_y(row))
                        .into_widget(),
                );
            }
        }
    }
}

/// [`Frame::text_pieces`] further split where a decoration's text colour starts or ends,
/// so each piece has one colour.
fn text_pieces_colored(f: &Frame, line: usize, cs: usize, ce: usize) -> Vec<(usize, usize)> {
    let pieces = f.text_pieces(line, cs, ce);
    if f.text_colors.is_empty() {
        return pieces;
    }
    let (ls, le) = (
        f.li.byte_at(f.src, line, 0),
        f.li.byte_at(f.src, line, usize::MAX),
    );
    let mut cuts: Vec<usize> = Vec::new();
    for &(x, y, _) in f.text_colors {
        for b in [x, y] {
            if b > ls && b < le {
                cuts.push(f.li.col_of(f.src, b));
            }
        }
    }
    if cuts.is_empty() {
        return pieces;
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut out = Vec::new();
    for (a, b) in pieces {
        let mut at = a;
        for &c in cuts.iter().filter(|&&c| c > a && c < b) {
            out.push((at, c));
            at = c;
        }
        out.push((at, b));
    }
    out
}

/// Whitespace/EOL markers: spaces→·, tabs→→ (aligned overlay) plus a ¶ at each line end.
fn whitespace(f: &Frame, layers: &mut Vec<AnyWidget>) {
    if !f.p.render_whitespace {
        return;
    }
    for line in f.first_line..=f.last_line {
        if f.disp.is_hidden(line) {
            continue;
        }
        let len = f.li.line_char_len(line);
        for (row, seg) in f.segments(line) {
            let (cs, ce) = match f.hclip {
                Some((c0, c1)) => (seg.start.max(c0).min(seg.end), seg.end.min(c1)),
                None => (seg.start, seg.end),
            };
            // A tab: an arrow spanning the tab up to its tab stop (VS Code draws `→` over
            // the tab's whole width).
            for &t in f.li.tabs_of(line) {
                let t = t as usize;
                if t < cs || t >= ce {
                    continue;
                }
                let x0 = f.seg_char_x(&seg, t);
                let x1 = f.seg_x(&seg, t + 1);
                let y = f.row_y(row);
                let shaft = (x1 - x0 - f.advance * 0.9).max(0.0);
                if shaft > 0.0 {
                    layers.push(rect_at(
                        x0 + f.advance * 0.2,
                        y + f.line_px / 2.0,
                        shaft,
                        1.0,
                        f.theme.whitespace,
                    ));
                }
                layers.push(
                    Positioned::new(
                        text_rich(vec![
                            span("→".to_string())
                                .size(f.fs as f32)
                                .font_family(f.font_family)
                                .color(f.theme.whitespace),
                        ])
                        .line_height(f.lh as f32),
                    )
                    .left(x1 - f.advance)
                    .top(y)
                    .into_widget(),
                );
            }
            for (a, b) in f.text_pieces(line, cs, ce) {
                let bs = f.li.byte_at(f.src, line, a);
                let be = f.li.byte_at(f.src, line, b);
                let marks: String = f.src[bs..be]
                    .chars()
                    .map(|c| match c {
                        ' ' => '·',
                        _ => ' ',
                    })
                    .collect();
                if !marks.trim().is_empty() {
                    layers.push(
                        Positioned::new(
                            text_rich(vec![
                                span(marks)
                                    .size(f.fs as f32)
                                    .font_family(f.font_family)
                                    .color(f.theme.whitespace),
                            ])
                            .line_height(f.lh as f32)
                            .letter_spacing(f.letter_spacing as f32),
                        )
                        .left(f.seg_char_x(&seg, a))
                        .top(f.row_y(row))
                        .into_widget(),
                    );
                }
            }
            // ¶ at the true line end (only on the line's last segment).
            if seg.end == len {
                layers.push(
                    Positioned::new(
                        text("¶".to_string())
                            .size((f.fs * 0.9) as f32)
                            .line_height(f.lh as f32)
                            .font_family(f.font_family)
                            .color(f.theme.whitespace),
                    )
                    .left(f.seg_char_x(&seg, len))
                    .top(f.row_y(row))
                    .into_widget(),
                );
            }
        }
    }
}

/// Diagnostics: a severity-colored squiggle under each range (a short dotted mark under the
/// start for hints), unnecessary code faded and deprecated code struck through — per
/// line-segment, clipped to the visible window.
fn diagnostics(f: &Frame, layers: &mut Vec<AnyWidget>) {
    use crate::language::{DiagnosticSeverity as S, DiagnosticTag as T};
    for d in f.diags.iter() {
        let (lo, hi) = (d.from.min(f.src.len()), d.to.min(f.src.len()));
        let sev = d.d.severity();
        let color = crate::view::lsp::severity_color(f.theme, sev);
        let unnecessary = d.has(T::Unnecessary);
        let deprecated = d.has(T::Deprecated);
        let (la, ca) = (f.li.line_of(f.src, lo), f.li.col_of(f.src, lo));
        let (lb, cb) = (f.li.line_of(f.src, hi), f.li.col_of(f.src, hi));
        if sev == S::Hint && !unnecessary && !deprecated {
            // VS Code draws hints as three dots under the start.
            if f.line_visible(la) {
                let (x, y) = f.xy(la, ca);
                for i in 0..3 {
                    layers.push(rect_at(
                        x + i as f64 * 3.0,
                        y + f.line_px - 2.0,
                        2.0,
                        2.0,
                        color,
                    ));
                }
            }
            continue;
        }
        for line in la.max(f.first_line)..=lb.min(f.last_line) {
            if f.disp.is_hidden(line) {
                continue;
            }
            let start_col = if line == la { ca } else { 0 };
            let end_col = if line == lb {
                cb
            } else {
                f.li.line_char_len(line)
            };
            // Per visual segment so it follows wrapped rows.
            for (row, seg) in f.segments(line) {
                let s = start_col.max(seg.start);
                let e = end_col.min(seg.end);
                if e <= s && !(lo == hi && line == la) {
                    continue;
                }
                let x = f.seg_char_x(&seg, s);
                let w = (f.seg_x(&seg, e) - x).max(f.advance);
                let y = f.row_y(row);
                if unnecessary {
                    layers.push(rect_at(
                        x,
                        y,
                        w,
                        f.line_px,
                        with_alpha(f.theme.background, 0.5),
                    ));
                }
                if deprecated {
                    layers.push(rect_at(x, y + f.line_px / 2.0, w, 1.0, f.theme.foreground));
                }
                if !(unnecessary && sev == S::Hint) && !(deprecated && sev == S::Hint) {
                    layers.push(rect_at(x, y + f.line_px - 2.0, w, 2.0, color));
                }
            }
        }
    }
}

fn rect_at(x: f64, y: f64, w: f64, h: f64, color: Color) -> AnyWidget {
    Positioned::new(
        container()
            .width(w)
            .height(h)
            .decoration(BoxDecoration::new().color(color)),
    )
    .left(x)
    .top(y)
    .into_widget()
}

/// Host-provided inlay hints: faded inline labels in the columns reserved for them (the
/// display map shifts the rest of the line right, like VS Code's injected text).
fn inlay_hints(f: &Frame, layers: &mut Vec<AnyWidget>) {
    let Some(sig) = f.p.inlay_hints else {
        return;
    };
    for (k, h) in sig.get().iter().enumerate() {
        let Some(Some((line, col, _, off))) = f.inlay_slots.props.get(k).copied() else {
            continue;
        };
        if !f.line_visible(line) {
            continue;
        }
        let (x, y) = f.xy(line, col);
        layers.push(
            Positioned::new(
                text(h.label.clone())
                    .size((f.fs * 0.85) as f32)
                    .line_height(f.lh as f32)
                    .font_family(f.font_family)
                    .color(f.theme.muted),
            )
            .left(x + (off as f64 + 0.25) * f.advance)
            .top(y)
            .into_widget(),
        );
    }
}

/// One blinking caret per cursor head in the visible window (all in phase).
pub(crate) fn carets(f: &Frame, layers: &mut Vec<AnyWidget>) {
    use crate::config::{CursorBlinking as B, CursorStyle as S};
    if !f.caret_on {
        return;
    }
    // Blink shaping: smooth/phase fade the alpha, expand scales the height.
    let wave = 0.5 + 0.5 * (std::f64::consts::TAU * f.caret_phase).cos();
    let (alpha, scale) = match f.p.cursor_blinking {
        B::Smooth => (wave, 1.0),
        B::Phase => (wave * wave * (3.0 - 2.0 * wave), 1.0),
        B::Expand => (1.0, 0.2 + 0.8 * wave),
        _ => (1.0, 1.0),
    };
    let color = with_alpha(f.theme.caret, alpha as f32);
    let primary = f.sels.primary();
    for r in f.sels.ranges() {
        let l = f.li.line_of(f.src, r.head);
        if !f.line_visible(l) {
            continue;
        }
        let (mut x, mut y) = f.xy(l, f.li.col_of(f.src, r.head));
        if *r == primary {
            x += f.caret_offset.0;
            y += f.caret_offset.1;
        }
        let h = f.fs * 1.15;
        // A block / underline caret spans the char under it — a tab's full width.
        let cw = {
            let n = crate::geometry::next_char(f.src, r.head);
            if n > r.head && f.src.as_bytes()[r.head] == b'\t' {
                f.bytes_w(r.head, n)
            } else {
                f.advance
            }
        };
        let style = if f.overtype {
            S::Block
        } else {
            f.p.cursor_style
        };
        let (w, hh, top, deco) = match style {
            S::Line => (
                2.0,
                h * scale,
                y + (f.line_px - h * scale) / 2.0,
                BoxDecoration::new().color(color),
            ),
            S::LineThin => (
                1.0,
                h * scale,
                y + (f.line_px - h * scale) / 2.0,
                BoxDecoration::new().color(color),
            ),
            S::Block => (
                cw,
                f.line_px * scale,
                y + f.line_px * (1.0 - scale) / 2.0,
                BoxDecoration::new().color(with_alpha(f.theme.caret, (alpha * 0.55) as f32)),
            ),
            S::BlockOutline => (
                cw,
                f.line_px * scale,
                y + f.line_px * (1.0 - scale) / 2.0,
                BoxDecoration::new().border(Border::new(color, 1.0)),
            ),
            S::Underline => (
                cw,
                2.0,
                y + f.line_px - 2.0,
                BoxDecoration::new().color(color),
            ),
            S::UnderlineThin => (
                cw,
                1.0,
                y + f.line_px - 1.0,
                BoxDecoration::new().color(color),
            ),
        };
        layers.push(
            Positioned::new(container().width(w).height(hh).decoration(deco))
                .left(x)
                .top(top)
                .into_widget(),
        );
    }
}
