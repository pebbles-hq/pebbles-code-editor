//! Form-field editors: `tab_stop` puts the editor in Pebbles' Tab order, `tab_moves_focus`
//! makes Tab leave it instead of indenting; the default editor stays out of the order.

use pebbles::core::{Ui, create_root_signal};
use pebbles::prelude::*;
use pebbles::render::TextEnv;
use pebbles_code_editor::code_editor;

const SIZE: Size = Size {
    width: 500.0,
    height: 300.0,
};

fn settle(ui: &mut Ui, env: &mut TextEnv) {
    for _ in 0..4 {
        ui.rebuild_if_dirty();
        ui.layout(env, SIZE);
    }
}

fn mount(root: AnyWidget) -> (Ui, TextEnv) {
    pebbles::widgets::overlay::init();
    pebbles::core::focus::init();
    let mut ui = Ui::new();
    let mut env = TextEnv::new();
    ui.mount_root(View::new(Color::from_rgba8(255, 255, 255, 255), root).into_widget());
    settle(&mut ui, &mut env);
    (ui, env)
}

#[test]
fn tab_stop_editor_joins_the_order_and_tab_leaves_it() {
    let text = create_root_signal(String::from("a"));
    let (mut ui, mut env) = mount(
        code_editor(text)
            .tab_stop(true)
            .tab_moves_focus(true)
            .height(40.0)
            .into_widget(),
    );
    assert_eq!(
        pebbles::core::focus::registered_nodes(ui.window_id()).len(),
        1
    );
    ui.focus_move(true);
    assert!(pebbles::core::focus::editor_is_focused());
    assert!(
        !pebbles::core::focus::focused_wants_tab(),
        "Tab moves focus on"
    );
    settle(&mut ui, &mut env);
}

#[test]
fn tab_stop_editor_without_tab_moves_focus_still_indents() {
    let text = create_root_signal(String::from("a"));
    let (mut ui, _env) = mount(code_editor(text).tab_stop(true).height(40.0).into_widget());
    ui.focus_move(true);
    assert!(
        pebbles::core::focus::focused_wants_tab(),
        "multi-line: Tab stays indent"
    );
}

#[test]
fn default_editor_is_not_a_tab_stop() {
    let text = create_root_signal(String::from("a"));
    let (ui, _env) = mount(code_editor(text).height(40.0).into_widget());
    assert!(pebbles::core::focus::registered_nodes(ui.window_id()).is_empty());
}
