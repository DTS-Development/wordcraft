//! A font the host page uploads in a bundled Korean font's name, on the page and in the PDF. In a
//! test program of its own: it changes the process's fonts. Needs the PPM font set and its names
//! (`CRAFT_FONTS_DIR=ppm/fonts-ko`, `--features wordcraft-fonts/ppm-host`); does nothing without.

use wordcraft_doc::{CharProps, Document, Paragraph, para_block};
use wordcraft_fonts::{CRAFT_FONTS, FontDb};
use wordcraft_layout::display::{DisplayOptions, Draw, page_display};
use wordcraft_layout::{LayoutCache, LayoutOptions, layout};
use wordcraft_pdf::{PdfOptions, export_layout};

fn font(family: &str) -> &'static [u8] {
    CRAFT_FONTS.iter().find(|f| f.family == family && f.style == "Regular").unwrap_or_else(|| panic!("no {family}")).bytes
}

/// The design that draws Korean text set in `family` ("" = none given): on the page, in the PDF.
fn drawn(family: &str) -> (String, String) {
    let mut d = Document::new();
    let props = CharProps { font: (!family.is_empty()).then(|| family.to_string()), ..Default::default() };
    d.body = vec![para_block(Paragraph::with_text("가나다", props))];
    let lay = layout(&d, &mut LayoutCache::new(), &LayoutOptions::default());
    let mut page: Vec<&str> = Vec::new();
    for draw in page_display(&d, &lay.pages[0], &DisplayOptions::default()) {
        if let Draw::Glyphs { face, .. } = draw {
            page.push(CRAFT_FONTS.iter().find(|f| f.bytes == face.data()).map_or("?", |f| f.family));
        }
    }
    page.dedup();
    let pdf = hayro_syntax::Pdf::new(export_layout(&d, &lay, &PdfOptions::default()).unwrap()).unwrap();
    let mut written = Vec::new();
    for o in pdf.objects() {
        if let hayro_syntax::object::Object::Dict(d) = o
            && let Some(name) = d.get::<hayro_syntax::object::Name<'_>>(b"FontName")
        {
            let name = name.as_str().to_string();
            let name = name.split_once('+').map_or(name.clone(), |(_, n)| n.to_string());
            written.push(CRAFT_FONTS.iter().find(|f| f.family.replace(' ', "") == name.trim_end_matches("-Regular")).map_or(name, |f| f.family.into()));
        }
    }
    (page.join("+"), written.join("+"))
}

#[test]
fn an_uploaded_korean_font_draws_the_same_on_the_page_and_in_the_pdf() {
    if CRAFT_FONTS.is_empty() || wordcraft_fonts::word::resolve("맑은 고딕", false, false).face.family != "NanumGothic" {
        eprintln!("skipped: not the PPM font set and names");
        return;
    }
    let db = FontDb::global();
    db.set_system_fallback(false);
    // Another design in the bundled font's name, then one with no Korean at all.
    let steps = [("none", None, "NanumGothic"), ("full", Some("Black Han Sans"), "Black Han Sans"), ("no Korean", Some("BIZ UDPGothic"), "NanumGothic")];
    let mut wrong = Vec::new();
    for (step, upload, want) in steps {
        if let Some(design) = upload {
            assert_eq!(db.install_uploaded_font("NanumGothic", font(design)).unwrap(), 1);
        }
        for family in ["NanumGothic", "나눔고딕", "맑은 고딕", "Calibri", "No Such Font", "", "바탕"] {
            let want = if family == "바탕" { "NanumMyeongjo" } else { want };
            let (page, pdf) = drawn(family);
            eprintln!("| {step} | {family} | {page} | {pdf} |");
            if page != want || pdf != want {
                wrong.push(format!("{step}, {family:?}: page {page}, PDF {pdf} (want {want})"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
