//! Timing the snapshot the leader makes while syncing (`Session::sync_snapshot`) on large documents, step by step,
//! and the size of the hidden state when many body paragraphs differ between the file and the room. Measurements
//! only, not run by default:
//!
//! `cargo test -p wordcraft-engine --release --lib snapshot_bench -- --ignored --nocapture --test-threads=1`
//! (`BENCH_PARAS`·`BENCH_FIELDS=100,500`·`BENCH_RICH=1` for `snapshot_bench_fields`).
//!
//! The documents are made here (paragraphs of ordinary text, a 4×4 table every 50 paragraphs, a comment every 20
//! with a reply every 40, a header and a footnote). `fields` paragraphs carry an unlocked DATE field whose result
//! is an older date, as in a room started on another day: reading the snapshot back puts today's date in each, so
//! that many body paragraphs differ between the file and the room.

use std::time::Instant;

use wordcraft_doc::props::CharProps;
use wordcraft_doc::table::{Cell, Table};
use wordcraft_doc::{Block, InlineObject, Path, Pos, Run, StoryRef};

use super::*;

const RUNS: usize = 7;

/// `BENCH_RICH=1`: paragraphs with formatted runs (larger state and patch per paragraph).
fn rich() -> bool {
    std::env::var("BENCH_RICH").is_ok_and(|v| v == "1")
}

/// A paragraph of about 70 characters.
fn line(i: usize) -> String {
    format!("Paragraph {i:05}: a line of ordinary text that fills a little of a page.")
}

/// A paragraph with an unlocked DATE field (its result set later).
fn dated_paragraph() -> Block {
    let mut s = Session::new(Document::default());
    s.run("text.insert", &json!({"text": "Dated line with a field: "})).unwrap();
    s.run("insert.field", &json!({"instr": "DATE", "result": "then"})).unwrap();
    s.run("text.insert", &json!({"text": " and some text after it."})).unwrap();
    (*s.doc.body[0]).clone()
}

/// The large document, saved and opened again (what a room starts from), with `fields` dated paragraphs spread
/// evenly over the body and their results set to an older date.
fn big_doc(paras: usize, fields: usize) -> Document {
    let text: Vec<String> = (0..paras).map(line).collect();
    let mut d = Document::from_text(&text.join("\n"));
    if rich() {
        // As a file from Word gives it: every run with a font and a size, a bold word and an italic tail.
        let base = CharProps { font: Some("Malgun Gothic".into()), size: Some(11.0), ..Default::default() };
        for b in &mut d.body {
            if let Block::Para(p) = std::sync::Arc::make_mut(b) {
                let n = p.text.len();
                p.runs = vec![
                    Run { len: 10, props: CharProps { bold: Some(true), ..base.clone() } },
                    Run { len: n - 20, props: base.clone() },
                    Run { len: 10, props: CharProps { italic: Some(true), ..base.clone() } },
                ];
            }
        }
    }
    if let Some(step) = paras.checked_div(fields) {
        let dated = dated_paragraph();
        for k in 0..fields {
            d.body[k * step] = std::sync::Arc::new(dated.clone());
        }
    }
    // Tables from the end, so the indices before stay put.
    for i in (1..paras / 50).rev() {
        let mut t = Table::new(4, 4, 468.0);
        for (r, row) in t.rows.iter_mut().enumerate() {
            for (c, cell) in row.cells.iter_mut().enumerate() {
                let w = cell.props.width;
                *cell = Cell::with_text(&format!("T{i} R{r} C{c}"));
                cell.props.width = w;
            }
        }
        d.insert_block(StoryRef::Body, &Path::top(i * 50), Block::Table(t)).unwrap();
    }
    let mut s = Session::new(d);
    s.run("insert.header", &json!({"text": "head"})).unwrap();
    s.run("insert.closeHeader", &json!({})).unwrap();
    s.sel = Selection::caret(s.doc.start_of(StoryRef::Body));
    s.run("references.footnote", &json!({"text": "a note"})).unwrap();
    let paths = s.doc.para_paths(StoryRef::Body);
    let top: Vec<Path> = paths.into_iter().filter(|p| p.depth() == 0).collect();
    for (n, path) in top.iter().enumerate().step_by(20).skip(1) {
        let at = |off| Pos { story: StoryRef::Body, path: path.clone(), off };
        let text = s.doc.para(StoryRef::Body, path).unwrap().text.clone();
        let end = text.char_indices().nth(9).map_or(text.len(), |(i, _)| i);
        s.sel = Selection { anchor: at(0), focus: at(end) };
        let id = s
            .run("review.newComment", &json!({"text": format!("comment {n}")}))
            .unwrap_or_else(|e| panic!("comment at {path:?} {text:?}: {e:?}"))["id"]
            .as_u64()
            .unwrap();
        if n % 40 == 0 {
            s.run("review.reply", &json!({"id": id, "text": "a reply"})).unwrap();
        }
    }
    let opts = crate::cmd::file::export_options(&s, &json!({}));
    let bytes = crate::io::save_bytes_opts("room.docx", &s.doc, &opts).unwrap();
    let mut doc = crate::io::open_bytes("room.docx", &bytes).unwrap();
    // The room started another day: the fields show an older date.
    for path in doc.para_paths(StoryRef::Body) {
        if let Ok(p) = doc.para_mut(StoryRef::Body, &path) {
            for o in &mut p.objects {
                if let InlineObject::Field { result, .. } = o {
                    *result = "1/1/2000".into();
                }
            }
        }
    }
    doc
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

/// (median, min): the machine is shared, so the min is the closest to an unloaded run.
fn median(mut v: Vec<f64>) -> (f64, f64) {
    v.sort_by(f64::total_cmp);
    (v[v.len() / 2], v[0])
}

/// The steps of `Session::sync_snapshot` (session.rs), timed one by one: the same calls in the same order.
/// Returns the times, the file size, the meta size and the hidden patch size (0 when none, `None` left out).
fn timed_snapshot(s: &Session) -> (Vec<(&'static str, f64)>, usize, usize, Option<usize>) {
    let name = "room.docx";
    let opts = crate::cmd::file::export_options(s, &json!({}));
    let live = s.sync.as_ref().unwrap().confirmed_state();
    let mut t_all = Vec::new();
    let t = Instant::now();
    let mut doc = s.doc.clone();
    t_all.push(("clone doc", ms(t)));
    let t = Instant::now();
    wordcraft_collab::sync_document(live, &mut doc).unwrap();
    t_all.push(("project state", ms(t)));
    let t = Instant::now();
    let plain = crate::io::save_bytes_opts(name, &doc, &opts).unwrap();
    t_all.push(("save docx", ms(t)));
    let t = Instant::now();
    let mut meta = wordcraft_collab::part_ids::snapshot_meta(&doc);
    t_all.push(("snapshot_meta", ms(t)));
    let t = Instant::now();
    let mut back = crate::io::read_back(name, &plain).unwrap();
    t_all.push(("read back", ms(t)));
    let t = Instant::now();
    if !wordcraft_collab::part_ids::restore(&mut back, &meta) {
        meta["parts"] = json!(wordcraft_collab::part_ids::paired_parts(&doc, &back));
        assert!(wordcraft_collab::part_ids::restore(&mut back, &meta));
    }
    t_all.push(("part ids", ms(t)));
    let t = Instant::now();
    let ids = wordcraft_collab::id_table(live, &back).unwrap();
    t_all.push(("id_table (state 1)", ms(t)));
    let t = Instant::now();
    let visible = wordcraft_collab::state_with_ids(&back, &ids).unwrap();
    t_all.push(("state_with_ids (state 2)", ms(t)));
    meta["ids"] = json!(ids);
    let t = Instant::now();
    let mut skipped = Vec::new();
    let hidden = wordcraft_collab::hidden::hidden_meta(live, &visible, &mut skipped);
    t_all.push(("hidden_meta (diff+overlay)", ms(t)));
    let hidden_len = hidden.as_ref().map(|h| serde_json::to_vec(h).unwrap().len());
    let t = Instant::now();
    let attached = match hidden {
        Some(h) => wordcraft_collab::hidden::attach(&mut meta, h, wordcraft_collab::hidden::META_LIMIT),
        None => true,
    };
    t_all.push(("attach (meta json)", ms(t)));
    let meta_len = serde_json::to_vec(&meta).unwrap().len();
    (t_all, plain.len(), meta_len, if attached { Some(hidden_len.unwrap_or(0)) } else { None })
}

fn bench(paras: usize, fields: usize) {
    let t = Instant::now();
    let doc = big_doc(paras, fields);
    let made = ms(t);
    let s = site(&doc, 1);
    let opts = crate::cmd::file::export_options(&s, &json!({}));
    // Warm up once.
    let _ = timed_snapshot(&s);
    let mut steps: Vec<Vec<f64>> = Vec::new();
    let mut names = Vec::new();
    let mut sizes = (0, 0, None);
    for _ in 0..RUNS {
        let (st, file, meta, hidden) = timed_snapshot(&s);
        if steps.is_empty() {
            steps = vec![Vec::new(); st.len()];
            names = st.iter().map(|(n, _)| *n).collect();
        }
        for (i, (_, v)) in st.into_iter().enumerate() {
            steps[i].push(v);
        }
        sizes = (file, meta, hidden);
    }
    let mut whole = Vec::new();
    for _ in 0..RUNS {
        let t = Instant::now();
        let (_, meta) = s.sync_snapshot("room.docx", &opts).unwrap().unwrap();
        whole.push(ms(t));
        let h = meta.get("hidden").map(|h| serde_json::to_vec(h).unwrap().len());
        assert_eq!(h.unwrap_or(0), sizes.2.unwrap_or(0), "the steps give the same hidden state as sync_snapshot");
    }
    // What a worker would need handed over: the room's confirmed state (as JSON) besides the saved bytes.
    let live = s.sync.as_ref().unwrap().confirmed_state();
    let t = Instant::now();
    let handoff = serde_json::to_vec(&(&live.text.0, &live.reg.0)).unwrap().len();
    let handoff_ms = ms(t);
    let blocks = s.doc.body.len();
    eprintln!(
        "\n== {paras} paragraphs{}, {fields} dated (body blocks {blocks}, comments {}, made in {made:.0} ms)",
        if rich() { " (rich)" } else { "" },
        s.doc.comments.len()
    );
    let (mut sum, mut sum_min) = (0.0, 0.0);
    eprintln!("  {:<28} {:>8} {:>8}", "step", "median", "min");
    for (n, v) in names.iter().zip(steps) {
        let (m, lo) = median(v);
        sum += m;
        sum_min += lo;
        eprintln!("  {n:<28} {m:>8.1} {lo:>8.1}");
    }
    eprintln!("  {:<28} {sum:>8.1} {sum_min:>8.1}", "sum of steps");
    let (m, lo) = median(whole);
    eprintln!("  {:<28} {m:>8.1} {lo:>8.1}", "sync_snapshot (whole)");
    eprintln!(
        "  file {} KB, meta {} KB, hidden {}",
        sizes.0 / 1024,
        sizes.1 / 1024,
        match sizes.2 {
            Some(0) => "none".to_string(),
            Some(n) => format!("{} KB carried", n / 1024),
            None => "LEFT OUT (over 2MB)".to_string(),
        }
    );
    eprintln!("  hand-off of the confirmed state as JSON: {} KB in {handoff_ms:.1} ms", handoff / 1024);
}

/// Snapshot time on 1000·3000·5000 paragraphs, nothing hidden (the usual case).
#[test]
#[ignore]
fn snapshot_bench_sizes() {
    for n in [1000, 3000, 5000] {
        bench(n, 0);
    }
}

/// Snapshot time and hidden size when many body paragraphs differ from the file (old DATE fields).
#[test]
#[ignore]
fn snapshot_bench_fields() {
    let n: usize = std::env::var("BENCH_PARAS").ok().and_then(|v| v.parse().ok()).unwrap_or(5000);
    let ks: Vec<usize> =
        std::env::var("BENCH_FIELDS").ok().map_or(vec![100, 240, 260, 500, 1000, 2000], |v| v.split(',').filter_map(|x| x.parse().ok()).collect());
    for k in ks {
        bench(n, k);
    }
}
