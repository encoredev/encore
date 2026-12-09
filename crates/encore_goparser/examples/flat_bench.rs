//! Compares the boxed `goast` parser with the flat prototype on a directory
//! of Go: parse time, heap held by the trees, allocations, drop time, and
//! one traversal (finding every `pkg.Func(...)` call).
//!
//! ```text
//! cargo run --release -p encore-goparser --example flat_bench -- <dir> [reps]
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use encore_goparser::flat;
use encore_goparser::goast;
use encore_goparser::parser::{self, Mode};
use encore_goparser::token::FileSet;
use encore_goparser::visit::{AstNodePath, NodeRef, Visit, VisitControl, inspect_with_path};

/// Counts live heap bytes and allocations.
struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_add(new_size, Ordering::Relaxed);
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn go_files(dir: &std::path::Path, out: &mut Vec<Arc<str>>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if !name.starts_with('.') && name != "node_modules" {
                go_files(&path, out);
            }
        } else if name.ends_with(".go")
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            out.push(Arc::from(text));
        }
    }
}

struct Run<T> {
    trees: Vec<T>,
    parse: Duration,
    held: usize,
    allocs: usize,
}

fn run<T>(files: &[Arc<str>], parse: impl Fn(&Arc<str>) -> T) -> Run<T> {
    let (live, allocs) = (LIVE.load(Ordering::Relaxed), ALLOCS.load(Ordering::Relaxed));
    let t = Instant::now();
    let trees: Vec<T> = files.iter().map(parse).collect();
    let parse = t.elapsed();
    Run {
        held: LIVE.load(Ordering::Relaxed) - live,
        allocs: ALLOCS.load(Ordering::Relaxed) - allocs,
        trees,
        parse,
    }
}

/// `x.Sel(...)` calls with an identifier `x`, by walking the boxed tree.
fn boxed_selector_calls(file: &goast::GoFile) -> usize {
    struct Count(usize);
    impl Visit for Count {
        fn visit(&mut self, node: NodeRef<'_>, _: &AstNodePath<'_>) -> VisitControl {
            if let NodeRef::CallExpr(c) = node
                && let goast::Expr::Selector(s) = c.fun.as_ref()
                && matches!(s.x.as_ref(), goast::Expr::Ident(_))
            {
                self.0 += 1;
            }
            VisitControl::Continue
        }
    }
    let mut count = Count(0);
    inspect_with_path(file, &mut count);
    count.0
}

/// The same calls in the flat tree: a scan of its expressions.
fn flat_selector_calls(ast: &flat::Ast) -> usize {
    ast.exprs
        .iter()
        .filter(|e| match e {
            flat::Expr::Call(c) => match ast.expr(c.fun) {
                flat::Expr::Selector(s) => matches!(ast.expr(s.x), flat::Expr::Ident(_)),
                _ => false,
            },
            _ => false,
        })
        .count()
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args.next().expect("usage: flat_bench <dir> [reps]");
    let reps: usize = args.next().and_then(|r| r.parse().ok()).unwrap_or(5);

    let mut files = Vec::new();
    go_files(std::path::Path::new(&dir), &mut files);
    let bytes: usize = files.iter().map(|f| f.len()).sum();
    println!(
        "{} files, {:.1} MB of Go, best of {reps}\n",
        files.len(),
        bytes as f64 / 1e6
    );

    let mut best: [(f64, f64, f64); 2] = [(f64::MAX, f64::MAX, f64::MAX); 2];
    let mut stats = [(0usize, 0usize, 0usize); 2];
    for _ in 0..reps {
        let boxed = run(&files, |src| {
            let fset = FileSet::new();
            parser::parse_file_output(&fset, "x.go", &**src, Mode::PARSE_COMMENTS)
                .unwrap()
                .0
                .unwrap()
        });
        let t = Instant::now();
        let calls: usize = boxed.trees.iter().map(boxed_selector_calls).sum();
        let walk = t.elapsed();
        let t = Instant::now();
        drop(boxed.trees);
        let dropped = t.elapsed();
        let b = &mut best[0];
        *b = (
            b.0.min(ms(boxed.parse)),
            b.1.min(ms(walk)),
            b.2.min(ms(dropped)),
        );
        stats[0] = (boxed.held, boxed.allocs, calls);

        let flat = run(&files, |src| {
            let fset = FileSet::new();
            flat::parse_file(&fset, "x.go", src.clone(), Mode::PARSE_COMMENTS).0
        });
        let t = Instant::now();
        let calls: usize = flat.trees.iter().map(flat_selector_calls).sum();
        let walk = t.elapsed();
        let t = Instant::now();
        drop(flat.trees);
        let dropped = t.elapsed();
        let b = &mut best[1];
        *b = (
            b.0.min(ms(flat.parse)),
            b.1.min(ms(walk)),
            b.2.min(ms(dropped)),
        );
        stats[1] = (flat.held, flat.allocs, calls);
    }

    println!(
        "{:<8} {:>10} {:>10} {:>12} {:>10} {:>10} {:>8}",
        "", "parse ms", "MB/s", "heap held", "allocs", "walk ms", "drop ms"
    );
    for (i, name) in ["goast", "flat"].iter().enumerate() {
        let (parse, walk, dropped) = best[i];
        let (held, allocs, _) = stats[i];
        println!(
            "{name:<8} {parse:>10.1} {:>10.0} {:>9.1} MB {allocs:>10} {walk:>10.1} {dropped:>8.1}",
            bytes as f64 / 1e6 / (parse / 1000.0),
            held as f64 / 1e6,
        );
    }
    assert_eq!(stats[0].2, stats[1].2, "both walks find the same calls");
    println!("\n(both walks found {} `pkg.Func(...)` calls)", stats[0].2);
}
