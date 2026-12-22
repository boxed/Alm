//! A native build shares a program out between objects, each optimized and
//! compiled by itself (`emit_objects` in the native back end), and a program
//! is only big enough for that to happen if it is big. This builds one small
//! program in a given number of shares, optimized and not, and holds each to
//! what the JavaScript back end prints.
//!
//! How many shares is said through the environment (`ALM_NATIVE_UNITS`),
//! which belongs to the whole process: so this file is one test, in a
//! process of its own.

mod common;

use std::process::Command;

use alm_compiler::{generate, ir, project};

/// Functions that call each other across whatever lines the shares are cut
/// on, and everything a share keeps for itself or reads from another: string
/// literals, constructors without arguments and closures of plain functions
/// (made once, when the program starts, by a function that is in one share),
/// top-level values, records of a shape, Floats read from records and written
/// back, a loop, a `case`, and functions passed to the list kernels.
const SOURCE: &str = r##"module Test exposing (main)

import Dict exposing (Dict)


type Shape
    = Circle Float
    | Rect Float Float
    | Dot
    | Empty


type alias Body =
    { name : String, shape : Shape, at : { x : Float, y : Float }, mass : Float }


origin : { x : Float, y : Float }
origin =
    { x = 0, y = 0 }


names : List String
names =
    [ "alpha", "beta", "gamma", "delta", "epsilon" ]


area : Shape -> Float
area shape =
    case shape of
        Circle r ->
            3 * r * r

        Rect w h ->
            w * h

        Dot ->
            0

        Empty ->
            0


shapeOf : Int -> Shape
shapeOf i =
    case modBy 4 i of
        0 ->
            Circle (toFloat i / 2)

        1 ->
            Rect (toFloat i) 1.5

        2 ->
            Dot

        _ ->
            Empty


describe : Shape -> String
describe shape =
    case shape of
        Circle _ ->
            "circle"

        Rect _ _ ->
            "rect"

        Dot ->
            "dot"

        Empty ->
            "empty"


body : Int -> String -> Body
body i name =
    { name = name ++ "-" ++ String.fromInt i
    , shape = shapeOf i
    , at = { origin | x = toFloat i * 1.25 }
    , mass = 1 + toFloat (modBy 3 i)
    }


move : Float -> Body -> Body
move by b =
    let
        at =
            b.at
    in
    { b | at = { at | x = at.x + by, y = at.y - by / 2 } }


heavier : Body -> Body -> Bool
heavier a b =
    a.mass * area a.shape > b.mass * area b.shape || a.name < b.name


total : List Body -> Float
total bodies =
    List.foldl (\b sum -> sum + b.mass * (area b.shape + b.at.x - b.at.y)) 0 bodies


steps : Int -> List Body -> List Body
steps n bodies =
    if n <= 0 then
        bodies

    else
        steps (n - 1) (List.map (move (toFloat n / 4)) bodies)


census : List Body -> Dict String Int
census bodies =
    List.foldl (\b -> Dict.update (describe b.shape) (\seen -> Just (Maybe.withDefault 0 seen + 1))) Dict.empty bodies


label : Body -> String
label b =
    b.name ++ ":" ++ describe b.shape ++ "@" ++ String.fromFloat b.at.x


isDot : Shape -> Bool
isDot shape =
    shape == Dot


main : String
main =
    let
        bodies =
            List.indexedMap body (List.concat (List.repeat 4 names))

        moved =
            steps 6 bodies
    in
    String.join "\n"
        [ String.fromFloat (total bodies)
        , String.fromFloat (total moved)
        , Debug.toString (Dict.toList (census moved))
        , String.join "," (List.map label (List.take 5 moved))
        , String.join "," (List.map describe (List.filter isDot (List.map .shape moved) ++ [ Empty, Dot ]))
        , Debug.toString (List.map (heavier (body 7 "x")) (List.take 6 bodies))
        , Debug.toString (List.maximum (List.map (area << .shape) moved))
        , Debug.toString origin
        ]
"##;

#[test]
fn a_program_in_any_number_of_objects_is_the_same_program() {
    let dir = common::test_dir("alm-native-units", "shares");
    let entry = dir.join("Test.elm");
    std::fs::write(&entry, SOURCE).expect("write fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|errors| {
        panic!("check failed:\n{}", errors.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("write bundle");
    let js = run(Command::new("node").arg("-e").arg(format!(
        "process.stdout.write(require({:?}).Elm.Test.main)",
        bundle.display()
    )));
    assert!(js.lines().count() == 8, "unexpected JS output:\n{js}");

    let program = ir::lower::lower_project_typed(&checked.modules, &checked.node_types);
    for units in ["1", "2", "5", "8"] {
        std::env::set_var("ALM_NATIVE_UNITS", units);
        for (level, opt) in [
            ("release", generate::native::OptLevel::Release),
            ("dev", generate::native::OptLevel::Debug),
        ] {
            let binary = dir.join(format!("test-{units}-{level}"));
            generate::native::build(&program, &binary, opt)
                .unwrap_or_else(|e| panic!("native build in {units} objects ({level}) failed: {e}"));
            let native = run(Command::new("timeout").arg("30").arg(&binary));
            assert_eq!(native, js, "in {units} objects ({level}), native and JS disagree");
        }
    }
    std::env::remove_var("ALM_NATIVE_UNITS");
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
