//! The IR corpus (`tests/ir/`) through `decl_lang::core`: every case's
//! answer (`examples/ir_corpus.rs`) against `tests/ir/expected.json`,
//! checking both semantic value and exact canonical key order.
mod common;
use common::*;

#[test]
fn ir_corpus_matches_expected() {
    let got_raw = ir_corpus::run();
    let want_raw =
        std::fs::read_to_string(ir_corpus::repo_root().join("tests/ir/expected.json")).unwrap();
    let got = parse(&got_raw);
    let want = parse(&want_raw);
    let (Value::JArr(got), Value::JArr(want)) = (&got, &want) else {
        panic!("expected JSON arrays");
    };
    assert_eq!(got.len(), want.len(), "every case answered");
    let mut failures = vec![];
    for (g, w) in got.iter().zip(want.iter()) {
        let g_txt = json_of(g);
        let w_txt = json_of(w);
        if !json_eq(g, w) || g_txt != w_txt {
            failures.push(format!(
                "{}\n      expected {}\n      got      {}",
                text(get(w, "name").unwrap()),
                &w_txt[..w_txt.len().min(300)],
                &g_txt[..g_txt.len().min(300)],
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "ir corpus failures:\n  {}",
        failures.join("\n  ")
    );
}
