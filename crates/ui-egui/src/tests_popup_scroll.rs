//! What the tests of menus and lists that scroll share: a short click on the scroll bar must leave
//! the popup open, as egui's default (`CloseOnClick`) doesn't.

use crate::WordApp;
use egui::accesskit::Role;
use egui::{Pos2, Rect, Ui, pos2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

/// `draw` alone in a window, with the app's fonts and theme.
pub(crate) fn window(app: WordApp, draw: fn(&mut Ui, &mut WordApp)) -> Harness<'static, WordApp> {
    let mut h = Harness::builder().with_size(egui::vec2(900.0, 760.0)).build_ui_state(
        move |ui, app: &mut WordApp| {
            let ctx = ui.ctx().clone();
            app.logic(&ctx);
            // The fonts `logic` installs take effect on the next frame, as `WordApp::ui` waits.
            if app.fonts_frames < 2 {
                app.fonts_frames += 1;
                return;
            }
            draw(ui, app);
        },
        app,
    );
    h.run_steps(4);
    h
}

pub(crate) fn new_app() -> WordApp {
    WordApp::new(wordcraft_engine::Session::new(wordcraft_doc::Document::new()), Default::default())
}

/// Presses and releases at `at` without moving: the frame of the release has just run.
fn tap<S>(h: &mut Harness<'static, S>, at: Pos2) {
    h.event(egui::Event::PointerMoved(at));
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() });
    }
    h.step();
}

pub(crate) fn click<S>(h: &mut Harness<'static, S>, at: Pos2) {
    tap(h, at);
    h.run_steps(4);
}

pub(crate) fn is_open<S>(h: &Harness<'static, S>) -> bool {
    egui::Popup::is_any_open(&h.ctx)
}

/// The scroll bar of the open popup, when it has one.
pub(crate) fn bar<S>(h: &Harness<'static, S>) -> Option<Rect> {
    let in_popup = |r: &Rect| h.ctx.layer_id_at(r.center()).is_some_and(|l| l.order == egui::Order::Foreground);
    h.query_all_by_role(Role::ScrollBar).map(|n| n.rect()).filter(|r| r.height() > r.width()).find(in_popup)
}

/// Clicks near the foot of the open popup's scroll bar and checks the click landed on the bar.
pub(crate) fn click_bar<S>(h: &mut Harness<'static, S>, what: &str) {
    assert!(is_open(h), "{what}: open before the click");
    let r = bar(h).unwrap_or_else(|| panic!("{what}: the popup has a scroll bar"));
    tap(h, pos2(r.center().x, r.max.y - 14.0));
    let hit = h.ctx.interaction_snapshot(|s| s.clicked).and_then(|id| h.ctx.read_response(id));
    assert!(hit.is_some_and(|r| r.sense.senses_drag()), "{what}: the click is on the bar");
    h.run_steps(4);
}

/// The centre of the open popup's entry named `label`.
pub(crate) fn entry<S>(h: &Harness<'static, S>, label: &str) -> Pos2 {
    let in_popup = |p: &Pos2| h.ctx.layer_id_at(*p).is_some_and(|l| l.order == egui::Order::Foreground);
    h.query_all_by_label(label).map(|n| n.rect().center()).find(in_popup).unwrap_or_else(|| panic!("{label} is in the popup"))
}

/// The centre of the first button `width` wide, from the left.
pub(crate) fn button_of_width<S>(h: &Harness<'static, S>, width: f32) -> Pos2 {
    let mut rects = h.ctx.interactive_rects_last_pass();
    rects.sort_by(|a, b| a.min.x.total_cmp(&b.min.x));
    rects.iter().find(|r| (r.width() - width).abs() < 0.1).unwrap_or_else(|| panic!("a button {width} wide in {rects:?}")).center()
}
