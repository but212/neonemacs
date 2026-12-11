use std::hint::black_box;
use std::ops::{ControlFlow, Range};

use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use weave_tree::{CHUNK_CAP, WeaveTree, WeaveTreeBuilder};

fn make_lines_bytes(total_bytes: usize, line_len: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(total_bytes);
    let mut col = 0usize;
    while buf.len() < total_bytes {
        if col + 1 >= line_len {
            buf.push(b'\n');
            col = 0;
        } else {
            buf.push(b'a' + u8::try_from(col % 26).expect("mod 26 < 256"));
            col += 1;
        }
    }
    buf
}

fn make_fragmented_doc(slices: usize, slice_bytes: usize) -> WeaveTree {
    let chunk = vec![b'x'; slice_bytes];
    let mut doc = WeaveTree::default();
    for _ in 0..slices {
        let pos = doc.total_bytes();
        let (next, _) = doc.replace(pos, 0, &chunk).expect("valid replace");
        doc = next;
    }
    doc
}

fn count_slices(doc: &WeaveTree, range: Range<usize>) -> usize {
    let mut count = 0;
    let _ = doc
        .try_for_each_slice(range, |_| {
            count += 1;
            ControlFlow::<()>::Continue(())
        })
        .expect("valid slice range");
    count
}

#[allow(clippy::too_many_lines)]
fn bench_weave_tree_core(c: &mut Criterion) {
    let mut group = c.benchmark_group("weave_tree_core");

    let base_100k = WeaveTree::from_bytes(&make_lines_bytes(100 * 1024, 80));

    // Pure in-place append fast-path (Arc::get_mut) across 16 consecutive keystrokes
    group.bench_function(BenchmarkId::new("edit_in_place", "insert_16_100kb"), |b| {
        b.iter_batched(
            || {
                base_100k
                    .clone()
                    .replace(50 * 1024, 0, b"z")
                    .expect("valid split")
                    .0
            },
            |mut doc| {
                for i in 0..16 {
                    let (next, _) = doc
                        .replace(50 * 1024 + 1 + i, 0, b"z")
                        .expect("valid in-place append");
                    doc = next;
                }
                black_box(doc)
            },
            BatchSize::SmallInput,
        );
    });

    // Pure in-place tail delete fast-path (Arc::get_mut) across 16 consecutive backspaces
    let pad32 = [b'q'; 32];
    group.bench_function(BenchmarkId::new("edit_in_place", "delete_16_100kb"), |b| {
        b.iter_batched(
            || {
                base_100k
                    .clone()
                    .replace(50 * 1024, 0, &pad32)
                    .expect("valid")
                    .0
            },
            |mut doc| {
                for i in (0..16).rev() {
                    let (next, _) = doc.replace(50 * 1024 + 16 + i, 1, b"").expect("valid");
                    doc = next;
                }
                black_box(doc)
            },
            BatchSize::SmallInput,
        );
    });

    let slice_count = 2000;
    // Adjacent chunks must exceed the copy-merge limit when combined.
    let deep_doc = make_fragmented_doc(slice_count, CHUNK_CAP / 2 + 1);
    let mid = deep_doc.total_bytes() / 2;
    let slice_range = mid - 500..mid + 500;
    assert_eq!(
        count_slices(&deep_doc, 0..deep_doc.total_bytes()),
        slice_count
    );
    assert_eq!(count_slices(&deep_doc, slice_range.clone()), 2);

    group.bench_function("cow_replace_at_boundary_deep_2000_slices", |b| {
        b.iter_batched(
            || deep_doc.clone(),
            |doc| {
                let (next, inv) = doc.replace(mid, 1, b"xy").expect("valid");
                black_box((next, inv))
            },
            BatchSize::SmallInput,
        );
    });

    group.bench_function("slice_across_boundary_deep_2000_slices", |b| {
        b.iter_with_large_drop(|| deep_doc.slice(slice_range.clone()).expect("valid slice"));
    });

    let raw_1mb = make_lines_bytes(1024 * 1024, 80);
    let doc_1mb = WeaveTree::from_bytes(&raw_1mb);

    // 64 KiB is not divisible by the three-byte UTF-8 unit size.
    let mut utf8_1mb = "가".repeat(raw_1mb.len() / "가".len());
    utf8_1mb.push('a'); // Bring the input to exactly 1 MiB.
    // Exclude output drops without retaining an unbounded batch of 1 MiB trees.
    let build_batch = BatchSize::NumIterations(16);
    for (input, bytes) in [
        ("build_1mib_ascii", raw_1mb.as_slice()),
        ("build_1mib_utf8", utf8_1mb.as_bytes()),
    ] {
        group.bench_function(BenchmarkId::new(input, "from_bytes"), |b| {
            b.iter_batched(|| bytes, WeaveTree::from_bytes, build_batch);
        });
        group.bench_function(BenchmarkId::new(input, "streaming_64kib_chunks"), |b| {
            b.iter_batched(
                || bytes,
                |bytes| {
                    let mut builder = WeaveTreeBuilder::new();
                    for chunk in bytes.chunks(64 * 1024) {
                        builder = builder.push_bytes(chunk);
                    }
                    builder.finish()
                },
                build_batch,
            );
        });
    }

    group.bench_function("visit_slices_1mb", |b| {
        b.iter(|| {
            let mut total = 0usize;
            let _ = doc_1mb
                .try_for_each_slice(0..doc_1mb.total_bytes(), |chunk| {
                    total += chunk.len();
                    ControlFlow::<()>::Continue(())
                })
                .expect("valid range");
            black_box(total)
        });
    });

    let mid_line = (doc_1mb.total_lines() - 1).div_ceil(2);
    let mid_offset = doc_1mb.line_to_offset(mid_line).expect("valid line");

    group.bench_function(
        BenchmarkId::new("metric_lookup_1mb", "line_to_offset"),
        |b| {
            b.iter(|| {
                let off = doc_1mb
                    .line_to_offset(black_box(mid_line))
                    .expect("valid line");
                black_box(off)
            });
        },
    );

    group.bench_function(
        BenchmarkId::new("metric_lookup_1mb", "offset_to_line"),
        |b| {
            b.iter(|| {
                let line = doc_1mb
                    .offset_to_line(black_box(mid_offset))
                    .expect("valid offset");
                black_box(line)
            });
        },
    );

    group.finish();
}

criterion_group!(benches, bench_weave_tree_core);
criterion_main!(benches);
