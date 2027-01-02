//! What a keystroke draws: the editor once, and of the visible rows only the one that was typed in.

use pebbles::core::create_root_signal;
use pebbles::prelude::*;
use pebbles_code_editor::{code_editor, debug};
use pebbles_testing::Harness;

const H: f64 = 400.0;

fn mount() -> Harness {
    pebbles::core::keyboard::set_modifiers(false, false, false, false);
    let src: String = (0..3000)
        .map(|i| format!("fn f{i}() {{\n    let v = {i};\n}}\n"))
        .collect();
    let code = create_root_signal(src);
    let mut h = Harness::new().window(900.0, H);
    h.mount_widget(
        code_editor(code)
            .language(pebbles_code_editor::lang::by_name("rust"))
            .height(H)
            .minimap(true)
            .sticky_scroll(true),
    );
    h.frames(3);
    h.click(Offset::new(300.0, 200.0));
    h.settle();
    h
}

fn renders(name: &str) -> u64 {
    debug::slice_stats()
        .into_iter()
        .find(|e| e.0 == name)
        .map_or(0, |e| e.1)
}

#[test]
fn a_keystroke_draws_the_row_it_is_typed_in() {
    let mut h = mount();
    h.press("a");
    h.settle();
    for c in "bcdefg".chars() {
        let r0 = debug::render_count();
        debug::reset_slices();
        h.press(&c.to_string());
        h.settle();
        assert_eq!(debug::render_count() - r0, 1, "{c}: the editor");
        // Once with the old colours moved along, and again when the line is parsed.
        let rows = renders("row");
        assert!((1..=3).contains(&rows), "{c}: {rows} rows drawn");
    }
}
