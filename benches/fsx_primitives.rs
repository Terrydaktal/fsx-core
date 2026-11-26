use criterion::{Criterion, black_box, criterion_group, criterion_main};
use fsx::{
    encode_lossless_path, format_count, format_size_compact_3, metadata_snapshot_for,
    normalize_lexical,
};
use std::path::Path;

fn benchmark_primitives(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("fsx-primitives");
    group.bench_function("normalize-path", |bencher| {
        bencher.iter(|| normalize_lexical(black_box(Path::new("../../a/./b/../c"))))
    });
    group.bench_function("format-size", |bencher| {
        bencher.iter(|| format_size_compact_3(black_box(156_600_000)))
    });
    group.bench_function("format-count", |bencher| {
        bencher.iter(|| format_count(black_box(1_532_000)))
    });
    group.bench_function("metadata-snapshot", |bencher| {
        bencher.iter(|| metadata_snapshot_for(black_box(Path::new("Cargo.toml"))))
    });
    let unicode_path = format!("/{}file%", "汉字é😀/".repeat(128));
    group.bench_function("lossless-unicode-path", |bencher| {
        bencher.iter(|| encode_lossless_path(black_box(Path::new(&unicode_path))))
    });
    #[cfg(feature = "colors")]
    group.bench_function("ls-colors-lookup", |bencher| {
        let spec =
            fsx::colors::parse_ls_colors_value("di=01;34:ln=01;36:*.rs=38;5;208:ex=38;2;0;245;200");
        bencher.iter(|| {
            fsx::colors::color_code_for_path(
                black_box("src/main.rs"),
                false,
                false,
                false,
                false,
                &spec,
            )
        })
    });
    #[cfg(feature = "colors")]
    group.bench_function("ls-colors-long-name", |bencher| {
        let spec = fsx::colors::parse_ls_colors_value(
            "*.rs=rust:*.tar.gz=archive:*rc=config:*a?*.rs=complex:fi=regular",
        );
        let name = format!("{}.rs", "long-name-".repeat(24));
        bencher.iter(|| {
            fsx::colors::color_code_for_path(black_box(&name), false, false, false, false, &spec)
        })
    });
    #[cfg(feature = "terminal")]
    group.bench_function("append-split-hyperlink", |bencher| {
        let mut cache = fsx::terminal::HyperlinkCache::default();
        let mut output = String::new();
        bencher.iter(|| {
            output.clear();
            cache.append_split_path_link(
                &mut output,
                black_box(Path::new("/tmp/space name/汉字 #")),
                "/tmp/space name/",
                "汉字 #",
            );
            black_box(&output);
        })
    });
    #[cfg(feature = "ignore")]
    group.bench_function("inherited-ignore-warm-directory", |bencher| {
        let fixture = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(fixture.path().join("a/b/c/d/e")).unwrap();
        std::fs::write(fixture.path().join(".gitignore"), "*.tmp\n").unwrap();
        std::fs::write(fixture.path().join("a/.gitignore"), "!keep.tmp\n").unwrap();
        let matcher = fsx::ignore::IgnoreMatcher::from_root(fixture.path()).unwrap();
        let path = fixture.path().join("a/b/c/d/e/keep.tmp");
        assert!(!matcher.is_ignored(&path, false));
        bencher.iter(|| matcher.is_ignored(black_box(&path), false))
    });
    group.finish();
}

criterion_group!(benches, benchmark_primitives);
criterion_main!(benches);
