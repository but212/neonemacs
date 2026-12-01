//! Core invariants and anchor preservation tests (I-01).

use neonemacs::core::Config;
use neonemacs::core::Doc;
use neonemacs::core::Edit;
use neonemacs::core::Editor;
use neonemacs::core::Eol;
use neonemacs::core::{Key, KeySeq, parse_key_seq};

#[test]
fn key_sequence_variants_are_public() {
    assert_eq!(parse_key_seq("C-f"), Ok(KeySeq::Single(Key::ctrl('f'))));
    assert_eq!(parse_key_seq("C-x C-f"), Ok(KeySeq::CtlX(Key::ctrl('f'))));
}

#[test]
fn with_text_clears_stale_undo() {
    let ed = Editor::new(Config::default());
    let initial_text = Doc::from_bytes(b"line 1\nline 2\nline 3\n");
    let (ed, id) = ed.add_buffer("test", initial_text, neonemacs::core::Backing::None);

    let ed = neonemacs::core::switch_to(ed, id);
    let (ed, _) = ed.apply(Edit::insert(2, b"c".as_slice()));

    let replaced = ed.with_buffer(id, |b| {
        b.with_text(Doc::from_bytes(b"PRE_LINE\nline 1\nline 2\nline 3\n"))
            .set_eol(Eol::Lf)
    });
    let buf = replaced.buffer_by_id(id);

    assert_eq!(buf.undo().groups(), []);

    let (switched_ed, fx) = replaced.undo(Vec::new());
    assert_eq!(switched_ed.message(), "No further undo information");
    assert_eq!(fx, [] as [neonemacs::core::effect::Effect; 0]);
}
