//! Shared plumbing for integration tests that execute compiled JavaScript
//! under node.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

/// A per-test scratch directory that removes itself when the test finishes.
///
/// The test harnesses build real binaries (~5 MB each) into `temp_dir()`
/// (redirected to the in-project `.almtmp/` by `.cargo/config.toml`), and the
/// per-PID directory names meant nothing was ever reused or removed — tens of
/// gigabytes accumulated across runs. Dropping the guard deletes the
/// directory; a panicking test keeps its artifacts for inspection, as does
/// setting `ALM_KEEP_TEST_DIRS=1`.
///
/// Derefs to `Path`, so call sites keep using `dir.join(..)` / `&dir`.
pub struct TestDir {
    path: PathBuf,
}

/// Create `temp_dir()/<tag>/<name>-<pid>-<thread>` and return its guard.
pub fn test_dir(tag: &str, name: &str) -> TestDir {
    let path = std::env::temp_dir().join(tag).join(format!(
        "{}-{}-{:?}",
        name,
        std::process::id(),
        std::thread::current().id()
    ));
    // The tag directory is shared, and a test finishing on another thread
    // removes it once it empties (see `Drop`) — which can land between this
    // call making the tag directory and making its own inside it. Losing that
    // race is not a failure of the test; go again.
    let mut attempts = 0;
    while let Err(error) = std::fs::create_dir_all(&path) {
        attempts += 1;
        assert!(attempts < 32, "create test dir {}: {error}", path.display());
    }
    TestDir { path }
}

impl std::ops::Deref for TestDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for TestDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if std::thread::panicking() || std::env::var_os("ALM_KEEP_TEST_DIRS").is_some() {
            return;
        }
        let _ = std::fs::remove_dir_all(&self.path);
        // Tidy the shared tag directory too once it empties. `remove_dir`
        // refuses a non-empty directory, so a running test keeps its files;
        // one that is just starting may have to recreate the tag directory,
        // which `test_dir` allows for.
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// Compile a single Elm module, panicking with rendered reports on failure.
pub fn compile_single(file_name: &str, source: &str) -> String {
    unwrap_compiled(file_name, source, alm_compiler::compile(source))
}

/// Compile with dead-code elimination disabled — for tests that splice in
/// references to kernel internals the app itself never uses.
pub fn compile_single_no_dce(file_name: &str, source: &str) -> String {
    unwrap_compiled(file_name, source, alm_compiler::compile_no_dce(source))
}

/// Compile `source` (declaring `module <module_name>`) through the full project
/// pipeline, returning JS. Needed for modules that import a bundled effect
/// module (Time/Random/Http), whose source is injected only on the project path
/// (`check_project`), not the single-module `compile` API.
pub fn compile_via_project(module_name: &str, source: &str) -> String {
    let dir = test_dir("proj-compile", module_name);
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        dir.join("elm.json"),
        r#"{ "type": "application", "source-directories": ["src"], "elm-version": "0.19.3",
            "dependencies": { "direct": { "elm/core": "1.0.5" }, "indirect": {} },
            "test-dependencies": { "direct": {}, "indirect": {} } }"#,
    )
    .unwrap();
    let entry = src.join(format!("{module_name}.elm"));
    std::fs::write(&entry, source).unwrap();
    match alm_compiler::project::check_project(&entry) {
        Ok(checked) => alm_compiler::generate::generate_project(&checked.modules),
        Err(errors) => panic!(
            "project compilation failed:\n{}",
            errors.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n")
        ),
    }
}

fn unwrap_compiled(
    file_name: &str,
    source: &str,
    result: Result<String, Vec<alm_compiler::reporting::Report>>,
) -> String {
    match result {
        Ok(js) => js,
        Err(reports) => panic!(
            "compilation failed:\n{}",
            reports
                .iter()
                .map(|r| r.render(file_name, source))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    }
}

/// Write JavaScript to a per-test temp file and return its path.
///
/// The path is stable per (tag, thread) — no PID — so repeated runs overwrite
/// a handful of small files instead of accumulating a directory per process.
/// Cross-process races are not a concern: each test binary uses its own tag,
/// and within a binary the thread id disambiguates parallel tests.
pub fn write_js(tag: &str, javascript: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("alm-js");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{}-{:?}.js", tag, std::thread::current().id()));
    std::fs::write(&path, javascript).unwrap();
    path
}

/// Run a node script, panicking (with the generated JS attached) if node
/// exits nonzero. Returns trimmed stdout.
pub fn run_node(script: &str, javascript_for_error: &str) -> String {
    // Neutralize inherited color forcing (FORCE_COLOR / CLICOLOR_FORCE): with
    // it set, node wraps numbers in ANSI escapes (`\u{1b}[33m42\u{1b}[39m`) and
    // every numeric backend-vs-JS comparison spuriously fails.
    let output = Command::new("node")
        .arg("-e")
        .arg(script)
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .output()
        .expect("failed to run node");
    if !output.status.success() {
        panic!(
            "node failed:\n{}\n\ngenerated JS:\n{}",
            String::from_utf8_lossy(&output.stderr),
            javascript_for_error
        );
    }
    String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_string()
}
