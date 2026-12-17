//! Architectural boundary & Rust hygiene guards for `graph/*`.
//!
//! Enforces hexagonal architecture isolation and Pragmatic Rust hygiene
//! mechanically:
//! - Domain/hexagon crates (`graph/ir`, `graph/cypher`, `graph/runtime`) must
//!   never import `turso_core`, `turso_ast`, `turso_sqlite`, or `turso_ext`.
//! - The pure Cypher-to-`turso_ast` read/expression compiler
//!   (`graph/frontend/src/lower/{ast_builder,expr,read}`) must never import
//!   `turso_core`.
//! - Non-donor `graph/*` crates use `#[expect(..., reason = "...")]` instead of
//!   `#[allow(...)]`, avoid wildcard `pub use ...::*` re-exports, and keep
//!   implementation modules balanced (< 1,500 LOC).

use std::fs;
use std::path::{Path, PathBuf};

fn graph_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("graph/tests parent is graph/")
        .to_path_buf()
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn hexagon_core_crates_have_no_turso_engine_dependencies() {
    let root = graph_root();
    let forbidden = ["turso_core", "turso_ast", "turso_sqlite", "turso_ext"];
    for crate_dir in ["ir/src", "cypher/src", "runtime/src"] {
        let mut files = Vec::new();
        collect_rs_files(&root.join(crate_dir), &mut files);
        assert!(
            !files.is_empty(),
            "expected Rust sources under graph/{crate_dir}"
        );
        for file in files {
            let content = fs::read_to_string(&file).expect("read source file");
            for (line_no, line) in content.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                for token in forbidden {
                    assert!(
                        !trimmed.contains(token),
                        "hexagon boundary violation: {}:{}: references `{token}`",
                        file.display(),
                        line_no + 1
                    );
                }
            }
        }
    }
}

#[test]
fn pure_cypher_read_compiler_has_no_turso_core_imports() {
    let lower = graph_root().join("frontend/src/lower");
    let mut files = vec![lower.join("ast_builder.rs")];
    collect_rs_files(&lower.join("expr"), &mut files);
    collect_rs_files(&lower.join("read"), &mut files);
    for file in files {
        let content = fs::read_to_string(&file).expect("read compiler source");
        for (line_no, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            assert!(
                !trimmed.contains("turso_core"),
                "pure compiler boundary violation: {}:{}: references `turso_core`",
                file.display(),
                line_no + 1
            );
        }
    }
}

#[test]
fn graph_crates_use_expect_instead_of_allow_and_no_glob_reexports() {
    let root = graph_root();
    for crate_dir in [
        "ir/src",
        "cypher/src",
        "runtime/src",
        "frontend/src",
        "cli/src",
        "testkit/src",
    ] {
        let mut files = Vec::new();
        collect_rs_files(&root.join(crate_dir), &mut files);
        for file in files {
            let content = fs::read_to_string(&file).expect("read source file");
            let line_count = content.lines().count();
            assert!(
                line_count <= 1500,
                "module right-sizing violation: {} has {line_count} LOC (limit 1500)",
                file.display()
            );
            for (line_no, line) in content.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                assert!(
                    !trimmed.starts_with("#[allow(") && !trimmed.starts_with("#![allow("),
                    "use #[expect(..., reason = \"...\")] instead of #[allow(...)]: {}:{}",
                    file.display(),
                    line_no + 1
                );
                assert!(
                    !(trimmed.starts_with("pub use ") && trimmed.ends_with("::*;")),
                    "avoid wildcard pub use re-export: {}:{}",
                    file.display(),
                    line_no + 1
                );
            }
        }
    }
}
