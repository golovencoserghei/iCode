//! Manual benchmark: `cargo test --release -p icode-engine --test bench_reconcile -- --ignored --nocapture`
//! (`BENCH_N` files, default 5000, all changed since the last index).

use std::fs;
use std::time::Instant;
use icode_engine::{index_path, reconcile_by_stat, SqliteCodeStore};

#[test]
#[ignore]
fn bench_reconcile_5k() {
    let n: usize = std::env::var("BENCH_N").ok().and_then(|v| v.parse().ok()).unwrap_or(5000);
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let gen = |rev: u32| {
        for i in 0..n {
            let d = root.join(format!("m{}", i % 50));
            fs::create_dir_all(&d).unwrap();
            fs::write(
                d.join(format!("f{i}.js")),
                format!(
                    "// rev {rev}\nfunction a{i}() {{ return b{i}() + h{}(); }}\nfunction b{i}() {{ return obj.run() + c{i}(); }}\nfunction c{i}() {{ return h{}(); }}\nfunction h{i}() {{ return 1; }}\n",
                    (i + 1) % n, (i + 7) % n
                ),
            )
            .unwrap();
        }
    };
    gen(0);
    let store = SqliteCodeStore::open(&root).unwrap();
    index_path(&root, &store).unwrap();
    // Every file changes (a branch switch the daemon slept through).
    std::thread::sleep(std::time::Duration::from_millis(1100));
    gen(1);
    let t = Instant::now();
    let s = reconcile_by_stat(&root, &store, &root).unwrap();
    eprintln!("BENCH n={n} reconcile_by_stat: {:?} indexed={}", t.elapsed(), s.files_indexed);
}
