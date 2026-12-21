//! Differential type-error tests: each `type_errors/<name>.elm` fixture must
//! produce diagnostics byte-identical to `type_errors/<name>.txt`, which is the
//! exact stderr of `elm make` on the same source. This pins alm's type
//! errors to the official compiler's (`Reporting.Error.Type`), the way
//! `parse_error_test` pins its syntax errors.
//!
//! The captures were taken from elm 0.19.1. For 0.19.3 only their documentation
//! links were rewritten (`elm-lang.org/0.19.1/…` → `0.19.3`): comparing the two
//! releases' reporting sources shows no other change to these reports. They
//! have not been re-captured from a 0.19.3 binary.
//!
//! Fixtures still known to differ are listed in `KNOWN_DIFFERENT`; the test
//! fails if one of those starts matching (delete it from the list) as well as
//! if a matching one regresses.

use std::fs;
use std::path::Path;

/// Fixtures alm does not yet render exactly like elm. Each entry is a category
/// of `Reporting.Error.Type` that has not been ported.
const KNOWN_DIFFERENT: &[&str] = &[
    // A self-referential type (`x x`) is reported as an ordinary argument
    // mismatch rather than elm's separate INFINITE TYPE report. Both compilers
    // detect the cycle; they differ in *when*. alm's unifier refuses to build
    // the cycle and blames the unification that would have created it, while
    // elm builds it and checks each let/lambda binding afterwards, reporting
    // the binding. Matching elm means letting unification succeed and deferring
    // the check — a change to the core of the type checker, not a missing pass.
    "infinite_type",
];

fn render(source: &str) -> String {
    match alm_compiler::compile_named_typed(source, "Main", false) {
        Ok(_) => panic!("expected a type error, but compilation succeeded"),
        Err(reports) => {
            let mut out = String::new();
            for report in &reports {
                out.push_str(&report.render("src/Main.elm", source));
            }
            out
        }
    }
}

#[test]
fn type_errors_match_elm() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/type_errors");
    let mut fixtures: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().map(|e| e == "elm").unwrap_or(false))
        .collect();
    fixtures.sort();
    assert!(!fixtures.is_empty(), "no fixtures found in {}", dir.display());

    let mut regressed = Vec::new();
    let mut newly_matching = Vec::new();
    for elm in &fixtures {
        let name = elm.file_stem().unwrap().to_string_lossy().to_string();
        let source = fs::read_to_string(elm).unwrap();
        let expected = fs::read_to_string(elm.with_extension("txt")).unwrap();
        let got = render(&source);
        let known = KNOWN_DIFFERENT.contains(&name.as_str());
        match (got == expected, known) {
            (true, true) => newly_matching.push(name),
            (false, false) => regressed.push(format!(
                "\n=== {} ===\n--- expected (elm) ---\n{}\n--- got (alm) ---\n{}",
                name, expected, got
            )),
            _ => {}
        }
    }
    assert!(
        newly_matching.is_empty(),
        "these fixtures now match elm — remove them from KNOWN_DIFFERENT: {newly_matching:?}"
    );
    assert!(regressed.is_empty(), "{} fixture(s) differ:{}", regressed.len(), regressed.join(""));
}
