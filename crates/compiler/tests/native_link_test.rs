//! What a native program is made of besides what it runs: nothing, as far as
//! the compiler can tell. A definition `main` never comes to is not compiled
//! (`ir::Program::reached`), and the regex engine is linked into the programs
//! that name a regex and no others (`uses_regex` in the native back end).
//! Each program here is held to what the JavaScript back end prints.

mod common;

use std::path::Path;
use std::process::Command;

use alm_compiler::{generate, ir, project};

/// A project of one module, with elm/regex to import.
fn project_of(dir: &Path, source: &str) -> std::path::PathBuf {
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        dir.join("elm.json"),
        r#"{ "type": "application", "source-directories": ["src"], "elm-version": "0.19.1",
            "dependencies": { "direct": { "elm/core": "1.0.5", "elm/regex": "1.0.0" }, "indirect": {} },
            "test-dependencies": { "direct": {}, "indirect": {} } }"#,
    )
    .unwrap();
    let entry = src.join("Test.elm");
    std::fs::write(&entry, source).unwrap();
    entry
}

/// What the program prints as JavaScript and natively, and how large the
/// native executable is.
fn both(dir: &Path, source: &str, name: &str) -> (String, String, u64) {
    let entry = project_of(dir, source);
    let checked = project::check_project(&entry).unwrap_or_else(|errors| {
        panic!("check failed:\n{}", errors.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let bundle = dir.join(format!("{name}.js"));
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("write bundle");
    let js = run(Command::new("node").arg("-e").arg(format!(
        "process.stdout.write(require({:?}).Elm.Test.main)",
        bundle.display()
    )));
    let program = ir::lower::lower_project_typed(&checked.modules, &checked.node_types);
    let binary = dir.join(name);
    generate::native::build(&program, &binary, generate::native::OptLevel::Release)
        .unwrap_or_else(|e| panic!("native build of {name} failed: {e}"));
    let native = run(Command::new("timeout").arg("30").arg(&binary));
    (js, native, std::fs::metadata(&binary).expect("the executable").len())
}

fn run(command: &mut Command) -> String {
    command.env_remove("FORCE_COLOR").env_remove("CLICOLOR_FORCE").env("NO_COLOR", "1");
    let output = command.output().expect("run");
    assert!(
        output.status.success(),
        "{:?} failed:\nstdout: {}\nstderr: {}",
        command,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim_end().to_string()
}

const WITH_A_REGEX: &str = r##"module Test exposing (main)

import Regex exposing (Regex)


word : Regex
word =
    Maybe.withDefault Regex.never (Regex.fromString "[a-z]+(\\d*)")


shout : Regex.Match -> String
shout match =
    String.toUpper match.match ++ "#" ++ String.fromInt match.index ++ "/" ++ String.fromInt match.number


main : String
main =
    String.join "\n"
        [ Debug.toString (Regex.contains word "abc12 de3")
        , Debug.toString (List.map (\m -> ( m.match, m.index, m.submatches )) (Regex.find word "abc12 de3 !! f"))
        , Regex.replace word shout "abc12 de3 !! f"
        , Debug.toString (Regex.split (Maybe.withDefault Regex.never (Regex.fromString ",\\s*")) "a, b,c,   d")
        , Debug.toString (Regex.contains Regex.never "anything")
        , Debug.toString (Regex.fromString "(" == Nothing)
        , Debug.toString (List.length (Regex.findAtMost 2 word "a b c d"))
        ]
"##;

/// The same module with the regex left where `main` does not come to it:
/// imported, and used by a function nothing calls.
const WITH_A_REGEX_NOT_COME_TO: &str = r##"module Test exposing (main, unused)

import Regex exposing (Regex)


word : Regex
word =
    Maybe.withDefault Regex.never (Regex.fromString "[a-z]+(\\d*)")


unused : String -> Bool
unused text =
    Regex.contains word text


main : String
main =
    String.join "\n" (List.map String.toUpper [ "abc12", "de3" ])
"##;

/// A program that names a regex has the engine, and one that does not has
/// not: it is more than a megabyte of a program.
#[test]
fn the_regex_engine_is_in_the_programs_that_name_a_regex() {
    let dir = common::test_dir("alm-native-link", "regex");
    let (js, native, with) = both(&dir, WITH_A_REGEX, "with");
    assert!(js.lines().count() == 7, "unexpected JS output:\n{js}");
    assert_eq!(native, js, "with a regex, native and JS disagree");
    let (js, native, without) = both(&dir, WITH_A_REGEX_NOT_COME_TO, "without");
    assert_eq!(js, "ABC12\nDE3");
    assert_eq!(native, js, "without a regex, native and JS disagree");
    assert!(
        without + (1 << 20) < with,
        "{without} bytes without a regex, {with} with one: the engine is in both or in neither"
    );
}

/// A top-level value nothing comes to is not worked out, so one that cannot
/// be does no harm, natively or in the JavaScript, which leaves it out.
#[test]
fn what_main_never_comes_to_is_not_worked_out() {
    let dir = common::test_dir("alm-native-link", "reached");
    let source = r##"module Test exposing (main, alsoNever)

import Dict exposing (Dict)


never : Int
never =
    Debug.todo "this is not to be worked out"


alsoNever : Int -> Int
alsoNever n =
    n + never + Dict.size table


table : Dict String Int
table =
    Dict.fromList [ ( "a", 1 ), ( "b", 2 ) ]


used : List Int
used =
    List.map (\n -> n * Dict.size table) [ 1, 2, 3 ]


main : String
main =
    Debug.toString used
"##;
    let (js, native, _) = both(&dir, source, "reached");
    assert_eq!(js, "[2,4,6]");
    assert_eq!(native, js, "native and JS disagree");
}

/// The runtime makes the kernel functions a program names into values, as
/// the program starts, and no others (`kernel_fns!` in the runtime): so the
/// linker has the rest to leave out, which is most of the runtime. Here the
/// program hands `String.fromInt` and `String.join` on as values, and has
/// those and nothing of `Dict`.
#[test]
fn the_kernels_a_program_names_are_the_ones_it_has() {
    let dir = common::test_dir("alm-native-link", "kernels");
    let source = r##"module Test exposing (main)


joined : (List String -> String) -> List Int -> String
joined join numbers =
    join (List.map String.fromInt numbers)


main : String
main =
    joined (String.join ",") [ 1, 2, 3 ] ++ " " ++ String.fromFloat (List.foldl (+) 0.5 [ 1, 2 ])
"##;
    let (js, native, size) = both(&dir, source, "kernels");
    assert_eq!(js, "1,2,3 3.5");
    assert_eq!(native, js, "native and JS disagree");
    // Only where the linker leaves out what nothing names (`link`).
    if cfg!(target_os = "macos") {
        let symbols = run(Command::new("nm").arg(dir.join("kernels")));
        assert!(symbols.contains("rtg$String$fromInt"), "the program names String.fromInt");
        assert!(!symbols.contains("rtg$Dict$insert"), "the program has Dict.insert and names nothing of Dict");
        assert!(size < 1 << 20, "{size} bytes: the whole runtime is in a program that uses little of it");
    }
}
