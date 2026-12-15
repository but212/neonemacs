//! I-12: no `&mut` in public function or inherent method parameters, trait declarations or
//! implementations, return types, type aliases, or fields. Internal functions and inherent methods
//! may borrow local state in their parameters. This `syn` AST scan checks both crates' syntax, not
//! effective visibility through module paths or macro expansion (docs/context.md §4.1).
//!
//! I-10: no I/O crate in `neonemacs-core` (`std::fs`, `std::process`, `mlua`, `crossterm`). The
//! scan parses source AST, so it catches multi-line signatures and grouped `use` trees, though
//! it still does not expand macros. The same scans also check the sibling `weave-tree` crate.
//! I-37: explicit `crate::` references between top-level modules are acyclic, except for the
//! core commands/dispatch pair. This scan does not resolve names or expand macros.

use std::fs;
use std::path::{Path, PathBuf};
use syn::visit::{self, Visit};

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).expect("crates/neonemacs-core/src exists") {
        let path = entry.expect("readable directory entry").path();
        if path.is_dir() {
            files.extend(rust_files(&path));
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
    files
}

fn collect_hits(root: &Path, check: fn(&str) -> Vec<String>) -> Vec<String> {
    let mut hits = Vec::new();
    for file in rust_files(root) {
        let source = fs::read_to_string(&file).expect("readable source file");
        hits.extend(
            check(&source)
                .into_iter()
                .map(|hit| format!("{}: {hit}", file.display())),
        );
    }
    hits
}

struct MutSigVisitor {
    hits: Vec<String>,
    in_trait_impl: bool,
    allow_parameter_borrow: bool,
}

impl MutSigVisitor {
    fn check_source(source: &str) -> Vec<String> {
        let syntax = syn::parse_file(source).expect("valid Rust source file");
        let mut visitor = Self {
            hits: Vec::new(),
            in_trait_impl: false,
            allow_parameter_borrow: false,
        };
        visitor.visit_file(&syntax);
        visitor.hits
    }

    fn check_signature(&mut self, sig: &syn::Signature, visibility: &syn::Visibility) {
        if matches!(visibility, syn::Visibility::Public(_)) {
            self.visit_signature(sig);
        } else {
            self.visit_generics(&sig.generics);
            self.allow_parameter_borrow = true;
            for input in &sig.inputs {
                self.visit_fn_arg(input);
            }
            self.allow_parameter_borrow = false;
            self.visit_return_type(&sig.output);
        }
    }
}

impl<'ast> Visit<'ast> for MutSigVisitor {
    fn visit_item(&mut self, i: &'ast syn::Item) {
        // An item inside a parameter's const expression has its own boundary.
        let previous = std::mem::replace(&mut self.allow_parameter_borrow, false);
        visit::visit_item(self, i);
        self.allow_parameter_borrow = previous;
    }

    fn visit_item_fn(&mut self, i: &'ast syn::ItemFn) {
        self.check_signature(&i.sig, &i.vis);
    }

    fn visit_item_impl(&mut self, i: &'ast syn::ItemImpl) {
        let previous = std::mem::replace(&mut self.in_trait_impl, i.trait_.is_some());
        visit::visit_item_impl(self, i);
        self.in_trait_impl = previous;
    }

    fn visit_impl_item_fn(&mut self, i: &'ast syn::ImplItemFn) {
        if self.in_trait_impl {
            self.visit_signature(&i.sig);
        } else {
            self.check_signature(&i.sig, &i.vis);
        }
    }

    fn visit_trait_item_fn(&mut self, i: &'ast syn::TraitItemFn) {
        self.visit_signature(&i.sig);
    }

    fn visit_item_type(&mut self, i: &'ast syn::ItemType) {
        self.visit_type(&i.ty);
    }

    fn visit_field(&mut self, i: &'ast syn::Field) {
        self.visit_type(&i.ty);
    }

    fn visit_receiver(&mut self, i: &'ast syn::Receiver) {
        match &i.kind {
            syn::ReceiverKind::Typed(_, ty) => self.visit_type(ty),
            syn::ReceiverKind::Reference(_, _, Some(_)) if !self.allow_parameter_borrow => {
                self.hits.push("&mut self".to_owned());
            }
            _ => {}
        }
    }

    fn visit_return_type(&mut self, i: &'ast syn::ReturnType) {
        // A callback's return type is still a return type, even inside a parameter.
        let previous = std::mem::replace(&mut self.allow_parameter_borrow, false);
        visit::visit_return_type(self, i);
        self.allow_parameter_borrow = previous;
    }

    fn visit_type_reference(&mut self, i: &'ast syn::TypeReference) {
        if !self.allow_parameter_borrow && i.mutability.is_some() {
            self.hits.push("&mut".to_owned());
        }
        visit::visit_type_reference(self, i);
    }
}

#[test]
fn core_preserves_value_passing_boundaries() {
    let core = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let hits = collect_hits(&core, MutSigVisitor::check_source);
    assert!(
        hits.is_empty(),
        "I-12: &mut in a core signature:\n{}",
        hits.join("\n")
    );
}

#[test]
fn scanner_distinguishes_public_boundaries_from_internal_borrows() {
    let has_mut = |src: &str| !MutSigVisitor::check_source(src).is_empty();
    assert!(has_mut("pub fn step(ed: &mut Editor) {}"));
    assert!(has_mut(
        "pub fn multi_line(\n    a: usize,\n    out: &mut Vec<Rect>,\n) {}"
    ));
    assert!(has_mut("impl Foo { pub fn scroll(&mut self) {} }"));
    assert!(has_mut("impl Foo { pub fn scroll(self: &mut Self) {} }"));
    assert!(has_mut("trait Push { fn push(&mut self); }"));
    assert!(has_mut(
        "pub struct Foo; impl core::fmt::Debug for Foo {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str(\"Foo\")
            }
        }"
    ));
    assert!(has_mut("pub type Builtin = fn(&mut Editor);"));
    assert!(has_mut("fn f() -> &mut Text { loop {} }"));
    assert!(has_mut(
        "fn helper(make: fn() -> &'static mut u8) { let _ = make(); }"
    ));
    assert!(has_mut(
        "impl Foo { pub(crate) fn helper(&mut self, make: &mut impl FnMut() -> &'static mut u8) { let _ = make(); } }"
    ));
    assert!(has_mut("struct S { buf: &'static mut [u8] }"));
    assert!(has_mut(
        "fn f(_: [u8; { struct Slot(&'static mut u8); 0 }]) {}"
    ));
    assert!(!has_mut(
        "fn f(_: [u8; { struct Slot(u8); 0 }], _: &mut u8) {}"
    ));
    assert!(!has_mut("fn visit(f: &mut impl FnMut()) { f(); }"));
    assert!(!has_mut(
        "pub(super) fn visit(f: &mut impl FnMut()) { f(); }"
    ));
    assert!(!has_mut("impl Foo { pub(crate) fn push(&mut self) {} }"));
    assert!(!has_mut("fn f(mut ed: Editor) { let r = &mut ed; }"));
    assert!(!has_mut(
        "fn f() { let x = std::mem::take(&mut buf); let mut t = Text::default(); }"
    ));
}

struct IoImportVisitor {
    hits: Vec<String>,
}

impl IoImportVisitor {
    fn check_source(source: &str) -> Vec<String> {
        let syntax = syn::parse_file(source).expect("valid Rust source file");
        let mut visitor = Self { hits: Vec::new() };
        visitor.visit_file(&syntax);
        visitor.hits
    }

    fn is_forbidden(segments: &[String]) -> bool {
        matches!(
            segments.first().map(String::as_str),
            Some("mlua" | "crossterm")
        ) || (segments.first().map(String::as_str) == Some("std")
            && matches!(segments.get(1).map(String::as_str), Some("fs" | "process")))
    }

    fn walk_use_tree(&mut self, prefix: &mut Vec<String>, tree: &syn::UseTree) {
        match tree {
            syn::UseTree::Path(p) => {
                prefix.push(p.ident.to_string());
                if Self::is_forbidden(prefix) {
                    self.hits.push(prefix.join("::"));
                } else {
                    self.walk_use_tree(prefix, &p.tree);
                }
                prefix.pop();
            }
            syn::UseTree::Name(n) => {
                prefix.push(n.ident.to_string());
                if Self::is_forbidden(prefix) {
                    self.hits.push(prefix.join("::"));
                }
                prefix.pop();
            }
            syn::UseTree::Rename(r) => {
                prefix.push(r.ident.to_string());
                if Self::is_forbidden(prefix) {
                    self.hits.push(prefix.join("::"));
                }
                prefix.pop();
            }
            syn::UseTree::Group(g) => {
                for item in &g.items {
                    self.walk_use_tree(prefix, item);
                }
            }
            syn::UseTree::Glob(_) => {}
        }
    }
}

impl<'ast> Visit<'ast> for IoImportVisitor {
    fn visit_item_use(&mut self, i: &'ast syn::ItemUse) {
        let mut prefix = Vec::new();
        self.walk_use_tree(&mut prefix, &i.tree);
    }

    fn visit_path(&mut self, i: &'ast syn::Path) {
        let segs: Vec<String> = i.segments.iter().map(|s| s.ident.to_string()).collect();
        if Self::is_forbidden(&segs) {
            self.hits.push(segs.join("::"));
        }
        visit::visit_path(self, i);
    }
}

#[test]
fn core_imports_no_io_crate() {
    let core = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let hits = collect_hits(&core, IoImportVisitor::check_source);
    assert!(
        hits.is_empty(),
        "I-10: I/O import in core:\n{}",
        hits.join("\n")
    );
}

#[test]
fn io_scanner_tells_imports_from_comments() {
    let has_io = |src: &str| !IoImportVisitor::check_source(src).is_empty();
    assert!(has_io("use std::fs;"));
    assert!(has_io("use std::fs::File;"));
    assert!(has_io("use std::{\n    io,\n    fs,\n    path::Path,\n};"));
    assert!(has_io("use std::{io, process};"));
    assert!(has_io(
        "fn f() { let _ = std::process::Command::new(\"ls\"); }"
    ));
    assert!(has_io("use mlua::Lua;"));
    assert!(has_io("use crossterm::event::KeyCode;"));
    assert!(!has_io("// use std::fs;\nfn f() {}"));
    assert!(!has_io(
        "/// Reads through `std::fs` in the shell.\nfn f() {}"
    ));
    assert!(!has_io("use std::collections::BTreeMap;"));
    assert!(!has_io("use std::path::{Path, PathBuf};"));
    assert!(!has_io("fn f() { let filesystem = 1; }"));
}

#[test]
fn weave_tree_preserves_value_passing_boundaries() {
    let weave = Path::new(env!("CARGO_MANIFEST_DIR")).join("../weave-tree/src");
    let hits = collect_hits(&weave, MutSigVisitor::check_source);
    assert!(
        hits.is_empty(),
        "I-12: &mut in a weave-tree signature:\n{}",
        hits.join("\n")
    );
}

#[test]
fn weave_tree_imports_no_io_crate() {
    let weave = Path::new(env!("CARGO_MANIFEST_DIR")).join("../weave-tree/src");
    let hits = collect_hits(&weave, IoImportVisitor::check_source);
    assert!(
        hits.is_empty(),
        "I-10: I/O import in weave-tree:\n{}",
        hits.join("\n")
    );
}

#[test]
fn neonemacs_syntax_preserves_value_passing_boundaries() {
    let syntax = Path::new(env!("CARGO_MANIFEST_DIR")).join("../neonemacs-syntax/src");
    let hits = collect_hits(&syntax, MutSigVisitor::check_source);
    assert!(
        hits.is_empty(),
        "I-12: &mut in a neonemacs-syntax signature:\n{}",
        hits.join("\n")
    );
}

#[test]
fn neonemacs_syntax_imports_no_io_crate() {
    let syntax = Path::new(env!("CARGO_MANIFEST_DIR")).join("../neonemacs-syntax/src");
    let hits = collect_hits(&syntax, IoImportVisitor::check_source);
    assert!(
        hits.is_empty(),
        "I-10: I/O import in neonemacs-syntax:\n{}",
        hits.join("\n")
    );
}

fn has_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<syn::Path>()
                .is_ok_and(|p| p.is_ident("test"))
    })
}

struct ModuleEdgeVisitor {
    top: String,
    edges: std::collections::BTreeSet<(String, String)>,
}

impl ModuleEdgeVisitor {
    fn check_source(top: &str, source: &str) -> std::collections::BTreeSet<(String, String)> {
        let syntax = syn::parse_file(source).expect("valid Rust source file");
        let mut visitor = Self {
            top: top.to_owned(),
            edges: std::collections::BTreeSet::new(),
        };
        visitor.visit_file(&syntax);
        visitor.edges
    }

    fn record_ident(&mut self, ident: &syn::Ident) {
        let name = ident.to_string();
        if name != self.top {
            self.edges.insert((self.top.clone(), name));
        }
    }

    fn walk_use_tree(&mut self, tree: &syn::UseTree) {
        match tree {
            syn::UseTree::Path(p) if p.ident == "crate" => self.walk_crate_use_tree(&p.tree),
            syn::UseTree::Group(g) => {
                for item in &g.items {
                    self.walk_use_tree(item);
                }
            }
            _ => {}
        }
    }

    fn walk_crate_use_tree(&mut self, tree: &syn::UseTree) {
        match tree {
            syn::UseTree::Path(p) => self.record_ident(&p.ident),
            syn::UseTree::Name(n) => self.record_ident(&n.ident),
            syn::UseTree::Rename(r) => self.record_ident(&r.ident),
            syn::UseTree::Group(g) => {
                for item in &g.items {
                    self.walk_crate_use_tree(item);
                }
            }
            syn::UseTree::Glob(_) => {}
        }
    }
}

impl<'ast> Visit<'ast> for ModuleEdgeVisitor {
    fn visit_item_mod(&mut self, i: &'ast syn::ItemMod) {
        if !has_cfg_test(&i.attrs) {
            visit::visit_item_mod(self, i);
        }
    }

    fn visit_item_fn(&mut self, i: &'ast syn::ItemFn) {
        if !has_cfg_test(&i.attrs) {
            visit::visit_item_fn(self, i);
        }
    }

    fn visit_impl_item_fn(&mut self, i: &'ast syn::ImplItemFn) {
        if !has_cfg_test(&i.attrs) {
            visit::visit_impl_item_fn(self, i);
        }
    }

    fn visit_item_use(&mut self, i: &'ast syn::ItemUse) {
        if !has_cfg_test(&i.attrs) {
            self.walk_use_tree(&i.tree);
        }
    }

    fn visit_path(&mut self, i: &'ast syn::Path) {
        if i.segments.len() >= 2 && i.segments[0].ident == "crate" {
            self.record_ident(&i.segments[1].ident);
        }
        visit::visit_path(self, i);
    }
}

/// I-37: explicit `crate::<module>` references in module files, excluding `lib.rs` and
/// test-support files. Skip the repository's `#[cfg(test)]` modules, functions and imports.
fn module_edges(src: &Path) -> std::collections::BTreeSet<(String, String)> {
    let mut edges = std::collections::BTreeSet::new();
    for file in rust_files(src) {
        let rel = file
            .strip_prefix(src)
            .expect("file is under crate source root");
        let top = rel
            .components()
            .next()
            .expect("non-empty path")
            .as_os_str()
            .to_string_lossy()
            .trim_end_matches(".rs")
            .to_owned();
        if matches!(top.as_str(), "lib" | "test_support" | "scenarios") {
            continue;
        }
        let source = fs::read_to_string(&file).expect("readable source file");
        edges.extend(ModuleEdgeVisitor::check_source(&top, &source));
    }
    edges
}

/// The pairs of modules that reach each other.
fn mutual_pairs(
    edges: &std::collections::BTreeSet<(String, String)>,
) -> std::collections::BTreeSet<(String, String)> {
    let mut reach = edges.clone();
    loop {
        let more: Vec<(String, String)> = reach
            .iter()
            .flat_map(|(a, b)| {
                reach
                    .iter()
                    .filter(move |(c, _)| c == b)
                    .map(move |(_, d)| (a.clone(), d.clone()))
            })
            .filter(|pair| !reach.contains(pair))
            .collect();
        if more.is_empty() {
            break;
        }
        reach.extend(more);
    }
    reach
        .iter()
        .filter(|(a, b)| a < b && reach.contains(&(b.clone(), a.clone())))
        .cloned()
        .collect()
}

#[test]
fn core_modules_form_no_cycle_but_commands_and_dispatch() {
    let core = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let cycles = mutual_pairs(&module_edges(&core));
    let accepted =
        std::collections::BTreeSet::from([("commands".to_owned(), "dispatch".to_owned())]);
    assert_eq!(cycles, accepted, "I-37: module cycles in core");
}

#[test]
fn weave_tree_modules_form_no_cycle() {
    let weave = Path::new(env!("CARGO_MANIFEST_DIR")).join("../weave-tree/src");
    let cycles = mutual_pairs(&module_edges(&weave));
    assert!(
        cycles.is_empty(),
        "I-37: module cycles in weave-tree: {cycles:?}"
    );
}

#[test]
fn neonemacs_syntax_modules_form_no_cycle() {
    let syntax = Path::new(env!("CARGO_MANIFEST_DIR")).join("../neonemacs-syntax/src");
    let cycles = mutual_pairs(&module_edges(&syntax));
    assert!(
        cycles.is_empty(),
        "I-37: module cycles in neonemacs-syntax: {cycles:?}"
    );
}

#[test]
fn cycle_finder_sees_indirect_cycles() {
    let edge = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    let edges = std::collections::BTreeSet::from([edge("a", "b"), edge("b", "c"), edge("c", "a")]);
    let pairs = mutual_pairs(&edges);
    assert_eq!(pairs.len(), 3);
    let line = std::collections::BTreeSet::from([edge("a", "b"), edge("b", "c")]);
    assert!(mutual_pairs(&line).is_empty());
}

#[test]
fn module_edges_ast_skips_cfg_test_without_truncating_later_items() {
    let src = r#"
        #[cfg(test)]
        use crate::test_support::editor;

        use {crate::file::Backing, {crate::{eol::Eol, key::Key}}};

        pub fn f() -> crate::undo::Edit {
            let _ = crate::width::bytes_width(b"", crate::config::Config::default().metrics());
            loop {}
        }

        #[cfg(test)]
        mod tests {
            fn helper() {
                let _ = crate::render::scroll_with_areas;
            }
        }
    "#;
    let edges = ModuleEdgeVisitor::check_source("buffer", src);
    assert!(edges.contains(&("buffer".to_owned(), "file".to_owned())));
    assert!(edges.contains(&("buffer".to_owned(), "eol".to_owned())));
    assert!(edges.contains(&("buffer".to_owned(), "key".to_owned())));
    assert!(edges.contains(&("buffer".to_owned(), "undo".to_owned())));
    assert!(edges.contains(&("buffer".to_owned(), "width".to_owned())));
    assert!(edges.contains(&("buffer".to_owned(), "config".to_owned())));
    assert!(!edges.contains(&("buffer".to_owned(), "test_support".to_owned())));
    assert!(!edges.contains(&("buffer".to_owned(), "render".to_owned())));
}
