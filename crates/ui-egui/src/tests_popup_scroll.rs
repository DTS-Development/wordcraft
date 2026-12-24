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
    // Dialogs are in the foreground too, and a popup can cover a bar of theirs: the popup is the
    // area on top, and its bar lies wholly inside it.
    let top = h.ctx.memory(|m| m.areas().top_layer_id(egui::Order::Foreground)).and_then(|l| h.ctx.memory(|m| m.area_rect(l.id)));
    let in_popup = |r: &Rect| top.is_some_and(|t| t.contains_rect(*r));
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

/// The whole editor with the page focused.
fn editor(app: WordApp) -> Harness<'static, WordApp> {
    let mut h = Harness::builder().with_size(egui::vec2(1440.0, 900.0)).build_ui_state(
        |ui, app: &mut WordApp| {
            let ctx = ui.ctx().clone();
            app.logic(&ctx);
            app.ui(ui);
        },
        app,
    );
    h.state_mut().canvas.want_focus = true;
    h.run_steps(6);
    assert!(h.state().canvas.focused, "the page starts with the keyboard");
    h
}

fn document(h: &Harness<'static, WordApp>) -> String {
    format!("{:?}", h.state().session.doc)
}

/// A letter, Backspace, Delete and, with `enter`, Enter, each checked against the document as it was.
fn type_into(h: &mut Harness<'static, WordApp>, what: &str, enter: bool) {
    let before = document(h);
    let key = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() };
    for e in
        [egui::Event::Text("Z".into()), key(egui::Key::Backspace), key(egui::Key::Delete)].into_iter().chain(enter.then(|| key(egui::Key::Enter)))
    {
        let name = format!("{e:?}");
        h.event(e);
        h.run_steps(2);
        assert!(document(h) == before, "{what}: {name} changed the document");
    }
}

/// What the tests below rule out: with no menu open, the same letter does reach the document.
#[test]
fn a_letter_reaches_the_document_with_no_menu_open() {
    let mut h = editor(new_app());
    let before = document(&h);
    h.event(egui::Event::Text("Z".into()));
    h.run_steps(2);
    assert!(document(&h) != before);
}

/// The same as below for the drop-downs of dialogs.
#[test]
fn keys_after_a_click_on_a_drop_downs_scroll_bar_leave_the_document_alone() {
    let mut opened = Vec::new();
    for name in ["symbol", "borders", "envelopes", "labels"] {
        let start = || {
            let mut a = new_app();
            a.run("text.insert", serde_json::json!({"text": "word"})).unwrap();
            a.run("select.all", serde_json::json!({})).unwrap();
            let mut h = editor(a);
            let dialog = crate::dialogs::Dialog::open(name, h.state_mut());
            h.state_mut().dialog = dialog;
            h.run_steps(4);
            h
        };
        let boxes: Vec<Pos2> = start().query_all_by_role(Role::ComboBox).map(|n| n.rect().center()).collect();
        for at in boxes {
            let mut h = start();
            click(&mut h, at);
            if is_open(&h) && bar(&h).is_some() {
                let what = format!("{name} {at:?}");
                click_bar(&mut h, &what);
                assert!(is_open(&h), "{what}: the bar leaves the list open");
                // Enter is the dialog's OK, list open or not.
                type_into(&mut h, &what, false);
                opened.push(what);
            }
        }
    }
    assert!(opened.len() >= 5, "{opened:?}");
}

/// A menu left open by a click on its scroll bar doesn't let what is typed next into the document.
/// Every control of the tabs with such menus is clicked; the ones that open a scrolling popup count.
#[test]
fn keys_after_a_click_on_a_menus_scroll_bar_leave_the_document_alone() {
    use serde_json::json;
    for (tab, least) in [("Home", 6), ("Insert", 1), ("Equation", 3)] {
        let start = || {
            let mut a = new_app();
            for _ in 0..15 {
                a.run("text.insert", json!({"text": "word"})).unwrap();
                a.run("select.all", json!({})).unwrap();
                a.run("format.bold", json!({})).unwrap();
                a.run("format.italic", json!({})).unwrap();
                a.run("caret.docEnd", json!({})).unwrap();
            }
            if tab == "Equation" {
                a.run("insert.equation", json!({})).unwrap();
            } else {
                a.run("select.all", json!({})).unwrap();
            }
            let mut h = editor(a);
            h.state_mut().ui.tab = tab.into();
            h.state_mut().ui.mini_toolbar = true;
            h.run_steps(3);
            h
        };
        let h = start();
        let small = |r: &Rect| r.width() < 200.0 && r.height() < 100.0 && r.width() > 8.0;
        // The title bar and ribbon, and the mini toolbar over the page.
        let mini = h.ctx.data(|d| d.get_temp::<[Rect; 2]>(crate::mini_toolbar::shown_id())).map_or(Rect::NOTHING, |[bar, _]| bar);
        let controls: Vec<Rect> =
            h.ctx.interactive_rects_last_pass().into_iter().filter(|r| small(r) && (r.max.y < 190.0 || mini.contains(r.center()))).collect();
        let undo_list = h.ctx.read_response(crate::chrome::undo_list_button_id()).unwrap().rect;
        let mut undo_list_typed = false;
        let mut opened = Vec::new();
        for r in controls {
            let mut h = start();
            click(&mut h, r.center());
            if !is_open(&h) || bar(&h).is_none() {
                continue;
            }
            let what = format!("{tab} {r:?}");
            click_bar(&mut h, &what);
            if is_open(&h) {
                type_into(&mut h, &what, true);
                undo_list_typed |= undo_list.contains(r.center());
                opened.push(what);
            }
        }
        assert!(opened.len() >= least, "{tab}: {opened:?}");
        assert!(undo_list_typed, "{tab}: the Undo list is among them: {opened:?}");
    }
}

/// The font box's list drops while a name is typed: Enter picks a font and closes it, and a click
/// on its scroll bar gives the box the keyboard back.
#[test]
fn keys_after_enter_or_a_bar_click_in_the_font_box_leave_the_document_alone() {
    for enter in [true, false] {
        let mut a = new_app();
        a.run("text.insert", serde_json::json!({"text": "word"})).unwrap();
        let mut h = editor(a);
        let font = h.state_mut().session.run("format.state", &serde_json::json!({})).unwrap()["font"].as_str().unwrap().to_string();
        let field = h.query_all_by_role(Role::TextInput).find(|n| n.value().is_some_and(|v| v == font)).unwrap().rect().center();
        click(&mut h, field);
        assert!(!h.state().canvas.focused, "the font box has the keyboard");
        h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
        h.step();
        h.event(egui::Event::Text("a".into()));
        h.run_steps(3);
        if enter {
            h.key_press(egui::Key::Enter);
            h.run_steps(3);
        } else {
            // Cleared, the box lists every font.
            h.key_press(egui::Key::Backspace);
            h.run_steps(3);
            let bar = h
                .query_all_by_role(Role::ScrollBar)
                .map(|n| n.rect())
                .find(|r| h.ctx.layer_id_at(r.center()).is_some_and(|l| l.order == egui::Order::Tooltip))
                .expect("the list scrolls");
            click(&mut h, pos2(bar.center().x, bar.max.y - 14.0));
        }
        // After a bar click the box has the keyboard, and Enter picks a font.
        type_into(&mut h, if enter { "after Enter" } else { "after a bar click" }, enter);
    }
}
