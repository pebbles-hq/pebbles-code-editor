//! VS Code parity features driven through the headless harness: gutter change bars + peek +
//! revert/stage, the overview ruler, relative line numbers, linked tag editing, links,
//! colour picker, Unicode highlighting, cursor styles, folded badges.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use pebbles::core::create_root_signal;
use pebbles::prelude::*;
use pebbles_code_editor::{
    ChangeHunk, CursorBlinking, CursorStyle, DiffHunkAction, LineNumbers, code_editor,
    editor_controller, lang,
};
use pebbles_testing::Harness;

const LINE: f64 = 13.5 * 1.6;
fn row_y(line: usize) -> f64 {
    10.0 + line as f64 * LINE + LINE / 2.0
}

fn tap_label(h: &mut Harness, label: &str) {
    let node = h
        .semantics_tree()
        .into_iter()
        .find(|n| n.props.label == label)
        .unwrap_or_else(|| panic!("no {label:?} in the semantics tree"));
    if std::env::var("DBG").is_ok() {
        for n in h.semantics_tree() {
            eprintln!("{:?} {:?} {:?}", n.props.role, n.props.label, n.bounds);
        }
    }
    let c = node.bounds.center();
    h.click(Offset::new(c.x, c.y));
}

#[test]
fn change_bars_peek_revert_and_stage() {
    let base = create_root_signal(String::from("a\nb\nc\nd"));
    let code = create_root_signal(String::from("a\nX\nc\nd\ne"));
    let staged: Rc<RefCell<Vec<(ChangeHunk, String)>>> = Rc::default();
    let st = staged.clone();
    let mut h = Harness::new().window(700.0, 400.0);
    h.mount_widget(
        code_editor(code)
            .height(380.0)
            .change_baseline(base)
            .on_stage_hunk(move |hk, text| st.borrow_mut().push((hk.clone(), text.to_string())))
            .autofocus(),
    );
    h.frames(3);
    // Click the modified bar on line 1 (far left of the gutter): the peek opens.
    h.tap(Offset::new(1.0, row_y(1)));
    h.frames(2);
    assert!(h.find_text("Modified · change 1 of 2"), "peek header");
    assert!(h.find_text("- b"), "base line shown");
    tap_label(&mut h, "Stage");
    h.frames(2);
    assert_eq!(staged.borrow().len(), 1);
    assert_eq!(staged.borrow()[0].1, "X");
    // Reopen and revert.
    h.tap(Offset::new(1.0, row_y(1)));
    h.frames(2);
    tap_label(&mut h, "Revert");
    h.frames(2);
    assert_eq!(code.get(), "a\nb\nc\nd\ne");
    // The added last line: revert removes it.
    h.tap(Offset::new(1.0, row_y(4)));
    h.frames(2);
    assert!(h.find_text("Added · change 1 of 1"));
    tap_label(&mut h, "Revert");
    h.frames(2);
    assert_eq!(code.get(), "a\nb\nc\nd");
}

#[test]
fn relative_line_numbers() {
    let code = create_root_signal(String::from("a\nb\nc\nd"));
    let ctrl = editor_controller();
    let mut h = Harness::new().window(500.0, 300.0);
    h.mount_widget(
        code_editor(code)
            .height(280.0)
            .line_numbers(LineNumbers::Relative)
            .controller(ctrl),
    );
    ctrl.set_cursor(2, 0);
    h.frames(3);
    // Caret line shows its absolute number (3); the others show distances 2, 1, 1.
    assert!(h.find_text("3"));
    assert_eq!(h.find_all_text("1").len(), 2);
    assert!(h.find_text("2"));
    assert!(!h.find_text("4"));
}

#[test]
fn linked_editing_renames_the_closing_tag() {
    let code = create_root_signal(String::from("<div>x</div>"));
    let ctrl = editor_controller();
    let mut h = Harness::new().window(500.0, 300.0);
    h.mount_widget(
        code_editor(code)
            .language(lang::by_name("html"))
            .height(280.0)
            .controller(ctrl)
            .autofocus(),
    );
    h.frames(2);
    ctrl.set_cursor(0, 4); // after "<div"
    h.frames(2);
    h.key(KeyInput::Backspace);
    h.key(KeyInput::Backspace);
    h.key(KeyInput::Backspace);
    for c in ["s", "p", "a", "n"] {
        h.key(KeyInput::Insert(c.into()));
    }
    assert_eq!(code.get(), "<span>x</span>");
    // One undo step per keystroke pair: undo restores both tags together.
    h.key(KeyInput::Undo);
    assert_eq!(code.get(), "<spa>x</spa>");
}

#[test]
fn ctrl_click_opens_links() {
    let code = create_root_signal(String::from("see https://example.com/x now"));
    let opened: Rc<RefCell<Vec<String>>> = Rc::default();
    let o = opened.clone();
    let mut h = Harness::new().window(700.0, 300.0);
    h.mount_widget(
        code_editor(code)
            .gutter(false)
            .height(280.0)
            .on_open_link(move |u| o.borrow_mut().push(u.to_string()))
            .autofocus(),
    );
    h.frames(2);
    pebbles::core::keyboard::set_modifiers(false, true, false, false);
    let adv = 13.5 * 0.6;
    h.click(Offset::new(14.0 + 10.0 * adv, row_y(0)));
    pebbles::core::keyboard::set_modifiers(false, false, false, false);
    assert_eq!(opened.borrow().as_slice(), ["https://example.com/x"]);
}

/// A colour as Flutter writes it has a swatch before its name and keeps its notation; a colour the caller names shows one too, but
/// pressing it opens nothing.
#[test]
fn flutter_colours_and_named_colours_have_a_swatch() {
    let text = "a: Color(0xFFFF0000), b: scheme.primary";
    let code = create_root_signal(String::from(text));
    let mut h = Harness::new().window(700.0, 400.0);
    h.mount_widget(
        code_editor(code)
            .language(lang::by_name("dart"))
            .gutter(false)
            .color_names(Rc::new(vec![("scheme.primary".into(), [9, 8, 7, 255])]))
            .height(380.0),
    );
    h.frames(2);
    let adv = 13.5 * 0.6;
    let sz = (LINE * 0.55).min(adv * 1.2);
    let before = |col: f64| Offset::new(14.0 + col * adv - sz / 2.0 - 1.0, row_y(0));
    let field_of = |h: &mut Harness, hex: &str| {
        h.semantics_tree()
            .into_iter()
            .find(|n| n.props.value.as_deref() == Some(hex))
            .map(|n| n.bounds)
    };
    h.click(before(25.0));
    h.frames(2);
    assert!(
        field_of(&mut h, "#090807").is_none(),
        "a name has no picker"
    );
    h.click(before(3.0));
    h.frames(2);
    let f = field_of(&mut h, "#ff0000").expect("picker hex field");
    h.click(Offset::new(f.center().x, f.center().y));
    h.key(KeyInput::SelectAll);
    h.key(KeyInput::Insert("#00ff0080".into()));
    h.key(KeyInput::Enter);
    h.frames(2);
    assert_eq!(code.get(), "a: Color(0x8000FF00), b: scheme.primary");
}

#[test]
fn colour_swatch_opens_picker_and_applies() {
    let code = create_root_signal(String::from("a { color: #ff0000; }"));
    let mut h = Harness::new().window(700.0, 400.0);
    h.mount_widget(
        code_editor(code)
            .language(lang::by_name("css"))
            .gutter(false)
            .height(380.0),
    );
    h.frames(2);
    // The swatch sits just left of the literal (column 11).
    let adv = 13.5 * 0.6;
    let sz = (LINE * 0.55).min(adv * 1.2);
    let swatch = Offset::new(14.0 + 11.0 * adv - sz / 2.0 - 1.0, row_y(0));
    let field_of = |h: &mut Harness, hex: &str| {
        h.semantics_tree()
            .into_iter()
            .find(|n| n.props.value.as_deref() == Some(hex))
            .map(|n| n.bounds)
    };
    // Open, press into the hex field (a real click: the press blurs first, like the shell),
    // then Escape dismisses without applying.
    h.click(swatch);
    h.frames(2);
    let f = field_of(&mut h, "#ff0000").expect("picker hex field");
    h.click(Offset::new(f.center().x, f.center().y));
    h.frames(1);
    // The press focused the field (typing edits the field, not the document).
    h.key(KeyInput::Insert("z".into()));
    h.frames(1);
    assert!(
        field_of(&mut h, "#ff0000z").is_some(),
        "the click focused the hex field"
    );
    assert_eq!(code.get(), "a { color: #ff0000; }");
    h.key(KeyInput::Escape);
    h.frames(2);
    assert!(
        field_of(&mut h, "#ff0000").is_none(),
        "Escape closes the picker"
    );
    assert_eq!(code.get(), "a { color: #ff0000; }");
    // Reopen, click the field, replace the value, submit.
    h.click(swatch);
    h.frames(2);
    let f = field_of(&mut h, "#ff0000").expect("picker hex field");
    h.click(Offset::new(f.center().x, f.center().y));
    h.key(KeyInput::SelectAll);
    h.key(KeyInput::Insert("#00ff00".into()));
    h.key(KeyInput::Enter);
    h.frames(2);
    assert_eq!(code.get(), "a { color: #00ff00; }");
    // Reopen and click the first preset in the swatch grid (below the field row).
    h.click(swatch);
    h.frames(2);
    let f = field_of(&mut h, "#00ff00").expect("picker hex field");
    let panel_left = 14.0 + 11.0 * adv;
    h.click(Offset::new(
        panel_left + 8.0 + 2.0 + 8.0,
        f.y1 + 6.0 + 2.0 + 8.0,
    ));
    h.frames(2);
    assert_eq!(code.get(), "a { color: #f44336; }");
}

#[test]
fn folding_shows_a_line_count_badge() {
    let code = create_root_signal(String::from("fn a() {\n    x\n    y\n}\n"));
    let folds = create_root_signal(BTreeSet::from([0usize]));
    let mut h = Harness::new().window(500.0, 300.0);
    h.mount_widget(code_editor(code).height(280.0).folds(folds));
    h.frames(3);
    assert!(h.find_text("⋯ 2 lines"));
}

#[test]
fn cursor_styles_and_blinking_render() {
    for style in [
        CursorStyle::Line,
        CursorStyle::LineThin,
        CursorStyle::Block,
        CursorStyle::BlockOutline,
        CursorStyle::Underline,
        CursorStyle::UnderlineThin,
    ] {
        for blink in [
            CursorBlinking::Blink,
            CursorBlinking::Smooth,
            CursorBlinking::Phase,
            CursorBlinking::Expand,
            CursorBlinking::Solid,
        ] {
            let code = create_root_signal(String::from("abc\n\u{200B}x\u{1}"));
            let mut h = Harness::new().window(400.0, 200.0);
            h.mount_widget(
                code_editor(code)
                    .height(180.0)
                    .cursor_style(style)
                    .cursor_blinking(blink)
                    .smooth_caret(true)
                    .autofocus(),
            );
            h.frames(2);
            h.key(KeyInput::Move {
                motion: Motion::Right,
                extend: false,
            });
            h.frames(2);
        }
    }
}

#[test]
fn control_characters_render_as_symbols() {
    let code = create_root_signal(String::from("a\u{1}b"));
    let mut h = Harness::new().window(400.0, 200.0);
    h.mount_widget(code_editor(code).height(180.0));
    h.frames(2);
    assert!(h.find_text("␁"));
}

#[test]
fn hovering_the_fold_badge_previews_the_hidden_lines() {
    let code = create_root_signal(String::from("fn a() {\n    hidden_x\n    hidden_y\n}\n"));
    let folds = create_root_signal(BTreeSet::from([0usize]));
    let mut h = Harness::new().window(500.0, 300.0);
    h.mount_widget(View::new(
        Color::from_rgba8(255, 255, 255, 255),
        pebbles::widgets::overlay::OverlayHost::wrap(code_editor(code).height(280.0).folds(folds)),
    ));
    h.frames(3);
    assert!(!h.find_text("    hidden_x"));
    // Sweep the first line until the pointer is over the badge and the preview opens.
    let mut shown = false;
    for (x, y) in (0..400).step_by(6).flat_map(|x| [(x, 8), (x, 14), (x, 20)]) {
        h.hover(Offset::new(x as f64, y as f64));
        h.advance(0.8);
        h.frames(2);
        if h.find_text("    hidden_x") && h.find_text("    hidden_y") {
            shown = true;
            break;
        }
    }
    assert!(shown, "fold preview tooltip lists the hidden lines");
    assert!(h.find_text("⋯ 2 lines"));
}

#[test]
fn breakpoint_margin_toggles_and_breakpoints_follow_edits() {
    pebbles::widgets::overlay::init();
    pebbles::core::focus::init();
    let code = create_root_signal(String::from("a\nb\nc\n"));
    let bps = create_root_signal(BTreeSet::from([2usize]));
    let mut h = Harness::new().window(500.0, 300.0);
    h.mount_widget(code_editor(code).height(280.0).breakpoints(bps).autofocus());
    h.frames(3);
    // Clicking down the glyph margin toggles a breakpoint on some line; a second click
    // on the same spot toggles it off again.
    let mut hit = None;
    for y in (2..80).step_by(3) {
        let at = Offset::new(8.0, y as f64);
        h.click(at);
        if bps.get() != BTreeSet::from([2usize]) {
            hit = Some(at);
            break;
        }
    }
    let at = hit.expect("a click in the margin toggles a breakpoint");
    let toggled = bps.get();
    h.click(at);
    assert_eq!(bps.get(), BTreeSet::from([2usize]), "{toggled:?}");
    bps.set(BTreeSet::from([1, 2]));
    h.frames(1);
    // Inserting a line at the top shifts both down.
    code.set(String::from("x\na\nb\nc\n"));
    h.frames(2);
    assert_eq!(bps.get(), BTreeSet::from([2, 3]));
    // Deleting the line holding a breakpoint collapses it onto the edit line.
    code.set(String::from("x\na\nc\n"));
    h.frames(2);
    assert_eq!(bps.get(), BTreeSet::from([2]));
}

#[test]
fn breakpoint_marks_render_kinds_follow_edits_and_route_clicks_and_menus() {
    use pebbles_code_editor::{BreakpointMark, EditorMenuItem, StackFrameLine};
    use std::collections::BTreeMap;
    pebbles::widgets::overlay::init();
    pebbles::core::focus::init();
    let code = create_root_signal(String::from("a\nb\nc\nd\n"));
    let cond = BreakpointMark {
        condition: Some("x > 1".into()),
        ..BreakpointMark::default()
    };
    let log = BreakpointMark {
        log_message: Some("hi".into()),
        verified: false,
        ..BreakpointMark::default()
    };
    let off = BreakpointMark {
        enabled: false,
        ..BreakpointMark::default()
    };
    let marks = create_root_signal(BTreeMap::from([(0usize, cond), (1, log), (2, off)]));
    let frames = create_root_signal(vec![StackFrameLine { line: 3, top: true }]);
    let clicked = Rc::new(RefCell::new(Vec::<usize>::new()));
    let c2 = clicked.clone();
    let menu_line = Rc::new(RefCell::new(None::<usize>));
    let m2 = menu_line.clone();
    let mut h = Harness::new().window(500.0, 300.0);
    h.mount_widget(View::new(
        Color::from_rgba8(255, 255, 255, 255),
        pebbles::widgets::overlay::OverlayHost::wrap(
            code_editor(code)
                .height(280.0)
                .breakpoint_marks(marks)
                .stack_frame_lines(frames)
                .on_breakpoint_click(move |l| c2.borrow_mut().push(l))
                .breakpoint_menu(move |l| {
                    let m = m2.clone();
                    vec![EditorMenuItem::new("bp", "Remove Breakpoint", move |_| {
                        *m.borrow_mut() = Some(l)
                    })]
                }),
        ),
    ));
    h.frames(3);
    let labels: Vec<String> = h
        .semantics_tree()
        .into_iter()
        .map(|n| n.props.label)
        .collect();
    for l in [
        "Conditional breakpoint line 1",
        "Unverified logpoint line 2",
        "Disabled breakpoint line 3",
        "Glyph margin line 4",
        "Current statement line 4",
    ] {
        assert!(labels.iter().any(|x| x == l), "{l}: {labels:?}");
    }
    let at = |h: &Harness, l: &str| {
        let b = h
            .semantics_tree()
            .into_iter()
            .find(|n| n.props.label == l)
            .unwrap()
            .bounds;
        Offset::new((b.x0 + b.x1) / 2.0, (b.y0 + b.y1) / 2.0)
    };
    // A click goes to the host (no toggle of its own).
    let p = at(&h, "Glyph margin line 4");
    h.click(p);
    assert_eq!(*clicked.borrow(), vec![3]);
    assert_eq!(marks.get().len(), 3);
    // The right-click menu is the host's.
    let p = at(&h, "Disabled breakpoint line 3");
    h.ui.dispatch_secondary_tap_down(p);
    h.ui.dispatch_secondary_tap_up(p);
    h.frames(2);
    assert!(h.find_text("Remove Breakpoint"));
    // Marks follow edits above them.
    code.set(String::from("aX\nY\nb\nc\nd\n"));
    h.frames(2);
    assert_eq!(
        marks.get().keys().copied().collect::<Vec<_>>(),
        vec![0, 2, 3]
    );
}

#[test]
fn side_by_side_diff_editor_scrolls_both_sides_together() {
    pebbles::widgets::overlay::init();
    pebbles::core::focus::init();
    let base: String = (0..200).map(|i| format!("line {i}\n")).collect();
    let cur = base.replace("line 5\n", "line five\n");
    let original = create_root_signal(base);
    let modified = create_root_signal(cur);
    let offsets = Rc::new(RefCell::new(Vec::<f64>::new()));
    let o2 = offsets.clone();
    let mut h = Harness::new().window(800.0, 300.0);
    // (A component root needs the shell's `View` for pointer routing in the harness.)
    h.mount_widget(View::new(
        Color::from_rgba8(255, 255, 255, 255),
        pebbles_code_editor::diff_editor(original, modified)
            .height(280.0)
            .configure(move |e| {
                let o = o2.clone();
                e.on_scroll(move |y| o.borrow_mut().push(y))
            }),
    ));
    h.frames(3);
    // Wheel over the left (original) side.
    pebbles::core::keyboard::set_modifiers(false, false, false, false);
    h.scroll(Offset::new(200.0, 150.0), 200.0);
    h.advance(1.0);
    h.frames(3);
    let o = offsets.borrow();
    let moved: Vec<f64> = o.iter().copied().filter(|&y| y > 1.0).collect();
    assert!(moved.len() >= 2, "both sides scrolled: {o:?}");
    assert!(moved.windows(2).any(|w| (w[0] - w[1]).abs() < 0.5), "{o:?}");
    // Editing the modified side keeps the original untouched.
    assert!(original.get().contains("line 5\n"));
}

#[test]
fn diff_editor_collapses_unchanged_regions_and_runs_hunk_buttons() {
    for side_by_side in [true, false] {
        pebbles::widgets::overlay::init();
        pebbles::core::focus::init();
        let base: String = (0..60).map(|i| format!("line {i}\n")).collect();
        let cur = base
            .replace("line 10\n", "line ten\n")
            .replace("line 40\n", "  line 40  \n");
        let original = create_root_signal(base.clone());
        let modified = create_root_signal(cur);
        let staged: Rc<RefCell<Vec<(ChangeHunk, String)>>> = Rc::default();
        let st = staged.clone();
        let mut h = Harness::new().window(900.0, 400.0);
        h.mount_widget(View::new(
            Color::from_rgba8(255, 255, 255, 255),
            pebbles_code_editor::diff_editor(original, modified)
                .side_by_side(side_by_side)
                .height(380.0)
                .ignore_whitespace(true)
                .collapse_unchanged(true)
                .hunk_actions(vec![
                    DiffHunkAction::host("Stage Change", tabler::PLUS, move |hk, t| {
                        st.borrow_mut().push((hk.clone(), t.to_string()))
                    }),
                    DiffHunkAction::revert(),
                ]),
        ));
        h.frames(3);
        // Whitespace-only line 40 is unchanged: one hunk, so two collapsed regions
        // (lines 1..7 above, 14..61 below; line 0 stays visible).
        let labels: Vec<String> = h
            .semantics_tree()
            .into_iter()
            .map(|n| n.props.label)
            .collect();
        let bars = |l: &[String], s: &str| l.iter().filter(|x| x.as_str() == s).count();
        let sides = if side_by_side { 2 } else { 1 };
        assert_eq!(bars(&labels, "Expand 6 hidden lines"), sides, "{labels:?}");
        assert_eq!(bars(&labels, "Expand 47 hidden lines"), sides, "{labels:?}");
        assert_eq!(bars(&labels, "Stage Change"), 1, "{labels:?}");
        assert!(!h.find_text("line 30"), "collapsed lines are not rendered");
        tap_label(&mut h, "Expand 47 hidden lines");
        h.frames(3);
        assert!(h.find_text("line 30"), "expanded");
        tap_label(&mut h, "Stage Change");
        h.frames(2);
        assert_eq!(staged.borrow().len(), 1);
        assert_eq!(staged.borrow()[0].1, "line ten");
        tap_label(&mut h, "Revert Change");
        h.frames(2);
        assert!(modified.get().contains("line 10\n"), "reverted");
        assert!(
            modified.get().contains("  line 40  \n"),
            "whitespace change kept"
        );
    }
}

#[test]
fn bracket_pair_guides_and_active_indent_guide_render() {
    let count = |guides: bool, indent: bool| {
        pebbles::widgets::overlay::init();
        pebbles::core::focus::init();
        let code = create_root_signal(String::from("fn a() {\n    if x {\n        y\n    }\n}\n"));
        let ctrl = pebbles_code_editor::editor_controller();
        let mut h = Harness::new().window(500.0, 300.0);
        h.mount_widget(
            code_editor(code)
                .height(280.0)
                .bracket_pair_guides(guides)
                .indent_guides(indent)
                .controller(ctrl)
                .autofocus(),
        );
        h.frames(3);
        ctrl.set_cursor(2, 8);
        h.frames(2);
        h.render_node_count()
    };
    assert!(
        count(true, false) > count(false, false),
        "bracket pair guides"
    );
    assert!(count(false, true) > count(false, false), "indent guides");
}

#[test]
fn find_replace_shows_match_count_and_replaces_all() {
    let code = create_root_signal(String::from("foo bar foo baz foo"));
    let mut h = Harness::new().window(700.0, 300.0);
    h.mount_widget(View::new(
        Color::from_rgba8(255, 255, 255, 255),
        code_editor(code).height(280.0).autofocus(),
    ));
    h.frames(3);
    h.key(KeyInput::Replace);
    h.frames(2);
    let find_field = h
        .semantics_tree()
        .into_iter()
        .find(|n| n.props.label == "Find")
        .expect("find field")
        .bounds
        .center();
    let _ = find_field;
    // Ctrl+H seeds the query from the word at the caret ("foo"), selected: typing
    // replaces it.
    assert!(h.find_text("1/3"), "seeded query counts matches");
    h.key(KeyInput::Insert("ba".into()));
    h.frames(2);
    assert!(h.find_text("1/2"), "typing replaced the seeded query");
    h.key(KeyInput::SelectAll);
    h.key(KeyInput::Insert("foo".into()));
    h.frames(2);
    assert_eq!(
        code.get(),
        "foo bar foo baz foo",
        "typing went to the find field"
    );
    assert!(h.find_text("1/3"), "match count shown");
    let center = |label: &str, h: &Harness| {
        let n = h
            .semantics_tree()
            .into_iter()
            .find(|n| n.props.label == label)
            .unwrap_or_else(|| panic!("{label}"));
        let c = n.bounds.center();
        Offset::new(c.x, c.y)
    };
    // Replace All with the (empty) replacement removes every match in one step.
    let all = center("All", &h);
    h.click(all);
    h.frames(2);
    assert_eq!(code.get(), " bar  baz ");
}

#[test]
fn overview_ruler_and_current_line_highlight_render() {
    let count = |ruler: bool, current: bool| {
        pebbles::widgets::overlay::init();
        pebbles::core::focus::init();
        let src: String = (0..300).map(|i| format!("line {i} foo\n")).collect();
        let code = create_root_signal(src.clone());
        let base = create_root_signal(src.replace("line 7 foo", "line seven"));
        let mut h = Harness::new().window(500.0, 300.0);
        h.mount_widget(
            code_editor(code)
                .height(280.0)
                .diff_base(base)
                .overview_ruler(ruler)
                .current_line(current)
                .autofocus(),
        );
        h.frames(3);
        h.render_node_count()
    };
    // Cursor + change marks in the scrollbar ruler.
    assert!(
        count(true, true) > count(false, true) + 1,
        "overview ruler marks"
    );
    assert!(count(true, true) > count(true, false), "current-line band");
}
