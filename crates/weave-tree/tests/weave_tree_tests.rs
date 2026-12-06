use core::ops::ControlFlow;
use proptest::prelude::*;
use weave_tree::{
    CHUNK_CAP, DocError, MAX_SLICE_BYTES, Replace, Unit, WeaveTree, WeaveTreeBuilder,
};

fn collect_range(tree: &WeaveTree, range: core::ops::Range<usize>) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = tree
        .try_for_each_slice(range, |chunk| {
            out.extend_from_slice(chunk);
            ControlFlow::<()>::Continue(())
        })
        .unwrap();
    out
}

fn collect_range_rev(tree: &WeaveTree, range: core::ops::Range<usize>) -> Vec<u8> {
    let mut chunks = Vec::new();
    let _ = tree
        .try_for_each_slice_rev(range, |chunk| {
            chunks.push(chunk.to_vec());
            ControlFlow::<()>::Continue(())
        })
        .unwrap();
    chunks.reverse();
    chunks.concat()
}

#[test]
fn line_breaks_metrics_and_bounds_work() {
    let text = "a\né\n😀b";
    let tree = WeaveTree::from_bytes(text.as_bytes());
    assert_eq!(tree.total_bytes(), 10);
    assert_eq!(tree.total_lines(), 3);
    assert_eq!(tree.offset_to_line(0), Ok(0));
    assert_eq!(tree.offset_to_line(2), Ok(1));
    assert_eq!(tree.offset_to_line(10), Ok(2));
    assert_eq!(tree.line_to_offset(0), Ok(0));
    assert_eq!(tree.line_to_offset(1), Ok(2));
    assert_eq!(tree.line_to_offset(2), Ok(5));
    assert_eq!(
        tree.line_to_offset(3),
        Err(DocError::OutOfBounds {
            offset: 3,
            len: 0,
            total: 2,
        })
    );
}

#[test]
fn line_coordinates_preserve_boundaries_across_slices() {
    let boundary = 32 * MAX_SLICE_BYTES;
    let mut data = vec![b'a'; boundary];
    data[0] = b'\n';
    data[boundary - 1] = b'\n';
    data.extend_from_slice("é\n".as_bytes());
    let tree = WeaveTree::from_bytes(&data);
    let end = data.len();

    assert_eq!(tree.offset_to_line(boundary - 1), Ok(1));
    assert_eq!(tree.offset_to_line(boundary), Ok(2));
    assert_eq!(
        tree.offset_to_line(boundary + 1),
        Err(DocError::InvalidBoundary {
            offset: boundary + 1,
        })
    );
    assert_eq!(tree.offset_to_line(end - 1), Ok(2));
    assert_eq!(tree.line_to_offset(2), Ok(boundary));
    assert_eq!(tree.line_to_offset(3), Ok(end));
    assert_eq!(tree.offset_to_line(end), Ok(3));
    assert_eq!(
        tree.offset_to_line(end + 1),
        Err(DocError::OutOfBounds {
            offset: end + 1,
            len: 0,
            total: end,
        })
    );
}

#[test]
fn streaming_traverses_multi_slice_tree() {
    let mut raw = Vec::new();
    for i in 0..(MAX_SLICE_BYTES + 200) {
        if i % 100 == 99 {
            raw.push(b'\n');
        } else {
            raw.push(b'a' + u8::try_from(i % 26).expect("mod 26 < 256"));
        }
    }
    raw.extend_from_slice("한글😀".as_bytes());
    raw.push(0xFF);

    let tree = WeaveTreeBuilder::new()
        .push_bytes(&raw[..5000])
        .push_bytes(&raw[5000..])
        .finish();
    tree.assert_invariants();

    assert_eq!(collect_range(&tree, 0..tree.total_bytes()), raw);
    assert_eq!(collect_range_rev(&tree, 0..tree.total_bytes()), raw);
    assert_eq!(
        tree.total_lines(),
        1 + memchr::memchr_iter(b'\n', &raw).count()
    );
}

#[test]
fn streaming_stops_at_the_requested_slice_in_both_directions() {
    let mut data = vec![b'a'; 33 * MAX_SLICE_BYTES];
    let base = 17 * MAX_SLICE_BYTES;
    data[base..base + MAX_SLICE_BYTES].fill(b'b');
    data[base + MAX_SLICE_BYTES] = b'c';
    let tree = WeaveTree::from_bytes(&data);
    let range = base - 1..base + MAX_SLICE_BYTES + 1;

    for (reverse, first) in [(false, b'a'), (true, b'c')] {
        let mut seen = Vec::new();
        let mut visit = |chunk: &[u8]| {
            seen.push(chunk[0]);
            if chunk[0] == b'b' {
                ControlFlow::Break(chunk.len())
            } else {
                ControlFlow::Continue(())
            }
        };
        let result = if reverse {
            tree.try_for_each_slice_rev(range.clone(), &mut visit)
        } else {
            tree.try_for_each_slice(range.clone(), &mut visit)
        };
        assert_eq!(result, Ok(ControlFlow::Break(MAX_SLICE_BYTES)));
        assert_eq!(seen, [first, b'b']);
    }
}

#[test]
fn reverse_units_keep_byte_offsets_across_slices() {
    let boundary = MAX_SLICE_BYTES;
    let mut data = vec![b'a'; boundary - 2];
    data.extend_from_slice("é".as_bytes());
    data.push(0xFF);
    data.extend_from_slice("😀!".as_bytes());
    let tree = WeaveTree::from_bytes(&data);

    let mut units = Vec::new();
    let result = tree.try_for_each_unit_rev(boundary - 3..data.len() - 1, |offset, unit, len| {
        units.push((offset, unit, len));
        ControlFlow::<()>::Continue(())
    });
    assert_eq!(result, Ok(ControlFlow::Continue(())));
    assert_eq!(
        units,
        [
            (boundary + 1, Unit::Char('😀'), 4),
            (boundary, Unit::Raw(0xFF), 1),
            (boundary - 2, Unit::Char('é'), 2),
            (boundary - 3, Unit::Char('a'), 1),
        ]
    );
}

proptest! {
    #[test]
    fn proptest_summary_monoid_and_edits(
        init in proptest::collection::vec(any::<u8>(), 0..512),
        ops in proptest::collection::vec((0usize..512, 0usize..64, proptest::collection::vec(any::<u8>(), 0..64)), 1..20)
    ) {
        let mut tree = WeaveTree::from_bytes(&init);
        let mut oracle = init;

        for (raw_off, raw_del, ins) in ops {
            let off = tree.floor_boundary(raw_off.min(tree.total_bytes()));
            let end = tree.ceil_boundary((off + raw_del).min(tree.total_bytes()));
            let del = end - off;

            let (next, inv) = tree.clone().replace(off, del, &ins).unwrap();
            next.assert_invariants();
            oracle.splice(off..off + del, ins.iter().copied());

            let collected = collect_range(&next, 0..next.total_bytes());
            prop_assert_eq!(&collected, &oracle);

            let expected_lines = 1 + memchr::memchr_iter(b'\n', &oracle).count();
            prop_assert_eq!(next.total_lines(), expected_lines);

            let (restored, _) = next.clone().apply(inv).unwrap();
            prop_assert_eq!(restored, tree);

            let snapped = next.floor_boundary(off);
            let prefix = &oracle[..snapped];
            let expected_line = memchr::memchr_iter(b'\n', prefix).count();
            let expected_start = memchr::memrchr(b'\n', prefix).map_or(0, |pos| pos + 1);
            prop_assert_eq!(next.offset_to_line(snapped), Ok(expected_line));
            prop_assert_eq!(next.line_to_offset(expected_line), Ok(expected_start));

            tree = next;
        }
    }

    #[test]
    fn proptest_slice_range_roundtrip(
        data in proptest::collection::vec(any::<u8>(), 0..400),
        a in 0usize..400,
        b in 0usize..400,
    ) {
        let tree = WeaveTree::from_bytes(&data);
        let lo = tree.floor_boundary(a.min(b).min(tree.total_bytes()));
        let hi = tree.ceil_boundary(a.max(b).min(tree.total_bytes()));

        let slice = tree.slice(lo..hi).unwrap();
        slice.assert_invariants();
        prop_assert_eq!(&collect_range(&slice, 0..slice.total_bytes()), &data[lo..hi]);
        prop_assert_eq!(&collect_range(&tree, lo..hi), &data[lo..hi]);
        prop_assert_eq!(&collect_range_rev(&tree, lo..hi), &data[lo..hi]);

        let (t2, inv) = tree.clone().apply(Replace { offset: lo, delete_len: hi - lo, insert: WeaveTree::default() }).unwrap();
        let (t3, _) = t2.apply(inv).unwrap();
        prop_assert_eq!(t3, tree);
    }
}

#[test]
fn edge_deletes_keep_line_counts_in_the_document_and_inverse() {
    for (offset, kept, removed) in [
        (0, &b"x\n"[..], &b"\n\n"[..]),
        (2, &b"\n\n"[..], &b"x\n"[..]),
    ] {
        let original = b"\n\nx\n";
        let (next, inverse) = WeaveTree::from_bytes(original)
            .replace(offset, removed.len(), b"")
            .unwrap();
        next.assert_invariants();
        inverse.insert.assert_invariants();
        assert_eq!(next, WeaveTree::from_bytes(kept));
        assert_eq!(inverse.insert, WeaveTree::from_bytes(removed));
        assert_eq!(inverse.insert.backing_bytes(), removed.len());
        assert_eq!(
            next.apply(inverse).unwrap().0,
            WeaveTree::from_bytes(original)
        );
    }
}

#[test]
fn interleaved_front_delete_and_tail_insert_bounds_backing_and_u16_end() {
    let mut tree = WeaveTree::from_bytes(&[b'a'; 1024]);
    let chunk = [b'b'; 1000];
    for _ in 0..80 {
        (tree, _) = tree.replace(0, 1000, b"").unwrap();
        (tree, _) = tree.replace(24, 0, &chunk).unwrap();
        tree.assert_invariants();
        assert!(tree.backing_bytes() <= weave_tree::MAX_SLICE_BYTES);
    }
    assert_eq!(tree.total_bytes(), 1024);
}

#[test]
fn deleting_all_but_one_byte_can_retain_the_original_backing() {
    let tree = WeaveTree::from_bytes(&vec![b'x'; MAX_SLICE_BYTES]);
    let (tree, inverse) = tree.replace(0, MAX_SLICE_BYTES - 1, b"").unwrap();
    drop(inverse);
    assert_eq!(tree.total_bytes(), 1);
    assert_eq!(tree.backing_bytes(), MAX_SLICE_BYTES);
}

#[test]
fn backing_bytes_counts_buffer_length_after_in_place_truncation() {
    let mut tree = WeaveTree::from_bytes(&[b'x'; 5000]);
    for offset in [4000, 3000, 2000] {
        (tree, _) = tree.replace(offset, 1000, b"").unwrap();
    }
    assert_eq!(tree.backing_bytes(), 2000);
    assert_eq!(tree.slice(0..1).unwrap().backing_bytes(), 2000);
}

#[test]
fn edit_seams_merge_for_empty_short_and_long_inserts() {
    let cases: &[(&[u8], usize, &[u8], &str)] = &[
        (b"\xC3X\xA9", 1, b"", "é"),
        (b"\xF0\x9FX\x80", 2, b"\x98", "😀"),
        (b"\xF0X\x80", 1, b"\x9F\x98", "😀"),
        (b"\xC3X\xA9", 1, b"\xA9\xC3", "éé"),
        (b"\xC3X\xA9", 1, b"\xA9!\xC3", "é!é"),
    ];
    for &(original, offset, insert, expected) in cases {
        let tree = WeaveTree::from_bytes(original);
        let edits = [
            tree.clone()
                .replace(offset, 1, insert)
                .expect("valid byte insertion"),
            tree.clone()
                .apply(Replace {
                    offset,
                    delete_len: 1,
                    insert: WeaveTree::from_bytes(insert),
                })
                .expect("valid tree insertion"),
        ];
        for (next, inv) in edits {
            next.assert_invariants();
            assert_eq!(
                collect_range(&next, 0..next.total_bytes()),
                expected.as_bytes()
            );
            for (start, ch) in expected.char_indices() {
                let end = start + ch.len_utf8();
                assert_eq!(next.decode_at(start), Some((Unit::Char(ch), ch.len_utf8())));
                for pos in start + 1..end {
                    assert!(!next.is_boundary(pos));
                    assert_eq!(next.floor_boundary(pos), start);
                    assert_eq!(next.ceil_boundary(pos), end);
                }
            }
            assert_eq!(next.apply(inv).expect("undo").0, tree);
        }
    }
}

#[test]
fn inverse_captures_the_whole_expanded_range_across_slices() {
    let offset = MAX_SLICE_BYTES;
    let mut original = vec![b'x'; 2 * offset + 2];
    original[offset - 1] = 0xC3;
    original[2 * offset] = 0xA9;
    let tree = WeaveTree::from_bytes(&original);
    let (next, inverse) = tree
        .clone()
        .replace(offset, offset, b"\xA9!\xC3")
        .expect("valid two-seam edit");

    next.assert_invariants();
    assert_eq!(
        collect_range(&next, offset - 1..offset + 4),
        "é!é".as_bytes()
    );
    assert_eq!(inverse.offset, offset - 1);
    assert_eq!(inverse.delete_len, 5);
    assert_eq!(
        collect_range(&inverse.insert, 0..inverse.insert.total_bytes()),
        original[offset - 1..2 * offset + 1],
    );
    assert_eq!(next.apply(inverse).expect("valid inverse").0, tree);
}

#[test]
fn edit_seam_near_usize_max_does_not_overflow() {
    let target = usize::MAX - 3;
    let mut acc = WeaveTree::default();
    let mut pow = WeaveTree::from_bytes(&[b'a'; CHUNK_CAP]);
    let mut rem_blocks = target / CHUNK_CAP;
    while rem_blocks > 0 {
        if rem_blocks & 1 == 1 {
            let off = acc.total_bytes();
            (acc, _) = acc
                .apply(Replace {
                    offset: off,
                    delete_len: 0,
                    insert: pow.clone(),
                })
                .unwrap();
        }
        rem_blocks >>= 1;
        if rem_blocks > 0 {
            let off = pow.total_bytes();
            let rhs = pow.clone();
            (pow, _) = pow
                .apply(Replace {
                    offset: off,
                    delete_len: 0,
                    insert: rhs,
                })
                .unwrap();
        }
    }
    let tail_bytes = vec![b'a'; target % CHUNK_CAP];
    let off = acc.total_bytes();
    (acc, _) = acc.replace(off, 0, &tail_bytes).unwrap();

    let (tree, _) = acc.replace(target, 0, &[0xA9]).unwrap();
    assert_eq!(tree.total_bytes(), usize::MAX - 2);
    assert_eq!(tree.decode_at(target), Some((Unit::Raw(0xA9), 1)));

    let (merged, inv) = tree.replace(target, 0, &[0xC3]).unwrap();
    assert_eq!(merged.total_bytes(), usize::MAX - 1);
    assert_eq!(merged.decode_at(target), Some((Unit::Char('é'), 2)));
    assert_eq!(
        collect_range(&merged, (target - 3)..merged.total_bytes()),
        b"aaa\xC3\xA9"
    );

    // Undo ends at usize::MAX - 1, where adding the window size before clamping would overflow.
    let (restored, _) = merged.apply(inv).unwrap();
    assert_eq!(restored.total_bytes(), usize::MAX - 2);
    assert_eq!(restored.decode_at(target), Some((Unit::Raw(0xA9), 1)));
    assert_eq!(
        collect_range(&restored, (target - 3)..restored.total_bytes()),
        b"aaa\xA9"
    );
}
