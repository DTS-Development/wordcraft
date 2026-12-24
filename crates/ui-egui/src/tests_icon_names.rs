//! Insert › Icons names its icons in the interface's language, finds them by either name, and
//! still puts the English name in the document.

use crate::WordApp;
use crate::dialogs::Dialog;
use crate::i18n::{Lang, trc};
use crate::tests_popup_scroll::{click, new_app};
use egui::Rect;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use wordcraft_render::icon_lib::ICONS;

/// The icon picker open in `language`, with `query` typed and `selected` chosen.
fn picker(language: &str, query: &str, selected: &str) -> Harness<'static, WordApp> {
    let mut app = new_app();
    app.ui.language = language.into();
    app.dialog = Some(Dialog::Icons { query: query.into(), category: String::new(), selected: selected.into() });
    let mut h = Harness::builder().with_size(egui::vec2(1440.0, 900.0)).build_ui_state(
        |ui, app: &mut WordApp| {
            let ctx = ui.ctx().clone();
            app.logic(&ctx);
            app.ui(ui);
        },
        app,
    );
    h.run_steps(6);
    h
}

/// The icons shown, in reading order: the only 56-point squares on the screen.
fn cells(h: &Harness<'static, WordApp>) -> Vec<Rect> {
    let square = |r: &Rect| (r.width() - 56.0).abs() < 0.5 && (r.height() - 56.0).abs() < 0.5;
    h.query_all_by(|n| n.bounding_box().is_some()).map(|n| n.rect()).filter(square).collect()
}

/// The id of the only icon `query` leaves.
fn found(language: &str, query: &str) -> String {
    let mut h = picker(language, query, "");
    let cells = cells(&h);
    assert_eq!(cells.len(), 1, "{language} {query:?}");
    click(&mut h, cells[0].center());
    match &h.state().dialog {
        Some(Dialog::Icons { selected, .. }) => selected.clone(),
        d => panic!("the picker stays open: {d:?}"),
    }
}

#[test]
fn every_icon_has_a_korean_and_a_japanese_name() {
    let mut missing = Vec::new();
    for code in ["ko", "ja"] {
        let lang = Lang::from_code(code).unwrap();
        missing.extend(ICONS.iter().filter(|i| trc(lang, "icon", i.name) == i.name).map(|i| format!("{code}: {}", i.name)));
    }
    assert!(missing.is_empty(), "{} untranslated: {missing:#?}", missing.len());
    let ja = Lang::from_code("ja").unwrap();
    assert_eq!(trc(ja, "icon", "Group"), "グループ", "the people, not the Group command");
}

#[test]
fn icon_tooltips_and_the_chosen_name_are_in_the_interface_language() {
    for (language, name) in [("en", "Light Bulb"), ("ko", "전구"), ("ja", "電球")] {
        let mut h = picker(language, "bulb", "");
        assert!(h.query_by_label(name).is_none(), "{language}: nothing named yet");
        let at = cells(&h)[0].center();
        h.event(egui::Event::PointerMoved(at));
        h.run_steps(60);
        assert!(h.query_by_label(name).is_some(), "{language}: the tooltip says {name}");
        let h = picker(language, "", "lightbulb");
        assert!(h.query_by_label(name).is_some(), "{language}: the chosen icon is named {name}");
    }
}

#[test]
fn icons_are_found_by_their_english_and_translated_names() {
    for (language, queries) in [("ko", ["light bulb", "전구", "전구 bulb"]), ("ja", ["light bulb", "電球", "電球 bulb"])] {
        for q in queries {
            assert_eq!(found(language, q), "lightbulb", "{language} {q:?}");
        }
    }
    assert!(cells(&picker("en", "전구", "")).is_empty(), "another language's names don't match");
}

#[test]
fn an_inserted_icon_is_described_in_english_whatever_the_language() {
    let alt = |language: &str| {
        let mut h = picker(language, "bulb", "lightbulb");
        let label = trc(Lang::from_code(language).unwrap(), "", "Insert");
        let button = h.query_all_by_role_and_label(egui::accesskit::Role::Button, label).map(|n| n.rect()).max_by(|a, b| a.top().total_cmp(&b.top()));
        click(&mut h, button.unwrap().center());
        assert!(h.state().dialog.is_none(), "{language}: inserted");
        format!("{:?}", h.state().session.doc)
    };
    for language in ["en", "ko", "ja"] {
        assert!(alt(language).contains("alt: \"Light Bulb\""), "{language}");
    }
}
