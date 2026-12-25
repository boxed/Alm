//! WasmGC backend (experimental). Compiles `Test.main` with the WasmGC code
//! generator, runs the module under Node, and checks the result matches the JS
//! backend. Phase W1 covers integer programs only.

mod common;

use std::process::Command;

use alm_compiler::{generate, project};

// Shared host env: Math.* plus the memory-backed host_ftoa/host_atof/host_now
// (String.fromFloat/toFloat, Time.now). `mem` is a holder bound after instantiation
// but only read when the imports are actually called (during render/main_int).
const HOST_ENV: &str = r#"
let mem;
const HM={math_sin:Math.sin,math_cos:Math.cos,math_tan:Math.tan,math_asin:Math.asin,math_acos:Math.acos,math_atan:Math.atan,math_log:Math.log,math_atan2:Math.atan2,math_pow:Math.pow,host_now:()=>0,
  host_ftoa:(x,o)=>{const b=Buffer.from(String(x));new Uint8Array(mem.buffer,o,b.length).set(b);return b.length;},
  host_atof:(p,l,o)=>{const s=Buffer.from(new Uint8Array(mem.buffer,p,l)).toString();if(s.length===0||/[\sxbo]/.test(s))return 0;const n=+s;if(n!==n)return 0;new DataView(mem.buffer).setFloat64(o,n,true);return 1;}};
const HOST_IMPORTS={env:new Proxy(HM,{get:(t,k)=>t[k]||(()=>0)})};
"#;

const RUNNER_TAIL: &str = r#"
const fs = require('fs');
const bytes = fs.readFileSync(process.argv[2]);
const instance = new WebAssembly.Instance(new WebAssembly.Module(bytes), HOST_IMPORTS);
mem = instance.exports.memory;
console.log(instance.exports.main_int().toString());
"#;

// Runs `render()` (for `main : String`), reading the UTF-8 bytes back out of
// the module's linear memory.
const STR_RUNNER_TAIL: &str = r#"
const fs = require('fs');
const bytes = fs.readFileSync(process.argv[2]);
const instance = new WebAssembly.Instance(new WebAssembly.Module(bytes), HOST_IMPORTS);
mem = instance.exports.memory;
const len = instance.exports.render();
const out = new Uint8Array(instance.exports.memory.buffer, 0, len);
process.stdout.write(Buffer.from(out).toString('utf8'));
"#;

/// Compile a whole module whose `main : String` and assert all backends agree.
fn assert_str_prog(test_name: &str, source: &str) {
    assert_str_prog_impl(test_name, source, true);
}

fn assert_str_prog_impl(test_name: &str, source: &str, check_native: bool) {
    str_prog(test_name, source, check_native);
}

/// What a `main : String` module prints, on every back end alike.
fn str_prog(test_name: &str, source: &str, check_native: bool) -> String {
    let dir = common::test_dir("alm-wasmgc", test_name);
    let entry = dir.join("Test.elm");
    std::fs::write(&entry, source).expect("write fixture");

    let checked = project::check_project(&entry).unwrap_or_else(|errors| {
        panic!("check failed:\n{}", errors.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });

    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("write bundle");
    let js = run(Command::new("node").arg("-e").arg(format!(
        "process.stdout.write(require({:?}).Elm.Test.main)",
        bundle.display()
    )));

    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let runner = dir.join("run_str.cjs");
    std::fs::write(&runner, format!("{HOST_ENV}{STR_RUNNER_TAIL}")).expect("write runner");
    let wasm_out = run(Command::new("node").arg(&runner).arg(&wasm));

    if check_native {
        if let Some(nat) = native_out(&entry, &dir) {
            assert_eq!(js, nat, "JS and native backends disagree");
        }
    }
    assert_eq!(js, wasm_out, "JS and WasmGC backends disagree");
    js
}

/// Compile a `main : String` module with the WasmGC backend only and assert its
/// output equals `expected`. For programs the JS backend can't run (e.g. deep
/// mutual recursion, which only the WasmGC `return_call` path keeps bounded).
fn assert_str_prog_wasm_only(test_name: &str, source: &str, expected: &str) {
    let dir = common::test_dir("alm-wasmgc", test_name);
    let entry = dir.join("Test.elm");
    std::fs::write(&entry, source).expect("write fixture");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let runner = dir.join("run_str.cjs");
    std::fs::write(&runner, format!("{HOST_ENV}{STR_RUNNER_TAIL}")).expect("write runner");
    let wasm_out = run(Command::new("node").arg(&runner).arg(&wasm));
    assert_eq!(wasm_out, expected, "WasmGC output mismatch");
}

fn run(cmd: &mut Command) -> String {
    // Strip inherited color forcing: with FORCE_COLOR set, node wraps numbers
    // in ANSI escapes (`\u{1b}[33m42\u{1b}[39m`) and every numeric diff fails.
    cmd.env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1");
    let out = cmd.output().expect("spawn node");
    assert!(
        out.status.success(),
        "node failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

/// Build the program with the native (uniform) backend and run it, returning
/// its stdout. Returns `None` when the native toolchain isn't available so the
/// JS/WasmGC diff still runs; a real backend error panics. The binary is run
/// under `timeout` since native code is uncapped.
fn native_out(entry: &std::path::Path, dir: &std::path::Path) -> Option<String> {
    let bin = dir.join("native_app");
    match project::compile_project_native(entry, &bin, generate::native::OptLevel::Release) {
        Ok(_) => {
            let out = Command::new("timeout")
                .arg("30")
                .arg(&bin)
                .output()
                .expect("run native binary");
            assert!(
                out.status.success(),
                "native run failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            Some(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
        }
        Err(e) => {
            eprintln!(
                "native backend skipped for this test:\n{}",
                e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n")
            );
            None
        }
    }
}

/// Compile `main = <int expr>` with both backends and assert they agree.
fn assert_int(test_name: &str, expr: &str) {
    let source = format!("module Test exposing (main)\n\nmain : Int\nmain =\n    {expr}\n");
    assert_int_prog(test_name, &source);
}

/// Compile a whole module whose `main : Int` and assert both backends agree.
fn assert_int_prog(test_name: &str, source: &str) {
    let dir = common::test_dir("alm-wasmgc", test_name);
    let entry = dir.join("Test.elm");
    std::fs::write(&entry, &source).expect("write fixture");

    let checked = project::check_project(&entry).unwrap_or_else(|errors| {
        panic!(
            "check failed:\n{}",
            errors.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n")
        )
    });

    // JS backend.
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("write bundle");
    let js = run(Command::new("node").arg("-e").arg(format!(
        "console.log(require({:?}).Elm.Test.main)",
        bundle.display()
    )));

    // WasmGC backend.
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!(
            "wasmgc build failed:\n{}",
            e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n")
        )
    });
    let runner = dir.join("run.cjs");
    std::fs::write(&runner, format!("{HOST_ENV}{RUNNER_TAIL}")).expect("write runner");
    let wasm_out = run(Command::new("node").arg(&runner).arg(&wasm));

    if let Some(nat) = native_out(&entry, &dir) {
        assert_eq!(js, nat, "JS and native backends disagree");
    }
    assert_eq!(js, wasm_out, "JS and WasmGC backends disagree");
}

#[test]
fn int_add() {
    assert_int("add", "40 + 2");
}

#[test]
fn int_arith() {
    assert_int("arith", "(10 - 3) * 6 // 2");
}

#[test]
fn int_negate() {
    assert_int("negate", "-5 + 10");
}

#[test]
fn int_if() {
    assert_int("if", "if 3 > 2 then 100 else 0");
}

#[test]
fn int_if_chain() {
    assert_int("if_chain", "if 1 > 2 then 10 else if 5 == 5 then 20 else 30");
}

#[test]
fn recursion_factorial() {
    assert_int_prog(
        "factorial",
        "module Test exposing (main)\n\n\
         fact : Int -> Int\n\
         fact n = if n <= 1 then 1 else n * fact (n - 1)\n\n\
         main : Int\n\
         main = fact 10\n",
    );
}

#[test]
fn recursion_fib() {
    assert_int_prog(
        "fib",
        "module Test exposing (main)\n\n\
         fib : Int -> Int\n\
         fib n = if n < 2 then n else fib (n - 1) + fib (n - 2)\n\n\
         main : Int\n\
         main = fib 20\n",
    );
}

#[test]
fn let_bindings() {
    assert_int_prog(
        "let",
        "module Test exposing (main)\n\n\
         main : Int\n\
         main =\n    let\n        x = 10\n        y = x * x\n    in\n    x + y\n",
    );
}

#[test]
fn multi_arg_and_helpers() {
    assert_int_prog(
        "multiarg",
        "module Test exposing (main)\n\n\
         addThree : Int -> Int -> Int -> Int\n\
         addThree a b c = a + b + c\n\n\
         main : Int\n\
         main = addThree 1 20 300\n",
    );
}

#[test]
fn string_literal() {
    assert_str_prog(
        "str_lit",
        "module Test exposing (main)\n\nmain : String\nmain = \"hello world\"\n",
    );
}

#[test]
fn string_append() {
    assert_str_prog(
        "str_append",
        "module Test exposing (main)\n\nmain : String\nmain = \"foo\" ++ \"-\" ++ \"bar\"\n",
    );
}

#[test]
fn string_from_int() {
    assert_str_prog(
        "str_from_int",
        "module Test exposing (main)\n\n\
         main : String\n\
         main = \"n=\" ++ String.fromInt (6 * 7)\n",
    );
}

#[test]
fn case_jump_table_dispatch() {
    // A flat constructor `case` (compiled to a `br_table` on wasm-gc) with
    // bound args and a mix of arities, exercised across every tag; the result
    // must match js and native.
    assert_str_prog(
        "case_jump_table",
        "module Test exposing (main)\n\n\
         type Op = Add Int Int | Neg Int | Zero | Double Int\n\n\
         eval : Op -> Int\n\
         eval op =\n\
         \x20   case op of\n\
         \x20       Add a b -> a + b\n\
         \x20       Neg n -> 0 - n\n\
         \x20       Zero -> 0\n\
         \x20       Double n -> n * 2\n\n\
         classify : Int -> String\n\
         classify n =\n\
         \x20   case n of\n\
         \x20       0 -> \"z\"\n\
         \x20       1 -> \"o\"\n\
         \x20       2 -> \"t\"\n\
         \x20       _ -> \"m\"\n\n\
         main : String\n\
         main =\n\
         \x20   String.fromInt (eval (Add 3 4) + eval (Neg 5) + eval Zero + eval (Double 6))\n\
         \x20       ++ \"|\" ++ classify 0 ++ classify 2 ++ classify 9\n",
    );
}

#[test]
fn case_nested_decision_tree() {
    // Nested constructor patterns (a refutable inner ctor under an outer one),
    // plus a repeated outer tag with an inner literal — compiled via the shared
    // decision tree on wasm-gc (br_table + if-chain). Result must match js and
    // native.
    assert_str_prog(
        "case_nested",
        "module Test exposing (main)\n\n\
         type Inner = A Int | B | C Int\n\
         type Outer = Wrap Inner | None2\n\n\
         describe : Outer -> String\n\
         describe o =\n\
         \x20   case o of\n\
         \x20       Wrap (A n) -> \"A\" ++ String.fromInt n\n\
         \x20       Wrap B -> \"B\"\n\
         \x20       Wrap (C n) -> \"C\" ++ String.fromInt n\n\
         \x20       None2 -> \"none\"\n\n\
         score : ( Maybe Int, Int ) -> String\n\
         score pair =\n\
         \x20   case pair of\n\
         \x20       ( Just 0, _ ) -> \"j0\"\n\
         \x20       ( Just n, 1 ) -> \"j\" ++ String.fromInt n ++ \"-one\"\n\
         \x20       ( Just n, _ ) -> \"j\" ++ String.fromInt n\n\
         \x20       ( Nothing, _ ) -> \"no\"\n\n\
         main : String\n\
         main =\n\
         \x20   String.join \"|\"\n\
         \x20       [ describe (Wrap (A 1)), describe (Wrap B), describe (Wrap (C 3)), describe None2\n\
         \x20       , score ( Just 0, 9 ), score ( Just 5, 1 ), score ( Just 5, 2 ), score ( Nothing, 0 ) ]\n",
    );
}

#[test]
fn case_shared_join_point() {
    // The first column (P|Q|R|S2) is exhaustive, so the wildcard `(_, D n)` row
    // reaches all four edges. wasm-gc emits that body once as a shared join-point
    // block the other leaves `br` to. Result must match js and native.
    assert_str_prog(
        "case_shared",
        "module Test exposing (main)\n\n\
         type T = P | Q | R | S2\n\
         type U = C | D Int\n\n\
         pick : ( T, U ) -> Int\n\
         pick pair =\n\
         \x20   case pair of\n\
         \x20       ( P, C ) -> 1\n\
         \x20       ( Q, C ) -> 2\n\
         \x20       ( R, C ) -> 3\n\
         \x20       ( S2, C ) -> 4\n\
         \x20       ( _, D n ) -> n + 100\n\n\
         main : String\n\
         main =\n\
         \x20   String.join \",\"\n\
         \x20       (List.map (String.fromInt << pick)\n\
         \x20           [ ( P, C ), ( Q, C ), ( R, C ), ( S2, C ), ( P, D 5 ), ( R, D 9 ) ])\n",
    );
}

#[test]
fn maybe_result_combinators() {
    assert_str_prog(
        "maybe_result_combinators",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n\
         \x20   let\n\
         \x20       a = Maybe.andThen (\\x -> if x > 0 then Just (x * 2) else Nothing) (Just 5)\n\
         \x20       b = Maybe.map2 (\\x y -> x + y) (Just 3) (Just 4)\n\
         \x20       c = Maybe.map3 (\\x y z -> x + y + z) (Just 1) (Just 2) Nothing\n\
         \x20       r = Result.map2 (\\x y -> x * y) (Ok 6) (Ok 7)\n\
         \x20       e = Result.map3 (\\x y z -> String.fromInt (x + y + z)) (Ok 1) (Err \"bad\") (Ok 3)\n\
         \x20   in\n\
         \x20   String.concat\n\
         \x20       [ String.fromInt (Maybe.withDefault -1 a)\n\
         \x20       , \",\"\n\
         \x20       , String.fromInt (Maybe.withDefault -1 b)\n\
         \x20       , \",\"\n\
         \x20       , String.fromInt (Maybe.withDefault -9 c)\n\
         \x20       , \",\"\n\
         \x20       , String.fromInt (Result.withDefault -1 r)\n\
         \x20       , \",\"\n\
         \x20       , Result.withDefault \"?\" e\n\
         \x20       , \",\"\n\
         \x20       , String.fromInt (List.length (2 :: [ 3, 4 ]))\n\
         \x20       ]\n",
    );
}

#[test]
fn dict_merge() {
    assert_str_prog(
        "dict_merge",
        "module Test exposing (main)\n\n\
         import Dict\n\n\
         main : String\n\
         main =\n\
         \x20   let\n\
         \x20       a = Dict.fromList [ ( 1, \"a1\" ), ( 2, \"a2\" ), ( 4, \"a4\" ) ]\n\
         \x20       b = Dict.fromList [ ( 2, \"b2\" ), ( 3, \"b3\" ), ( 4, \"b4\" ), ( 5, \"b5\" ) ]\n\
         \x20       tag t k acc = acc ++ t ++ String.fromInt k ++ \";\"\n\
         \x20   in\n\
         \x20   Dict.merge (\\k _ acc -> tag \"L\" k acc) (\\k _ _ acc -> tag \"B\" k acc) (\\k _ acc -> tag \"R\" k acc) a b \"\"\n",
    );
}

#[test]
fn dict_partition() {
    assert_str_prog(
        "dict_partition",
        "module Test exposing (main)\n\n\
         import Dict\n\n\
         main : String\n\
         main =\n\
         \x20   let\n\
         \x20       d = Dict.fromList [ ( 1, \"a\" ), ( 2, \"b\" ), ( 3, \"c\" ), ( 4, \"d\" ) ]\n\
         \x20       ( evens, odds ) = Dict.partition (\\k _ -> modBy 2 k == 0) d\n\
         \x20       show dd = Dict.toList dd |> List.map (\\( k, v ) -> String.fromInt k ++ v) |> String.join \",\"\n\
         \x20   in\n\
         \x20   show evens ++ \"|\" ++ show odds\n",
    );
}

#[test]
fn string_slice_pad() {
    assert_str_prog(
        "string_slice_pad",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n\
         \x20   [ String.slice 2 5 \"snakes\"\n\
         \x20   , String.slice -3 -1 \"snakes\"\n\
         \x20   , String.slice 0 -1 \"hello\"\n\
         \x20   , String.pad 5 '.' \"1\"\n\
         \x20   , String.pad 4 '-' \"ab\"\n\
         \x20   ]\n\
         \x20       |> String.join \"|\"\n",
    );
}

#[test]
fn basics_polar() {
    // js<->wasm (both use node Math); native libm can differ by an ulp on trig.
    assert_str_prog(
        "basics_polar",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n\
         \x20   let\n\
         \x20       ( x, y ) = fromPolar ( 2.0, 1.0 )\n\
         \x20       ( r, t ) = toPolar ( 3.0, 4.0 )\n\
         \x20   in\n\
         \x20   [ round (1000000.0 * x), round (1000000.0 * y), round (1000000.0 * r), round (1000000.0 * t) ]\n\
         \x20       |> List.map String.fromInt\n\
         \x20       |> String.join \",\"\n",
    );
}

#[test]
fn string_replace() {
    assert_str_prog(
        "string_replace",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n\
         \x20   String.replace \"o\" \"0\" \"foo boo\"\n\
         \x20       ++ \"|\"\n\
         \x20       ++ String.replace \", \" \";\" \"a, b, c\"\n",
    );
}

#[test]
fn min_max_nan_semantics() {
    // Elm `min a b = if a < b then a else b`, `max a b = if a < b then b else a`.
    // With a NaN operand, `a < b` is false either way, so min/max return the
    // second/first arg respectively. All backends must match JS.
    assert_str_prog(
        "min_max_nan",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n\
         \x20   String.join \"|\" (List.map String.fromFloat\n\
         \x20       [ min (0/0) 1.0, min 1.0 (0/0), max (0/0) 1.0, max 1.0 (0/0)\n\
         \x20       , min 2.0 3.0, max 2.0 3.0 ])\n",
    );
}

#[test]
fn float_formatting_notation() {
    // String.fromFloat must match JS `String(x)` (ECMAScript Number::toString)
    // on all backends, including the exponential-notation thresholds (|x| >= 1e21
    // or < 1e-6). Native derives this from Rust's shortest digits; regression for
    // the fix where native used plain fixed notation. (No transcendentals — those
    // differ by a ULP between libm and V8's Math.)
    assert_str_prog(
        "float_notation",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n\
         \x20   String.join \"|\" (List.map String.fromFloat\n\
         \x20       [ 0.0000001, 0.000001, 1.0e21, 1.0e20, 1.0e22, 5.0, 1234.5\n\
         \x20       , -0.5, -1.0e-7, -3.5e30, 0.1, 1000000.5, 0.30000000000000004\n\
         \x20       , 123456789.123456789, 12345678901234567890.0 ])\n",
    );
}

#[test]
fn string_from_to_float() {
    assert_str_prog(
        "string_from_to_float",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n\
         \x20   [ String.fromFloat 3.14\n\
         \x20   , String.fromFloat 100.0\n\
         \x20   , String.fromFloat -0.5\n\
         \x20   , case String.toFloat \"2.5\" of\n\
         \x20       Just x -> String.fromFloat (x * 2.0)\n\
         \x20       Nothing -> \"no\"\n\
         \x20   , case String.toFloat \"abc\" of\n\
         \x20       Just _ -> \"y\"\n\
         \x20       Nothing -> \"no\"\n\
         \x20   ]\n\
         \x20       |> String.join \"|\"\n",
    );
}

#[test]
fn numeric_transcendentals() {
    // wasm-gc calls node's Math.* (same libm as the JS runner), so js==wasm is
    // exact; native uses system libm and can differ by an ulp on trig, so this
    // is a js<->wasm check. Integer/rational parts (^, logBase 2 8) are exact.
    assert_str_prog(
        "numeric_transcendentals",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n\
         \x20   [ round (1000000.0 * sin 1.0)\n\
         \x20   , round (1000000.0 * cos 0.5)\n\
         \x20   , round (1000000.0 * tan 0.3)\n\
         \x20   , round (1000000.0 * atan2 1.0 2.0)\n\
         \x20   , round (1000000.0 * logBase 2.0 8.0)\n\
         \x20   , round (1000000.0 * pi)\n\
         \x20   , round (1000000.0 * degrees 180.0)\n\
         \x20   , 2 ^ 10\n\
         \x20   , round (1000000.0 * (2.0 ^ 0.5))\n\
         \x20   ]\n\
         \x20       |> List.map String.fromInt\n\
         \x20       |> String.join \",\"\n",
    );
}

#[test]
fn random_generators() {
    assert_str_prog(
        "random_generators",
        "module Test exposing (main)\n\n\
         import Random\n\n\
         main : String\n\
         main =\n\
         \x20   let\n\
         \x20       s0 = Random.initialSeed 42\n\
         \x20       (a, s1) = Random.step (Random.int 1 100) s0\n\
         \x20       (b, s2) = Random.step (Random.int 1 100) s1\n\
         \x20       (c, s3) = Random.step (Random.map (\\x -> x * 2) (Random.int 0 10)) s2\n\
         \x20       (d, _) = Random.step (Random.map2 (\\x y -> x - y) (Random.int 0 9) (Random.int 0 9)) s3\n\
         \x20       (p, _) = Random.step (Random.pair (Random.int 1 6) (Random.int 1 6)) s0\n\
         \x20       (f, _) = Random.step (Random.andThen (\\n -> Random.int 0 n) (Random.int 5 5)) s0\n\
         \x20   in\n\
         \x20   [ a, b, c, d, Tuple.first p, Tuple.second p, f ]\n\
         \x20       |> List.map String.fromInt\n\
         \x20       |> String.join \",\"\n",
    );
}

#[test]
fn random_independent_seed() {
    assert_str_prog(
        "random_independent_seed",
        "module Test exposing (main)\n\n\
         import Random\n\n\
         main : String\n\
         main =\n\
         \x20   let\n\
         \x20       ( s1, seed1 ) = Random.step Random.independentSeed (Random.initialSeed 99)\n\
         \x20       ( a, _ ) = Random.step (Random.int 0 1000000) s1\n\
         \x20       ( b, _ ) = Random.step (Random.int 0 1000000) seed1\n\
         \x20   in\n\
         \x20   String.fromInt a ++ \",\" ++ String.fromInt b\n",
    );
}

#[test]
fn string_indexes() {
    assert_str_prog(
        "string_indexes",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n\
         \x20   [ String.indexes \"ab\" \"abXabYabab\" |> List.map String.fromInt |> String.join \",\"\n\
         \x20   , String.indexes \"\" \"xyz\" |> List.length |> String.fromInt\n\
         \x20   , String.indexes \"z\" \"xyz\" |> List.map String.fromInt |> String.join \",\"\n\
         \x20   ]\n\
         \x20       |> String.join \"|\"\n",
    );
}

#[test]
fn random_uniform_weighted() {
    assert_str_prog(
        "random_uniform_weighted",
        "module Test exposing (main)\n\n\
         import Random\n\n\
         main : String\n\
         main =\n\
         \x20   let\n\
         \x20       s0 = Random.initialSeed 1\n\
         \x20       ( a, s1 ) = Random.step (Random.uniform \"x\" [ \"y\", \"z\", \"w\" ]) s0\n\
         \x20       ( b, s2 ) = Random.step (Random.uniform \"x\" [ \"y\", \"z\", \"w\" ]) s1\n\
         \x20       ( c, _ ) = Random.step (Random.weighted ( 10.0, \"big\" ) [ ( 1.0, \"small\" ) ]) s2\n\
         \x20   in\n\
         \x20   String.join \",\" [ a, b, c ]\n",
    );
}

#[test]
fn random_list_and_mapn() {
    assert_str_prog(
        "random_list_and_mapn",
        "module Test exposing (main)\n\n\
         import Random\n\n\
         main : String\n\
         main =\n\
         \x20   let\n\
         \x20       s0 = Random.initialSeed 7\n\
         \x20       ( xs, s1 ) = Random.step (Random.list 5 (Random.int 0 9)) s0\n\
         \x20       ( m, _ ) =\n\
         \x20           Random.step\n\
         \x20               (Random.map4 (\\a b c d -> a + b + c + d)\n\
         \x20                   (Random.int 0 5) (Random.int 0 5) (Random.int 0 5) (Random.int 0 5))\n\
         \x20               s1\n\
         \x20   in\n\
         \x20   (List.map String.fromInt xs |> String.join \",\") ++ \"|\" ++ String.fromInt m\n",
    );
}

#[test]
fn list_map4_map5() {
    assert_str_prog(
        "list_map4_map5",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n\
         \x20   let\n\
         \x20       four = List.map4 (\\a b c d -> a + b + c + d) [1,2,3] [10,20,30] [100,200] [1000,2000,3000]\n\
         \x20       five = List.map5 (\\a b c d e -> a * b + c - d + e) [2] [3] [4] [5] [6]\n\
         \x20   in\n\
         \x20   String.join \";\" (List.map String.fromInt (four ++ five))\n",
    );
}

#[test]
fn list_sort_with() {
    assert_str_prog(
        "list_sort_with",
        "module Test exposing (main)\n\n\
         descend : Int -> Int -> Order\n\
         descend a b = compare b a\n\n\
         main : String\n\
         main =\n\
         \x20   [ 3, 1, 4, 1, 5, 9, 2, 6 ]\n\
         \x20       |> List.sortWith descend\n\
         \x20       |> List.map String.fromInt\n\
         \x20       |> String.join \",\"\n",
    );
}

#[test]
fn string_from_int_negative() {
    assert_str_prog(
        "str_from_int_neg",
        "module Test exposing (main)\n\n\
         main : String\n\
         main = String.fromInt (0 - 12345)\n",
    );
}

#[test]
fn string_from_int_zero() {
    assert_str_prog(
        "str_from_int_zero",
        "module Test exposing (main)\n\nmain : String\nmain = String.fromInt 0\n",
    );
}

// Function composition (>> and <<) as first-class values, applied.
#[test]
fn compose_operators() {
    assert_str_prog(
        "compose_ops",
        "module Test exposing (main)\n\n\
         inc : Int -> Int\n\
         inc n = n + 1\n\n\
         main : String\n\
         main =\n    (inc >> String.fromInt) 5 ++ \":\" ++ (String.fromInt << inc) 5\n",
    );
}

// Composition passed to a higher-order function (List.map).
#[test]
fn compose_in_map() {
    assert_str_prog(
        "compose_map",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    String.join \",\" (List.map (String.fromInt << (\\n -> n * 2)) [ 1, 2, 3 ])\n",
    );
}

// String literals as case patterns.
#[test]
fn string_case_patterns() {
    assert_str_prog(
        "string_case",
        "module Test exposing (main)\n\n\
         classify : String -> String\n\
         classify s =\n    case s of\n        \"red\" -> \"stop\"\n        \"green\" -> \"go\"\n        _ -> \"?\"\n\n\
         main : String\n\
         main =\n    classify \"red\" ++ classify \"green\" ++ classify \"blue\"\n",
    );
}

// A self-recursive local function whose recursive call sits inside a nested
// lambda (`List.map (\k -> ... go (n-1)) ...`): the direct self-call fast path
// can't cross the lambda boundary, so `go` must be bound to a real closure.
#[test]
fn self_recursion_through_lambda() {
    assert_str_prog(
        "self_rec_lambda",
        "module Test exposing (main)\n\n\
         render : Int -> String\n\
         render depth =\n    let\n        go n =\n            if n <= 0 then\n                \".\"\n            else\n                String.concat (List.map (\\k -> String.fromInt k ++ go (n - 1)) [ n ])\n    in\n    go depth\n\n\
         main : String\n\
         main =\n    render 3\n",
    );
}

// Combinators whose result is itself a function ((<|), (|>), (>>), always,
// identity) get eta-expanded to their instantiated arrow count and over-applied
// — the surplus arg must be applied to the returned closure, not dropped (which
// left a partial closure where a value was expected: a runtime illegal cast).
// This is the shape elm/parser's `keeper`/`ignorer` (map2 (<|) / map2 always)
// reduce to.
#[test]
fn combinator_over_application() {
    assert_str_prog(
        "combinator_overapp",
        "module Test exposing (main)\n\n\
         add : Int -> Int -> Int\n\
         add a b = a + b\n\n\
         main : String\n\
         main =\n    let\n        apL = (<|)\n        apR = (|>)\n        comp = (<<)\n        alwaysF = always\n        idF = identity\n        g1 = apL add 40\n        g2 = apR 40 add\n        g3 = comp add (\\n -> n) 5\n        g4 = alwaysF add 999\n        g5 = idF add\n    in\n    String.join \",\"\n        [ String.fromInt (g1 2)\n        , String.fromInt (g2 2)\n        , String.fromInt (g3 100)\n        , String.fromInt (g4 1 2)\n        , String.fromInt (g5 3 4)\n        ]\n",
    );
}

// Time calendar accessors (toYear/toMonth/toDay/toWeekday/toHour/toMinute/
// toSecond/toMillis) under UTC and a fixed custom zone — civil-date math.
#[test]
fn time_calendar() {
    assert_str_prog(
        "time_calendar",
        "module Test exposing (main)\n\n\
         import Time\n\n\
         monthStr : Time.Month -> String\n\
         monthStr m =\n    case m of\n        Time.Jan -> \"Jan\"\n        Time.Jul -> \"Jul\"\n        Time.Dec -> \"Dec\"\n        _ -> \"?\"\n\n\
         wdStr : Time.Weekday -> String\n\
         wdStr w =\n    case w of\n        Time.Mon -> \"Mon\"\n        Time.Fri -> \"Fri\"\n        Time.Sun -> \"Sun\"\n        _ -> \"?\"\n\n\
         show : Time.Zone -> Time.Posix -> String\n\
         show z t =\n    String.fromInt (Time.toYear z t) ++ \"-\" ++ monthStr (Time.toMonth z t) ++ \"-\"\n        ++ String.fromInt (Time.toDay z t) ++ \" \" ++ wdStr (Time.toWeekday z t) ++ \" \"\n        ++ String.fromInt (Time.toHour z t) ++ \":\" ++ String.fromInt (Time.toMinute z t)\n        ++ \":\" ++ String.fromInt (Time.toSecond z t) ++ \".\" ++ String.fromInt (Time.toMillis z t)\n\n\
         main : String\n\
         main =\n    let\n        t = Time.millisToPosix 1500000123456\n    in\n    show Time.utc t ++ \" | \" ++ show (Time.customZone (5 * 60 + 30) []) t\n",
    );
}

// String.trimLeft / trimRight (one-sided ASCII whitespace trim).
#[test]
fn string_trim_sides() {
    assert_str_prog(
        "str_trim_sides",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    \"[\" ++ String.trimLeft \"  hi  \" ++ \"|\" ++ String.trimRight \"  hi  \" ++ \"]\"\n",
    );
}

// Debug.toString across every type shape: scalars (incl. escaping), Unit,
// lists, tuples, records (alphabetical field order), Maybe/Result, custom
// unions (nullary + args, with the ctor-arg parenthesization rule), recursive
// types (Tree), Dict/Set. Diffed against the JS backend's `_Debug_toString`.
#[test]
fn debug_to_string() {
    assert_str_prog(
        "debug_to_string",
        r#"module Test exposing (main)

import Dict
import Set

type Tree = Leaf | Node Int Tree Tree

type Color = Red | Green | Blue

main : String
main =
    let
        n : Maybe Int
        n = Nothing

        ok : Result String Int
        ok = Ok 3

        er : Result String Int
        er = Err "bad"
    in
    String.join "\n"
        [ Debug.toString 42
        , Debug.toString -7
        , Debug.toString 3.14
        , Debug.toString True
        , Debug.toString 'a'
        , Debug.toString '\n'
        , Debug.toString "he\"llo\nworld\t!"
        , Debug.toString ()
        , Debug.toString [ 1, 2, 3 ]
        , Debug.toString [ [ 1 ], [ 2, 3 ] ]
        , Debug.toString ( 1, "two" )
        , Debug.toString ( 1, 2, 3 )
        , Debug.toString { name = "Bo", age = 5 }
        , Debug.toString (Just 5)
        , Debug.toString n
        , Debug.toString (Just (Just 5))
        , Debug.toString ok
        , Debug.toString er
        , Debug.toString Red
        , Debug.toString (Node 1 Leaf (Node 2 Leaf Leaf))
        , Debug.toString (Dict.fromList [ ( 1, "a" ), ( 2, "b" ) ])
        , Debug.toString (Set.fromList [ 3, 1, 2 ])
        , Debug.toString [ Just 1, Nothing ]
        ]
"#,
    );
}

// A mutual-recursion group where members are also used as VALUES (collected in
// a list) and CALLED from a nested helper function — both need each sibling
// bound as a real closure in the lifted body, not just the direct-call fast
// path. (This is the shape json-schema's big validator `let` has.)
#[test]
fn recursion_group_value_use() {
    assert_str_prog(
        "rec_group_value",
        "module Test exposing (main)\n\n\
         run : Int -> Int\n\
         run start =\n    let\n        va n =\n            if n <= 0 then 0 else vb (n - 1)\n        vb n =\n            let\n                helper x =\n                    va x\n            in\n            if n <= 0 then 1 else helper (n - 1)\n        validators =\n            [ va, vb ]\n    in\n    List.sum (List.map (\\fn -> fn start) validators)\n\n\
         main : String\n\
         main =\n    String.fromInt (run 7)\n",
    );
}

// Mutually-recursive local let functions (isEven/isOdd reference each other):
// they must share a capture set so each can call the other.
#[test]
fn mutual_let_recursion() {
    assert_str_prog(
        "mutual_let",
        "module Test exposing (main)\n\n\
         classify : Int -> String\n\
         classify start =\n    let\n        isEven n =\n            if n == 0 then True else isOdd (n - 1)\n        isOdd n =\n            if n == 0 then False else isEven (n - 1)\n    in\n    if isEven start then \"even\" else \"odd\"\n\n\
         main : String\n\
         main =\n    classify 10 ++ \":\" ++ classify 7\n",
    );
}

// Mutually-recursive local functions that also close over an enclosing binding
// (the shared capture set must carry it to both).
#[test]
fn mutual_let_recursion_capture() {
    assert_str_prog(
        "mutual_let_cap",
        "module Test exposing (main)\n\n\
         run : Int -> Int\n\
         run bump =\n    let\n        ping n acc =\n            if n == 0 then acc else pong (n - 1) (acc + bump)\n        pong n acc =\n            if n == 0 then acc else ping (n - 1) (acc + bump)\n    in\n    ping 6 0\n\n\
         main : String\n\
         main =\n    String.fromInt (run 5)\n",
    );
}

// A constructor with some of its arguments is a function of the rest, and
// not the value with fewer.
#[test]
fn constructor_with_some_of_its_arguments() {
    assert_str_prog(
        "ctor_partial",
        "module Test exposing (main)\n\n\
         type Shape = Square Int Int | Box Int Int Int\n\n\
         main : String\n\
         main =\n    Debug.toString ( List.map (Square 2) [ 3, 4 ], Maybe.map (Box 1 2) (Just 3), (Box 1) 2 3 )\n",
    );
}

// Maybe.map4 / map5 (all-Just and a Nothing short-circuit).
#[test]
fn maybe_map4_5() {
    assert_str_prog(
        "maybe_map45",
        "module Test exposing (main)\n\n\
         sum4 : Int -> Int -> Int -> Int -> Int\n\
         sum4 a b c d = a + b + c + d\n\n\
         main : String\n\
         main =\n    let\n        r4 = Maybe.map4 sum4 (Just 1) (Just 2) (Just 3) (Just 4)\n        r5 = Maybe.map5 (\\a b c d e -> a + b + c + d + e) (Just 1) (Just 2) Nothing (Just 4) (Just 5)\n    in\n    (case r4 of\n        Just n -> String.fromInt n\n        Nothing -> \"-\")\n        ++ \":\"\n        ++ (case r5 of\n            Just n -> String.fromInt n\n            Nothing -> \"nothing\")\n",
    );
}

// Record destructuring in a case branch and inside a tuple pattern — both need
// the scrutinee type threaded down to resolve sorted field positions.
#[test]
fn record_pattern_in_case_and_tuple() {
    assert_str_prog(
        "record_pat_nested",
        "module Test exposing (main)\n\n\
         type alias P = { name : String, age : Int }\n\n\
         describe : P -> String\n\
         describe p =\n    case p of\n        { name, age } -> name ++ \"/\" ++ String.fromInt age\n\n\
         pair : ( P, Int ) -> String\n\
         pair t =\n    case t of\n        ( { name }, n ) -> name ++ String.fromInt n\n\n\
         main : String\n\
         main =\n    describe { name = \"a\", age = 3 } ++ \":\" ++ pair ( { name = \"b\", age = 9 }, 7 )\n",
    );
}

// Record pattern in a constructor-argument position (`Move { x, y }`): the
// constructor's declared arg type supplies the record's field set.
#[test]
fn record_pattern_in_ctor_arg() {
    assert_str_prog(
        "record_pat_ctor",
        "module Test exposing (main)\n\n\
         type Msg\n    = Move { x : Int, y : Int }\n    | Reset\n\n\
         handle : Msg -> String\n\
         handle msg =\n    case msg of\n        Move { x, y } -> String.fromInt x ++ \",\" ++ String.fromInt y\n        Reset -> \"reset\"\n\n\
         main : String\n\
         main =\n    handle (Move { x = 3, y = 7 }) ++ \";\" ++ handle Reset\n",
    );
}

// Operators used first-class then partially applied: (|>), (==), and a partially
// applied 2-arg kernel (modBy) passed to List.map.
#[test]
fn operators_first_class() {
    assert_str_prog(
        "ops_first_class",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    let\n        apply = (|>)\n        eq3 = (==) 3\n    in\n    String.join \",\" (List.map String.fromInt (List.map (modBy 3) [ 4, 5, 6, 7 ]))\n        ++ \":\"\n        ++ (if apply 3 eq3 then \"y\" else \"n\")\n",
    );
}

#[test]
fn string_recursive_build() {
    assert_str_prog(
        "str_rec",
        "module Test exposing (main)\n\n\
         range : Int -> String\n\
         range n = if n <= 0 then \"\" else range (n - 1) ++ String.fromInt n\n\n\
         main : String\n\
         main = range 5\n",
    );
}

#[test]
fn custom_type_case() {
    assert_str_prog(
        "color",
        "module Test exposing (main)\n\n\
         type Color = Red | Green | Blue\n\n\
         name : Color -> String\n\
         name c = case c of\n            Red -> \"red\"\n            Green -> \"green\"\n            Blue -> \"blue\"\n\n\
         main : String\n\
         main = name Green ++ \"-\" ++ name Blue\n",
    );
}

#[test]
fn maybe_case() {
    assert_str_prog(
        "maybe",
        "module Test exposing (main)\n\n\
         describe : Maybe Int -> String\n\
         describe m = case m of\n            Just n -> \"just \" ++ String.fromInt n\n            Nothing -> \"nothing\"\n\n\
         main : String\n\
         main = describe (Just 42) ++ \"/\" ++ describe Nothing\n",
    );
}

#[test]
fn list_sum_recursive() {
    assert_str_prog(
        "list_sum",
        "module Test exposing (main)\n\n\
         sum : List Int -> Int\n\
         sum xs = case xs of\n            [] -> 0\n            x :: rest -> x + sum rest\n\n\
         main : String\n\
         main = String.fromInt (sum [1, 2, 3, 4, 5])\n",
    );
}

#[test]
fn tuple_case() {
    assert_str_prog(
        "tuple",
        "module Test exposing (main)\n\n\
         main : String\n\
         main = case ( 3, 4 ) of\n        ( a, b ) -> String.fromInt (a * b)\n",
    );
}

#[test]
fn record_access() {
    assert_str_prog(
        "record",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    let\n        p = { x = 7, y = 9 }\n    in\n    String.fromInt (p.x + p.y)\n",
    );
}

#[test]
fn nested_case_and_lists() {
    assert_str_prog(
        "nested",
        "module Test exposing (main)\n\n\
         firstTwo : List Int -> String\n\
         firstTwo xs = case xs of\n            a :: b :: _ -> String.fromInt a ++ \",\" ++ String.fromInt b\n            [ a ] -> String.fromInt a\n            [] -> \"empty\"\n\n\
         main : String\n\
         main = firstTwo [ 10, 20, 30 ] ++ \"|\" ++ firstTwo [ 99 ] ++ \"|\" ++ firstTwo []\n",
    );
}

#[test]
fn higher_order_apply() {
    assert_str_prog(
        "hof_apply",
        "module Test exposing (main)\n\n\
         apply : (Int -> Int) -> Int -> Int\n\
         apply f x = f x\n\n\
         inc : Int -> Int\n\
         inc n = n + 1\n\n\
         main : String\n\
         main = String.fromInt (apply inc 5)\n",
    );
}

#[test]
fn partial_application() {
    assert_str_prog(
        "partial",
        "module Test exposing (main)\n\n\
         add : Int -> Int -> Int\n\
         add a b = a + b\n\n\
         main : String\n\
         main =\n    let\n        add5 = add 5\n    in\n    String.fromInt (add5 10 + add5 100)\n",
    );
}

#[test]
fn pipeline() {
    assert_str_prog(
        "pipeline",
        "module Test exposing (main)\n\n\
         double : Int -> Int\n\
         double n = n * 2\n\n\
         main : String\n\
         main = String.fromInt (5 |> double |> double)\n",
    );
}

#[test]
fn list_map_lambda() {
    assert_str_prog(
        "list_map",
        "module Test exposing (main)\n\n\
         join : List Int -> String\n\
         join xs = List.foldl (\\n acc -> acc ++ String.fromInt n ++ \",\") \"\" xs\n\n\
         main : String\n\
         main = join (List.map (\\x -> x * x) [ 1, 2, 3, 4 ])\n",
    );
}

#[test]
fn list_length_and_fold() {
    assert_str_prog(
        "list_len",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    let\n        xs = [ 5, 10, 15 ]\n    in\n    String.fromInt (List.length xs) ++ \":\" ++ String.fromInt (List.foldl (+) 0 xs)\n",
    );
}

#[test]
fn floats_and_equality() {
    assert_str_prog(
        "floats",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    let\n        x = 3.0 * 2.5\n        r = Basics.round (x + 0.5)\n    in\n    String.fromInt r ++ \"/\" ++ String.fromInt (if x == 7.5 then 1 else 0)\n",
    );
}

#[test]
fn structural_equality() {
    assert_str_prog(
        "eq",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    let\n        a = [ 1, 2, 3 ] == [ 1, 2, 3 ]\n        b = ( \"x\", 5 ) == ( \"x\", 6 )\n        c = Just 3 == Just 3\n    in\n    String.fromInt (if a then 1 else 0) ++ String.fromInt (if b then 1 else 0) ++ String.fromInt (if c then 1 else 0)\n",
    );
}

#[test]
fn bool_ops_and_conversions() {
    assert_str_prog(
        "boolops",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    let\n        t = (1 < 2) && not (3 < 2)\n        n = round (toFloat 7 / 2.0)\n    in\n    String.fromInt (if t || False then n else 0)\n",
    );
}

#[test]
fn list_append_and_char() {
    assert_str_prog(
        "listapp",
        "module Test exposing (main)\n\n\
         showList : List Int -> String\n\
         showList xs = List.foldl (\\n acc -> acc ++ String.fromInt n) \"\" xs\n\n\
         main : String\n\
         main = showList ([ 1, 2 ] ++ [ 3, 4 ]) ++ String.fromInt (Char.toCode 'A')\n",
    );
}

#[test]
fn list_reverse_filter_foldr() {
    assert_str_prog(
        "list_rff",
        "module Test exposing (main)\n\n\
         show : List Int -> String\n\
         show xs = List.foldr (\\n acc -> String.fromInt n ++ acc) \"\" xs\n\n\
         main : String\n\
         main =\n    let\n        xs = [ 1, 2, 3, 4, 5, 6 ]\n        evens = List.filter (\\n -> modBy 2 n == 0) xs\n    in\n    show (List.reverse xs) ++ \"|\" ++ show evens\n",
    );
}

#[test]
fn list_range_member_concat() {
    assert_str_prog(
        "list_rmc",
        "module Test exposing (main)\n\n\
         sumStr : List Int -> String\n\
         sumStr xs = List.foldl (\\n acc -> acc ++ String.fromInt n ++ \",\") \"\" xs\n\n\
         main : String\n\
         main =\n    let\n        r = List.range 1 5\n        c = List.concat [ [ 1, 2 ], [ 3 ], [ 4, 5 ] ]\n    in\n    sumStr r ++ \"|\" ++ sumStr c ++ \"|\" ++ (if List.member 3 r then \"yes\" else \"no\")\n",
    );
}

#[test]
fn list_take_drop() {
    assert_str_prog(
        "list_td",
        "module Test exposing (main)\n\n\
         show : List Int -> String\n\
         show xs = List.foldl (\\n acc -> acc ++ String.fromInt n) \"\" xs\n\n\
         main : String\n\
         main =\n    let\n        xs = List.range 1 9\n    in\n    show (List.take 3 xs) ++ \"|\" ++ show (List.drop 6 xs)\n",
    );
}

#[test]
fn basics_abs_min_max_negate() {
    assert_str_prog(
        "abs_minmax",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    String.fromInt (abs (0 - 7))\n        ++ \",\" ++ String.fromInt (min 3 8)\n        ++ \",\" ++ String.fromInt (max 3 8)\n        ++ \",\" ++ String.fromInt (negate 4)\n",
    );
}

#[test]
fn maybe_tuple_head() {
    assert_str_prog(
        "maybe_tuple",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    let\n        xs = [ 10, 20, 30 ]\n        h = Maybe.withDefault 0 (List.head xs)\n        doubled = Maybe.map (\\n -> n * 2) (List.head xs)\n        p = ( 7, 9 )\n    in\n    String.fromInt h\n        ++ \",\" ++ String.fromInt (Maybe.withDefault 0 doubled)\n        ++ \",\" ++ String.fromInt (Tuple.first p + Tuple.second p)\n",
    );
}

#[test]
fn char_classifiers() {
    assert_str_prog(
        "char_class",
        "module Test exposing (main)\n\n\
         classify : Char -> String\n\
         classify c =\n    if Char.isDigit c then \"d\" else if Char.isLower c then \"l\" else if Char.isUpper c then \"u\" else \"?\"\n\n\
         main : String\n\
         main = classify '5' ++ classify 'a' ++ classify 'Z' ++ classify '!'\n",
    );
}

#[test]
fn maybe_nothing_paths() {
    assert_str_prog(
        "maybe_nothing",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    let\n        empty = List.drop 5 [ 1, 2, 3 ]\n    in\n    String.fromInt (Maybe.withDefault -1 (List.head empty))\n        ++ \",\" ++ String.fromInt (Maybe.withDefault -1 (Maybe.map (\\n -> n + 1) (List.head empty)))\n",
    );
}

#[test]
fn string_join_repeat_affix() {
    assert_str_prog(
        "str_jra",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    String.join \", \" [ \"a\", \"b\", \"c\" ]\n        ++ \"|\" ++ String.repeat 3 \"ab\"\n        ++ \"|\" ++ (if String.startsWith \"foo\" \"foobar\" then \"y\" else \"n\")\n        ++ (if String.endsWith \"bar\" \"foobar\" then \"y\" else \"n\")\n        ++ (if String.startsWith \"xyz\" \"foobar\" then \"y\" else \"n\")\n",
    );
}

#[test]
fn string_join_from_ints() {
    assert_str_prog(
        "str_join_ints",
        "module Test exposing (main)\n\n\
         main : String\n\
         main = String.join \"-\" (List.map String.fromInt (List.range 1 5))\n",
    );
}

#[test]
fn sort_and_compare() {
    assert_str_prog(
        "sort",
        "module Test exposing (main)\n\n\
         show : List Int -> String\n\
         show xs = String.join \",\" (List.map String.fromInt xs)\n\n\
         main : String\n\
         main =\n    show (List.sort [ 5, 2, 8, 1, 9, 3 ])\n        ++ \"|\" ++ String.fromInt (min 7 3)\n        ++ \",\" ++ String.fromInt (max 7 3)\n",
    );
}

#[test]
fn sort_strings() {
    assert_str_prog(
        "sort_str",
        "module Test exposing (main)\n\n\
         main : String\n\
         main = String.join \" \" (List.sort [ \"banana\", \"apple\", \"cherry\" ])\n",
    );
}

#[test]
fn compare_min_max_float_string() {
    assert_str_prog(
        "cmp_misc",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    (if min \"abc\" \"abd\" == \"abc\" then \"y\" else \"n\")\n        ++ (if max 2.5 1.5 == 2.5 then \"y\" else \"n\")\n",
    );
}

#[test]
fn list_all_any() {
    assert_str_prog(
        "all_any",
        "module Test exposing (main)\n\n\
         yn : Bool -> String\n\
         yn b = if b then \"y\" else \"n\"\n\n\
         main : String\n\
         main =\n    \
            yn (List.all (\\n -> n > 0) [ 1, 2, 3 ])\n        ++ yn (List.all (\\n -> n > 1) [ 1, 2, 3 ])\n        ++ yn (List.any (\\n -> n > 2) [ 1, 2, 3 ])\n        ++ yn (List.any (\\n -> n > 9) [ 1, 2, 3 ])\n        ++ yn (List.all (\\n -> n > 0) [])\n        ++ yn (List.any (\\n -> n > 0) [])\n",
    );
}

#[test]
fn list_min_max() {
    assert_str_prog(
        "minmax",
        "module Test exposing (main)\n\n\
         show : Maybe Int -> String\n\
         show m =\n    case m of\n        Just n ->\n            String.fromInt n\n\n        Nothing ->\n            \"-\"\n\n\
         main : String\n\
         main =\n    \
            show (List.minimum [ 5, 2, 8, 1, 9 ])\n        ++ \",\" ++ show (List.maximum [ 5, 2, 8, 1, 9 ])\n        ++ \",\" ++ show (List.minimum [])\n",
    );
}

#[test]
fn list_indexed_map() {
    assert_str_prog(
        "imap",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    \
            [ \"a\", \"b\", \"c\" ]\n        |> List.indexedMap (\\i s -> String.fromInt i ++ s)\n        |> String.join \",\"\n",
    );
}

#[test]
fn list_sum_product() {
    assert_int_prog(
        "sumprod",
        "module Test exposing (main)\n\n\
         main : Int\n\
         main = List.sum [ 1, 2, 3, 4 ] + List.product [ 1, 2, 3, 4 ] + List.sum []\n",
    );
}

#[test]
fn list_sum_float() {
    assert_str_prog(
        "sumf",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    \
            if List.sum [ 1.5, 2.5, 4.0 ] == 8.0 then\n        \"y\"\n\n    else\n        \"n\"\n",
    );
}

#[test]
fn list_partition_unzip() {
    assert_str_prog(
        "partition_unzip",
        "module Test exposing (main)\n\n\
         ints : List Int -> String\n\
         ints xs = String.join \",\" (List.map String.fromInt xs)\n\n\
         main : String\n\
         main =\n    \
            let\n        ( evens, odds ) =\n            List.partition (\\n -> modBy 2 n == 0) [ 1, 2, 3, 4, 5 ]\n\n        ( nums, strs ) =\n            List.unzip [ ( 1, \"a\" ), ( 2, \"b\" ), ( 3, \"c\" ) ]\n    in\n    ints evens ++ \"|\" ++ ints odds ++ \"|\" ++ ints nums ++ \"|\" ++ String.join \",\" strs\n",
    );
}

#[test]
fn bitwise_and_float_predicates() {
    assert_str_prog(
        "bitwise",
        "module Test exposing (main)\n\n\
         yn : Bool -> String\n\
         yn b = if b then \"y\" else \"n\"\n\n\
         main : String\n\
         main =\n    \
            String.join \",\"\n        (List.map String.fromInt\n            [ Bitwise.and 12 10\n            , Bitwise.or 12 10\n            , Bitwise.xor 12 10\n            , Bitwise.complement 0\n            , Bitwise.shiftLeftBy 2 1\n            , Bitwise.shiftRightBy 1 8\n            , Bitwise.shiftRightZfBy 1 -1\n            ]\n        )\n        ++ \"|\" ++ yn (isNaN (0.0 / 0.0)) ++ yn (isNaN 1.0)\n        ++ yn (isInfinite (1.0 / 0.0)) ++ yn (isInfinite 2.0)\n        ++ \"|\" ++ String.fromInt (round (pi * 100)) ++ \",\" ++ String.fromInt (round (e * 100))\n",
    );
}

#[test]
fn tuple_param_patterns() {
    // Tuple destructuring in function params (top-level and lambda).
    assert_str_prog(
        "tuple_params",
        "module Test exposing (main)\n\n\
         add : ( Int, Int ) -> Int\n\
         add ( a, b ) = a + b\n\n\
         nested : ( Int, ( String, Int ) ) -> String\n\
         nested ( n, ( s, m ) ) = s ++ String.fromInt (n + m)\n\n\
         main : String\n\
         main =\n    \
            String.fromInt (add ( 3, 4 ))\n        ++ \"|\" ++ nested ( 10, ( \"x\", 5 ) )\n        ++ \"|\" ++ String.join \",\" (List.map (\\( k, v ) -> k ++ String.fromInt v) [ ( \"a\", 1 ), ( \"b\", 2 ) ])\n",
    );
}

#[test]
fn record_param_patterns() {
    // Record destructuring in a function param, a lambda param, and a let
    // binding (`{ a, b }`). Each named field loads from its sorted T_ARR slot.
    assert_str_prog(
        "record_params",
        "module Test exposing (main)\n\n\
         type alias P = { a : Int, b : Int }\n\n\
         sum : P -> Int\n\
         sum { a, b } = a + b\n\n\
         main : String\n\
         main =\n    \
            String.fromInt (sum { a = 40, b = 2 })\n        ++ \"|\" ++ String.fromInt ((\\{ a } -> a) { a = 100, b = 7 })\n        ++ \"|\" ++ (let { b } = { a = 1, b = 9 } in String.fromInt b)\n",
    );
}

#[test]
fn tuple_map_xor_map3() {
    assert_str_prog(
        "tuple_xor_map3",
        "module Test exposing (main)\n\n\
         yn : Bool -> String\n\
         yn b = if b then \"y\" else \"n\"\n\n\
         showT : ( Int, String ) -> String\n\
         showT t =\n    \"(\" ++ String.fromInt (Tuple.first t) ++ \",\" ++ Tuple.second t ++ \")\"\n\n\
         main : String\n\
         main =\n    \
            showT (Tuple.mapFirst (\\n -> n + 1) ( 4, \"x\" ))\n        ++ showT (Tuple.mapSecond (\\s -> s ++ \"!\") ( 4, \"x\" ))\n        ++ showT (Tuple.mapBoth (\\n -> n * 2) (\\s -> String.toUpper s) ( 4, \"x\" ))\n        ++ \"|\" ++ yn (xor True False) ++ yn (xor True True)\n        ++ \"|\" ++ String.join \",\" (List.map3 (\\a b c -> String.fromInt (a + b + c)) [ 1, 2, 3 ] [ 10, 20, 30 ] [ 100, 200 ])\n",
    );
}

#[test]
fn deforest_fold_map() {
    // foldl/foldr over a `List.map` deforest into one loop (no intermediate
    // list). Covers: scalar map (Int sum), tuple map + destructuring fold
    // (unboxed field splice), foldr order, a capture in both g and f, a
    // non-tuple eqref map, and map over a scalar (List Int) source.
    assert_str_prog(
        "deforest_fold_map",
        "module Test exposing (main)\n\n\
         xs : List Int\n\
         xs =\n    List.range 1 5\n\n\
         k : Int\n\
         k =\n    10\n\n\
         main : String\n\
         main =\n    \
            String.fromInt (List.foldl (\\v acc -> acc + v) 0 (List.map (\\n -> n * n) xs))\n        ++ \"|\" ++ String.fromInt (List.foldl (\\( a, b ) acc -> acc + a + b) 0 (List.map (\\n -> ( n, n * 2 )) xs))\n        ++ \"|\" ++ String.fromFloat (List.foldl (\\( _, y ) acc -> acc + y) 0 (List.map (\\n -> ( n, toFloat n / 2 )) xs))\n        ++ \"|\" ++ List.foldr (\\v acc -> acc ++ v) \"\" (List.map (\\n -> String.fromInt n) xs)\n        ++ \"|\" ++ String.fromInt (List.foldl (\\v acc -> acc + v + k) 0 (List.map (\\n -> n * k) xs))\n        ++ \"|\" ++ String.fromInt (List.foldl (\\v acc -> acc + v) 0 (List.map (\\n -> n + 1) [ 10, 20, 30 ]))\n",
    );
}

#[test]
fn soa_list_of_flat_tuples() {
    // Structure-of-arrays backing for `List` of a flat scalar tuple. Exercises
    // the literal (columnar build), pattern-matching the head (widen), fold and
    // map over the columns, and String rendering — all must match JS/native
    // whether SoA is on (ALM_UNBOX_SOA) or off (boxed tuples).
    assert_str_prog(
        "soa_tuples",
        "module Test exposing (main)\n\n\
         pairs : List ( Int, Float )\n\
         pairs =\n    [ ( 1, 1.5 ), ( 2, 2.5 ), ( 3, 3.5 ) ]\n\n\
         showP : ( Int, Float ) -> String\n\
         showP ( n, x ) =\n    String.fromInt n ++ \":\" ++ String.fromFloat x\n\n\
         headStr : List ( Int, Float ) -> String\n\
         headStr xs =\n    case xs of\n        ( n, x ) :: _ ->\n            showP ( n, x )\n\n        [] ->\n            \"empty\"\n\n\
         main : String\n\
         main =\n    \
            String.join \",\" (List.map showP pairs)\n        ++ \"|\" ++ String.fromInt (List.foldl (\\( n, _ ) acc -> acc + n) 0 pairs)\n        ++ \"|\" ++ String.fromFloat (List.foldl (\\( _, x ) acc -> acc + x) 0 pairs)\n        ++ \"|\" ++ headStr pairs\n        ++ \"|\" ++ String.join \",\" (List.map (\\( n, x ) -> String.fromInt (n * 2) ++ \"/\" ++ String.fromFloat (x + 1)) pairs)\n        ++ \"|\" ++ String.fromInt (List.length pairs)\n        ++ \"|\" ++ String.join \",\" (List.map showP (List.map (\\( n, x ) -> ( n + 10, x )) pairs))\n        ++ \"|\" ++ String.join \",\" (List.map showP (( 0, 0.5 ) :: pairs))\n        ++ \"|\" ++ String.join \",\" (List.map showP (pairs ++ [ ( 9, 9.5 ) ]))\n        ++ \"|\" ++ headStr []\n",
    );
}

#[test]
fn string_pad_and_list_more() {
    assert_str_prog(
        "pad_more",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    \
            \"[\" ++ String.padLeft 5 '0' \"42\" ++ \"]\"\n        ++ \"[\" ++ String.padRight 5 '.' \"ab\" ++ \"]\"\n        ++ \"[\" ++ String.padLeft 2 '0' \"toolong\" ++ \"]\"\n        ++ \"|\" ++ String.join \",\" (List.map String.fromInt (List.concatMap (\\n -> [ n, n ]) [ 1, 2, 3 ]))\n        ++ \"|\" ++ String.join \"\" (List.intersperse \"-\" [ \"a\", \"b\", \"c\" ])\n        ++ \"|\" ++ String.join \"\" (List.intersperse \"-\" [ \"solo\" ])\n",
    );
}

#[test]
fn list_repeat_filtermap_sortby() {
    assert_str_prog(
        "repeat_fm_sortby",
        "module Test exposing (main)\n\n\
         parity : Int -> Maybe Int\n\
         parity n =\n    if modBy 2 n == 0 then Just (n * n) else Nothing\n\n\
         main : String\n\
         main =\n    \
            String.join \",\" (List.map String.fromInt (List.repeat 4 7))\n        ++ \"|\" ++ String.join \",\" (List.map String.fromInt (List.repeat 0 9))\n        ++ \"|\" ++ String.join \",\" (List.map String.fromInt (List.filterMap parity [ 1, 2, 3, 4, 5, 6 ]))\n        ++ \"|\" ++ String.join \",\" (List.sortBy String.length [ \"ccc\", \"a\", \"bb\", \"dddd\" ])\n        ++ \"|\" ++ String.join \",\" (List.map String.fromInt (List.sortBy negate [ 3, 1, 2 ]))\n",
    );
}

#[test]
fn kernels_as_values() {
    // Bare kernels passed to higher-order functions (no lambda wrapper).
    assert_str_prog(
        "kernel_values",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    \
            String.map Char.toUpper \"hello\"\n        ++ \"|\" ++ String.filter Char.isDigit \"a1b2\"\n        ++ \"|\" ++ String.join \",\" (List.map String.toUpper [ \"ab\", \"cd\" ])\n        ++ \"|\" ++ String.join \",\" (List.map String.fromInt (List.map String.length [ \"a\", \"abcd\" ]))\n        ++ \"|\" ++ String.join \",\" (List.map String.reverse [ \"ab\", \"cd\" ])\n",
    );
}

#[test]
fn string_words_lines() {
    // String.lines splits on \r\n / \r / \n on all three backends.
    assert_str_prog(
        "words_lines",
        "module Test exposing (main)\n\n\
         show : List String -> String\n\
         show xs = \"[\" ++ String.join \"~\" xs ++ \"]\"\n\n\
         main : String\n\
         main =\n    \
            show (String.words \"  the   quick brown\\tfox \")\n        ++ show (String.words \"\")\n        ++ show (String.lines \"a\\nb\\r\\nc\\rd\")\n        ++ show (String.lines \"trailing\\n\")\n",
    );
}

#[test]
fn string_split() {
    assert_str_prog(
        "split",
        "module Test exposing (main)\n\n\
         show : List String -> String\n\
         show xs = \"[\" ++ String.join \"~\" xs ++ \"]\"\n\n\
         main : String\n\
         main =\n    \
            show (String.split \",\" \"a,b,c\")\n        ++ show (String.split \",\" \"a,,b\")\n        ++ show (String.split \",\" \",a,\")\n        ++ show (String.split \",\" \"nocommas\")\n        ++ show (String.split \"\" \"xyz\")\n        ++ show (String.split \", \" \"1, 2, 3\")\n",
    );
}

#[test]
fn result_module() {
    assert_str_prog(
        "result",
        "module Test exposing (main)\n\n\
         parse : String -> Result String Int\n\
         parse s =\n    case String.toInt s of\n        Just n ->\n            Ok n\n\n        Nothing ->\n            Err (\"bad: \" ++ s)\n\n\
         showR : Result String Int -> String\n\
         showR r =\n    case r of\n        Ok n ->\n            \"ok\" ++ String.fromInt n\n\n        Err e ->\n            \"err(\" ++ e ++ \")\"\n\n\
         showM : Maybe Int -> String\n\
         showM m =\n    case m of\n        Just n ->\n            \"j\" ++ String.fromInt n\n\n        Nothing ->\n            \"no\"\n\n\
         main : String\n\
         main =\n    \
            String.fromInt (Result.withDefault 0 (parse \"7\"))\n        ++ \",\" ++ String.fromInt (Result.withDefault 0 (parse \"x\"))\n        ++ \"|\" ++ showR (Result.map (\\n -> n * 2) (parse \"5\"))\n        ++ \",\" ++ showR (Result.map (\\n -> n * 2) (parse \"x\"))\n        ++ \"|\" ++ showR (Result.mapError (\\e -> \"E\") (parse \"x\"))\n        ++ \"|\" ++ showR (Result.andThen (\\n -> Ok (n + 1)) (parse \"9\"))\n        ++ \"|\" ++ showM (Result.toMaybe (parse \"3\"))\n        ++ \",\" ++ showM (Result.toMaybe (parse \"x\"))\n",
    );
}

#[test]
fn basics_clamp() {
    assert_str_prog(
        "clamp",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    \
            String.fromInt (clamp 0 10 5)\n        ++ \",\" ++ String.fromInt (clamp 0 10 -3)\n        ++ \",\" ++ String.fromInt (clamp 0 10 42)\n        ++ \"|\" ++ (if clamp 1.0 2.0 3.5 == 2.0 then \"y\" else \"n\")\n",
    );
}

#[test]
fn string_length_utf16() {
    // Elm String.length counts UTF-16 code units: BMP = 1, astral = 2.
    // All three backends agree (native derives UTF-16 units from its UTF-8).
    assert_str_prog(
        "len16",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    \
            String.fromInt (String.length \"abc\")\n        ++ \",\" ++ String.fromInt (String.length \"a\\u{00E9}o\")\n        ++ \",\" ++ String.fromInt (String.length \"\\u{2603}\")\n        ++ \",\" ++ String.fromInt (String.length \"\\u{1F600}\")\n        ++ \",\" ++ String.fromInt (String.length \"\")\n",
    );
}

#[test]
fn string_char_bridge() {
    assert_str_prog(
        "char_bridge",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    \
            String.map (\\c -> Char.toUpper c) \"hello\"\n        ++ \"|\" ++ String.filter (\\c -> Char.isDigit c) \"a1b2c3\"\n        ++ \"|\" ++ String.reverse \"abcde\"\n        ++ \"|\" ++ String.cons 'x' \"yz\"\n        ++ \"|\" ++ String.fromList (String.toList \"roundtrip\")\n        ++ \"|\" ++ String.fromInt (String.foldl (\\c acc -> acc + 1) 0 \"abc\")\n",
    );
}

#[test]
fn string_uncons() {
    assert_str_prog(
        "uncons",
        "module Test exposing (main)\n\n\
         show : Maybe ( Char, String ) -> String\n\
         show m =\n    case m of\n        Just ( c, rest ) ->\n            String.fromChar c ++ \"/\" ++ rest\n\n        Nothing ->\n            \"-\"\n\n\
         main : String\n\
         main =\n    show (String.uncons \"abc\") ++ \"|\" ++ show (String.uncons \"\")\n",
    );
}

#[test]
fn string_utf8_roundtrip() {
    // Multi-byte code points must survive decode/re-encode and reverse.
    assert_str_prog(
        "utf8",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    \
            String.reverse \"a\\u{00E9}o\"\n        ++ \"|\" ++ String.fromList (String.toList \"\\u{2603}\\u{1F600}z\")\n",
    );
}

#[test]
fn char_breadth() {
    assert_str_prog(
        "char_breadth",
        "module Test exposing (main)\n\n\
         yn : Bool -> String\n\
         yn b = if b then \"y\" else \"n\"\n\n\
         cc : Char -> String\n\
         cc c = String.fromInt (Char.toCode c)\n\n\
         main : String\n\
         main =\n    \
            cc (Char.toUpper 'a')\n        ++ \",\" ++ cc (Char.toUpper 'Z')\n        ++ \",\" ++ cc (Char.toUpper '3')\n        ++ \",\" ++ cc (Char.toLower 'A')\n        ++ \",\" ++ cc (Char.toLower 'q')\n        ++ \"|\" ++ yn (Char.isAlpha 'q')\n        ++ yn (Char.isAlpha '7')\n        ++ yn (Char.isAlphaNum '7')\n        ++ yn (Char.isHexDigit 'f')\n        ++ yn (Char.isHexDigit 'g')\n        ++ yn (Char.isOctDigit '7')\n        ++ yn (Char.isOctDigit '8')\n",
    );
}

#[test]
fn string_to_int() {
    assert_str_prog(
        "toint",
        "module Test exposing (main)\n\n\
         show : Maybe Int -> String\n\
         show m =\n    case m of\n        Just n ->\n            String.fromInt n\n\n        Nothing ->\n            \"x\"\n\n\
         main : String\n\
         main =\n    \
            show (String.toInt \"42\")\n        ++ \",\" ++ show (String.toInt \"-17\")\n        ++ \",\" ++ show (String.toInt \"+5\")\n        ++ \",\" ++ show (String.toInt \"12a\")\n        ++ \",\" ++ show (String.toInt \"\")\n        ++ \",\" ++ show (String.toInt \"-\")\n        ++ \",\" ++ show (String.toInt \"007\")\n",
    );
}

#[test]
fn string_contains() {
    assert_str_prog(
        "contains",
        "module Test exposing (main)\n\n\
         yn : Bool -> String\n\
         yn b = if b then \"y\" else \"n\"\n\n\
         main : String\n\
         main =\n    \
            yn (String.contains \"cat\" \"concatenate\")\n        ++ yn (String.contains \"dog\" \"concatenate\")\n        ++ yn (String.contains \"\" \"abc\")\n        ++ yn (String.contains \"abcd\" \"abc\")\n        ++ yn (String.contains \"ate\" \"concatenate\")\n",
    );
}

#[test]
fn string_slicing() {
    assert_str_prog(
        "slicing",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    \
            String.left 3 \"abcdef\"\n        ++ \"|\" ++ String.right 2 \"abcdef\"\n        ++ \"|\" ++ String.dropLeft 2 \"abcdef\"\n        ++ \"|\" ++ String.dropRight 2 \"abcdef\"\n        ++ \"|\" ++ String.left 99 \"ab\"\n        ++ \"|\" ++ String.right 99 \"ab\"\n        ++ \"|\" ++ String.dropLeft 99 \"ab\"\n        ++ \"[\" ++ String.left 0 \"ab\" ++ \"]\"\n",
    );
}

#[test]
fn string_case_trim() {
    assert_str_prog(
        "case_trim",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    \
            String.toUpper \"Hello, World!\"\n        ++ \"|\" ++ String.toLower \"Hello, World!\"\n        ++ \"|\" ++ String.trim \"  \\t spaced \\n \"\n        ++ \"|\" ++ String.trim \"nopad\"\n",
    );
}

#[test]
fn list_map2() {
    assert_str_prog(
        "map2",
        "module Test exposing (main)\n\n\
         main : String\n\
         main =\n    \
            List.map2 (\\a b -> a + b) [ 1, 2, 3 ] [ 10, 20, 30, 40 ]\n        |> List.map String.fromInt\n        |> String.join \",\"\n",
    );
}

#[test]
fn dict_basics() {
    assert_str_prog(
        "dict_basics",
        "module Test exposing (main)\n\n\
         show : Maybe Int -> String\n\
         show m =\n    case m of\n        Just n ->\n            String.fromInt n\n\n        Nothing ->\n            \"-\"\n\n\
         yn : Bool -> String\n\
         yn b = if b then \"y\" else \"n\"\n\n\
         d : Dict.Dict String Int\n\
         d =\n    Dict.fromList [ ( \"b\", 2 ), ( \"a\", 1 ), ( \"c\", 3 ), ( \"a\", 9 ) ]\n\n\
         main : String\n\
         main =\n    \
            show (Dict.get \"a\" d)\n        ++ \",\" ++ show (Dict.get \"c\" d)\n        ++ \",\" ++ show (Dict.get \"z\" d)\n        ++ \"|\" ++ String.fromInt (Dict.size d)\n        ++ \"|\" ++ yn (Dict.member \"b\" d)\n        ++ yn (Dict.member \"z\" d)\n        ++ \"|\" ++ String.join \",\" (Dict.keys d)\n        ++ \"|\" ++ String.join \",\" (List.map String.fromInt (Dict.values d))\n",
    );
}

#[test]
fn dict_insert_remove_update() {
    assert_str_prog(
        "dict_ins_rem",
        "module Test exposing (main)\n\n\
         showEntry : ( String, Int ) -> String\n\
         showEntry pair = Tuple.first pair ++ String.fromInt (Tuple.second pair)\n\n\
         dump : Dict.Dict String Int -> String\n\
         dump dd = String.join \",\" (List.map showEntry (Dict.toList dd))\n\n\
         main : String\n\
         main =\n    \
            let\n        d0 = Dict.empty\n        d1 = Dict.insert \"m\" 5 (Dict.insert \"a\" 1 (Dict.insert \"z\" 9 d0))\n        d2 = Dict.insert \"a\" 100 d1\n        d3 = Dict.remove \"z\" d2\n        d4 = Dict.update \"m\" (\\mv -> Maybe.map (\\v -> v + 1) mv) d3\n        d5 = Dict.update \"x\" (\\_ -> Just 7) d4\n    in\n    dump d1 ++ \"|\" ++ dump d2 ++ \"|\" ++ dump d3 ++ \"|\" ++ dump d4 ++ \"|\" ++ dump d5\n",
    );
}

#[test]
fn dict_fold_map_filter_combine() {
    assert_str_prog(
        "dict_combine",
        "module Test exposing (main)\n\n\
         showEntry : ( String, Int ) -> String\n\
         showEntry pair = Tuple.first pair ++ String.fromInt (Tuple.second pair)\n\n\
         dump : Dict.Dict String Int -> String\n\
         dump dd = String.join \",\" (List.map showEntry (Dict.toList dd))\n\n\
         a : Dict.Dict String Int\n\
         a = Dict.fromList [ ( \"a\", 1 ), ( \"b\", 2 ), ( \"c\", 3 ) ]\n\n\
         b : Dict.Dict String Int\n\
         b = Dict.fromList [ ( \"b\", 20 ), ( \"d\", 40 ) ]\n\n\
         main : String\n\
         main =\n    \
            String.fromInt (Dict.foldl (\\_ v acc -> v + acc) 0 a)\n        ++ \"|\" ++ dump (Dict.map (\\_ v -> v * 10) a)\n        ++ \"|\" ++ dump (Dict.filter (\\_ v -> v > 1) a)\n        ++ \"|\" ++ dump (Dict.union a b)\n        ++ \"|\" ++ dump (Dict.intersect a b)\n        ++ \"|\" ++ dump (Dict.diff a b)\n",
    );
}

#[test]
fn set_basics() {
    assert_str_prog(
        "set_basics",
        "module Test exposing (main)\n\n\
         yn : Bool -> String\n\
         yn b = if b then \"y\" else \"n\"\n\n\
         dump : Set.Set Int -> String\n\
         dump s = String.join \",\" (List.map String.fromInt (Set.toList s))\n\n\
         s : Set.Set Int\n\
         s = Set.fromList [ 3, 1, 2, 3, 1 ]\n\n\
         main : String\n\
         main =\n    \
            dump s\n        ++ \"|\" ++ String.fromInt (Set.size s)\n        ++ \"|\" ++ yn (Set.member 2 s)\n        ++ yn (Set.member 9 s)\n        ++ \"|\" ++ dump (Set.insert 5 (Set.remove 1 s))\n        ++ \"|\" ++ String.fromInt (Set.foldl (+) 0 s)\n",
    );
}

#[test]
fn set_combine() {
    assert_str_prog(
        "set_combine",
        "module Test exposing (main)\n\n\
         dump : Set.Set Int -> String\n\
         dump s = String.join \",\" (List.map String.fromInt (Set.toList s))\n\n\
         a : Set.Set Int\n\
         a = Set.fromList [ 1, 2, 3, 4 ]\n\n\
         b : Set.Set Int\n\
         b = Set.fromList [ 3, 4, 5, 6 ]\n\n\
         main : String\n\
         main =\n    \
            dump (Set.union a b)\n        ++ \"|\" ++ dump (Set.intersect a b)\n        ++ \"|\" ++ dump (Set.diff a b)\n        ++ \"|\" ++ dump (Set.filter (\\x -> modBy 2 x == 0) a)\n        ++ \"|\" ++ dump (Set.map (\\x -> x * x) a)\n",
    );
}

#[test]
fn array_basics() {
    assert_str_prog(
        "array_basics",
        "module Test exposing (main)\n\n\
         show : Maybe Int -> String\n\
         show m =\n    case m of\n        Just n ->\n            String.fromInt n\n\n        Nothing ->\n            \"-\"\n\n\
         dump : Array.Array Int -> String\n\
         dump a = String.join \",\" (List.map String.fromInt (Array.toList a))\n\n\
         arr : Array.Array Int\n\
         arr = Array.fromList [ 10, 20, 30, 40 ]\n\n\
         main : String\n\
         main =\n    \
            String.fromInt (Array.length arr)\n        ++ \"|\" ++ show (Array.get 2 arr)\n        ++ \",\" ++ show (Array.get 9 arr)\n        ++ \"|\" ++ dump (Array.set 1 99 arr)\n        ++ \"|\" ++ dump (Array.push 50 arr)\n        ++ \"|\" ++ dump (Array.initialize 4 (\\i -> i * i))\n        ++ \"|\" ++ dump (Array.slice 1 3 arr)\n        ++ \"|\" ++ dump (Array.slice 1 -1 arr)\n        ++ \"|\" ++ String.fromInt (Array.foldl (+) 0 arr)\n        ++ \"|\" ++ dump (Array.map (\\x -> x + 1) arr)\n        ++ \"|\" ++ dump (Array.filter (\\x -> x > 15) arr)\n",
    );
}

#[test]
fn array_indexed() {
    assert_str_prog(
        "array_indexed",
        "module Test exposing (main)\n\n\
         showPair : ( Int, Int ) -> String\n\
         showPair p = String.fromInt (Tuple.first p) ++ \":\" ++ String.fromInt (Tuple.second p)\n\n\
         arr : Array.Array Int\n\
         arr = Array.fromList [ 7, 8, 9 ]\n\n\
         main : String\n\
         main =\n    \
            String.join \",\" (List.map showPair (Array.toIndexedList arr))\n        ++ \"|\" ++ String.join \",\" (List.map String.fromInt (Array.toList (Array.indexedMap (\\i x -> i + x) arr)))\n",
    );
}

#[test]
fn json_encode_compact() {
    assert_str_prog(
        "json_compact",
        "module Test exposing (main)\n\n\
         import Json.Encode as E\n\n\
         main : String\n\
         main =\n    \
            E.encode 0\n        (E.object\n            [ ( \"name\", E.string \"Ann \\\"Q\\\"\" )\n            , ( \"age\", E.int 30 )\n            , ( \"ratio\", E.float 2.0 )\n            , ( \"tags\", E.list E.string [ \"a\", \"b\" ] )\n            , ( \"active\", E.bool True )\n            , ( \"note\", E.null )\n            , ( \"empty\", E.object [] )\n            ]\n        )\n",
    );
}

#[test]
fn json_encode_pretty() {
    assert_str_prog(
        "json_pretty",
        "module Test exposing (main)\n\n\
         import Json.Encode as E\n\n\
         main : String\n\
         main =\n    \
            E.encode 2\n        (E.object\n            [ ( \"a\", E.int 1 )\n            , ( \"nested\", E.list E.int [ 1, 2, 3 ] )\n            ]\n        )\n",
    );
}

#[test]
fn json_decode_basics() {
    assert_str_prog(
        "json_dec",
        "module Test exposing (main)\n\n\
         import Json.Decode as D\n\n\
         person : D.Decoder String\n\
         person =\n    D.map2 (\\n a -> n ++ \"/\" ++ String.fromInt a)\n        (D.field \"name\" D.string)\n        (D.field \"age\" D.int)\n\n\
         main : String\n\
         main =\n    \
            (case D.decodeString person \"{ \\\"name\\\": \\\"Bob\\\", \\\"age\\\": 42 }\" of\n        Ok s -> s\n\n        Err _ -> \"ERR\"\n    )\n        ++ \"|\" ++ (case D.decodeString (D.list D.int) \"[1, 2, 3]\" of\n        Ok xs -> String.join \",\" (List.map String.fromInt xs)\n\n        Err _ -> \"ERR\"\n    )\n        ++ \"|\" ++ (case D.decodeString (D.field \"a\" (D.field \"b\" D.bool)) \"{\\\"a\\\":{\\\"b\\\":true}}\" of\n        Ok b -> if b then \"y\" else \"n\"\n\n        Err _ -> \"ERR\"\n    )\n        ++ \"|\" ++ (case D.decodeString D.int \"not json\" of\n        Ok _ -> \"ok\"\n\n        Err _ -> \"ERR\"\n    )\n",
    );
}

#[test]
fn json_decode_combinators() {
    assert_str_prog(
        "json_dec2",
        "module Test exposing (main)\n\n\
         import Json.Decode as D\n\n\
         showMaybe : Maybe Int -> String\n\
         showMaybe m =\n    case m of\n        Just n -> String.fromInt n\n\n        Nothing -> \"-\"\n\n\
         main : String\n\
         main =\n    \
            (case D.decodeString (D.maybe (D.field \"x\" D.int)) \"{\\\"y\\\":1}\" of\n        Ok m -> showMaybe m\n\n        Err _ -> \"ERR\"\n    )\n        ++ \"|\" ++ (case D.decodeString (D.oneOf [ D.int, D.succeed 0 ]) \"\\\"hi\\\"\" of\n        Ok n -> String.fromInt n\n\n        Err _ -> \"ERR\"\n    )\n        ++ \"|\" ++ (case D.decodeString (D.index 1 D.string) \"[\\\"a\\\",\\\"b\\\"]\" of\n        Ok s -> s\n\n        Err _ -> \"ERR\"\n    )\n        ++ \"|\" ++ (case D.decodeString (D.at [ \"a\", \"b\" ] D.int) \"{\\\"a\\\":{\\\"b\\\":7}}\" of\n        Ok n -> String.fromInt n\n\n        Err _ -> \"ERR\"\n    )\n        ++ \"|\" ++ (case D.decodeString (D.nullable D.int) \"null\" of\n        Ok m -> showMaybe m\n\n        Err _ -> \"ERR\"\n    )\n",
    );
}

/// Browser.sandbox static-render parity: the WasmGC `render_html` export vs the
/// JS backend rendering the same program into the shared DOM stub.
fn assert_sandbox_html(test_name: &str, source: &str) {
    let dir = common::test_dir("alm-wasmgc", test_name);
    let entry = dir.join("Test.elm");
    std::fs::write(&entry, source).expect("write fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|errors| {
        panic!("check failed:\n{}", errors.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });

    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");

    // JS oracle: render the program into the DOM stub, serialize the body.
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let oracle = dir.join("oracle.cjs");
    std::fs::write(
        &oracle,
        format!(
            "const {{Document,serializeBody}}=require({sup:?}+'/dom_stub.cjs');\
             const {{start}}=require({sup:?}+'/js_driver.cjs');\
             const doc=new Document();start({b:?},doc);\
             process.stdout.write(serializeBody(doc));",
            sup = support, b = bundle.display()
        ),
    )
    .expect("oracle");
    let js = run(Command::new("node").arg(&oracle));

    // WasmGC: call render_html and read the string out of linear memory.
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let runner = dir.join("run_html.cjs");
    std::fs::write(
        &runner,
        "const fs=require('fs');const b=fs.readFileSync(process.argv[2]);\
         const i=new WebAssembly.Instance(new WebAssembly.Module(b),{env:new Proxy({M:{math_sin:Math.sin,math_cos:Math.cos,math_tan:Math.tan,math_asin:Math.asin,math_acos:Math.acos,math_atan:Math.atan,math_log:Math.log,math_atan2:Math.atan2,math_pow:Math.pow}},{get:(t,k)=>t.M[k]||(()=>0)})});\
         const n=i.exports.render_html();\
         process.stdout.write(Buffer.from(new Uint8Array(i.exports.memory.buffer,0,n)).toString('utf8'));",
    )
    .expect("runner");
    let wasm_out = run(Command::new("node").arg(&runner).arg(&wasm));

    assert_eq!(js, wasm_out, "JS and WasmGC sandbox render disagree");
}

#[test]
fn svg_elements() {
    // SVG elements/attributes render like HTML (namespace doesn't affect the
    // serialized string). Also exercises a Unit case pattern.
    assert_sandbox_html(
        "svg_elements",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (div)\n\
         import Svg\n\
         import Svg.Attributes as SvgAttr\n\n\
         classify : () -> String\n\
         classify u =\n\
         \x20   case u of\n\
         \x20       () -> \"unit\"\n\n\
         view : Int -> Html.Html Never\n\
         view _ =\n\
         \x20   div []\n\
         \x20       [ Svg.svg [ SvgAttr.viewBox \"0 0 10 10\", SvgAttr.width \"10\" ]\n\
         \x20           [ Svg.circle [ SvgAttr.cx \"5\", SvgAttr.cy \"5\", SvgAttr.r \"4\", SvgAttr.fill \"red\" ] [] ]\n\
         \x20       , Html.text (classify ())\n\
         \x20       ]\n\n\
         main : Program () Int Never\n\
         main = Browser.sandbox { init = 0, update = \\_ m -> m, view = view }\n",
    );
}

#[test]
fn attributes_property() {
    assert_sandbox_html(
        "attrs_property",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (input, div)\n\
         import Html.Attributes as A\n\
         import Json.Encode as E\n\n\
         view : Int -> Html.Html Never\n\
         view _ =\n\
         \x20   div []\n\
         \x20       [ input [ A.property \"value\" (E.string \"hi\"), A.property \"checked\" (E.bool True) ] []\n\
         \x20       , input [ A.property \"disabled\" (E.bool False) ] []\n\
         \x20       ]\n\n\
         main : Program () Int Never\n\
         main = Browser.sandbox { init = 0, update = \\_ m -> m, view = view }\n",
    );
}

#[test]
fn attributes_bool() {
    assert_sandbox_html(
        "attrs_bool",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (input, div)\n\
         import Html.Attributes as A\n\n\
         view : Int -> Html.Html Never\n\
         view _ =\n\
         \x20   div []\n\
         \x20       [ input [ A.type_ \"checkbox\", A.checked True, A.disabled True, A.required True ] []\n\
         \x20       , input [ A.disabled False, A.hidden True ] []\n\
         \x20       ]\n\n\
         main : Program () Int Never\n\
         main = Browser.sandbox { init = 0, update = \\_ m -> m, view = view }\n",
    );
}

#[test]
fn attributes_int_and_string() {
    assert_sandbox_html(
        "attrs_int_string",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (div, text)\n\
         import Html.Attributes as A\n\n\
         view : Int -> Html.Html Never\n\
         view _ =\n\
         \x20   div\n\
         \x20       [ A.tabindex 3, A.width 10, A.colspan 2, A.rowspan 1\n\
         \x20       , A.for \"y\", A.min \"0\", A.max \"9\", A.step \"2\", A.action \"/x\", A.method \"post\"\n\
         \x20       ]\n\
         \x20       [ text \"hi\" ]\n\n\
         main : Program () Int Never\n\
         main = Browser.sandbox { init = 0, update = \\_ m -> m, view = view }\n",
    );
}

#[test]
fn attributes_class_list() {
    assert_sandbox_html(
        "class_list",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (div, text)\n\
         import Html.Attributes as A\n\n\
         type Msg = Noop\n\n\
         view : Int -> Html.Html Msg\n\
         view _ =\n\
         \x20   div [ A.classList [ ( \"active\", True ), ( \"hidden\", False ), ( \"big\", True ) ] ]\n\
         \x20       [ text \"hi\" ]\n\n\
         main : Program () Int Msg\n\
         main = Browser.sandbox { init = 0, update = \\_ m -> m, view = view }\n",
    );
}

// Regression: a classList with no true classes builds `String.join " " []`,
// which used to trap `illegal cast` (empty list has a null backing). Exercised
// here via a keyed patch that creates rows on update (the js-framework-benchmark
// shape) — but the bug was in str_join, not the keyed path.
#[test]
fn keyed_classlist_update() {
    assert_sandbox_click(
        "keyed_classlist_update",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (Html, button, div, text)\n\
         import Html.Attributes exposing (classList)\n\
         import Html.Events exposing (onClick)\n\
         import Html.Keyed as Keyed\n\n\
         type Msg = Run\n\n\
         row2 : Int -> ( String, Html Msg )\n\
         row2 i =\n    ( String.fromInt i, div [ classList [ ( \"danger\", False ) ] ] [ text (String.fromInt i) ] )\n\n\
         view : Int -> Html Msg\n\
         view n =\n    div [] [ button [ onClick Run ] [ text \"run\" ], Keyed.node \"div\" [] (List.map row2 (List.range 1 n)) ]\n\n\
         main : Program () Int Msg\n\
         main = Browser.sandbox { init = 0, update = \\_ _ -> 3, view = view }\n",
    );
}

// Attribute REMOVAL parity: when an update drops an attribute key (custom
// `data-*` = AATTR, and a `style` = ASTYLE) that was present before, the patch
// must remove it from the DOM — matching the JS backend's unapplyAttr. Before
// the attr-diff removal pass, wasm-gc left the stale attr, diverging from JS.
// `class` stays in both states (must NOT be removed).
#[test]
fn attr_removal_on_update() {
    assert_sandbox_click(
        "attr_removal_on_update",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (Html, button, div, text)\n\
         import Html.Attributes as A\n\
         import Html.Events exposing (onClick)\n\n\
         type Msg = Toggle\n\n\
         view : Bool -> Html Msg\n\
         view on =\n\
         \x20   div []\n\
         \x20       [ button [ onClick Toggle ] [ text \"t\" ]\n\
         \x20       , div\n\
         \x20           (if on then\n\
         \x20               [ A.class \"c\", A.attribute \"data-x\" \"y\", A.style \"color\" \"red\" ]\n\
         \x20            else\n\
         \x20               [ A.class \"c\" ])\n\
         \x20           [ text \"x\" ]\n\
         \x20       ]\n\n\
         main : Program () Bool Msg\n\
         main = Browser.sandbox { init = True, update = \\_ _ -> False, view = view }\n",
    );
}

// Boolean-property (ABOOL) parity on patch: the same-tag arm must now APPLY a
// bool prop whose value changed (disabled True→False → clear it) and REMOVE one
// whose key is dropped entirely — matching the JS backend's AProp handling.
// Before this, wasm-gc ignored ABOOL on patch, leaving a stale `disabled`.
#[test]
fn bool_prop_toggle_on_update() {
    assert_sandbox_click(
        "bool_prop_toggle",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (Html, button, div, input)\n\
         import Html.Attributes as A\n\
         import Html.Events exposing (onClick)\n\n\
         type Msg = Toggle\n\n\
         view : Bool -> Html Msg\n\
         view on =\n\
         \x20   div []\n\
         \x20       [ button [ onClick Toggle ] [ Html.text \"t\" ]\n\
         \x20       , input [ A.disabled on ] []\n\
         \x20       , input (if on then [ A.disabled True ] else []) []\n\
         \x20       ]\n\n\
         main : Program () Bool Msg\n\
         main = Browser.sandbox { init = True, update = \\_ _ -> False, view = view }\n",
    );
}

#[test]
fn keyed_handler_table_grows() {
    // Each row carries an event handler, so one render registers one handler per
    // row. Rendering ~5000 handler-bearing rows exceeds the initial handler-table
    // capacity (MAX_HANDLERS), which used to trap `array element access out of
    // bounds`; the table now doubles on demand. Asserts the oversized render
    // still matches the JS backend (js-framework-benchmark create-rows shape).
    assert_sandbox_click(
        "keyed_handler_table_grows",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (Html, a, button, div, text)\n\
         import Html.Events exposing (onClick)\n\
         import Html.Keyed as Keyed\n\n\
         type Msg = Run | Select Int\n\n\
         row2 : Int -> ( String, Html Msg )\n\
         row2 i =\n    ( String.fromInt i, div [] [ a [ onClick (Select i) ] [ text (String.fromInt i) ] ] )\n\n\
         view : Int -> Html Msg\n\
         view n =\n    div [] [ button [ onClick Run ] [ text \"run\" ], Keyed.node \"div\" [] (List.map row2 (List.range 1 n)) ]\n\n\
         update : Msg -> Int -> Int\n\
         update msg n =\n    case msg of\n        Run ->\n            5000\n\n        Select _ ->\n            n\n\n\
         main : Program () Int Msg\n\
         main = Browser.sandbox { init = 0, update = update, view = view }\n",
    );
}

// The WasmGC backend emits `return_call` for tail-position applications
// (direct calls become `return_call`, closure applications tail the final
// `apply1`, whose dispatch is `return_call_ref`), so deep self-tail-recursion
// runs in constant stack. This 200000-deep count previously overflowed with
// `Maximum call stack size exceeded`. Compared JS↔WasmGC only.
#[test]
fn deep_tail_recursion() {
    assert_str_prog(
        "deep_tail_recursion",
        "module Test exposing (main)\n\n\
         count : Int -> Int -> Int\n\
         count n acc =\n    if n <= 0 then acc else count (n - 1) (acc + 1)\n\n\
         main : String\n\
         main = String.fromInt (count 200000 0)\n",
    );
}

// Tail recursion through a let-bound helper (a closure application, resolved as
// a direct self-call): 150000 deep must run in constant stack. The JS backend
// compiles this self-tail-call to a loop, so JS↔WasmGC agree.
#[test]
fn deep_tail_recursion_closure() {
    assert_str_prog(
        "deep_tail_closure",
        "module Test exposing (main)\n\n\
         sumTo : Int -> Int\n\
         sumTo n =\n    let\n        go acc k =\n            if k <= 0 then acc else go (acc + 1) (k - 1)\n    in\n    go 0 n\n\n\
         main : String\n\
         main =\n    String.fromInt (sumTo 150000)\n",
    );
}

// Mutual tail recursion between two top-level functions, 500000 deep. `return_call`
// keeps the stack constant. This is WasmGC-only: neither Elm nor the alm JS
// backend turns *mutual* tail-calls into loops, so the JS build overflows here —
// the WasmGC backend is strictly stronger, so there is nothing to diff against.
#[test]
fn deep_mutual_recursion() {
    assert_str_prog_wasm_only(
        "deep_mutual",
        "module Test exposing (main)\n\n\
         isEven : Int -> Bool\n\
         isEven n =\n    if n == 0 then True else isOdd (n - 1)\n\n\
         isOdd : Int -> Bool\n\
         isOdd n =\n    if n == 0 then False else isEven (n - 1)\n\n\
         main : String\n\
         main =\n    if isEven 500000 then \"even\" else \"odd\"\n",
        "even",
    );
}

#[test]
fn sandbox_static_render() {
    assert_sandbox_html(
        "sandbox",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (div, span, text)\n\
         import Html.Attributes exposing (attribute, style)\n\n\
         type Msg = Noop\n\n\
         update : Msg -> Int -> Int\n\
         update _ m = m\n\n\
         view : Int -> Html.Html Msg\n\
         view _ =\n    \
            div [ attribute \"id\" \"root\" ]\n        [ span [] [ text \"hi <b> & x\" ]\n        , div [ style \"color\" \"red\", attribute \"data-n\" \"1\" ] [ text \"y\" ]\n        , text \"tail\"\n        ]\n\n\
         main : Program () Int Msg\n\
         main = Browser.sandbox { init = 0, update = update, view = view }\n",
    );
}

/// Browser.sandbox event parity: initial render + after a click, WasmGC (real
/// DOM via host imports) vs the JS backend, both driven through the DOM stub.
fn assert_sandbox_click(test_name: &str, source: &str) {
    let dir = common::test_dir("alm-wasmgc", test_name);
    let entry = dir.join("Test.elm");
    std::fs::write(&entry, source).expect("write fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|errors| {
        panic!("check failed:\n{}", errors.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");

    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });

    let script = dir.join("m2.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody,dispatchEvent}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function findBtn(n){{if(n.tagName==='button')return n;for(const c of (n.childNodes||[])){{const r=findBtn(c);if(r)return r;}}return null;}}\
             function run(startFn,arg){{const doc=new Document();startFn(arg,doc);\
               const a=serializeBody(doc);const b=findBtn(doc.body);if(b)dispatchEvent(b,'click',{{}});\
               const c=serializeBody(doc);return [a,c];}}\
             const j=run(js.start,{b:?});const w=run(wg.start,{w:?});\
             process.stdout.write([j[0],w[0],j[1],w[1]].join('\\u001e'));",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 4, "unexpected output: {out}");
    assert_eq!(parts[0], parts[1], "initial render disagrees");
    assert_eq!(parts[2], parts[3], "post-click render disagrees");
}

/// Drive a Browser.sandbox through a SEQUENCE of clicks (each by element `id`)
/// on both the JS and WasmGC backends, asserting the serialized DOM agrees after
/// every step. Exercises event diffing on patch: a handler added to / removed
/// from / updated on a persisting node must behave identically to the JS oracle
/// (which surgically diffs listeners). Before wasm-gc gained event diffing, an
/// added handler never fired, a removed one still fired, and an updated one kept
/// its stale captured value — all diverging from JS here.
fn assert_event_steps(test_name: &str, source: &str, clicks: &[&str]) {
    let dir = common::test_dir("alm-wasmgc", test_name);
    let entry = dir.join("Test.elm");
    std::fs::write(&entry, source).expect("write fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|errors| {
        panic!("check failed:\n{}", errors.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let clicks_js = format!("[{}]", clicks.iter().map(|c| format!("{c:?}")).collect::<Vec<_>>().join(","));
    let script = dir.join("steps.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody,dispatchEvent}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             const clicks={clicks};\
             function byId(n,id){{if(n.getAttribute&&n.getAttribute('id')===id)return n;for(const c of (n.childNodes||[])){{const r=byId(c,id);if(r)return r;}}return null;}}\
             function run(startFn,arg){{const doc=new Document();startFn(arg,doc);const snaps=[serializeBody(doc)];\
               for(const id of clicks){{const el=byId(doc.body,id);if(el)dispatchEvent(el,'click',{{}});snaps.push(serializeBody(doc));}}return snaps;}}\
             const j=run(js.start,{b:?});const w=run(wg.start,{w:?});\
             process.stdout.write(j.join('\\u001d')+'\\u001f'+w.join('\\u001d'));",
            sup = support, clicks = clicks_js, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let (j, w) = out.split_once('\u{1f}').expect("two backends");
    let js_steps: Vec<&str> = j.split('\u{1d}').collect();
    let wg_steps: Vec<&str> = w.split('\u{1d}').collect();
    assert_eq!(js_steps.len(), wg_steps.len(), "snapshot count differs");
    for (i, (a, b)) in js_steps.iter().zip(wg_steps.iter()).enumerate() {
        assert_eq!(a, b, "backends disagree at step {i}");
    }
}

#[test]
fn event_decoder_update_on_patch() {
    // The button's handler captures the current count, so each render the handler
    // CHANGES (onClick (SetN (n+1))). Clicking twice must reach 2 — proving the
    // handler's decoder is updated in place on patch (a stale decoder would keep
    // sending SetN 1, sticking at 1).
    assert_event_steps(
        "event_update",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (Html, button, text)\n\
         import Html.Attributes exposing (id)\n\
         import Html.Events exposing (onClick)\n\n\
         type Msg = SetN Int\n\n\
         view : Int -> Html Msg\n\
         view n =\n    button [ id \"up\", onClick (SetN (n + 1)) ] [ text (String.fromInt n) ]\n\n\
         main : Program () Int Msg\n\
         main = Browser.sandbox { init = 0, update = \\(SetN k) _ -> k, view = view }\n",
        &["up", "up", "up"],
    );
}

#[test]
fn event_add_and_remove_on_patch() {
    // \"x\" gains an onClick when armed and loses it when disarmed. Clicking \"x\"
    // only counts while armed. Sequence: click x (unarmed, no-op) → arm → click x
    // (counts) → disarm → click x (no-op). A missing add would drop the count; a
    // failed remove would over-count — both caught against the JS oracle.
    assert_event_steps(
        "event_add_remove",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (Html, button, div, text)\n\
         import Html.Attributes exposing (id)\n\
         import Html.Events exposing (onClick)\n\n\
         type Msg = Toggle | Hit\n\n\
         view : ( Bool, Int ) -> Html Msg\n\
         view ( on, hits ) =\n    \
            div []\n\
         \x20       [ button [ id \"tog\", onClick Toggle ] [ text \"tog\" ]\n\
         \x20       , button (id \"x\" :: (if on then [ onClick Hit ] else [])) [ text (String.fromInt hits) ]\n\
         \x20       ]\n\n\
         update : Msg -> ( Bool, Int ) -> ( Bool, Int )\n\
         update msg ( on, hits ) =\n    \
            case msg of\n\
         \x20       Toggle -> ( not on, hits )\n\n\
         \x20       Hit -> ( on, hits + 1 )\n\n\
         main : Program () ( Bool, Int ) Msg\n\
         main = Browser.sandbox { init = ( False, 0 ), update = update, view = view }\n",
        &["x", "tog", "x", "tog", "x"],
    );
}

#[test]
fn events_custom() {
    // Html.Events.custom returns { message, stopPropagation, preventDefault };
    // verify the message dispatches and preventDefault is honored.
    let dir = common::test_dir("alm-wasmgc", "custom_event");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (button, text)\n\
         import Html.Events as E\n\
         import Json.Decode as D\n\n\
         type Msg = Clicked\n\n\
         update : Msg -> Int -> Int\n\
         update Clicked _ = 7\n\n\
         view : Int -> Html.Html Msg\n\
         view n =\n\
         \x20   button\n\
         \x20       [ E.custom \"click\"\n\
         \x20           (D.succeed { message = Clicked, stopPropagation = False, preventDefault = True })\n\
         \x20       ]\n\
         \x20       [ text (String.fromInt n) ]\n\n\
         main : Program () Int Msg\n\
         main = Browser.sandbox { init = 0, update = update, view = view }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m_cu.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody,dispatchEvent}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function findBtn(n){{if(n.tagName==='button')return n;for(const c of (n.childNodes||[])){{const r=findBtn(c);if(r)return r;}}return null;}}\
             function run(startFn,arg){{const doc=new Document();const r=startFn(arg,doc);\
               const ev={{}};dispatchEvent(findBtn(doc.body),'click',ev);\
               const out=serializeBody(doc)+'|pd='+(!!ev.defaultPrevented);if(r&&r.restore)r.restore();return out;}}\
             const j=run(js.start,{b:?});const w=run(wg.start,{w:?});\
             process.stdout.write(j+'\\u001e'+w);",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 2, "unexpected: {out}");
    assert_eq!(parts[0], parts[1], "custom event disagrees");
    assert_eq!(parts[1], "<button>7</button>|pd=true", "custom msg + preventDefault: {}", parts[1]);
}

#[test]
fn events_prevent_default() {
    // preventDefaultOn "click" (succeed (Clicked, True)): the msg dispatches AND
    // the event is preventDefaulted. Both backends must agree on the render and
    // on defaultPrevented.
    let dir = common::test_dir("alm-wasmgc", "prevent_default");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (button, text)\n\
         import Html.Events as E\n\
         import Json.Decode as D\n\n\
         type Msg = Clicked\n\n\
         update : Msg -> Int -> Int\n\
         update Clicked _ = 1\n\n\
         view : Int -> Html.Html Msg\n\
         view n =\n\
         \x20   button [ E.preventDefaultOn \"click\" (D.succeed ( Clicked, True )) ] [ text (String.fromInt n) ]\n\n\
         main : Program () Int Msg\n\
         main = Browser.sandbox { init = 0, update = update, view = view }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m_pd.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody,dispatchEvent}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function findBtn(n){{if(n.tagName==='button')return n;for(const c of (n.childNodes||[])){{const r=findBtn(c);if(r)return r;}}return null;}}\
             function run(startFn,arg){{const doc=new Document();const r=startFn(arg,doc);\
               const ev={{}};dispatchEvent(findBtn(doc.body),'click',ev);\
               const out=serializeBody(doc)+'|pd='+(!!ev.defaultPrevented);if(r&&r.restore)r.restore();return out;}}\
             const j=run(js.start,{b:?});const w=run(wg.start,{w:?});\
             process.stdout.write(j+'\\u001e'+w);",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 2, "unexpected: {out}");
    assert_eq!(parts[0], parts[1], "preventDefaultOn disagrees");
    assert_eq!(parts[1], "<button>1</button>|pd=true", "msg + preventDefault: {}", parts[1]);
}

#[test]
fn events_on_check() {
    // onCheck fires on "change" reading target.checked; dispatch a change with
    // checked=true and assert both backends update identically.
    let dir = common::test_dir("alm-wasmgc", "on_check");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (div, input, text)\n\
         import Html.Attributes as A\n\
         import Html.Events as E\n\n\
         type Msg = Toggle Bool\n\n\
         update : Msg -> Int -> Int\n\
         update (Toggle b) _ = if b then 1 else 0\n\n\
         view : Int -> Html.Html Msg\n\
         view n =\n\
         \x20   div [] [ input [ A.type_ \"checkbox\", E.onCheck Toggle ] [], text (String.fromInt n) ]\n\n\
         main : Program () Int Msg\n\
         main = Browser.sandbox { init = 0, update = update, view = view }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m_chk.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody,dispatchEvent}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function findIn(n){{if(n.tagName==='input')return n;for(const c of (n.childNodes||[])){{const r=findIn(c);if(r)return r;}}return null;}}\
             function run(startFn,arg){{const doc=new Document();const r=startFn(arg,doc);\
               const inp=findIn(doc.body);dispatchEvent(inp,'change',{{target:{{checked:true}}}});\
               const out=serializeBody(doc);if(r&&r.restore)r.restore();return out;}}\
             const j=run(js.start,{b:?});const w=run(wg.start,{w:?});\
             process.stdout.write(j+'\\u001e'+w);",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 2, "unexpected: {out}");
    assert_eq!(parts[0], parts[1], "onCheck render disagrees");
    assert!(parts[1].contains(">1<"), "checkbox toggle should set model to 1: {}", parts[1]);
}

#[test]
fn task_perform_chain() {
    // Clicking runs Task.perform over a succeed |> map |> andThen |> map2 chain;
    // the resulting message updates the model. Exercises task_run + the
    // CMD_TASK_PERFORM path in run_cmd. Both backends must agree.
    assert_sandbox_click(
        "task_perform",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (button, div, text)\n\
         import Html.Events exposing (onClick)\n\
         import Task\n\n\
         type Msg = Go | Got Int\n\n\
         task : Task.Task Never Int\n\
         task =\n\
         \x20   Task.succeed 10\n\
         \x20       |> Task.map (\\x -> x + 5)\n\
         \x20       |> Task.andThen (\\x -> Task.succeed (x * 2))\n\
         \x20       |> (\\t -> Task.map2 (+) t (Task.succeed 100))\n\n\
         update : Msg -> Int -> ( Int, Cmd Msg )\n\
         update msg n =\n\
         \x20   case msg of\n\
         \x20       Go -> ( n, Task.perform Got task )\n\
         \x20       Got v -> ( v, Cmd.none )\n\n\
         view : Int -> Html.Html Msg\n\
         view n =\n\
         \x20   div [] [ button [ onClick Go ] [ text \"go\" ], div [] [ text (String.fromInt n) ] ]\n\n\
         main : Program () Int Msg\n\
         main =\n\
         \x20   Browser.element\n\
         \x20       { init = \\_ -> ( 0, Cmd.none ), update = update, view = view, subscriptions = \\_ -> Sub.none }\n",
    );
}

#[test]
fn keyed_reorder() {
    // Html.Keyed.node with a reordering update: the initial render and the
    // post-click (rotated) render must match the JS backend. Exercises VKEYED
    // render + the keyed reconciliation path in patch.
    assert_sandbox_click(
        "keyed_reorder",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (button, div, li, text)\n\
         import Html.Keyed\n\
         import Html.Events exposing (onClick)\n\n\
         type Msg = Rotate\n\n\
         update : Msg -> List Int -> List Int\n\
         update _ xs =\n\
         \x20   case xs of\n\
         \x20       a :: rest -> rest ++ [ a ]\n\
         \x20       [] -> xs\n\n\
         viewItem : Int -> ( String, Html.Html Msg )\n\
         viewItem k = ( String.fromInt k, li [] [ text (String.fromInt k) ] )\n\n\
         view : List Int -> Html.Html Msg\n\
         view xs =\n\
         \x20   div []\n\
         \x20       [ button [ onClick Rotate ] [ text \"go\" ]\n\
         \x20       , Html.Keyed.node \"ul\" [] (List.map viewItem xs)\n\
         \x20       ]\n\n\
         main : Program () (List Int) Msg\n\
         main = Browser.sandbox { init = [ 1, 2, 3, 4 ], update = update, view = view }\n",
    );
}

#[test]
fn keyed_shuffle_add_remove() {
    // A single update that simultaneously reorders survivors, drops a key, and
    // introduces a new one: [1,2,3,4,5] -> [5,4,2,1,6]. This is the case that
    // most stresses minimal-move (LIS) reconciliation — the surviving nodes are
    // permuted (so the LIS/insert-before order matters), key 3 is removed, and
    // key 6 is freshly rendered. The wasm-gc final DOM must match the JS backend
    // exactly (same order, no dropped/duplicated nodes).
    assert_sandbox_click(
        "keyed_shuffle_add_remove",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (button, div, li, text)\n\
         import Html.Keyed\n\
         import Html.Events exposing (onClick)\n\n\
         type Msg = Go\n\n\
         update : Msg -> List Int -> List Int\n\
         update _ _ = [ 5, 4, 2, 1, 6 ]\n\n\
         viewItem : Int -> ( String, Html.Html Msg )\n\
         viewItem k = ( String.fromInt k, li [] [ text (String.fromInt k) ] )\n\n\
         view : List Int -> Html.Html Msg\n\
         view xs =\n\
         \x20   div []\n\
         \x20       [ button [ onClick Go ] [ text \"go\" ]\n\
         \x20       , Html.Keyed.node \"ul\" [] (List.map viewItem xs)\n\
         \x20       ]\n\n\
         main : Program () (List Int) Msg\n\
         main = Browser.sandbox { init = [ 1, 2, 3, 4, 5 ], update = update, view = view }\n",
    );
}

#[test]
fn sandbox_click_counter() {
    assert_sandbox_click(
        "sandbox_click",
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (button, div, text)\n\
         import Html.Events exposing (onClick)\n\n\
         type Msg = Inc\n\n\
         update : Msg -> Int -> Int\n\
         update _ n = n + 1\n\n\
         view : Int -> Html.Html Msg\n\
         view n =\n    div [] [ button [ onClick Inc ] [ text \"+\" ], div [] [ text (String.fromInt n) ] ]\n\n\
         main : Program () Int Msg\n\
         main = Browser.sandbox { init = 0, update = update, view = view }\n",
    );
}

#[test]
fn element_incoming_port() {
    // An incoming port subscription: send a value from the host, decode it in
    // update, and assert both backends render the delivered value identically.
    let dir = common::test_dir("alm-wasmgc", "incoming_port");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "port module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (div, text)\n\
         import Json.Decode as D\n\n\
         port fromJs : (D.Value -> msg) -> Sub msg\n\n\
         type Msg = Got D.Value\n\n\
         init : () -> ( Int, Cmd Msg )\n\
         init _ = ( 0, Cmd.none )\n\n\
         update : Msg -> Int -> ( Int, Cmd Msg )\n\
         update (Got v) _ =\n    ( case D.decodeValue D.int v of\n        Ok n -> n\n        Err _ -> -1\n    , Cmd.none )\n\n\
         view : Int -> Html.Html Msg\n\
         view n =\n    div [] [ text (String.fromInt n) ]\n\n\
         main : Program () Int Msg\n\
         main =\n    Browser.element { init = init, update = update, view = view, subscriptions = \\_ -> fromJs Got }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m7.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function run(startFn,arg){{const doc=new Document();const r=startFn(arg,doc);\
               r.sendPort('fromJs',42);return serializeBody(doc);}}\
             const j=run(js.start,{b:?});const w=run(wg.start,{w:?});\
             process.stdout.write(j+'\\u001e'+w);",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 2, "unexpected output: {out}");
    assert_eq!(parts[0], parts[1], "incoming-port render disagrees");
    assert_eq!(parts[1], "<div>42</div>", "expected delivered value 42");
}

#[test]
fn document_title_and_body() {
    // Browser.document: view returns { title, body }. Assert both backends set
    // the same title and render the same body, at init and after a click.
    let dir = common::test_dir("alm-wasmgc", "document");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (button, div, text)\n\
         import Html.Events exposing (onClick)\n\n\
         type Msg = Inc\n\n\
         init : () -> ( Int, Cmd Msg )\n\
         init _ = ( 0, Cmd.none )\n\n\
         update : Msg -> Int -> ( Int, Cmd Msg )\n\
         update _ n = ( n + 1, Cmd.none )\n\n\
         view : Int -> Browser.Document Msg\n\
         view n =\n    { title = \"Count \" ++ String.fromInt n\n    , body = [ button [ onClick Inc ] [ text \"+\" ], div [] [ text (String.fromInt n) ] ]\n    }\n\n\
         main : Program () Int Msg\n\
         main =\n    Browser.document { init = init, update = update, view = view, subscriptions = \\_ -> Sub.none }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m6.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody,dispatchEvent}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function findBtn(n){{if(n.tagName==='button')return n;for(const c of (n.childNodes||[])){{const r=findBtn(c);if(r)return r;}}return null;}}\
             function run(startFn,arg){{const doc=new Document();startFn(arg,doc);\
               const a=doc.title+'|'+serializeBody(doc);\
               const b=findBtn(doc.body);if(b)dispatchEvent(b,'click',{{}});\
               const c=doc.title+'|'+serializeBody(doc);return [a,c];}}\
             const j=run(js.start,{b:?});const w=run(wg.start,{w:?});\
             process.stdout.write([j[0],w[0],j[1],w[1]].join('\\u001e'));",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 4, "unexpected output: {out}");
    assert_eq!(parts[0], parts[1], "initial title/body disagree");
    assert_eq!(parts[2], parts[3], "post-click title/body disagree");
    assert_eq!(
        parts[2], "Count 1|<div><button>+</button><div>1</div></div>",
        "unexpected document render"
    );
}

#[test]
fn accessor_function() {
    // `.field` used as a first-class function (List.map .name / .age).
    assert_str_prog(
        "accessor",
        "module Test exposing (main)\n\n\
         people : List { name : String, age : Int }\n\
         people = [ { name = \"ann\", age = 3 }, { name = \"bo\", age = 1 } ]\n\n\
         main : String\n\
         main =\n    String.join \",\" (List.map .name people)\n\
         \x20       ++ \"|\"\n\
         \x20       ++ String.fromInt (List.sum (List.map .age people))\n",
    );
}

#[test]
fn url_from_string_pure() {
    // De-risk the hand-written Url.fromString parser as a pure function, diffed
    // across all three backends, before wiring Browser.application.
    assert_str_prog(
        "url_from_string",
        "module Test exposing (main)\n\n\
         import Url\n\n\
         one : String -> String\n\
         one s =\n    case Url.fromString s of\n\
         \x20       Nothing -> \"NOTHING\"\n\
         \x20       Just u ->\n\
         \x20           u.host ++ \"|\" ++ String.fromInt (Maybe.withDefault 0 u.port_)\n\
         \x20               ++ \"|\" ++ u.path\n\
         \x20               ++ \"|\" ++ Maybe.withDefault \"-\" u.query\n\
         \x20               ++ \"|\" ++ Maybe.withDefault \"-\" u.fragment\n\n\
         main : String\n\
         main =\n    String.join \"\\n\"\n\
         \x20       [ one \"https://example.com:8080/a/b?x=1#frag\"\n\
         \x20       , one \"http://elm-lang.org/\"\n\
         \x20       , one \"https://foo.com\"\n\
         \x20       , one \"ftp://nope.com/\"\n\
         \x20       , one \"https://a.com/p?q\"\n\
         \x20       , one \"https://a.com/p#f\"\n\
         \x20       ]\n",
    );
}

#[test]
fn element_animation_frame() {
    // onAnimationFrameDelta: advance the clock and flush one frame; the delta
    // (rounded to avoid the float→string gap) must render the same in both.
    let dir = common::test_dir("alm-wasmgc", "anim_frame");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Browser.Events\n\
         import Html exposing (div, text)\n\n\
         type Msg = Tick Float\n\n\
         init : () -> ( Int, Cmd Msg )\n\
         init _ = ( 0, Cmd.none )\n\n\
         update : Msg -> Int -> ( Int, Cmd Msg )\n\
         update (Tick d) n = ( n + round d, Cmd.none )\n\n\
         view : Int -> Html.Html Msg\n\
         view n =\n    div [] [ text (String.fromInt n) ]\n\n\
         main : Program () Int Msg\n\
         main =\n    Browser.element { init = init, update = update, view = view, subscriptions = \\_ -> Browser.Events.onAnimationFrameDelta Tick }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m14.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function run(startFn,arg){{const doc=new Document();const r=startFn(arg,doc);\
               r.clock.advance(16);r.clock.flushFrame();\
               const out=serializeBody(doc);if(r.restore)r.restore();return out;}}\
             const j=run(js.start,{b:?});const w=run(wg.start,{w:?});\
             process.stdout.write(j+'\\u001e'+w);",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 2, "unexpected output: {out}");
    assert_eq!(parts[0], parts[1], "onAnimationFrameDelta render disagrees");
    assert_eq!(parts[1], "<div>16</div>", "expected one 16ms frame");
}

#[test]
fn sandbox_keyed_and_lazy() {
    // Html.Keyed.ul with keyed <li>s and Html.Lazy.lazy wrapping a view. Output
    // must match the JS backend at init and after a click that reorders.
    let dir = common::test_dir("alm-wasmgc", "keyed_lazy");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (Html, button, div, li, text)\n\
         import Html.Attributes exposing (id)\n\
         import Html.Events exposing (onClick)\n\
         import Html.Keyed as Keyed\n\
         import Html.Lazy exposing (lazy)\n\n\
         type Msg = Flip\n\n\
         row : Int -> ( String, Html Msg )\n\
         row n = ( String.fromInt n, li [ id (String.fromInt n) ] [ text (String.fromInt n) ] )\n\n\
         listView : Bool -> Html Msg\n\
         listView flipped =\n    Keyed.ul []\n\
         \x20       (if flipped then [ row 2, row 1 ] else [ row 1, row 2 ])\n\n\
         update : Msg -> Bool -> Bool\n\
         update _ b = not b\n\n\
         view : Bool -> Html Msg\n\
         view b =\n    div [] [ button [ onClick Flip ] [ text \"f\" ], lazy listView b ]\n\n\
         main : Program () Bool Msg\n\
         main = Browser.sandbox { init = False, update = update, view = view }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m13.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody,dispatchEvent}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function findBtn(n){{if(n.tagName==='button')return n;for(const c of (n.childNodes||[])){{const r=findBtn(c);if(r)return r;}}return null;}}\
             function run(startFn,arg){{const doc=new Document();startFn(arg,doc);\
               const a=serializeBody(doc);dispatchEvent(findBtn(doc.body),'click',{{}});\
               const b=serializeBody(doc);return a+' >> '+b;}}\
             const j=run(js.start,{b:?});const w=run(wg.start,{w:?});\
             process.stdout.write(j+'\\u001e'+w);",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 2, "unexpected output: {out}");
    assert_eq!(parts[0], parts[1], "keyed/lazy render disagrees");
}

#[test]
fn application_nav() {
    // Browser.application: init parses the location into the model; clicking
    // pushes a new URL, whose onUrlChange updates the model. Assert both
    // backends render the initial path then the navigated path identically.
    let dir = common::test_dir("alm-wasmgc", "application");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Browser.Navigation as Nav\n\
         import Html exposing (button, div, text)\n\
         import Html.Events exposing (onClick)\n\
         import Url\n\n\
         type alias Model = { key : Nav.Key, path : String }\n\n\
         type Msg = Go | Changed Url.Url\n\n\
         init : () -> Url.Url -> Nav.Key -> ( Model, Cmd Msg )\n\
         init _ url key = ( { key = key, path = url.path }, Cmd.none )\n\n\
         update : Msg -> Model -> ( Model, Cmd Msg )\n\
         update msg model =\n    case msg of\n\
         \x20       Go -> ( model, Nav.pushUrl model.key \"/page2\" )\n\
         \x20       Changed url -> ( { model | path = url.path }, Cmd.none )\n\n\
         view : Model -> Browser.Document Msg\n\
         view model =\n    { title = \"t\", body = [ button [ onClick Go ] [ text \"go\" ], div [] [ text model.path ] ] }\n\n\
         main : Program () Model Msg\n\
         main =\n    Browser.application\n\
         \x20       { init = init, update = update, view = view\n\
         \x20       , subscriptions = \\_ -> Sub.none\n\
         \x20       , onUrlChange = Changed, onUrlRequest = \\_ -> Go\n\
         \x20       }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m12.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody,dispatchEvent}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function findBtn(n){{if(n.tagName==='button')return n;for(const c of (n.childNodes||[])){{const r=findBtn(c);if(r)return r;}}return null;}}\
             function run(startFn,arg){{const doc=new Document();const r=startFn(arg,doc);\
               const a=serializeBody(doc);dispatchEvent(findBtn(doc.body),'click',{{}});\
               const b=serializeBody(doc);if(r.restore)r.restore();return a+' >> '+b;}}\
             const j=run(js.start,{b:?});const w=run(wg.start,{w:?});\
             process.stdout.write(j+'\\u001e'+w);",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 2, "unexpected output: {out}");
    assert_eq!(parts[0], parts[1], "application render disagrees");
    assert!(parts[1].contains("/page2"), "expected navigation to /page2, got {}", parts[1]);
}

#[test]
fn element_browser_events_keydown() {
    // Browser.Events.onKeyDown with a decoder reading the "key" field. Firing a
    // document keydown must decode and render the key identically in both.
    let dir = common::test_dir("alm-wasmgc", "browser_events");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Browser.Events\n\
         import Html exposing (div, text)\n\
         import Json.Decode as D\n\n\
         type Msg = Key String\n\n\
         init : () -> ( String, Cmd Msg )\n\
         init _ = ( \"none\", Cmd.none )\n\n\
         update : Msg -> String -> ( String, Cmd Msg )\n\
         update (Key k) _ = ( k, Cmd.none )\n\n\
         view : String -> Html.Html Msg\n\
         view s =\n    div [] [ text s ]\n\n\
         subs : String -> Sub Msg\n\
         subs _ =\n    Browser.Events.onKeyDown (D.map Key (D.field \"key\" D.string))\n\n\
         main : Program () String Msg\n\
         main =\n    Browser.element { init = init, update = update, view = view, subscriptions = subs }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m11.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody,dispatchDocEvent}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function run(startFn,arg){{const doc=new Document();const r=startFn(arg,doc);\
               dispatchDocEvent(doc,'keydown',{{key:'x'}});\
               const out=serializeBody(doc);if(r.restore)r.restore();return out;}}\
             const j=run(js.start,{b:?});const w=run(wg.start,{w:?});\
             process.stdout.write(j+'\\u001e'+w);",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 2, "unexpected output: {out}");
    assert_eq!(parts[0], parts[1], "onKeyDown render disagrees");
    assert_eq!(parts[1], "<div>x</div>", "expected decoded key 'x'");
}

#[test]
fn element_time_every() {
    // Time.every subscription. Advancing the (shared, deterministic) virtual
    // clock past two intervals must leave both backends showing the last tick's
    // posix millis, identically.
    let dir = common::test_dir("alm-wasmgc", "time_every");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (div, text)\n\
         import Time\n\n\
         type Msg = Tick Time.Posix\n\n\
         init : () -> ( Int, Cmd Msg )\n\
         init _ = ( 0, Cmd.none )\n\n\
         update : Msg -> Int -> ( Int, Cmd Msg )\n\
         update (Tick p) _ = ( Time.posixToMillis p, Cmd.none )\n\n\
         view : Int -> Html.Html Msg\n\
         view n =\n    div [] [ text (String.fromInt n) ]\n\n\
         main : Program () Int Msg\n\
         main =\n    Browser.element { init = init, update = update, view = view, subscriptions = \\_ -> Time.every 1000 Tick }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m10.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             async function run(startFn,arg){{const doc=new Document();const r=startFn(arg,doc);\
               await new Promise(function(res){{setImmediate(res);}});\
               r.clock.advance(2500);const out=serializeBody(doc);if(r.restore)r.restore();return out;}}\
             (async function(){{const j=await run(js.start,{b:?});const w=await run(wg.start,{w:?});\
               process.stdout.write(j+'\\u001e'+w);}})();",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 2, "unexpected output: {out}");
    assert_eq!(parts[0], parts[1], "Time.every render disagrees");
    assert_eq!(parts[1], "<div>2000</div>", "expected last tick at t=2000");
}

#[test]
fn task_time_now() {
    // Time.now is a synchronous Task leaf (host clock). init performs it; the
    // model shows the clock time (0 at start), rendered identically on wasm.
    let dir = common::test_dir("alm-wasmgc", "time_now");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (div, text)\n\
         import Task\n\
         import Time\n\n\
         type Msg = Got Time.Posix\n\n\
         init : () -> ( Int, Cmd Msg )\n\
         init _ = ( -1, Task.perform Got Time.now )\n\n\
         update : Msg -> Int -> ( Int, Cmd Msg )\n\
         update (Got t) _ = ( Time.posixToMillis t, Cmd.none )\n\n\
         view : Int -> Html.Html Msg\n\
         view n = div [] [ text (String.fromInt n) ]\n\n\
         main : Program () Int Msg\n\
         main =\n\
         \x20   Browser.element { init = init, update = update, view = view, subscriptions = \\_ -> Sub.none }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m_now.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody}}=require(S+'/dom_stub.cjs');\
             const wg=require(S+'/wasmgc_driver.cjs');\
             const doc=new Document();wg.start({w:?},doc);\
             process.stdout.write(serializeBody(doc));",
            sup = support, w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    assert_eq!(out, "<div>0</div>", "Time.now should resolve to the clock time (0)");
}

#[test]
fn task_sleep_async() {
    // init performs `Process.sleep 1000 |> andThen (\_ -> succeed 42)`. Before
    // the clock advances both show 0; after advancing past 1000ms the suspended
    // task resumes (via host_set_timeout → alm_task_resume) and both show 42.
    let dir = common::test_dir("alm-wasmgc", "task_sleep");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (div, text)\n\
         import Task\n\
         import Process\n\n\
         type Msg = Done Int\n\n\
         init : () -> ( Int, Cmd Msg )\n\
         init _ =\n\
         \x20   ( 0\n\
         \x20   , Task.perform Done (Process.sleep 1000 |> Task.andThen (\\_ -> Task.succeed 42))\n\
         \x20   )\n\n\
         update : Msg -> Int -> ( Int, Cmd Msg )\n\
         update (Done n) _ = ( n, Cmd.none )\n\n\
         view : Int -> Html.Html Msg\n\
         view n = div [] [ text (String.fromInt n) ]\n\n\
         main : Program () Int Msg\n\
         main =\n\
         \x20   Browser.element { init = init, update = update, view = view, subscriptions = \\_ -> Sub.none }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    // WasmGC-only: assert the correct elm semantics directly. (alm's JS backend
    // does not resume a Task-wrapped Process.sleep under the virtual clock in
    // this harness — a separate alm-js concern — so this isn't a js<->wasm diff.)
    let script = dir.join("m_sleep.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody}}=require(S+'/dom_stub.cjs');\
             const wg=require(S+'/wasmgc_driver.cjs');\
             const doc=new Document();const r=wg.start({w:?},doc);\
             const before=serializeBody(doc);r.clock.advance(2000);const after=serializeBody(doc);\
             process.stdout.write(before+'/'+after);",
            sup = support, w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    assert_eq!(out, "<div>0</div>/<div>42</div>", "async sleep should resolve 0 -> 42");
}

#[test]
fn element_http_get() {
    // Browser.element issues an Http.get on click; the host settles it with a
    // 200 body then a 404. Assert both backends render the same Result each time.
    let dir = common::test_dir("alm-wasmgc", "http_get");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (button, div, text)\n\
         import Html.Events exposing (onClick)\n\
         import Http\n\n\
         type Msg = Fetch | Got (Result Http.Error String)\n\n\
         init : () -> ( String, Cmd Msg )\n\
         init _ = ( \"start\", Cmd.none )\n\n\
         update : Msg -> String -> ( String, Cmd Msg )\n\
         update msg model =\n    case msg of\n        Fetch ->\n            ( model, Http.get { url = \"/data\", expect = Http.expectString Got } )\n        Got (Ok s) ->\n            ( \"ok:\" ++ s, Cmd.none )\n        Got (Err (Http.BadStatus code)) ->\n            ( \"bad:\" ++ String.fromInt code, Cmd.none )\n        Got (Err _) ->\n            ( \"err\", Cmd.none )\n\n\
         view : String -> Html.Html Msg\n\
         view s =\n    div [] [ button [ onClick Fetch ] [ text \"go\" ], div [] [ text s ] ]\n\n\
         main : Program () String Msg\n\
         main =\n    Browser.element { init = init, update = update, view = view, subscriptions = \\_ -> Sub.none }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m9.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody,dispatchEvent}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function findBtn(n){{if(n.tagName==='button')return n;for(const c of (n.childNodes||[])){{const r=findBtn(c);if(r)return r;}}return null;}}\
             const tick=()=>new Promise(r=>setImmediate(r));\
             async function run(startFn,arg,status,body){{const doc=new Document();const r=startFn(arg,doc);\
               dispatchEvent(findBtn(doc.body),'click',{{}});await tick();\
               r.resolveHttp(status,body);await tick();await tick();\
               const out=serializeBody(doc);if(r.restore)r.restore();return out;}}\
             (async()=>{{\
               const j1=await run(js.start,{b:?},200,'hello');const w1=await run(wg.start,{w:?},200,'hello');\
               const j2=await run(js.start,{b:?},404,'nope');const w2=await run(wg.start,{w:?},404,'nope');\
               process.stdout.write([j1,w1,j2,w2].join('\\u001e'));\
             }})();",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 4, "unexpected output: {out}");
    assert_eq!(parts[0], parts[1], "200 render disagrees");
    assert_eq!(parts[2], parts[3], "404 render disagrees");
    assert_eq!(parts[1], "<div><button>go</button><div>ok:hello</div></div>", "200 body");
    assert_eq!(parts[3], "<div><button>go</button><div>bad:404</div></div>", "404 status");
}

#[test]
fn element_http_task() {
    // Browser.element issues an Http.task at init via Task.attempt; the host
    // settles it with a 200 then a 404. The custom stringResolver pattern-matches
    // the Http.Response and both backends must render the same Result each time.
    let dir = common::test_dir("alm-wasmgc", "http_task");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (div, text)\n\
         import Http\n\
         import Task\n\n\
         type Msg = Got (Result String String)\n\n\
         resolver : Http.Resolver String String\n\
         resolver =\n    Http.stringResolver (\\resp ->\n        case resp of\n            Http.GoodStatus_ _ body -> Ok (\"good:\" ++ body)\n            Http.BadStatus_ meta _ -> Err (\"bad:\" ++ String.fromInt meta.statusCode)\n            _ -> Err \"other\")\n\n\
         init : () -> ( String, Cmd Msg )\n\
         init _ =\n    ( \"init\"\n    , Task.attempt Got (Http.task { method = \"GET\", headers = [], url = \"/data\", body = Http.emptyBody, resolver = resolver, timeout = Nothing })\n    )\n\n\
         update : Msg -> String -> ( String, Cmd Msg )\n\
         update (Got r) _ =\n    ( case r of\n        Ok b -> b\n        Err e -> e\n    , Cmd.none )\n\n\
         view : String -> Html.Html Msg\n\
         view s =\n    div [] [ text s ]\n\n\
         main : Program () String Msg\n\
         main =\n    Browser.element { init = init, update = update, view = view, subscriptions = \\_ -> Sub.none }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m9t.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             const tick=()=>new Promise(r=>setImmediate(r));\
             async function run(startFn,arg,status,body){{const doc=new Document();const r=startFn(arg,doc);\
               await tick();r.resolveHttp(status,body);await tick();await tick();\
               const out=serializeBody(doc);if(r.restore)r.restore();return out;}}\
             (async()=>{{\
               const j1=await run(js.start,{b:?},200,'hello');const w1=await run(wg.start,{w:?},200,'hello');\
               const j2=await run(js.start,{b:?},404,'nope');const w2=await run(wg.start,{w:?},404,'nope');\
               process.stdout.write([j1,w1,j2,w2].join('\\u001e'));\
             }})();",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 4, "unexpected output: {out}");
    assert_eq!(parts[0], parts[1], "200 render disagrees");
    assert_eq!(parts[2], parts[3], "404 render disagrees");
    assert_eq!(parts[1], "<div>good:hello</div>", "200 body");
    assert_eq!(parts[3], "<div>bad:404</div>", "404 status");
}

#[test]
fn cmd_map_task() {
    // Cmd.map composes the outer wrapper into the effect's toMsg: init performs a
    // task whose result is Got, then Cmd.map Wrapped funnels it to Wrapped (Got n).
    let dir = common::test_dir("alm-wasmgc", "cmd_map");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (div, text)\n\
         import Task\n\n\
         type Inner = Got Int\n\
         type Msg = Wrapped Inner\n\n\
         init : () -> ( Int, Cmd Msg )\n\
         init _ =\n    ( 0, Cmd.map Wrapped (Task.perform Got (Task.succeed 42)) )\n\n\
         update : Msg -> Int -> ( Int, Cmd Msg )\n\
         update (Wrapped (Got n)) _ = ( n, Cmd.none )\n\n\
         view : Int -> Html.Html Msg\n\
         view n =\n    div [] [ text (String.fromInt n) ]\n\n\
         main : Program () Int Msg\n\
         main = Browser.element { init = init, update = update, view = view, subscriptions = \\_ -> Sub.none }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("mcm.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             const tick=()=>new Promise(r=>setImmediate(r));\
             async function run(startFn,arg){{const doc=new Document();const r=startFn(arg,doc);\
               await tick();await tick();const out=serializeBody(doc);if(r.restore)r.restore();return out;}}\
             (async()=>{{const j=await run(js.start,{b:?});const w=await run(wg.start,{w:?});\
               process.stdout.write([j,w].join('\\u001e'));}})();",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 2, "unexpected output: {out}");
    assert_eq!(parts[0], parts[1], "Cmd.map render disagrees");
    assert_eq!(parts[1], "<div>42</div>", "Cmd.map should route Got 42 through Wrapped");
}

// Html.Attributes.map over an event handler: clicking a button whose onClick is
// mapped through Wrap must route to the outer Msg. WASM-ONLY — the alm JS backend
// crashes on Html.Attributes.map (`record.decoder.run` undefined; a separate
// alm-JS bug), so there is no JS reference to diff against; assert directly.
#[test]
fn attributes_map_event() {
    let dir = common::test_dir("alm-wasmgc", "attrs_map");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (Html, button, div, text)\n\
         import Html.Attributes as A\n\
         import Html.Events exposing (onClick)\n\n\
         type Child = Bump\n\
         type Msg = Wrap Child\n\n\
         update : Msg -> Int -> Int\n\
         update _ n = n + 1\n\n\
         view : Int -> Html Msg\n\
         view n =\n    div [] [ button [ A.map Wrap (onClick Bump) ] [ text \"+\" ], div [] [ text (String.fromInt n) ] ]\n\n\
         main : Program () Int Msg\n\
         main = Browser.sandbox { init = 0, update = update, view = view }\n",
    )
    .expect("fixture");
    project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("mam.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody,dispatchEvent}}=require(S+'/dom_stub.cjs');\
             const wg=require(S+'/wasmgc_driver.cjs');\
             function findBtn(n){{if(n.tagName==='button')return n;for(const c of (n.childNodes||[])){{const r=findBtn(c);if(r)return r;}}return null;}}\
             const doc=new Document();wg.start({w:?},doc);\
             const b=findBtn(doc.body);dispatchEvent(b,'click',{{}});dispatchEvent(b,'click',{{}});\
             process.stdout.write(serializeBody(doc));",
            sup = support, w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    assert_eq!(
        out, "<div><button>+</button><div>2</div></div>",
        "Html.Attributes.map should route two clicks through Wrap Bump"
    );
}

#[test]
fn sandbox_html_map() {
    // Html.map wraps a child view's messages. Clicking the mapped button must
    // route through the outer Msg (Wrap Bump) and increment — identical in both
    // backends, at init and after a click.
    let dir = common::test_dir("alm-wasmgc", "html_map");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (Html, button, div, text)\n\
         import Html.Events exposing (onClick)\n\n\
         type Child = Bump\n\n\
         childView : Html Child\n\
         childView =\n    button [ onClick Bump ] [ text \"+\" ]\n\n\
         type Msg = Wrap Child\n\n\
         update : Msg -> Int -> Int\n\
         update _ n = n + 1\n\n\
         view : Int -> Html Msg\n\
         view n =\n    div [] [ Html.map Wrap childView, div [] [ text (String.fromInt n) ] ]\n\n\
         main : Program () Int Msg\n\
         main = Browser.sandbox { init = 0, update = update, view = view }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m8.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody,dispatchEvent}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function findBtn(n){{if(n.tagName==='button')return n;for(const c of (n.childNodes||[])){{const r=findBtn(c);if(r)return r;}}return null;}}\
             function run(startFn,arg){{const doc=new Document();startFn(arg,doc);\
               const b=findBtn(doc.body);if(b)dispatchEvent(b,'click',{{}});\
               return serializeBody(doc);}}\
             const j=run(js.start,{b:?});const w=run(wg.start,{w:?});\
             process.stdout.write(j+'\\u001e'+w);",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 2, "unexpected output: {out}");
    assert_eq!(parts[0], parts[1], "Html.map render disagrees");
    assert_eq!(parts[1], "<div><button>+</button><div>1</div></div>", "mapped click should increment");
}

#[test]
fn sandbox_on_input() {
    // onInput carries the event payload (target.value). Type into the field and
    // assert both backends render the echoed text identically.
    let dir = common::test_dir("alm-wasmgc", "on_input");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (div, input, text)\n\
         import Html.Events exposing (onInput)\n\n\
         type Msg = Typed String\n\n\
         update : Msg -> String -> String\n\
         update (Typed s) _ = s\n\n\
         view : String -> Html.Html Msg\n\
         view s =\n    div [] [ input [ onInput Typed ] [], div [] [ text s ] ]\n\n\
         main : Program () String Msg\n\
         main = Browser.sandbox { init = \"\", update = update, view = view }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m5.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody,dispatchEvent}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function findInput(n){{if(n.tagName==='input')return n;for(const c of (n.childNodes||[])){{const r=findInput(c);if(r)return r;}}return null;}}\
             function run(startFn,arg){{const doc=new Document();startFn(arg,doc);\
               const i=findInput(doc.body);dispatchEvent(i,'input',{{target:{{value:'héllo'}}}});\
               return serializeBody(doc);}}\
             const j=run(js.start,{b:?});const w=run(wg.start,{w:?});\
             process.stdout.write(j+'\\u001e'+w);",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 2, "unexpected output: {out}");
    assert_eq!(parts[0], parts[1], "onInput render disagrees");
    assert!(parts[1].contains("héllo"), "expected echoed input, got {}", parts[1]);
}

#[test]
fn element_outgoing_port() {
    // Browser.element whose update returns a Cmd that sends an outgoing port.
    // Assert the WasmGC backend produces the same outgoing JSON as the JS one,
    // both at init and after a click.
    let dir = common::test_dir("alm-wasmgc", "element_port");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "port module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (button, div, text)\n\
         import Html.Events exposing (onClick)\n\
         import Json.Encode as E\n\n\
         port out : E.Value -> Cmd msg\n\n\
         type Msg = Inc\n\n\
         init : () -> ( Int, Cmd Msg )\n\
         init _ = ( 0, Cmd.none )\n\n\
         update : Msg -> Int -> ( Int, Cmd Msg )\n\
         update _ n = ( n + 1, out (E.int (n + 1)) )\n\n\
         view : Int -> Html.Html Msg\n\
         view n =\n    div [] [ button [ onClick Inc ] [ text \"+\" ], div [] [ text (String.fromInt n) ] ]\n\n\
         main : Program () Int Msg\n\
         main =\n    Browser.element { init = init, update = update, view = view, subscriptions = \\_ -> Sub.none }\n",
    )
    .expect("fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m4.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,dispatchEvent}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function findBtn(n){{if(n.tagName==='button')return n;for(const c of (n.childNodes||[])){{const r=findBtn(c);if(r)return r;}}return null;}}\
             function run(startFn,arg){{const doc=new Document();const r=startFn(arg,doc);\
               const b=findBtn(doc.body);if(b)dispatchEvent(b,'click',{{}});\
               return (r.outgoing.out||[]).join(',');}}\
             const j=run(js.start,{b:?});const w=run(wg.start,{w:?});\
             process.stdout.write(j+'\\u001e'+w);",
            sup = support, b = bundle.display(), w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), 2, "unexpected output: {out}");
    assert_eq!(parts[0], parts[1], "outgoing port stream disagrees");
    assert_eq!(parts[0], "1", "expected click to send out (E.int 1)");
}

#[test]
fn sandbox_diff_preserves_identity() {
    // After a click that only changes a text node, the diff/patch must keep the
    // unchanged <button> DOM node (a full rebuild would replace it).
    let dir = common::test_dir("alm-wasmgc", "sandbox_diff");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (button, div, text)\n\
         import Html.Events exposing (onClick)\n\n\
         type Msg = Inc\n\n\
         update : Msg -> Int -> Int\n\
         update _ n = n + 1\n\n\
         view : Int -> Html.Html Msg\n\
         view n =\n    div [] [ button [ onClick Inc ] [ text \"+\" ], div [] [ text (String.fromInt n) ] ]\n\n\
         main : Program () Int Msg\n\
         main = Browser.sandbox { init = 0, update = update, view = view }\n",
    )
    .expect("fixture");
    project::check_project(&entry).unwrap_or_else(|e| {
        panic!("check failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let script = dir.join("m3.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody,dispatchEvent}}=require(S+'/dom_stub.cjs');\
             const wg=require(S+'/wasmgc_driver.cjs');\
             function findBtn(n){{if(n.tagName==='button')return n;for(const c of (n.childNodes||[])){{const r=findBtn(c);if(r)return r;}}return null;}}\
             const doc=new Document();wg.start({w:?},doc);\
             const b0=findBtn(doc.body);dispatchEvent(b0,'click',{{}});const b1=findBtn(doc.body);\
             process.stdout.write((b0===b1?'SAME':'NEW')+'|'+serializeBody(doc));",
            sup = support, w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    assert_eq!(
        out, "SAME|<div><button>+</button><div>1</div></div>",
        "diff/patch should preserve the unchanged button node and update the count"
    );
}

/// Rough JS-vs-WasmGC compute benchmark across workload classes. Ignored in CI
/// (perf, not correctness); run with:
///   cargo test -p alm-compiler --test wasmgc_test bench_wasmgc_vs_js -- --ignored --nocapture
#[test]
#[ignore]
fn bench_wasmgc_vs_js() {
    use std::time::Instant;
    // (name, heavy main body, base main body). Each `main : String`; timing the
    // whole node process and subtracting the base cancels startup/instantiate.
    let prelude = "module Test exposing (main)\n\n";
    let workloads: &[(&str, &str, &str)] = &[
        ("fib(33) calls+int",
         "fib : Int -> Int\nfib n = if n < 2 then n else fib (n-1) + fib (n-2)\nmain : String\nmain = String.fromInt (fib 33)\n",
         "main : String\nmain = \"0\"\n"),
        ("foldl sum 3M int",
         "main : String\nmain = String.fromInt (List.foldl (+) 0 (List.range 1 3000000))\n",
         "main : String\nmain = String.fromInt (List.foldl (+) 0 (List.range 1 1))\n"),
        ("map+length 1M alloc",
         "main : String\nmain = String.fromInt (List.length (List.map (\\x -> x * 2) (List.range 1 1000000)))\n",
         "main : String\nmain = String.fromInt (List.length (List.map (\\x -> x * 2) (List.range 1 1)))\n"),
        ("string join 200k",
         "main : String\nmain = String.fromInt (String.length (String.join \",\" (List.map String.fromInt (List.range 1 200000))))\n",
         "main : String\nmain = String.fromInt (String.length (String.join \",\" (List.map String.fromInt (List.range 1 1))))\n"),
        ("string repeat 50k",
         "main : String\nmain = String.fromInt (String.length (String.repeat 50000 \"ab\"))\n",
         "main : String\nmain = String.fromInt (String.length (String.repeat 1 \"ab\"))\n"),
        ("json encode 100k",
         "import Json.Encode as E\nmain : String\nmain = String.fromInt (String.length (E.encode 0 (E.list E.int (List.range 1 100000))))\n",
         "import Json.Encode as E\nmain : String\nmain = String.fromInt (String.length (E.encode 0 (E.list E.int (List.range 1 1))))\n"),
        ("dict build+get 30k",
         "import Dict\nmain : String\nmain = String.fromInt (Dict.size (Dict.fromList (List.map (\\i -> ( i, i * 2 )) (List.range 1 30000))))\n",
         "import Dict\nmain : String\nmain = String.fromInt (Dict.size (Dict.fromList (List.map (\\i -> ( i, i * 2 )) (List.range 1 1))))\n"),
        // Incremental Dict.insert / Array.push: measured linear/log-linear on
        // both backends (the earlier O(n²) whole-vector-copy was fixed by the
        // amortized persistent-structure work). Kept to track the ratio.
        ("dict incremental 50k",
         "import Dict\nmain : String\nmain = String.fromInt (Dict.size (List.foldl (\\i d -> Dict.insert i i d) Dict.empty (List.range 1 50000)))\n",
         "import Dict\nmain : String\nmain = String.fromInt (Dict.size (List.foldl (\\i d -> Dict.insert i i d) Dict.empty (List.range 1 1)))\n"),
        ("array push 200k",
         "import Array\nmain : String\nmain = String.fromInt (Array.length (List.foldl Array.push Array.empty (List.range 1 200000)))\n",
         "import Array\nmain : String\nmain = String.fromInt (Array.length (List.foldl Array.push Array.empty (List.range 1 1)))\n"),
        ("string split 100k",
         "main : String\nmain = String.fromInt (List.length (String.split \",\" (String.repeat 100000 \"a,\")))\n",
         "main : String\nmain = String.fromInt (List.length (String.split \",\" (String.repeat 1 \"a,\")))\n"),
        ("record update 500k",
         "type alias R = { a : Int, b : Int }\nstep : Int -> R -> R\nstep i r = { r | a = r.a + i, b = r.b - i }\nmain : String\nmain = String.fromInt ((\\r -> r.a) (List.foldl step { a = 0, b = 0 } (List.range 1 500000)))\n",
         "type alias R = { a : Int, b : Int }\nstep : Int -> R -> R\nstep i r = { r | a = r.a + i, b = r.b - i }\nmain : String\nmain = String.fromInt ((\\r -> r.a) (List.foldl step { a = 0, b = 0 } (List.range 1 1)))\n"),
    ];
    let dir = common::test_dir("alm-wasmgc", "bench");
    for (name, heavy, base) in workloads {
        let mut jc = [0f64; 2];
        let mut wc = [0f64; 2];
        for (ci, body) in [heavy, base].iter().enumerate() {
            let entry = dir.join("Test.elm");
            std::fs::write(&entry, format!("{prelude}{body}")).unwrap();
            let checked = project::check_project(&entry).unwrap_or_else(|_| panic!("check failed: {name}"));
            let bundle = dir.join("b.js");
            std::fs::write(&bundle, generate::generate_project(&checked.modules)).unwrap();
            let wasm = dir.join("a.wasm");
            project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|_| panic!("wasm build failed: {name}"));
            let runner = dir.join("r.cjs");
            std::fs::write(&runner, format!("{HOST_ENV}{STR_RUNNER_TAIL}")).unwrap();
            let best = |mk: &dyn Fn() -> Command| {
                let mut b = f64::MAX;
                for _ in 0..5 {
                    let t = Instant::now();
                    let _ = run(&mut mk());
                    b = b.min(t.elapsed().as_secs_f64() * 1000.0);
                }
                b
            };
            jc[ci] = best(&|| {
                let mut c = Command::new("node");
                c.arg("-e").arg(format!("require({:?}).Elm.Test.main", bundle.display()));
                c
            });
            wc[ci] = best(&|| {
                let mut c = Command::new("node");
                c.arg(&runner).arg(&wasm);
                c
            });
        }
        let (js, wg) = (jc[0] - jc[1], wc[0] - wc[1]);
        eprintln!("BENCH {name:24} JS {js:7.1}ms  WasmGC {wg:7.1}ms  ratio {:.2}x", wg / js);
    }
}

/// Compile a `main : String` program that JSON-encodes `Elm.Kernel.HtmlAsJson.toJson`
/// of some Html and run it on the WasmGC backend, returning the JSON. This is the
/// exact reflection Test.Html's `Query`/`Selector` decoder consumes. The JS
/// backend's identical translation (and the shape the decoder reads) is pinned by
/// `html_query_test`; here we assert the WasmGC translation produces the same
/// decode-relevant structure.
fn htmljson_wasm(test_name: &str, view_body: &str) -> String {
    let source = format!(
        "module Test exposing (main)\n\nimport Html\nimport Html.Attributes as A\nimport Html.Keyed\nimport Json.Encode\n\ntoJson : Html.Html msg -> Json.Encode.Value\ntoJson =\n    Elm.Kernel.HtmlAsJson.toJson\n\nview : Html.Html ()\nview =\n{}\n\nmain : String\nmain =\n    Json.Encode.encode 0 (toJson view)\n",
        view_body
    );
    let dir = common::test_dir("alm-wasmgc", test_name);
    let entry = dir.join("Test.elm");
    std::fs::write(&entry, &source).expect("write fixture");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let runner = dir.join("run_str.cjs");
    std::fs::write(&runner, format!("{HOST_ENV}{STR_RUNNER_TAIL}")).expect("write runner");
    run(Command::new("node").arg(&runner).arg(&wasm))
}

#[test]
fn htmljson_reflects_query_shape() {
    let json = htmljson_wasm(
        "html_to_json",
        "    Html.div\n        [ A.class \"container\", A.id \"main\", A.style \"color\" \"red\", A.disabled True ]\n        [ Html.span [ A.class \"label\", A.class \"big\" ] [ Html.text \"hi\" ]\n        , Html.node \"custom-el\" [ A.attribute \"data-x\" \"y\" ] []\n        , Html.Keyed.node \"ul\"\n            []\n            [ ( \"k1\", Html.li [ A.class \"item\" ] [ Html.text \"a\" ] )\n            , ( \"k2\", Html.li [] [ Html.text \"b\" ] )\n            ]\n        ]",
    );
    // Element node: $=1, tag in c, facts in d, kids in e, int descendant count b.
    assert!(json.contains(r#""$":1"#), "no element node: {json}");
    assert!(json.contains(r#""c":"div""#), "no div tag: {json}");
    assert!(json.contains(r#""b":"#), "no descendant count: {json}");
    // Merged classes as top-level className.
    assert!(json.contains(r#""className":"container""#), "no root className: {json}");
    assert!(json.contains(r#""className":"label big""#), "no merged className: {json}");
    // Style bucket a1; string attr bucket a3 (id or data-x land here in the typed
    // vdom — the decoder unions a3 with top-level string props, so this matches).
    assert!(json.contains(r#""a1":{"color":"red"}"#), "no style bucket: {json}");
    assert!(json.contains(r#""data-x":"y""#), "no attribute: {json}");
    assert!(json.contains(r#""id":"main""#), "no id: {json}");
    // Bool property as a top-level fact.
    assert!(json.contains(r#""disabled":true"#), "no bool prop: {json}");
    // Text node: $=0, text under a.
    assert!(json.contains(r#"{"$":0,"a":"hi"}"#), "no text node: {json}");
    // Custom element tag preserved.
    assert!(json.contains(r#""c":"custom-el""#), "no custom tag: {json}");
    // Keyed node: $=2, kids are {a:key, b:child}.
    assert!(json.contains(r#""$":2"#), "no keyed node: {json}");
    assert!(json.contains(r#""c":"ul""#), "no ul tag: {json}");
    assert!(json.contains(r#""a":"k1""#), "no key: {json}");
    assert!(json.contains(r#""className":"item""#), "no keyed child className: {json}");
    // Empty fact buckets are omitted (matching elm/virtual-dom).
    assert!(!json.contains(r#""a0":{}"#), "empty event bucket not omitted: {json}");
}

#[test]
fn mjs_linear_algebra_matches_js() {
    // elm-explorations/linear-algebra can't be pulled into the inline single-module
    // harness, so reference the `Elm.Kernel.MJS` kernels directly (tyvar-typed
    // wrappers, exactly as Math.Vector3/Matrix4 do) and diff JS↔WasmGC. Native has
    // no MJS backend, so this is a JS↔WasmGC comparison only.
    let src = r#"module Test exposing (main)

v3 : Float -> Float -> Float -> v
v3 = Elm.Kernel.MJS.v3
getX : v -> Float
getX = Elm.Kernel.MJS.v3getX
getY : v -> Float
getY = Elm.Kernel.MJS.v3getY
getZ : v -> Float
getZ = Elm.Kernel.MJS.v3getZ
dot : v -> v -> Float
dot = Elm.Kernel.MJS.v3dot
cross : v -> v -> v
cross = Elm.Kernel.MJS.v3cross
len : v -> Float
len = Elm.Kernel.MJS.v3length
norm : v -> v
norm = Elm.Kernel.MJS.v3normalize
makeRotate : Float -> v -> m
makeRotate = Elm.Kernel.MJS.m4x4makeRotate
mul : m -> m -> m
mul = Elm.Kernel.MJS.m4x4mul
transform : m -> v -> v
transform = Elm.Kernel.MJS.v3mul4x4
setY : Float -> v -> v
setY = Elm.Kernel.MJS.v3setY

f : Float -> String
f x = String.fromFloat x

a : v
a = v3 1 2 3
b : v
b = v3 4 5 7
r : m
r = makeRotate 1.5 (v3 0 1 0)

main : String
main =
    String.join ","
        [ f (getX a), f (dot a b), f (len a)
        , (let c = cross a b in f (getX c) ++ ";" ++ f (getY c) ++ ";" ++ f (getZ c))
        , (let n = norm a in f (getX n))
        , (let t = transform (mul r r) a in f (getX t) ++ ";" ++ f (getZ t))
        , f (getY (setY 9 a))
        ]
"#;
    assert_str_prog("mjs_linalg", src);
}

#[test]
fn ctor_record_subpattern_instantiates_type_args() {
    // A ctor whose argument is a bare type parameter (`Single status`), matched
    // with a record sub-pattern (`Single { result }`) where the scrutinee's
    // concrete type instantiates that parameter to a record. The WasmGC backend
    // must instantiate the ctor's declared arg type at the scrutinee's type args
    // to give the record sub-pattern (and a first-class `.result` accessor over
    // the extended-record `Series` element) its field set — otherwise the field
    // sub-pattern types resolve to the un-substituted variable. (Regression:
    // Janiczek/elm-benchmark-cli-runner, "field access on non-record for result".)
    let src = r#"module Test exposing (main)

type SKind status
    = Single status
    | Series (List { status | name : String })

type alias Struct status =
    { name : String, structureKind : SKind status }

results : Struct { result : Int } -> List Int
results finished =
    case finished.structureKind of
        Single { result } ->
            [ result ]

        Series series ->
            series |> List.map .result

single : Struct { result : Int }
single = { name = "s", structureKind = Single { result = 42 } }

seriesV : Struct { result : Int }
seriesV = { name = "g", structureKind = Series [ { name = "a", result = 5 }, { name = "b", result = 7 } ] }

main : String
main =
    String.join "," (List.map String.fromInt (results single ++ results seriesV))
"#;
    assert_str_prog("ctor_record_subpat", src);
}

#[test]
fn unimplemented_effect_kernels_compile_as_traps() {
    // elm's own JS backend leaves File.Download / Markdown.toHtml kernels
    // undefined: a package referencing them compiles, then throws only if the
    // effect is actually run. WasmGC mirrors this — the kernels compile to a
    // trap, so a first-class reference (never invoked) builds and runs fine,
    // and only invoking the effect would trap. Here the references are held but
    // not invoked, so the program runs normally.
    let src = r#"module Test exposing (main)

dl : String -> String -> String -> cmd
dl = Elm.Kernel.File.download

md : attrs -> String -> html
md = Elm.Kernel.Markdown.toHtml

wg : opts -> attrs -> entities -> html
wg = Elm.Kernel.WebGL.toHtml

tx : url -> task
tx = Elm.Kernel.Texture.load

refs : List ()
refs = [ always () dl, always () md, always () wg, always () tx ]

main : String
main = String.fromInt (List.length refs)
"#;
    assert_str_prog_wasm_only("unimpl_effect_traps", src, "4");
}

#[test]
fn json_decode_dict_builds_a_usable_dict() {
    // `Json.Decode.dict` built its result with the stale sorted-vector helper
    // while the rest of Dict.* is a treap (T_TNODE) — so any Dict operation on a
    // decoded dict illegal-cast at runtime. (This also blocked Test.Html.Event
    // a0 handler decoding, which uses `dict (map handler value)`.) Now it builds
    // the treap like Dict.fromList.
    let src = r#"module Test exposing (main)

import Json.Decode as D
import Dict

main : String
main =
    case D.decodeString (D.dict D.int) "{\"a\":7,\"b\":9,\"c\":2}" of
        Ok d ->
            String.fromInt (Dict.size d)
                ++ "/" ++ String.join "," (Dict.keys d)
                ++ "/" ++ String.fromInt (Maybe.withDefault 0 (Dict.get "b" d))

        Err _ ->
            "ERR"
"#;
    assert_str_prog("json_dict", src);
}

#[test]
fn first_class_arithmetic_and_result_mapn() {
    // (+)/(-)/(*) are number-polymorphic; a first-class use over floats must pick
    // the Float instance (an Int-only wrapper would unbox_int a boxed Float and
    // illegal-cast). Also covers first-class (//)/(/) and Result.map4/map5.
    let src = r#"module Test exposing (main)

fadd : List Float
fadd = List.map2 (+) [ 10.0, 21.0 ] [ 4.0, 6.0 ]

fmul : List Float
fmul = List.map2 (*) [ 3.0, 5.0 ] [ 4.0, 6.0 ]

iadd : List Int
iadd = List.map2 (+) [ 10, 21 ] [ 4, 6 ]

idiv : List Int
idiv = List.map2 (//) [ 100, 20 ] [ 3, 6 ]

fdiv : List Float
fdiv = List.map2 (/) [ 10.0, 21.0 ] [ 4.0, 6.0 ]

r4 : Int
r4 = Result.withDefault 0 (Result.map4 (\a b c d -> a + b + c + d) (Ok 1) (Ok 2) (Ok 3) (Ok 4))

r5 : Int
r5 = Result.withDefault 0 (Result.map5 (\a b c d e -> a + b + c + d + e) (Ok 1) (Ok 2) (Ok 3) (Ok 4) (Ok 5))

main : String
main =
    String.join "|"
        [ String.join "," (List.map String.fromFloat fadd)
        , String.join "," (List.map String.fromFloat fmul)
        , String.join "," (List.map String.fromInt iadd)
        , String.join "," (List.map String.fromInt idiv)
        , String.join "," (List.map String.fromFloat fdiv)
        , String.fromInt r4 ++ "," ++ String.fromInt r5
        ]
"#;
    assert_str_prog("fc_arith_result_mapn", src);
}

#[test]
fn list_fold_of_map_sharing_a_parameter_name() {
    // The fold's lambda and the map's both call their element `x`. The two
    // bodies were emitted into one scope, so the map's `x` read the fold's:
    // the value it was in the middle of computing. Summed zeros.
    assert_str_prog(
        "fold_of_map_same_name",
        r#"module Test exposing (main)

type alias Row =
    { id : Int, score : Int }


main : String
main =
    let
        xs =
            List.range 1 100

        rows =
            List.map (\i -> { id = i, score = i * 3 }) xs
    in
    String.join ","
        [ String.fromInt (List.foldl (\x acc -> acc + x) 0 (List.map (\x -> x * 2) xs))
        , String.fromInt (List.foldr (\x acc -> acc - x) 0 (List.map (\x -> x + 1) xs))
        , String.fromFloat (List.foldl (\x acc -> acc + x) 0 (List.map (\x -> toFloat x / 2) xs))
        , String.fromInt (List.foldl (\row acc -> acc + row.score) 0 (List.map (\row -> { row | score = row.score * 2 }) rows))
        , String.fromInt (List.foldl (\( x, acc ) total -> total + x * acc) 0 (List.map (\x -> ( x, x + 1 )) xs))
        , String.fromInt (xs |> List.map (\acc -> acc * 2) |> List.foldl (\x acc -> acc + x) 0)
        ]
"#,
    );
}

#[test]
fn list_kernels_on_long_lists() {
    // Long enough that a kernel written as recursion runs out of stack, and
    // built by consing so that the input is several chunks, not one.
    assert_str_prog(
        "list_kernels_long",
        r#"module Test exposing (main)

build : Int -> List Int -> List Int
build n acc =
    if n <= 0 then
        acc

    else
        build (n - 1) (n :: acc)


sum : List Int -> String
sum xs =
    String.fromInt (List.length xs) ++ ":" ++ String.fromInt (List.sum xs)


firsts : List Int -> String
firsts xs =
    String.join "," (List.map String.fromInt (List.take 5 xs))


main : String
main =
    let
        xs =
            build 200000 []

        ( small, large ) =
            List.partition (\x -> modBy 10 x < 3) xs

        ( none, all ) =
            List.partition (\x -> x < 0) xs

        ( left, right ) =
            List.unzip (List.map (\x -> ( x, x * 2 )) xs)

        thirds =
            List.filterMap
                (\x ->
                    if modBy 3 x == 0 then
                        Just (x // 3)

                    else
                        Nothing
                )
                xs

        byLastDigit =
            List.sortBy (\x -> modBy 10 x) xs
    in
    String.join "|"
        [ sum small, firsts small, sum large, firsts large
        , sum none, sum all
        , sum left, sum right, firsts right
        , sum thirds, firsts thirds
        , sum (List.filterMap (\x -> if x == 77 then Just x else Nothing) xs)
        , sum byLastDigit, firsts byLastDigit, firsts (List.drop 100000 byLastDigit)
        , sum (List.intersperse 0 xs), firsts (List.intersperse 0 xs)
        , sum (List.map3 (\a b c -> a + b + c) xs xs (List.take 150000 xs))
        , sum (List.map4 (\a b c d -> a + b + c + d) xs xs xs (List.take 7 xs))
        , sum (List.map5 (\a b c d e -> a + b + c + d + e) xs xs xs xs xs)
        ]
"#,
    );
}

#[test]
fn list_kernels_on_short_lists() {
    // The same kernels at the edges: empty, one element, nothing kept,
    // everything kept, and a sort that has to be stable.
    assert_str_prog(
        "list_kernels_short",
        r#"module Test exposing (main)

show : List Int -> String
show xs =
    "[" ++ String.join "," (List.map String.fromInt xs) ++ "]"


pairs : ( List Int, List Int ) -> String
pairs ( a, b ) =
    show a ++ show b


words : List String -> String
words xs =
    String.join " " xs


main : String
main =
    String.join "|"
        [ pairs (List.partition (\x -> x > 2) [])
        , pairs (List.partition (\x -> x > 2) [ 1 ])
        , pairs (List.partition (\x -> x > 2) [ 5, 1, 4, 2, 3 ])
        , pairs (List.unzip [])
        , pairs (List.unzip [ ( 1, 2 ) ])
        , show (List.filterMap (\x -> Just (x + 1)) [])
        , show (List.filterMap (\x -> Just (x + 1)) [ 1, 2, 3 ])
        , show (List.filterMap (\_ -> Nothing) [ 1, 2, 3 ])
        , show (List.filterMap String.toInt [ "1", "x", "3", "", "5" ])
        , show (List.intersperse 0 [])
        , show (List.intersperse 0 [ 1 ])
        , show (List.intersperse 0 [ 1, 2 ])
        , show (List.intersperse 0 [ 1, 2, 3 ])
        , show (List.sortBy negate [])
        , show (List.sortBy negate [ 4 ])
        , show (List.sortBy (\x -> modBy 3 x) [ 9, 8, 7, 6, 5, 4, 3, 2, 1 ])
        , words (List.sortBy String.length [ "ccc", "a", "bb", "dd", "e", "fff", "" ])
        , words (List.sortBy (\( k, _ ) -> k) [ ( 2, "b" ), ( 1, "z" ), ( 2, "a" ), ( 1, "y" ) ] |> List.map Tuple.second)
        , show (List.map3 (\a b c -> a + b + c) [] [ 1 ] [ 2 ])
        , show (List.map3 (\a b c -> a * b - c) [ 1, 2, 3 ] [ 4, 5, 6 ] [ 7, 8 ])
        , show (List.map4 (\a b c d -> a + b + c + d) [ 1, 2 ] [ 10, 20 ] [ 100, 200 ] [ 1000, 2000 ])
        , show (List.map5 (\a b c d e -> a + b + c + d + e) [ 1, 2 ] [ 10, 20 ] [ 100, 200 ] [ 1000, 2000 ] [ 10000 ])
        ]
"#,
    );
}

#[test]
fn lists_keep_their_representation_across_kernels() {
    // Code compiled from Elm reads a `List Int`, `List Float` or `List Char` in
    // its unboxed form; the kernels are written against the boxed one. Each
    // definition in the fixture takes such a list through a kernel — stored,
    // built inside a tuple or a `Maybe`, decoded, returned by a kernel that was
    // passed as a function — and then takes it apart with a pattern, which
    // traps if the list came back in the wrong form. A third of them did.
    assert_str_prog("list_boundary", include_str!("fixtures/ListBoundary.elm"));
}

#[test]
fn dicts_and_sets_are_worked_on_as_trees() {
    // wasm-gc keeps a Dict or a Set as a tree, and used to turn it into a
    // list of pairs and back for most of what is asked of one: `update`
    // through a kernel that read only the first chunk of that list (wrong
    // past a handful of keys), `size` by building the list, `intersect` by
    // walking one list for every element of the other. The fixture asks
    // everything `Dict` and `Set` have of collections of several hundred
    // keys, and a few things of thirty thousand.
    let out = str_prog("dict_set", include_str!("fixtures/DictSet.elm"), true);
    assert_eq!(out.lines().count(), 48);
    assert!(out.contains("\n19: 166090\n"), "{out}");
}

#[test]
fn arrays_are_persistent_vectors() {
    // An Array on wasm-gc was one backing copied whole by every `set`. It is
    // a trie of 32-way nodes and a tail now. The fixture builds arrays by
    // `push` and by `fromList` at every length where the shape changes (32,
    // 33, 1024, 1056, 1057, 32800), reads and writes each index, compares the
    // two ways of building with `==`, and runs a sieve whose writes would not
    // finish if one still cost the length of the array.
    let out = str_prog("arrays", include_str!("fixtures/Arrays.elm"), true);
    assert_eq!(out.lines().count(), 45);
    assert!(out.contains("\n43: 6057\n"), "{out}");
}

#[test]
fn a_pair_made_to_be_matched_is_not_made() {
    // `case ( a, b ) of`: native code matches each part where it is. With
    // patterns inside patterns, a branch that takes anything, three parts, a
    // branch that names the whole pair (which then has to exist), parts that
    // are calls, and tuples that do exist read item by item.
    assert_str_prog(
        "case_of_pair",
        r#"module Test exposing (main)


type Shape
    = Circle Float
    | Rect Float Float
    | Dot


both : Maybe Int -> Maybe Int -> String
both a b =
    case ( a, b ) of
        ( Just x, Just y ) ->
            String.fromInt (x + y)

        ( Just x, Nothing ) ->
            "left " ++ String.fromInt x

        ( Nothing, Just y ) ->
            "right " ++ String.fromInt y

        _ ->
            "neither"


fizz : Int -> String
fizz n =
    case ( modBy 3 n, modBy 5 n ) of
        ( 0, 0 ) ->
            "fizzbuzz"

        ( 0, _ ) ->
            "fizz"

        ( _, 0 ) ->
            "buzz"

        ( r, _ ) ->
            String.fromInt (n * 10 + r)


three : Int -> Shape -> List Int -> String
three n shape items =
    case ( n, shape, items ) of
        ( 0, _, [] ) ->
            "nothing"

        ( _, Circle r, first :: _ ) ->
            "circle " ++ String.fromFloat r ++ " " ++ String.fromInt first

        ( k, Rect w h, [ only ] ) ->
            "rect " ++ String.fromFloat (w * h) ++ " " ++ String.fromInt (k + only)

        ( k, Dot, _ ) ->
            "dot " ++ String.fromInt k

        _ ->
            "other"


whole : Int -> Int -> String
whole a b =
    case ( a, b ) of
        ( 0, _ ) ->
            "zero"

        pair ->
            String.fromInt (Tuple.first pair) ++ "/" ++ String.fromInt (Tuple.second pair)


named : Int -> Int -> String
named a b =
    case ( a + 1, b * 2 ) of
        (( 1, _ ) as pair) ->
            "one " ++ Debug.toString pair

        ( x, y ) ->
            String.fromInt (x - y)


split : Int -> ( Int, ( String, Bool ) )
split n =
    ( n // 2, ( String.fromInt n, modBy 2 n == 0 ) )


viaFunction : Int -> String
viaFunction n =
    case split n of
        ( 0, ( text, _ ) ) ->
            "small " ++ text

        ( half, ( text, True ) ) ->
            "even " ++ text ++ " " ++ String.fromInt half

        ( half, ( _, False ) ) ->
            "odd " ++ String.fromInt half


count : Int -> Int -> Int -> Int
count i a acc =
    if i <= 0 then
        acc

    else
        case ( modBy 2 i, modBy 3 a ) of
            ( 0, 0 ) ->
                count (i - 1) (a + 1) (acc + 1)

            ( 1, k ) ->
                count (i - 1) (a + k) (acc + 2)

            _ ->
                count (i - 1) (a + 2) acc


main : String
main =
    let
        ( q, r ) =
            ( 17 // 5, modBy 5 17 )

        ( a, b, c ) =
            ( "x", 2, [ 3.5 ] )
    in
    String.join "\n"
        [ String.join "," [ both (Just 1) (Just 2), both (Just 1) Nothing, both Nothing (Just 2), both Nothing Nothing ]
        , String.join "," (List.map fizz [ 15, 9, 10, 7 ])
        , String.join "," [ three 0 Dot [], three 1 (Circle 1.5) [ 4, 5 ], three 2 (Rect 2 3) [ 7 ], three 3 Dot [ 1 ], three 4 (Rect 1 1) [], three 0 (Circle 2) [] ]
        , whole 0 5 ++ " " ++ whole 3 4
        , named 0 3 ++ " " ++ named 4 3
        , String.join "," (List.map viaFunction [ 1, 6, 7 ])
        , String.fromInt (count 1000 0 0)
        , String.fromInt q ++ " " ++ String.fromInt r ++ " " ++ a ++ String.fromInt b ++ Debug.toString c
        ]
"#,
    );
}

#[test]
fn record_fields_have_their_places() {
    // Native code lays a record's fields out in order of name and reads a
    // field of a record whose whole type is known straight from its place.
    // So: one type written with its fields in several orders, and made by
    // its alias's constructor (which takes them in the order declared); a
    // function over any record with a field, given records of several
    // shapes; updates of one field and of several, through such a function
    // too; an accessor, a record pattern, a record in a record.
    assert_str_prog(
        "record_field_places",
        r#"module Test exposing (main)


type alias Shape =
    { zeta : Int, name : String, alpha : Float, mid : Bool, beta : List Int }


type alias Wide =
    { h : Int, a : Int, g : Int, b : Int, f : Int, c : Int, e : Int, d : Int, i : Int, j : Int }


type alias Outer =
    { inner : Shape, count : Int, tag : String }


written : Shape
written =
    { name = "w", beta = [ 1, 2 ], zeta = 26, alpha = 1.5, mid = True }


sorted : Shape
sorted =
    { alpha = 2.5, beta = [ 3 ], mid = False, name = "s", zeta = 52 }


built : Shape
built =
    Shape 78 "b" 3.5 True [ 4, 5, 6 ]


show : Shape -> String
show s =
    s.name ++ " " ++ String.fromInt s.zeta ++ " " ++ String.fromFloat s.alpha ++ " " ++ (if s.mid then "T" else "F") ++ " " ++ String.fromInt (List.sum s.beta)


nameOf : { r | name : String } -> String
nameOf r =
    r.name ++ "!"


rename : String -> { r | name : String } -> { r | name : String }
rename to r =
    { r | name = to ++ r.name }


bump : Shape -> Shape
bump s =
    { s | zeta = s.zeta + 1, alpha = s.alpha * 2, beta = s.zeta :: s.beta }


wide : Int -> Wide
wide n =
    { a = n, b = n + 1, c = n + 2, d = n + 3, e = n + 4, f = n + 5, g = n + 6, h = n + 7, i = n + 8, j = n + 9 }


mix : Wide -> Int
mix w =
    w.a + 2 * w.b + 3 * w.c + 4 * w.d + 5 * w.e + 6 * w.f + 7 * w.g + 8 * w.h + 9 * w.i + 10 * w.j


turn : Wide -> Wide
turn w =
    { w | a = w.j, j = w.a, e = w.e * 2 }


spin : Int -> Wide -> Wide
spin n w =
    if n <= 0 then
        w

    else
        spin (n - 1) (turn w)


sumXY : { x : Int, y : Int } -> Int
sumXY { x, y } =
    x * 10 + y


deep : Outer -> Outer
deep o =
    let
        inner =
            o.inner
    in
    { o | inner = { inner | name = inner.name ++ o.tag, zeta = inner.zeta + o.count }, count = o.count + 1 }


main : String
main =
    let
        outer =
            deep (deep { tag = "+", inner = written, count = 3 })
    in
    String.join "\n"
        [ show written
        , show sorted
        , show built
        , String.join "," (List.map nameOf [ written, sorted, built ])
        , nameOf { name = "only" } ++ nameOf { name = "two", age = 3 } ++ nameOf { zzz = 1, name = "three", aaa = 2 }
        , show (rename "re" written) ++ " | " ++ (rename "x" { name = "y", aaa = 1 }).name
        , show (bump built) ++ " | " ++ show (bump (bump sorted))
        , String.join "," (List.map (.zeta >> String.fromInt) [ written, sorted, built ])
        , String.join "," (List.map .name [ written, sorted, built ])
        , String.fromInt (mix (wide 1)) ++ " " ++ String.fromInt (mix (spin 7 (wide 1))) ++ " " ++ String.fromInt (spin 2 (wide 5)).e
        , String.fromInt (sumXY { y = 2, x = 1 }) ++ " " ++ String.fromInt (sumXY { x = 3, y = 4 })
        , show outer.inner ++ " " ++ String.fromInt outer.count ++ " " ++ outer.tag
        , Debug.toString written
        , Debug.toString (wide 0)
        , if written == { written | name = "w" } then "same" else "different"
        , if sorted == { zeta = 52, name = "s", mid = False, beta = [ 3 ], alpha = 2.5 } then "same" else "different"
        ]
"#,
    );
}

#[test]
fn floats_held_as_doubles() {
    // Native code does arithmetic the checker typed as Float on doubles, and
    // holds a Float parameter or `let` that takes part in it as one: a loop
    // over Floats never makes a value word. Here is what could go wrong with
    // that. A Float written without a point is held as an Int; a NaN, an
    // infinity, -0 and a very large or very small magnitude are allocated; a
    // Float held as a double is also stored, captured, compared and printed.
    assert_str_prog(
        "floats_as_doubles",
        r#"module Test exposing (main)


type alias Body =
    { x : Float, v : Float, mass : Float }


step : Float -> Body -> Body
step dt body =
    let
        a =
            -9.81 * body.mass / (body.mass + 1)

        v =
            body.v + a * dt
    in
    { body | x = body.x + v * dt, v = v }


run : Int -> Float -> Body -> Body
run n dt body =
    if n <= 0 then
        body

    else
        run (n - 1) dt (step dt body)


sumTo : Float -> Float -> Float -> Float
sumTo acc x limit =
    if x > limit then
        acc

    else
        sumTo (acc + x * x) (x + 0.5) limit


grow : Int -> Float -> Float
grow n x =
    if n <= 0 then
        x

    else
        grow (n - 1) (x * 1.0e30)


shrink : Int -> Float -> Float
shrink n x =
    if n <= 0 then
        x

    else
        shrink (n - 1) (x / 1.0e30)


keep : Int -> Float -> List Float -> List Float
keep n x acc =
    if n <= 0 then
        acc

    else
        keep (n - 1) (x * -2) (x :: acc)


mean : Float -> Float -> Float
mean a b =
    let
        total =
            a + b

        half =
            total / 2
    in
    if half == total then
        half

    else
        half + (total - total)


whole : Float
whole =
    3


scale : Float -> (Float -> Float)
scale k =
    let
        twice =
            k * 2
    in
    \x -> x * twice + k


compareAll : Float -> Float -> String
compareAll a b =
    String.join " "
        [ if a < b then "lt" else "-"
        , if a <= b then "le" else "-"
        , if a > b then "gt" else "-"
        , if a >= b then "ge" else "-"
        , if a == b then "eq" else "-"
        , if a /= b then "ne" else "-"
        ]


negate2 : Float -> Float
negate2 x =
    -x


count : Int -> Float
count n =
    toFloat n * 0.25 + toFloat (n // 3)


polar : Float -> Float -> ( Float, Float )
polar r t =
    let
        x =
            r * cos t

        y =
            r * sin t
    in
    ( x - y + x * y, x )


main : String
main =
    let
        nan =
            0 / 0

        inf =
            1 / 0

        body =
            run 50 0.01 { x = 0, v = 0, mass = 2 }

        ( p, q ) =
            polar 2 0
    in
    String.join "\n"
        [ String.fromFloat body.x ++ " " ++ String.fromFloat body.v ++ " " ++ String.fromFloat body.mass
        , String.fromFloat (sumTo 0 0 10)
        , String.fromFloat (sumTo 0 1 0)
        , String.fromFloat (grow 3 1.5) ++ " " ++ String.fromFloat (grow 12 1.5) ++ " " ++ String.fromFloat (grow 12 -1.5)
        , String.fromFloat (shrink 3 1.5) ++ " " ++ String.fromFloat (shrink 12 1.5)
        , String.join "," (List.map String.fromFloat (keep 5 0.1 []))
        , String.join "," (List.map String.fromFloat (keep 3 inf []))
        , String.fromFloat (mean 1 2) ++ " " ++ String.fromFloat (mean inf 1) ++ " " ++ String.fromFloat (mean 0 0)
        , String.fromFloat (whole + 1) ++ " " ++ String.fromFloat (whole / 2) ++ " " ++ String.fromFloat (whole * whole - whole)
        , String.fromFloat (scale 1.5 2) ++ " " ++ String.fromFloat (scale whole whole)
        , compareAll 1 2 ++ " | " ++ compareAll 2 2 ++ " | " ++ compareAll whole 2.5
        , compareAll nan 1 ++ " | " ++ compareAll nan nan ++ " | " ++ compareAll inf inf ++ " | " ++ compareAll -inf inf
        , compareAll 0 (negate2 0) ++ " | " ++ compareAll (negate2 0) (0 * -1)
        , String.fromFloat (negate2 2.5) ++ " " ++ String.fromFloat (negate2 whole) ++ " " ++ String.fromFloat (1 / negate2 0) ++ " " ++ String.fromFloat (negate2 nan)
        , String.fromFloat (count 7) ++ " " ++ String.fromFloat (count -7) ++ " " ++ String.fromFloat (toFloat 9007199254740993 + 1)
        , String.fromFloat p ++ " " ++ String.fromFloat q
        , String.fromFloat (List.foldl (\x acc -> acc + x * 0.5) 0 [ 1, 2, 3.5 ])
        , String.fromFloat (List.sum (List.map (\x -> x / 4 - 1) [ 4, 8, whole ]))
        , Debug.toString ( whole, whole + 0.5, [ nan, inf, negate2 0 ] )
        , String.fromInt (round (sumTo 0 0 3)) ++ " " ++ String.fromInt (floor (whole / 2)) ++ " " ++ String.fromInt (truncate (negate2 2.7))
        ]
"#,
    );
}

#[test]
fn records_are_their_names_and_their_values() {
    // In native code a record is how many fields it has, one array of their
    // names that every record of its shape points to, and their values in
    // order of name; generated code makes one, copies one with some fields
    // new, and reads a field from its place when the type says what the
    // record's fields are. So: records written in every order of field, of
    // none, one, five, six and twenty fields; updates of one field and of
    // several, of the first and the last; reads through a type that names
    // the fields, through one that names only some, through an accessor
    // function and through a pattern; a record the runtime makes (a URL)
    // read and updated the same ways; equality of records made
    // in different places; and `Debug.toString` of all of it. What is found
    // out about a record (that it is of its shape, what a field of it is)
    // is kept for the code that follows and no other: so records read in
    // one arm of an `if` and after it, in a loop that makes a new one each
    // turn, in the branches of a `case`, and on either side of `&&`.
    assert_str_prog(
        "records_shapes",
        r##"module Test exposing (main)

import Url


type alias Vec =
    { x : Float, y : Float }


type alias Particle =
    { pos : Vec, vel : Vec, mass : Float, bounces : Int, alive : Bool }


type alias Wide =
    { a : Int, b : Int, c : Int, d : Int, e : Int, f : Int, g : Int, h : Int, i : Int, j : Int, k : Int, l : Int, m : Int, n : Int, o : Int, p : Int, q : Int, r : Int, s : Int, t : Int }


wide : Int -> Wide
wide z =
    { t = z + 19, a = z, s = z + 18, b = z + 1, r = z + 17, c = z + 2, q = z + 16, d = z + 3, p = z + 15, e = z + 4, o = z + 14, f = z + 5, n = z + 13, g = z + 6, m = z + 12, h = z + 7, l = z + 11, i = z + 8, k = z + 10, j = z + 9 }


sumWide : Wide -> Int
sumWide w =
    w.a + 2 * w.b + 3 * w.c + w.d + w.e + w.f + w.g + w.h + w.i + w.j + w.k + w.l + w.m + w.n + w.o + w.p + w.q + w.r + 5 * w.s + 7 * w.t


start : Int -> Particle
start i =
    { alive = True
    , pos = { y = toFloat (modBy 37 i), x = toFloat (modBy 100 i) }
    , bounces = 0
    , vel = { x = toFloat (modBy 7 i) - 3, y = toFloat (modBy 5 i) - 2 }
    , mass = 1 + toFloat (modBy 3 i)
    }


add : Vec -> Vec -> Vec
add a b =
    { x = a.x + b.x, y = a.y + b.y }


scale : Float -> Vec -> Vec
scale k v =
    { x = v.x * k, y = v.y * k }


step : Particle -> Particle
step p =
    let
        moved =
            { p | pos = add p.pos (scale 0.5 p.vel) }

        vel =
            moved.vel
    in
    if moved.pos.x < 0 || moved.pos.x > 100 then
        { moved | vel = { vel | x = negate vel.x }, bounces = moved.bounces + 1 }

    else if moved.pos.y < 0 || moved.pos.y > 100 then
        { moved | vel = { vel | y = negate vel.y }, bounces = moved.bounces + 1 }

    else if moved.bounces > 3 then
        { moved | alive = False }

    else
        { moved | vel = { vel | y = vel.y - 0.25 / moved.mass } }


run : Int -> Particle -> Particle
run steps p =
    if steps <= 0 || not p.alive then
        p

    else
        run (steps - 1) (step p)


named : { r | name : String } -> String
named thing =
    thing.name ++ "!"


renamed : String -> { r | name : String } -> { r | name : String }
renamed to thing =
    { thing | name = to ++ thing.name }


older : { r | age : Int, name : String } -> { r | age : Int, name : String }
older who =
    { who | age = who.age + 1, name = who.name ++ "+" }


describe : { name : String, age : Int } -> String
describe { name, age } =
    name ++ "/" ++ String.fromInt age


type alias Pair =
    { x : Int, y : Int }


pick : Bool -> Pair -> Pair -> Int
pick flag a b =
    let
        chosen =
            if flag then
                a

            else
                b
    in
    (if flag then
        a.x

     else
        b.y
    )
        + chosen.x * 10
        + a.y * 100
        + b.x * 1000
        + chosen.y * 10000


walk : Int -> Pair -> Int -> Int
walk n r acc =
    if n <= 0 then
        acc + r.x

    else if modBy 3 n == 0 && r.y > 2 then
        walk (n - 1) { r | y = r.x - r.y } (acc + r.y)

    else
        walk (n - 1) { r | x = r.x + r.y, y = n } (acc + r.y * 2)


viaCase : Maybe Pair -> Pair -> Int
viaCase maybe d =
    case maybe of
        Just r ->
            r.x + d.y * 10 + (if r.y > d.x || r.x > 3 then r.y else d.x) * 100

        Nothing ->
            d.x + (if d.y > 0 && d.x > 3 then d.y else d.x) * 10


urlBits : Bool -> Url.Url -> String
urlBits flag url =
    (if flag then
        url.host

     else
        ""
    )
        ++ url.path
        ++ (if String.isEmpty url.host && flag then
                "?"

            else
                url.host
           )
        ++ Maybe.withDefault "-" url.query


ints : List Int -> String
ints items =
    String.join "," (List.map String.fromInt items)


terms : List (() -> String)
terms =
    [ \_ -> Debug.toString (start 7) ++ " " ++ Debug.toString { b = 1, a = "x", c = [ { z = 1, y = 2 } ] } ++ " " ++ Debug.toString {}
    , \_ -> Debug.toString (List.map (\n -> run n (start 131)) [ 0, 1, 2, 10, 60, 300 ])
    , \_ -> Debug.toString (List.map (\i -> (run 200 (start i)).bounces) (List.range 1 12)) ++ " " ++ Debug.toString (List.map (\i -> round (run 50 (start i)).pos.x) (List.range 1 12))
    , \_ -> ints [ sumWide (wide 0), sumWide (wide 100), (wide 3).a, (wide 3).j, (wide 3).t ] ++ " " ++ Debug.toString (wide 1)
    , \_ ->
        let
            w =
                wide 10

            changed =
                { w | a = -1, t = -2, k = -3 }

            again =
                { changed | b = 0 }
        in
        ints [ sumWide changed, sumWide again, changed.a, changed.k, changed.t, again.b, again.c, w.a, w.t ] ++ " " ++ Debug.toString (again == changed) ++ Debug.toString ({ again | b = 11 } == changed)
    , \_ -> String.join " " [ named { name = "a" }, named { name = "b", age = 3 }, named { zebra = 1, name = "c", apple = 2 }, named (renamed "re" { name = "d", id = 9 }), Debug.toString (renamed "x" { name = "y" }), Debug.toString (renamed "x" { aa = 1, name = "y", zz = 2 }) ]
    , \_ -> Debug.toString (older { name = "n", age = 1 }) ++ Debug.toString (older { name = "n", age = 1, extra = [ 1.5 ] }) ++ describe (older { age = 41, name = "m" }) ++ " " ++ String.join "," (List.map .name [ { name = "p", age = 1 }, { age = 2, name = "q" } ]) ++ " " ++ ints (List.map .age [ { name = "p", age = 1 }, older { age = 2, name = "q" } ])
    , \_ -> Debug.toString [ { x = 1, y = 2 } == { y = 2, x = 1 }, { x = 1, y = 2 } == { x = 1, y = 3 }, start 3 == start 3, start 3 == start 4, step (start 3) == step (start 3), { p = { q = [ 1 ] } } == { p = { q = [ 1 ] } }, {} == {} ]
    , \_ -> ints [ pick True { x = 1, y = 2 } { x = 3, y = 4 }, pick False { x = 1, y = 2 } { x = 3, y = 4 }, walk 10 { x = 1, y = 1 } 0, walk 31 { y = 5, x = 2 } 7, viaCase (Just { x = 1, y = 2 }) { x = 3, y = 4 }, viaCase (Just { x = 5, y = 0 }) { x = 3, y = 4 }, viaCase Nothing { x = 3, y = 4 }, viaCase Nothing { x = 5, y = 6 } ]
    , \_ -> String.join " " (List.filterMap (Maybe.map (\url -> urlBits True url ++ "|" ++ urlBits False url ++ "|" ++ urlBits True { url | host = "" })) [ Url.fromString "http://a.b/c?d", Url.fromString "https://e/f", Url.fromString "nope" ])
    , \_ ->
        case Url.fromString "https://example.com:8042/over/there?name=ferret#nose" of
            Just url ->
                String.join " " [ url.host, url.path, Debug.toString url.port_, Debug.toString url.query, Debug.toString url.fragment, Url.toString { url | path = "/here", query = Nothing }, named { name = url.host }, Debug.toString (url == url), Debug.toString ({ url | host = "h" } == url), Debug.toString { host = url.host, path = url.path, port_ = url.port_, query = url.query, fragment = url.fragment } ]

            Nothing ->
                "no url"
    , \_ ->
        let
            make n =
                { id = n, tags = List.repeat n "t", inner = { id = n * 2, on = modBy 2 n == 0 } }

            all =
                List.map make (List.range 0 400)

            bumped =
                List.map (\r -> { r | inner = let i = r.inner in { i | id = i.id + r.id } }) all
        in
        ints [ List.sum (List.map (\r -> r.inner.id) bumped), List.length (List.filter (\r -> r.inner.on) bumped), List.sum (List.map (\r -> List.length r.tags) all) ]
    ]


main : String
main =
    String.join "\n" (List.map (\term -> term ()) terms)
"##,
    );
}

#[test]
fn lists_are_searched_without_asking_each_time() {
    // The native kernels that ask a question of a list (`member`, `any`,
    // `all`, `maximum`, `minimum`) and those that call a function on each
    // element (`map`, `filter`, `filterMap`, `foldl`) find out what the
    // function is once, read a chunk's elements where they are, and compare
    // Ints as the words they are. So: lists of one chunk and of several, of
    // Ints, of Floats, of whole numbers that are Floats, of strings, of
    // lists and of records; functions that captured nothing, one thing, four
    // and five, that are kernel functions, that are given fewer arguments
    // than they take and answer a function, and that allocate.
    assert_str_prog(
        "list_search",
        r##"module Test exposing (main)


chunked : List Int
chunked =
    List.concat [ [ 5, 3 ], [], List.foldl (::) [] (List.range 1 6), List.range 40 44 ] ++ [ -7 ] ++ List.drop 2 (List.range 1 5)


halves : List Float
halves =
    List.map (\n -> toFloat n / 2) (List.range 0 9)


between : Int -> Int -> Int -> Bool
between lo hi x =
    lo <= x && x <= hi


within : Int -> Int -> Int -> Int -> Int -> Bool
within a b c d x =
    a + b <= x && x <= c + d


within5 : Int -> Int -> Int -> Int -> Int -> Int -> Bool
within5 a b c d e x =
    a + b + e <= x && x <= c + d + e


add3 : Int -> Int -> Int -> Int
add3 a b c =
    a + b + c


weigh : Int -> Int -> Int -> Int -> Int
weigh a b x acc =
    acc * a + x * b


bools : List Bool -> String
bools flags =
    String.join "" (List.map (\flag -> if flag then "T" else "F") flags)


ints : List Int -> String
ints items =
    String.join "," (List.map String.fromInt items)


floats : List Float -> String
floats items =
    String.join "," (List.map String.fromFloat items)


terms : List (() -> String)
terms =
    [ \_ -> bools (List.map (\n -> List.member n chunked) [ 5, 3, 1, 6, 44, -7, 0, 45, 4, 2 ]) ++ " " ++ bools [ List.member 1 [], List.member 1 [ 1 ], List.member 2 [ 1 ] ]
    , \_ -> bools [ List.member 2 halves, List.member 2.5 halves, List.member 5 halves, List.member 0 halves, List.member 3 [ 1.5, 3, 4.5 ], List.member 3.0 [ 1, 2, 3 ], List.member (0 / 0) [ 0 / 0 ], List.member (1 / 0) [ 1, 1 / 0 ] ]
    , \_ -> bools [ List.member "b" [ "a", "b" ], List.member "c" [ "a", "b" ], List.member [ 1, 2 ] [ [ 1 ], [ 1, 2 ] ], List.member { x = 1 } [ { x = 2 }, { x = 1 } ], List.member ( 1, "a" ) [ ( 1, "b" ) ], List.member 'x' (String.toList "xyz"), List.member (Just 3) [ Nothing, Just 3 ] ]
    , \_ -> Debug.toString [ List.maximum chunked, List.minimum chunked, List.maximum [], List.minimum [ 9 ], List.maximum [ 3, 3, 3 ], List.maximum (List.range -5 -1), List.minimum (List.range -5 -1) ]
    , \_ -> Debug.toString [ List.maximum halves, List.minimum halves, List.maximum [ 1, 2.5, 2 ], List.minimum [ 3, 2.5, 4 ], List.maximum [ 2.5, 3 ], List.minimum [ -0.5, -1 ] ] ++ Debug.toString [ List.maximum [ "b", "abc", "c" ], List.minimum [ "b", "abc", "c" ] ] ++ Debug.toString (List.maximum [ ( 1, 'a' ), ( 1, 'b' ), ( 0, 'z' ) ]) ++ Debug.toString (List.minimum [ [ 2 ], [ 1, 9 ], [ 1 ] ])
    , \_ -> bools [ List.any (\x -> x > 43) chunked, List.any (\x -> x > 44) chunked, List.all (\x -> x > -8) chunked, List.all (\x -> x > -7) chunked, List.any (\x -> x == 0) [], List.all (\x -> x == 0) [], List.any (between 41 42) chunked, List.all (between -7 44) chunked, List.all (between -6 44) chunked ]
    , \_ -> bools [ List.any (within 20 20 1 40) chunked, List.any (within 20 30 1 40) chunked, List.all (within -3 -4 22 22) chunked, List.any (within5 10 10 1 20 20) chunked, List.all (within5 -1 -2 20 20 -4) chunked, List.any (within5 0 0 0 0 100) chunked ]
    , \_ -> bools [ List.any Char.isDigit (String.toList "ab1"), List.all Char.isDigit (String.toList "ab1"), List.any String.isEmpty [ "a", "" ], List.all (String.contains "a") [ "ab", "ba" ], List.any not [ True, True ], List.all identity [ True, False ] ]
    , \_ -> ints (List.filter (\x -> modBy 2 x == 0) chunked) ++ " " ++ ints (List.filter (between 2 5) chunked) ++ " " ++ ints (List.filter (within5 1 1 1 1 40) chunked) ++ " " ++ floats (List.filter (\x -> x > 3) halves) ++ " " ++ String.join "" (List.filter (String.startsWith "a") [ "ab", "ba", "a" ]) ++ ints (List.filter (always False) chunked)
    , \_ -> ints (List.map (add3 1 2) chunked) ++ " " ++ ints (List.map (\f -> f 10) (List.map (add3 1) [ 1, 2 ])) ++ " " ++ ints (List.map (\f -> f 1 1) (List.map add3 [ 5, 6 ])) ++ " " ++ String.join "," (List.map String.fromInt chunked) ++ " " ++ ints (List.map String.length (List.map (String.repeat 3) [ "ab", "" ]))
    , \_ -> ints (List.filterMap (\x -> if x > 4 then Just (x * 2) else Nothing) chunked) ++ " " ++ ints (List.filterMap String.toInt [ "1", "x", "22" ]) ++ " " ++ ints (List.filterMap List.head [ [], [ 3 ], [ 4, 5 ] ])
    , \_ -> ints [ List.foldl (+) 0 chunked, List.foldl (weigh 3 2) 1 [ 1, 2, 3 ], List.foldl (\x acc -> acc * 2 + x) 0 [ 1, 0, 1, 1 ], List.foldl max 0 chunked, List.length (List.foldl (::) [] chunked), List.foldl (\x acc -> acc + String.length x) 0 [ "ab", "c" ] ] ++ " " ++ ints (List.foldl (\x acc -> x :: List.map (\y -> y + x) acc) [] [ 1, 2, 3 ])
    , \_ ->
        let
            big =
                List.range 1 3000

            lists =
                List.map (\n -> List.range n (n + 3)) (List.range 1 300)
        in
        ints [ List.length (List.filter (\x -> List.member x [ 7, 77, 777, 2999, 3001 ]) big), List.length (List.filter (List.any (\x -> modBy 97 x == 0)) lists), List.length (List.filter (List.all (\x -> modBy 5 x /= 0)) lists), List.sum (List.filterMap List.maximum lists), List.sum (List.map (\xs -> String.length (String.join "" (List.map String.fromInt xs))) lists) ]
    ]


main : String
main =
    String.join "\n" (List.map (\term -> term ()) terms)
"##,
    );
}

#[test]
fn loops_of_numbers_keep_them_as_numbers() {
    // Native code holds a loop's numbers as what they are: a top-level
    // number written out is that number where it is used; a parameter that
    // is an Int every time round if it is the first time is asked what it is
    // once, where the loop is entered; a function of Floats is entered on
    // doubles by a call that names it, and on value words by one that has it
    // as a value; and a loop's new Floats are finished together, each made
    // of the old ones. So: every one of those, with Floats that are not
    // their own value word (an infinity, a NaN, a zero with a sign, a
    // number written without a point) among what goes in and comes out.
    assert_str_prog(
        "number_loops",
        r##"module Test exposing (main)


limit : Int
limit =
    100


low : Int
low =
    -3


scale : Float
scale =
    2.5


dip : Float
dip =
    -0.5


whole : Float
whole =
    4


mark : Char
mark =
    '#'


twice : Int
twice =
    limit * 2


count : Int -> Int -> Int
count n acc =
    if n >= limit then
        acc

    else
        count (n + 1) (acc + n)


between : Int -> Int -> Int -> Int
between from to acc =
    if from > to then
        acc

    else
        between (from + 1) to (acc + from * from - low)


collatz : Int -> Int -> Int
collatz n steps =
    if n == 1 then
        steps

    else if modBy 2 n == 0 then
        collatz (n // 2) (steps + 1)

    else
        collatz (3 * n + 1) (steps + 1)


fib : Int -> Int -> Int -> Int
fib a b n =
    if n <= 0 then
        a

    else
        fib b (a + b) (n - 1)


digits : Int -> Int -> String -> String
digits n base acc =
    if n < base then
        String.fromInt n ++ acc

    else
        digits (n // base) base (String.fromInt (modBy base n) ++ acc)


halves : Int -> Int -> Float -> Float
halves n size acc =
    if n >= size then
        acc

    else
        halves (n + 1) size (acc + toFloat n / toFloat size)


triangle : Int -> Int -> Int -> List Int -> List Int
triangle n step size acc =
    if n > size then
        List.reverse acc

    else
        triangle (n + step) (step + 1) size (n * 2 - step :: acc)


iter : Float -> Float -> Float -> Float -> Int -> Int
iter zr zi cr ci n =
    if n >= limit then
        1

    else if zr * zr + zi * zi > whole then
        0

    else
        iter (zr * zr - zi * zi + cr) (2.0 * zr * zi + ci) cr ci (n + 1)


row : Int -> Int -> Int -> Int -> Int
row size y x acc =
    if x >= size then
        acc

    else
        let
            cr =
                (toFloat x / toFloat size) * 3.0 - 2.0

            ci =
                (toFloat y / toFloat size) * 3.0 - 1.5
        in
        row size y (x + 1) (acc + iter 0.0 0.0 cr ci 0)


grid : Int -> Int -> Int -> Int
grid size y acc =
    if y >= size then
        acc

    else
        grid size (y + 1) (row size y 0 acc)


hyp : Float -> Float -> Float
hyp a b =
    sqrt (a * a + b * b)


label : Float -> String -> Int -> Float -> String
label a name n b =
    name ++ String.fromInt n ++ "=" ++ String.fromFloat (a * scale + b / 2 + dip)


power : Float -> Int -> Float
power x n =
    if n == 0 then
        1

    else
        x * power x (n - 1)


fibf : Float -> Float -> Int -> Float
fibf a b n =
    if n == 0 then
        a

    else
        fibf b (a + b) (n - 1)


turn : Float -> Float -> Int -> ( Float, Float )
turn x y n =
    if n == 0 then
        ( x, y )

    else
        turn (x * 0.6 - y * 0.8) (x * 0.8 + y * 0.6) (n - 1)


flip : Float -> Float -> Int -> Float
flip x y n =
    if n == 0 then
        x / y

    else
        flip -y (x / 2) (n - 1)


newton : Float -> Float -> Int -> Float
newton square x n =
    if n == 0 then
        x

    else
        newton square (x - (x * x - square) / (2 * x)) (n - 1)


grow : Float -> Int -> Float
grow x n =
    if n == 0 then
        x

    else
        grow (x * x) (n - 1)


kept : Float -> Float -> Int -> List Float -> List Float
kept x step n acc =
    if n == 0 then
        acc

    else
        kept (x + step) step (n - 1) (x :: acc)


ints : List Int -> String
ints items =
    String.join "," (List.map String.fromInt items)


floats : List Float -> String
floats items =
    String.join "," (List.map String.fromFloat items)


terms : List (() -> String)
terms =
    [ \_ -> ints [ limit, low, twice, limit + low, limit * low, abs low, negate limit ] ++ " " ++ floats [ scale, dip, whole, scale * dip, whole / scale, toFloat limit * dip ] ++ " " ++ String.fromList [ mark, mark ]
    , \_ -> ints [ count 0 0, count 90 7, count 100 7, count 1000 7, count low 0 ]
    , \_ -> ints [ between 1 10 0, between 10 1 5, between low 3 0, between 1 1000 0 ]
    , \_ -> ints (List.map (\n -> collatz n 0) [ 1, 2, 3, 7, 27, 97 ]) ++ " " ++ ints (List.map (fib 0 1) [ 0, 1, 2, 10, 50, 70 ])
    , \_ -> String.join " " [ digits 0 10 "", digits 255 2 "", digits 255 16 "!", digits 123456789 7 "" ]
    , \_ -> floats [ halves 0 4 0, halves 0 1000 0, halves 5 4 1.5, halves 0 3 (0 / 0) ]
    , \_ -> ints (triangle 0 1 40 []) ++ " " ++ ints (triangle 5 -1 6 [])
    , \_ -> ints [ grid 1 0 0, grid 2 0 0, grid 16 0 0, grid 40 0 0, iter 0 0 0 0 0, iter 0 0 2 2 0, iter 0 0 0 0 100, iter (1 / 0) 0 0 0 0, iter (0 / 0) 0 0 0 0 ]
    , \_ -> floats [ hyp 3 4, hyp 0.3 0.4, hyp (1 / 0) 1, hyp (0 / 0) 1, hyp 0 -0.0, hyp 1.0e200 1.0e200, hyp 1.0e-200 0 ]
    , \_ -> floats (List.map2 hyp [ 3, 5, 1.5 ] [ 4, 12, 2 ]) ++ " " ++ floats (List.map (hyp 6) [ 8, 2.5 ]) ++ " " ++ String.fromFloat (8 |> hyp 15)
    , \_ -> String.join " " [ label 1 "a" 2 3, label 0.1 "b" low 0.2, label (1 / 0) "c" 0 1, label 1.0e300 "d" 1 1.0e300, List.foldl (\n acc -> label (toFloat n) acc n 1) "z" [ 1, 2 ] ]
    , \_ -> floats [ power 2 10, power 1.5 3, power 2 1100, power -2 3, power 0.5 1100, power 10 0 ]
    , \_ -> floats [ fibf 0 1 10, fibf 0 1 80, fibf 0.5 0.25 3, fibf 0 1 1500 ] ++ " " ++ Debug.toString [ turn 1 0 1, turn 1 0 4, turn 3 4 25, turn 0 0 3 ]
    , \_ -> floats [ flip 1 2 0, flip 1 2 1, flip 1 2 2, flip 1 2 7, flip 0 1 1, flip 1 0 0, flip 0 0 0 ]
    , \_ -> floats [ newton 2 1 6, newton 9 1 8, newton 2 0 3, newton 0 1 4, grow 2 3, grow 2 11, grow 0.5 11, grow -1 3 ]
    , \_ -> floats (kept 0 0.25 5 []) ++ " " ++ floats (kept 1 (1 / 0) 3 []) ++ " " ++ floats (kept 1.0e308 1.0e308 3 [ dip ])
    ]


main : String
main =
    String.join "\n" (List.map (\term -> term ()) terms)
"##,
    );
}

#[test]
fn lists_are_walked_where_their_elements_are() {
    // Native code walks a list with a cursor that is the address of the
    // element it is at, reading it and stepping on without the runtime, and
    // asks the runtime only for the list a cursor stands for. So: walks over
    // lists of one chunk and of many (consed one at a time onto a shared
    // tail, appended, with chunks of nothing between), patterns that take
    // one element, two and a fixed number, a walk that stops early, one that
    // wants the rest as a list, one that allocates as it goes, two lists
    // walked together, and `abs`, `min` and `max` of Ints and of what is not.
    assert_str_prog(
        "list_cursors",
        r##"module Test exposing (main)


sum : List Int -> Int -> Int
sum xs acc =
    case xs of
        [] ->
            acc

        x :: rest ->
            sum rest (acc + x)


pairs : List Int -> Int -> Int
pairs xs acc =
    case xs of
        a :: b :: rest ->
            pairs rest (acc * 3 + a - b)

        [ a ] ->
            acc * 7 + a

        [] ->
            acc


shape : List Int -> String
shape xs =
    case xs of
        [] ->
            "none"

        [ a ] ->
            "one " ++ String.fromInt a

        [ a, b ] ->
            "two " ++ String.fromInt (a + b)

        [ a, b, c ] ->
            "three " ++ String.fromInt (a + b + c)

        a :: _ :: _ :: rest ->
            "more " ++ String.fromInt a ++ "+" ++ String.fromInt (List.length rest)


safe : Int -> Int -> List Int -> Bool
safe col dist placed =
    case placed of
        [] ->
            True

        q :: rest ->
            q /= col && abs (q - col) /= dist && safe col (dist + 1) rest


queens : Int -> Int -> Int -> List Int -> Int
queens n row col placed =
    if row == n then
        1

    else if col >= n then
        0

    else
        (if safe col 1 placed then
            queens n (row + 1) 0 (col :: placed)

         else
            0
        )
            + queens n row (col + 1) placed


after : Int -> List Int -> List Int
after n xs =
    case xs of
        [] ->
            []

        x :: rest ->
            if x == n then
                rest

            else
                after n rest


labels : List Int -> List String -> List String
labels xs acc =
    case xs of
        [] ->
            List.reverse acc

        x :: rest ->
            labels rest ((String.fromInt x ++ "!") :: acc)


dot : List Int -> List Int -> Int -> Int
dot xs ys acc =
    case ( xs, ys ) of
        ( x :: xrest, y :: yrest ) ->
            dot xrest yrest (acc + x * y)

        _ ->
            acc


doubled : List Int -> List Int
doubled xs =
    case xs of
        [] ->
            []

        x :: rest ->
            (x * 2) :: doubled rest


consed : Int -> List Int
consed n =
    List.foldl (\i acc -> i :: acc) [] (List.range 1 n)


chunked : List Int
chunked =
    List.concat [ [], [ 1, 2 ], [], [], consed 5, List.filter (\x -> x > 100) [ 1, 2 ], [ 9 ] ] ++ [] ++ List.drop 3 (List.range 1 6) ++ List.take 0 [ 1 ]


shared : List (List Int)
shared =
    let
        tail =
            [ 4, 5, 6 ]
    in
    [ 1 :: tail, 2 :: tail, 3 :: 2 :: tail, tail, List.drop 1 tail, 0 :: List.drop 3 tail ]


ints : List Int -> String
ints items =
    String.join "," (List.map String.fromInt items)


floats : List Float -> String
floats items =
    String.join "," (List.map String.fromFloat items)


terms : List (() -> String)
terms =
    [ \_ -> ints [ sum [] 0, sum [ 5 ] 0, sum (List.range 1 100) 0, sum (consed 1000) 0, sum chunked 0, sum (List.range 1 20000) 0 ]
    , \_ -> ints (List.map (\xs -> sum xs 0) shared) ++ " " ++ ints (List.map (\xs -> pairs xs 1) shared)
    , \_ -> ints [ pairs [] 1, pairs [ 4 ] 1, pairs [ 4, 9 ] 1, pairs chunked 1, pairs (consed 9) 1, pairs (consed 10) 1 ]
    , \_ -> String.join "; " (List.map shape [ [], [ 1 ], [ 1, 2 ], [ 1, 2, 3 ], [ 1, 2, 3, 4 ], chunked, consed 3, consed 2 ++ consed 2, List.drop 2 (consed 3) ])
    , \_ -> ints (List.map (\n -> queens n 0 0 []) [ 1, 2, 3, 4, 5, 6, 7 ])
    , \_ -> ints (after 3 (consed 6)) ++ " / " ++ ints (after 9 chunked) ++ " / " ++ ints (after 2 chunked) ++ " / " ++ ints (after 77 chunked) ++ " / " ++ ints (after 1 [ 1 ])
    , \_ -> String.join "" (labels chunked []) ++ " " ++ String.fromInt (List.length (labels (List.range 1 5000) []))
    , \_ -> ints [ dot [ 1, 2, 3 ] [ 4, 5, 6 ] 0, dot chunked (consed 4) 0, dot [] chunked 0, dot (consed 300) (List.range 1 300) 0 ]
    , \_ -> ints (doubled chunked) ++ " " ++ ints [ sum (doubled (List.range 1 3000)) 0, List.length (doubled (consed 2500)) ]
    , \_ -> ints [ abs 5, abs -5, abs 0, min 3 4, min 4 3, min -1 -2, max 3 4, max 4 3, max -1 -2, min 7 7, abs (min -3 (max 2 -9)) ]
    , \_ -> floats [ abs 2.5, abs -2.5, abs -0.5, min 1.5 2.5, max 1.5 2.5, min 2 1.5, max 2 1.5, min 1.5 2, max -1.5 -2, toFloat (abs -3) / 2 ]
    , \_ -> String.join "," [ min "b" "a", max "b" "a", String.fromList [ min 'x' 'y', max 'x' 'y' ], Debug.toString (min ( 1, "b" ) ( 1, "a" )), Debug.toString (max [ 1, 2 ] [ 1, 3 ]) ]
    , \_ -> ints (List.map2 max [ 1, 5, 3 ] [ 4, 2, 3 ]) ++ " " ++ ints (List.map abs [ -1, 2, -3 ]) ++ " " ++ String.fromInt (List.foldl min 99 [ 7, 3, 9 ]) ++ " " ++ floats (List.map2 min [ 1.5, 0 / 0 ] [ 0.5, 1 ])
    ]


main : String
main =
    String.join "\n" (List.map (\term -> term ()) terms)
"##,
    );
}

#[test]
fn function_values_are_called_where_they_can_be() {
    // Native code calls a function value itself where the value is a function
    // nothing was applied to and the call gives it all it takes, makes the
    // closure of a named function given too few arguments without applying
    // anything, and leaves the rest to the runtime. So: function values given
    // exactly what they take, too little and too much, with and without
    // captures, of one argument to six, named, anonymous and from the kernel,
    // in a list, in a record, composed, and defined in terms of each other.
    assert_str_prog(
        "function_values",
        r##"module Test exposing (main)


add3 : Int -> Int -> Int -> Int
add3 a b c =
    a * 100 + b * 10 + c


add6 : Int -> Int -> Int -> Int -> Int -> Int -> Int
add6 a b c d e f =
    ((((a * 10 + b) * 10 + c) * 10 + d) * 10 + e) * 10 + f


curried : Int -> (Int -> Int -> Int)
curried a =
    \b c -> a * 100 + b * 10 + c


adder : Int -> Int -> Int
adder k x =
    x + k


call1 : (Int -> a) -> Int -> a
call1 f x =
    f x


call2 : (Int -> Int -> a) -> Int -> Int -> a
call2 f x y =
    f x y


call3 : (Int -> Int -> Int -> a) -> Int -> Int -> Int -> a
call3 f x y z =
    f x y z


type alias Ops =
    { one : Int -> Int, two : Int -> Int -> Int }


parity : Int -> String
parity n =
    let
        even k =
            if k == 0 then
                "even"

            else
                odd (k - 1)

        odd k =
            if k == 0 then
                "odd"

            else
                even (k - 1)
    in
    call1 even n


ints : List Int -> String
ints items =
    String.join "," (List.map String.fromInt items)


terms : List (() -> String)
terms =
    [ \_ -> ints [ call1 (add3 1 2) 3, call2 (add3 1) 2 3, call3 add3 1 2 3, call1 (call2 add3 1 2) 3, call1 (call1 (call1 add3 1) 2) 3 ]
    , \_ -> ints [ call1 (curried 1) 2 3, call2 curried 1 2 3, call3 curried 1 2 3, call1 curried 1 2 3 ]
    , \_ -> ints [ call3 (add6 1 2 3) 4 5 6, call1 (add6 1 2 3 4 5) 6, call2 (add6 1) 2 3 4 5 6, call3 add6 1 2 3 4 5 6, List.foldl (add6 1 2 3 4) 0 [ 7, 8 ] ]
    , \_ -> ints (List.map (adder 10) [ 1, 2, 3 ]) ++ " " ++ ints (List.map2 adder [ 1, 2 ] [ 10, 20 ]) ++ " " ++ ints (List.map (\f -> f 5) [ adder 1, adder 2 >> adder 3, max 9, min 3 << negate, (+) 1, (\x -> x * x) ])
    , \_ -> ints [ call1 (max 4) 9, call2 max 4 9, call1 negate 4, call2 (+) 4 9, call1 ((-) 4) 9, call2 (\a b -> a - b) 4 9, call1 (String.length << String.fromInt) 12345 ]
    , \_ ->
        let
            ops =
                { one = adder 7, two = \a b -> a * b }

            scale =
                3

            scaled =
                \x -> x * scale
        in
        ints [ ops.one 1, ops.two 6 7, call1 ops.one 2, call2 ops.two 3 4, call1 scaled 5, List.sum (List.map scaled [ 1, 2, 3 ]) ]
    , \_ -> parity 7 ++ " " ++ parity 10 ++ " " ++ String.join "" (List.map (call1 String.fromInt) [ 1, 2, 3 ]) ++ " " ++ call1 String.repeat 2 "xy" ++ call1 (\n -> String.repeat n "ab") 3 ++ " " ++ call2 (\a b -> String.slice a b "abcdef") 1 3 ++ call2 String.slice 1 3 "abcdef"
    , \_ -> ints (List.map (\( f, x ) -> f x) (List.map2 Tuple.pair (List.map adder [ 1, 2, 3 ]) [ 10, 20, 30 ])) ++ " " ++ ints (List.indexedMap (call2 (\i x -> i * x)) [ 5, 6, 7 ])
    ]


main : String
main =
    String.join "\n" (List.map (\term -> term ()) terms)
"##,
    );
}

#[test]
fn strings_are_made_once() {
    // Native code makes a string in one allocation, text with it; looks for a
    // short string a byte at a time; replaces without splitting; hands back
    // the string it was given where nothing changes; and appends a run of
    // `++` in one go. So: each of those with matches at either end, next to
    // each other, overlapping, absent and of more than one byte; runs of `++`
    // of strings short and long, of lists, and nested on either side.
    assert_str_prog(
        "strings_made_once",
        r##"module Test exposing (main)


show : List String -> String
show items =
    "[" ++ String.join "|" items ++ "]"


ints : List Int -> String
ints items =
    show (List.map String.fromInt items)


long : String
long =
    String.repeat 30 "abc"


n : Int
n =
    String.length long


terms : List (() -> String)
terms =
    [ \_ -> show (String.split "," "a,b,,c,") ++ show (String.split "," "") ++ show (String.split "," "abc") ++ show (String.split "," ",")
    , \_ -> show (String.split "ab" "abxabab") ++ show (String.split "aa" "aaaaa") ++ show (String.split "é" "aébéé") ++ show (String.split "" "héj")
    , \_ -> show (String.split "needle-of-some-length" (String.repeat 20 "hay needle-of-some-length stack "))
    , \_ -> String.fromInt (List.length (String.split " " (String.repeat 40 "a b ")))
    , \_ -> String.replace "ab" "c" "abxabab" ++ " " ++ String.replace "ab" "" "ab" ++ " " ++ String.replace "x" "yy" "axbxc" ++ " " ++ String.replace "q" "z" "abc" ++ " " ++ String.replace "" "-" "abc"
    , \_ -> String.replace "aa" "b" "aaaaa" ++ " " ++ String.replace "é" "e" "été" ++ " " ++ String.replace "e" "é" "eve" ++ " " ++ String.replace "abc" "abcabc" "abc" ++ " " ++ String.replace "a" "a" "banana"
    , \_ -> String.fromInt (String.length (String.replace "abc" "x" long)) ++ " " ++ String.fromInt (String.length (String.replace "c" "long enough to grow" long))
    , \_ -> ints (String.indexes "a" "banana") ++ ints (String.indexes "an" "banana") ++ ints (String.indexes "aa" "aaaaa") ++ ints (String.indexes "é" "aébéé") ++ ints (String.indexes "" "abc") ++ ints (String.indexes "x" "")
    , \_ -> ints (String.indices "b" "aébéb")
    , \_ -> show (List.map (\( sub, s ) -> if String.contains sub s then "y" else "n") [ ( "", "" ), ( "", "a" ), ( "a", "" ), ( "abab", "xababx" ), ( "abab", "abaab" ), ( "é", "café" ), ( "c", "é" ), ( "a longer needle", long ++ "a longer needle" ), ( "a longer needle", long ) ])
    , \_ -> show (List.map String.fromInt [ 0, 7, -7, 10, 1000000, -1000000, 2147483647, -2147483648, 9007199254740991, -9007199254740991 ])
    , \_ -> ints (List.map String.length [ "", "a", "é", "日本語", "a😀b", long ])
    , \_ -> show [ String.toUpper "abc xyz 09", String.toLower "ABC XYZ 09", String.toUpper "", String.toUpper "ALREADY", String.toLower (String.toUpper long) ]
    , \_ -> show [ String.trim "  a b  ", String.trim "ab", String.trim "", String.trim "   ", String.trimLeft "  a ", String.trimLeft "a ", String.trimRight " a  ", String.trimRight " a" ]
    , \_ -> show [ String.repeat 0 "ab", String.repeat 1 "ab", String.repeat 3 "ab", String.repeat 3 "", String.repeat -2 "ab", String.repeat 2 "é" ]
    , \_ -> show [ String.join ", " [], String.join ", " [ "a" ], String.join ", " [ "a", "b", "c" ], String.join "" [ "a", "b" ], String.concat [], String.concat [ "a", "", "é", "c" ] ]
    , \_ -> String.fromInt (String.length (String.join long [ long, long, long ])) ++ " " ++ String.fromInt (String.length (String.concat (List.repeat 50 long)))
    , \_ -> "a" ++ "b" ++ "c" ++ " " ++ ("a" ++ "b") ++ "c" ++ " " ++ (("" ++ "") ++ "") ++ "." ++ ("x" ++ "" ++ "y" ++ "" ++ "z")
    , \_ -> "n=" ++ String.fromInt n ++ ", twice " ++ String.fromInt (n * 2) ++ " (" ++ String.repeat 2 "ab" ++ ")"
    , \_ -> String.fromInt (String.length (long ++ "-" ++ long ++ "-" ++ long)) ++ " " ++ String.right 8 ("a" ++ long ++ "b" ++ long ++ "c") ++ " " ++ String.left 5 (long ++ "x" ++ "y")
    , \_ -> String.right 12 (List.foldl (\i acc -> acc ++ String.fromInt i ++ ",") "" (List.range 1 60)) ++ " " ++ String.left 12 (List.foldl (\i acc -> String.fromInt i ++ "," ++ acc) "" (List.range 1 60))
    , \_ -> ints ([ 1 ] ++ [ 2, 3 ] ++ [] ++ [ 4 ]) ++ ints (([] ++ []) ++ [] ++ [ 9 ]) ++ ints ([] ++ [] ++ []) ++ ints (List.range 1 3 ++ List.range 4 6 ++ List.range 7 9)
    , \_ -> show ([ "a" ] ++ String.split "," "b,c" ++ [ "d" ++ "e" ++ "f" ])
    , \_ -> show (String.lines "a\nb\r\nc\rd") ++ show (String.words "  a  b\tc\n") ++ show [ String.dropLeft 2 "héllo", String.dropRight 2 "héllo", String.slice 1 3 "héllo", String.slice -3 -1 "héllo" ]
    ]


main : String
main =
    String.join "\n" (List.map (\term -> term ()) terms)
"##,
    );
}

#[test]
fn json_values_are_value_words() {
    // Native code and WebAssembly hold a JSON value as the Elm value it is
    // (a string, a number, a boolean) or as an array or object of such, read
    // JSON text straight into those, share short strings (WebAssembly: keys)
    // between objects, remember where a `field` decoder found its field,
    // and make an error only when it is the outcome. So: numbers as JSON
    // spells them and as it does not,
    // what is read written back, keys given twice (in small objects and in
    // ones large enough to be indexed), one decoder over objects of several
    // shapes, every combinator succeeding and failing, the errors as text,
    // equality and `Debug.toString` of values.
    assert_str_prog(
        "json_value_words",
        r##"module Test exposing (main)

import Array
import Dict
import Json.Decode as D
import Json.Encode as E


type alias Point =
    { x : Int, y : Int, label : Maybe String }


type Tree
    = Leaf Int
    | Node (List Tree)


tree : D.Decoder Tree
tree =
    D.oneOf
        [ D.map Leaf D.int
        , D.map Node (D.list (D.lazy (\_ -> tree)))
        ]


depth : Tree -> Int
depth t =
    case t of
        Leaf _ ->
            0

        Node kids ->
            1 + List.foldl (\kid acc -> max acc (depth kid)) 0 kids


point : D.Decoder Point
point =
    D.map3 Point (D.field "x" D.int) (D.field "y" D.int) (D.maybe (D.field "label" D.string))


show : (a -> String) -> Result D.Error a -> String
show toString result =
    case result of
        Ok value ->
            toString value

        Err _ ->
            "ERR"


explain : Result D.Error a -> String
explain result =
    case result of
        Ok _ ->
            "ok"

        Err error ->
            D.errorToString error


number : String -> String
number text =
    show String.fromFloat (D.decodeString D.float text)
        ++ "/"
        ++ show String.fromInt (D.decodeString D.int text)
        ++ "/"
        ++ show (E.encode 0) (D.decodeString D.value text)


{-| A whole number no Int holds: what `D.int` makes of one differs by back
end, as an Int itself does past 2^53.
-}
beyond : String -> String
beyond text =
    show String.fromFloat (D.decodeString D.float text)
        ++ "/"
        ++ show (E.encode 0) (D.decodeString D.value text)


again : Int -> String -> String
again indent text =
    show (E.encode indent) (D.decodeString D.value text)


wide : Int -> String
wide n =
    "{" ++ String.join "," (List.map (\i -> "\"k" ++ String.fromInt i ++ "\":" ++ String.fromInt i) (List.range 0 (n - 1)) ++ [ "\"k7\":700", "\"k3\":300" ]) ++ "}"


truth : Bool -> String
truth b =
    if b then
        "T"

    else
        "F"


shapes =
    "[{\"x\":1,\"y\":2},{\"y\":3,\"x\":4,\"label\":\"b\"},{\"label\":null,\"z\":0,\"x\":5,\"y\":6},{\"y\":7,\"label\":\"d\",\"x\":8}]"


made =
    [ E.object [ ( "x", E.int 10 ), ( "y", E.int 20 ) ]
    , E.object [ ( "label", E.string "m" ), ( "y", E.int 30 ), ( "x", E.int 40 ) ]
    ]


showPoint p =
    String.fromInt p.x ++ ":" ++ String.fromInt p.y ++ ":" ++ Maybe.withDefault "-" p.label


value =
    E.object
        [ ( "b", E.int 1 )
        , ( "a", E.list E.string [ "x", "y\n\"z\"" ] )
        , ( "n", E.null )
        , ( "f", E.float 2.5 )
        , ( "t", E.bool True )
        , ( "b", E.int 2 )
        , ( "o", E.object [] )
        , ( "e", E.list identity [] )
        , ( "d", E.dict String.fromInt E.float (Dict.fromList [ ( 30, 0.5 ), ( 4, 1 ) ]) )
        , ( "arr", E.array E.int (Array.fromList [ 3, 2, 1 ]) )
        ]


many =
    E.object (List.map (\i -> ( "key" ++ String.fromInt (modBy 50 i), E.int i )) (List.range 0 59))


terms : List (() -> String)
terms =
    [ \_ -> String.join " " (List.map number [ "0", "-0", "1.5", "1e3", "1E-2", "2.50", "1.0", "-12", "123456789012345", "1234567890123456", "1e-7", "9007199254740993", "1e400", "-1e400" ])
    , \_ -> String.join " " (List.map beyond [ "12345678901234567890", "1e21", "-1e30" ])
    , \_ -> String.join " " (List.map number [ "01", "1.", ".5", "-", "+1", "1e", "1e+", "0x10", "1 2", "--1", "1.e3", "", " 7 ", "true", "null", "\"3\"" ])
    , \_ -> again 0 " { \"a\" : [ 1 , 2.0 , { \"b\" : null } ] , \"c\" : \"d\\u00e9\\n\" , \"a\" : true , \"e\" : [ ] , \"f\" : { } } "
    , \_ -> again 2 "{\"a\":[1,[],{}],\"b\":{\"c\":[{\"d\":\"e\"}]}}"
    , \_ -> again 0 "{\"prefix_prefix_prefix_prefix_1\":1,\"prefix_prefix_prefix_prefix_2\":2,\"prefix_prefix_prefix_prefix_1\":3,\"aaaaaaaaaaaaaaaaaaaaaaab\":4,\"aaaaaaaaaaaaaaaaaaaaaaac\":5}"
    , \_ -> again 0 "[\"ab\",\"ab\",\"abc\",\"ab\",\"\",\"\",\"a\\tb\",\"a\\tb\",\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaab\",\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaac\"]"
    , \_ -> show (\pairs -> String.fromInt (List.length pairs) ++ " " ++ String.join "," (List.map (\( k, v ) -> k ++ "=" ++ String.fromInt v) (List.take 9 pairs)) ++ " " ++ String.fromInt (List.sum (List.map Tuple.second pairs))) (D.decodeString (D.keyValuePairs D.int) (wide 60))
    , \_ -> show (\dict -> String.fromInt (Dict.size dict) ++ " " ++ String.fromInt (Maybe.withDefault -1 (Dict.get "k7" dict)) ++ " " ++ String.fromInt (Maybe.withDefault -1 (Dict.get "k59" dict))) (D.decodeString (D.dict D.int) (wide 60))
    , \_ -> show (\pairs -> String.join "," (List.map (\( k, v ) -> k ++ "=" ++ String.fromInt v) pairs)) (D.decodeString (D.keyValuePairs D.int) (wide 5))
    , \_ -> String.fromInt (String.length (E.encode 0 many)) ++ " " ++ show (\pairs -> String.join "," (List.map (\( k, v ) -> k ++ "=" ++ String.fromInt v) (List.take 12 pairs))) (D.decodeValue (D.keyValuePairs D.int) many)
    , \_ -> show (\points -> String.join " " (List.map showPoint points)) (D.decodeString (D.list point) shapes)
    , \_ -> String.join " " (List.map (\v -> show showPoint (D.decodeValue point v)) made)
    , \_ -> show (\points -> String.join " " (List.map showPoint points)) (D.decodeString (D.list point) shapes)
    , \_ -> explain (D.decodeString (D.list point) "[{\"x\":1,\"y\":2},{\"x\":1},{\"y\":2}]")
    , \_ -> explain (D.decodeString (D.field "a" (D.index 1 (D.field "b" D.string))) "{\"a\":[0,{\"b\":5}]}")
    , \_ -> explain (D.decodeString (D.index 3 D.int) "[1,2]")
    , \_ -> explain (D.decodeString (D.oneOf [ D.int, D.field "n" D.int, D.fail "nothing fits" ]) "\"s\"")
    , \_ -> explain (D.decodeString (D.nullable D.int) "\"s\"")
    , \_ -> explain (D.decodeString (D.at [ "a", "b c" ] D.bool) "{\"a\":{\"b c\":1}}")
    , \_ -> explain (D.decodeString (D.keyValuePairs D.int) "{\"a\":1,\"b\":\"two\"}")
    , \_ -> explain (D.decodeString (D.dict D.int) "[1]")
    , \_ -> explain (D.decodeString (D.list D.int) "{\"a\":1}")
    , \_ -> explain (D.decodeString (D.int |> D.andThen (\n -> if n > 3 then D.fail ("too big: " ++ String.fromInt n) else D.succeed n)) "5")
    , \_ -> explain (D.decodeString (D.oneOf []) "1")
    , \_ -> show (\maybes -> String.join "," (List.map (Maybe.withDefault "N") maybes)) (D.decodeString (D.list (D.nullable D.string)) "[\"a\",null,\"b\",null,null,\"a\"]")
    , \_ -> show (\ints -> String.join "," (List.map String.fromInt ints)) (D.decodeString (D.list (D.oneOf [ D.at [ "missing", "deep" ] D.int, D.field "id" D.int |> D.andThen (\id -> D.succeed (id + 1)), D.succeed 0 ])) "[{\"id\":1},{\"missing\":{\"deep\":7}},3,{\"id\":\"x\"},{\"missing\":1,\"id\":9}]")
    , \_ -> show (\t -> String.fromInt (depth t)) (D.decodeString tree "[1,[2,[3,[4]],[]],5]")
    , \_ -> show String.fromInt (D.decodeString (D.field "length" D.int) "[1,2,3]") ++ " " ++ show String.fromInt (D.decodeString (D.field "1" D.int) "[10,20,30]") ++ " " ++ show String.fromInt (D.decodeString (D.field "length" D.int) "\"abc\"")
    , \_ -> show (\a -> String.fromInt (Array.length a) ++ String.fromInt (Maybe.withDefault 0 (Array.get 1 a))) (D.decodeString (D.array D.int) "[4,5,6]")
    , \_ -> show (\( a, rest ) -> String.fromInt a ++ "+" ++ String.fromInt (List.length rest)) (D.decodeString (D.oneOrMore Tuple.pair D.int) "[4,5,6]") ++ " " ++ show (\_ -> "some") (D.decodeString (D.oneOrMore Tuple.pair D.int) "[]")
    , \_ -> show String.fromInt (D.decodeString (D.map8 (\a b c d e f g h -> a + b + c + d + e + f + g + h) (D.index 0 D.int) (D.index 1 D.int) (D.index 2 D.int) (D.index 3 D.int) (D.index 4 D.int) (D.index 5 D.int) (D.index 6 D.int) (D.index 7 D.int)) "[1,2,3,4,5,6,7,8]")
    , \_ -> show String.fromInt (D.decodeString (D.map2 (\a b -> a * b) (D.index 0 D.int) (D.index 1 D.int) |> D.map (\n -> n + 1)) "[6,7]")
    , \_ -> show identity (D.decodeString (D.null "was null") "null") ++ " " ++ show identity (D.decodeString (D.null "was null") "0") ++ " " ++ show truth (D.decodeString D.bool "false") ++ " " ++ show truth (D.decodeString D.bool "0")
    , \_ -> show String.fromFloat (D.decodeValue D.float (E.int 3)) ++ " " ++ show String.fromInt (D.decodeValue D.int (E.float 4)) ++ " " ++ show String.fromInt (D.decodeValue D.int (E.float 4.5)) ++ " " ++ show identity (D.decodeValue D.string (E.string "s")) ++ " " ++ show String.fromInt (D.decodeValue D.int (E.string "s"))
    , \_ -> E.encode 0 value
    , \_ -> E.encode 3 value
    , \_ -> E.encode 0 (E.list E.float [ 0 / 0, 1 / 0, -1 / 0, -0.0, 1.0e21, 123456789.125 ]) ++ " " ++ E.encode 0 (E.list E.int [ 0, -7, 2147483647, 9007199254740991 ])
    , \_ -> E.encode 0 (E.string "tab\tquote\"back\\slash\u{0001}\u{001F}é😀\u{007F}")
    , \_ -> show (\v -> E.encode 0 (E.list identity [ v, v, E.object [ ( "v", v ) ] ])) (D.decodeString (D.field "keep" D.value) "{\"keep\":{\"a\":[1,\"two\",null]}}")
    , \_ -> String.join ""
        (List.map truth
            [ E.int 1 == E.float 1
            , E.int 1 == E.int 2
            , E.string "a" == E.string "a"
            , E.string "a" == E.int 1
            , E.float 1.5 == E.string "a"
            , E.string "a" == E.float 1.5
            , E.null == E.null
            , E.null == E.bool False
            , E.bool True == E.bool True
            , E.list E.int [ 1, 2 ] == E.list E.float [ 1, 2 ]
            , E.list E.int [ 1, 2 ] == E.list E.int [ 1, 3 ]
            , E.list identity [ E.int 1, E.string "a" ] == E.list identity [ E.float 1.5, E.string "a" ]
            , E.list identity [ E.float 1.5, E.null ] == E.list identity [ E.string "a", E.null ]
            , E.object [ ( "a", E.int 1 ), ( "b", E.null ) ] == E.object [ ( "b", E.null ), ( "a", E.int 1 ) ]
            , E.object [ ( "a", E.int 1 ), ( "b", E.null ) ] == E.object [ ( "a", E.int 1 ), ( "b", E.int 0 ) ]
            , D.decodeString D.value "{\"a\":[1,{\"b\":\"c\"}]}" == Ok (E.object [ ( "a", E.list identity [ E.int 1, E.object [ ( "b", E.string "c" ) ] ] ) ])
            ]
        )
    , \_ -> Debug.toString value
    , \_ -> Debug.toString [ E.string "s", E.int 3, E.float 2, E.float 2.5, E.bool False, E.null, E.list E.int [ 1 ], E.object [] ]
    , \_ -> Debug.toString (D.decodeString (D.list D.value) "[1,\"a\",[true],{\"k\":null}]")
    ]


main : String
main =
    String.join "\n" (List.map (\term -> term ()) terms)
"##,
    );
}

#[test]
fn json_strings_are_read_in_runs() {
    // A string in JSON text was read a byte at a time, each byte appended to
    // the string so far; it is copied out a run at a time now. Escapes, a
    // surrogate pair written as two escapes (one character, where it was
    // two), a control character that is not escaped (an error, as
    // `JSON.parse` has it), and text that ends inside a string.
    assert_str_prog(
        "json_string_runs",
        r##"module Test exposing (main)

import Json.Decode as D
import Json.Encode as E


inputs : List String
inputs =
    [ "\"\""
    , "\"a\""
    , "\"hello world\""
    , "\"a\\nb\""
    , "\"\\n\""
    , "\"\\\"\""
    , "\"x\\\"y\\\"z\""
    , "\"tab\\there\\\\back\""
    , "\"\\u0041bc\""
    , "\"ab\\u00e9\""
    , "\"\\ud83d\\ude00 smile\""
    , "\"héllo wörld 中文 😀\""
    , "\"unterminated"
    , "\"ends with backslash\\"
    , "\"a\\"
    , "\""
    , "  \"spaces around\"  "
    , "[\"a\",\"\",\"b\\/c\",\"\\b\\f\\r\"]"
    , "{\"k\\\"ey\":\"v\",\"\":\"empty key\",\"é\":\"ü\"}"
    , "\"" ++ String.repeat 500 "long " ++ "\""
    , "\"" ++ String.repeat 50 "q\\\"" ++ "\""
    , "\"a\u{0001}b\""
    , "\"trailing\" x"
    ]


show : String -> String
show input =
    case D.decodeString D.value input of
        Ok value ->
            "ok "
                ++ E.encode 0 value
                ++ " | "
                ++ Result.withDefault "<no>" (D.decodeValue D.string value)
                ++ " | "
                ++ String.join "," (Result.withDefault [ "<no>" ] (D.decodeValue (D.list D.string) value))
                ++ " | "
                ++ String.join "," (List.map (\( k, v ) -> k ++ "=" ++ v) (Result.withDefault [] (D.decodeValue (D.keyValuePairs D.string) value)))

        Err _ ->
            "err"


main : String
main =
    String.join "\n" (List.map show inputs)
"##,
    );
}

#[test]
fn a_record_update_keeps_the_fields_it_copies() {
    // The record being updated is held in a local while the new one is
    // built, and no local was counted for it: in a function with no other
    // binding it was the scratch local that unboxing a number uses, so
    // `p.bounces + 1` overwrote it and the field copied after it was read
    // from a number. "illegal cast", or a module that did not validate.
    assert_str_prog(
        "record_update_scratch",
        r#"module Test exposing (main)


type alias Particle =
    { mass : Float, bounces : Int, alive : Bool }


run : Int -> Particle -> Particle
run steps p =
    if steps <= 0 then
        p

    else
        run (steps - 1) { p | bounces = p.bounces + 1 }


bump : { a : Int, b : Int, c : Int, d : String } -> { a : Int, b : Int, c : Int, d : String }
bump r =
    { r | b = r.a + r.b * 2, c = r.c - r.b }


main : String
main =
    let
        p =
            run 3 { mass = 1.5, bounces = 0, alive = True }

        r =
            bump (bump { a = 1, b = 2, c = 3, d = "d" })
    in
    String.join " "
        [ String.fromInt p.bounces
        , String.fromFloat p.mass
        , String.fromInt r.a
        , String.fromInt r.b
        , String.fromInt r.c
        , r.d
        ]
"#,
    );
}

#[test]
fn a_function_made_in_a_fused_loop_captures_the_element() {
    // The element of a `List Int` walked by a fused loop is a bare i64. A
    // function made in the loop's body that mentions it stored it as it was
    // among its captures, which are values: the module did not validate.
    assert_str_prog(
        "fused_loop_capture",
        r#"module Test exposing (main)

import Dict


main : String
main =
    let
        counts =
            List.foldl
                (\i d -> Dict.update (modBy 5 i) (\m -> Just (Maybe.withDefault 0 m + i)) d)
                Dict.empty
                (List.range 1 100)

        adders =
            List.map (\i -> \x -> x + i) (List.range 1 5)

        halves =
            List.foldl (\x acc -> acc + List.sum (List.map (\y -> y * x) [ 1.5, 2.5 ])) 0 [ 1.0, 2.0, 3.0 ]
    in
    String.join " "
        [ String.fromInt (List.sum (Dict.values counts))
        , String.fromInt (List.sum (List.map (\f -> f 10) adders))
        , String.fromFloat halves
        ]
"#,
    );
}

#[test]
fn lists_walked_by_hand() {
    // A function that takes a list apart and calls itself with the rest reads
    // it through a cursor, a chunk and an index, and never builds the rest as
    // a list unless something wants it as one. One that conses onto its own
    // result is a loop. The fixture walks lists every way it can think of, over
    // lists of one chunk and of many, next to something plainer that computes
    // the same.
    let out = str_prog("list_walk", include_str!("fixtures/ListWalk.elm"), true);
    assert!(!out.contains("DIFFERS"), "{out}");
    assert_eq!(out.lines().count(), 46);
}

#[test]
fn a_function_out_of_a_kernel_is_called() {
    // A kernel that returns a value of any type can return a function, and
    // the call of that function comes with the kernel's own: `Tuple.first
    // ( f, 0 )` applied to an argument is one call with two. wasm-gc gave the
    // kernel both, which dropped the second, and the function came back
    // uncalled where a number was expected: "illegal cast".
    let out = str_prog(
        "kernel_result_called",
        r#"module Test exposing (main)

import Dict


inc : Int -> Int
inc y =
    y + 1


main : String
main =
    let
        chosen =
            Maybe.withDefault inc (Just (\y -> y * 2))
    in
    [ (Tuple.first ( inc, 0 )) 1
    , (Tuple.second ( 0, \y -> y * 7 )) 6
    , chosen 21
    , (Maybe.withDefault inc Nothing) 1
    , (Result.withDefault inc (Err "no")) 41
    , (List.foldl (\x f -> \y -> f y + x) (\y -> y + 1000) [ 1, 2 ]) 1
    , (List.foldr (\_ f -> f) (\y -> y + 1000) [ "a", "b" ]) 1
    , (String.foldl (\c f -> \y -> f y + Char.toCode c) inc "ab") 1
    , (Dict.foldl (\k v f -> \y -> f y + k + v) inc (Dict.fromList [ ( 1, 2 ) ])) 1
    , List.sum (List.map (\f -> f 1) [ Maybe.withDefault (\y -> y + 1) Nothing, Tuple.first ( inc, 0 ) ])
    ]
        |> List.map String.fromInt
        |> String.join ","
"#,
        true,
    );
    assert_eq!(out, "2,42,42,2,42,1004,1001,197,5,4");
}

#[test]
fn recursion_that_is_a_loop() {
    // A call to itself that a function makes last, or conses onto, or has on
    // the right of `||` or `&&`, is a jump: none of these runs out of stack,
    // however long the list. Every one of them did, on every back end, as it
    // does in elm.
    let out = str_prog(
        "recursion_loop",
        r#"module Test exposing (main)


map : (a -> b) -> List a -> List b
map f xs =
    case xs of
        [] ->
            []

        x :: rest ->
            f x :: map f rest


keep : (a -> Bool) -> List a -> List a
keep ok xs =
    case xs of
        [] ->
            []

        x :: rest ->
            if ok x then
                x :: keep ok rest

            else
                keep ok rest


join : List a -> List a -> List a
join xs ys =
    case xs of
        [] ->
            ys

        x :: rest ->
            x :: join rest ys


between : a -> List a -> List a
between sep xs =
    case xs of
        x :: ((_ :: _) as rest) ->
            x :: sep :: between sep rest

        _ ->
            xs


has : a -> List a -> Bool
has wanted xs =
    case xs of
        [] ->
            False

        x :: rest ->
            x == wanted || has wanted rest


sorted : List comparable -> Bool
sorted xs =
    case xs of
        a :: ((b :: _) as rest) ->
            a <= b && sorted rest

        _ ->
            True


main : String
main =
    let
        long =
            List.range 1 300000

        floats =
            List.map toFloat long

        words =
            List.map String.fromInt long
    in
    [ List.sum (map (\x -> x + 1) long)
    , List.length (keep (\x -> modBy 3 x == 0) long)
    , List.length (join long long)
    , List.length (between 0 long)
    , if has 300000 long then 1 else 0
    , if has 0 long then 1 else 0
    , if sorted long then 1 else 0
    , if sorted (join long long) then 1 else 0
    , round (List.sum (map (\x -> x / 2) floats))
    , List.length (keep (\x -> x > 1000.5) floats)
    , round (List.sum (join floats floats))
    , if sorted floats then 1 else 0
    , String.length (String.concat (map (\w -> w ++ "!") words))
    , List.length (between "," words)
    , if has "299999" words then 1 else 0
    , List.length (map (\x -> ( x, [ x ] )) long)
    ]
        |> List.map String.fromInt
        |> String.join ","
"#,
        true,
    );
    assert_eq!(
        out,
        "45000450000,100000,600000,599999,1,0,1,0,22500075000,299000,90000300000,1,1988895,599999,1,300000"
    );
}

#[test]
fn list_kernels_on_chunked_lists() {
    // A list built by consing is several chunks. Every kernel that walks one
    // is run over such a list — of Ints, which wasm-gc keeps unboxed, and of
    // Strings, which it does not — with callbacks that allocate, so a
    // collection can fall anywhere in the walk.
    assert_str_prog(
        "list_kernels_chunked",
        r#"module Test exposing (main)


build : Int -> List Int -> List Int
build n acc =
    if n <= 0 then
        acc

    else
        build (n - 1) (n :: acc)


names : Int -> List String -> List String
names n acc =
    if n <= 0 then
        acc

    else
        names (n - 1) (("n" ++ String.fromInt n) :: acc)


digest : List Int -> String
digest xs =
    String.fromInt (List.length xs)
        ++ ":"
        ++ String.fromInt (List.foldl (\x acc -> modBy 1000003 (acc * 31 + x)) 7 xs)


words : List String -> String
words ws =
    String.fromInt (List.length ws)
        ++ ":"
        ++ String.fromInt (List.foldl (\w acc -> modBy 1000003 (acc * 31 + String.length w)) 7 ws)
        ++ ":"
        ++ String.concat (List.take 3 ws)


maybe : Maybe Int -> String
maybe m =
    case m of
        Just x ->
            String.fromInt x

        Nothing ->
            "-"


flag : Bool -> String
flag b =
    if b then
        "T"

    else
        "F"


main : String
main =
    let
        xs =
            build 20000 []

        ws =
            names 20000 []

        halves =
            List.map (\x -> toFloat x / 2) xs
    in
    String.join "|"
        [ digest (List.map (\x -> x * 3 + 1) xs)
        , words (List.map (\w -> w ++ "!") ws)
        , digest (List.indexedMap (\i x -> i * x) xs)
        , words (List.indexedMap (\i w -> String.fromInt i ++ w) ws)
        , digest (List.filter (\x -> modBy 3 x == 1) xs)
        , words (List.filter (\w -> String.endsWith "7" w) ws)
        , digest (List.filterMap (\x -> if modBy 7 x == 0 then Just (x // 7) else Nothing) xs)
        , words (List.filterMap (\w -> if String.length w == 4 then Just (String.reverse w) else Nothing) ws)
        , String.fromInt (List.foldr (\x acc -> modBy 1000003 (acc * 31 + x)) 7 xs)
        , String.fromInt (List.foldr (\w acc -> modBy 1000003 (acc * 31 + String.length (w ++ "x"))) 7 ws)
        , digest (List.reverse xs)
        , words (List.reverse ws)
        , flag (List.member 19999 xs) ++ flag (List.member 20001 xs) ++ flag (List.member "n77" ws) ++ flag (List.member "x" ws)
        , flag (List.any (\x -> x > 19999) xs) ++ flag (List.any (\x -> x < 0) xs) ++ flag (List.all (\x -> x > 0) xs) ++ flag (List.all (\x -> x < 20000) xs)
        , flag (List.any (\w -> w == "n20000") ws) ++ flag (List.all (\w -> String.startsWith "n" w) ws)
        , maybe (List.maximum xs) ++ maybe (List.minimum xs) ++ maybe (List.maximum []) ++ Maybe.withDefault "-" (List.maximum ws) ++ Maybe.withDefault "-" (List.minimum ws)
        , String.fromInt (List.sum xs) ++ "," ++ String.fromInt (List.product (List.take 12 xs)) ++ "," ++ String.fromFloat (List.sum halves) ++ "," ++ String.fromFloat (List.product (List.take 9 halves))
        , digest (List.concat [ xs, [], List.take 3 xs, xs ])
        , words (List.concat [ ws, [], List.take 3 ws ])
        , digest (List.concatMap (\x -> [ x, x + 1 ]) xs)
        , digest (List.intersperse 0 xs)
        , words (List.intersperse "," ws)
        , digest (List.sort (List.map (\x -> modBy 977 (x * 7919)) xs))
        , words (List.sort ws)
        , digest (List.sortBy (\x -> modBy 977 (x * 7919)) xs)
        , words (List.sortBy String.length ws)
        , digest (List.sortWith (\a b -> compare (modBy 13 b) (modBy 13 a)) xs)
        , digest (List.map2 (\a b -> a - 2 * b) xs (List.reverse xs))
        , digest (List.range -5 20000) ++ digest (List.range 3 2) ++ digest (List.repeat 9000 4)
        , digest (xs ++ xs) ++ digest ([] ++ xs) ++ digest (xs ++ []) ++ words (ws ++ [ "a" ] ++ ws)
        , digest (List.drop 8190 xs) ++ digest (List.take 8190 xs) ++ digest (List.drop 19999 xs) ++ digest (List.drop 20000 xs)
        , maybe (List.head xs) ++ maybe (List.head (List.drop 20000 xs)) ++ maybe (Maybe.map List.length (List.tail xs))
        , (case List.partition (\x -> modBy 2 x == 0) xs of
            ( a, b ) ->
                digest a ++ digest b
          )
        , (case List.unzip (List.map (\x -> ( x, String.fromInt x )) xs) of
            ( a, b ) ->
                digest a ++ words b
          )
        ]
"#,
    );
}

#[test]
fn equality_and_calls_on_every_kind_of_value() {
    // The JavaScript backend writes `==` on numbers, strings and booleans as
    // `===`, and a saturated call to a known function as a direct call. Both
    // are decided per expression, so each kind of operand and each shape of
    // call is here once — along with text that only looks like a call.
    assert_str_prog(
        "equality_and_calls",
        r#"module Test exposing (main)


type Color
    = Red
    | Mix Int Int


same : a -> a -> Bool
same a b =
    a == b


add : Int -> Int -> Int
add a b =
    a + b


add3 : Int -> Int -> Int -> Int
add3 a b c =
    a + b * 10 + c * 100


curried : Int -> Int -> Int
curried a =
    \b -> a * b


alias : Int -> Int -> Int
alias =
    add


power : Int -> Int -> Int
power base n =
    if n <= 0 then
        1

    else
        base * power base (n - 1)


show : Bool -> String
show b =
    if b then
        "T"

    else
        "F"


main : String
main =
    let
        nan =
            0 / 0

        zero =
            0.0

        text =
            "A2($Test$add, 1, 2) and A3($Test$add3, 1, 2, 3) // not a call"

        partial =
            add 5
    in
    String.join " "
        [ show (1 == 1) ++ show (1 == 2) ++ show (1 /= 2) ++ show (1 /= 1)
        , show (1.5 == 1.5) ++ show (nan == nan) ++ show (nan /= nan) ++ show (zero == negate zero)
        , show ("a" == "a") ++ show ("a" == "b") ++ show ("a" /= "b") ++ show ("" == "")
        , show (True == True) ++ show (True == False) ++ show (False /= True)
        , show ('a' == 'a') ++ show ('a' == 'b') ++ show ('a' /= 'b') ++ show (Char.fromCode 97 == 'a')
        , show (( 1, "a" ) == ( 1, "a" )) ++ show (( 1, "a" ) /= ( 1, "b" ))
        , show ([ 1, 2 ] == [ 1, 2 ]) ++ show ([ 1, 2 ] == [ 1 ]) ++ show ([] /= [ 1 ])
        , show ({ x = 1, y = "a" } == { x = 1, y = "a" }) ++ show ({ x = 1 } /= { x = 2 })
        , show (Red == Red) ++ show (Mix 1 2 == Mix 1 2) ++ show (Mix 1 2 == Mix 2 1) ++ show (Red /= Mix 0 0)
        , show (Just 1 == Just 1) ++ show (Nothing == Just 1) ++ show (() == ())
        , show (same 1 1) ++ show (same "a" "b") ++ show (same [ 1 ] [ 1 ]) ++ show (same 'x' 'x') ++ show (same nan nan)
        , show (String.length text == 62) ++ show (String.contains "A2($Test$add, 1, 2)" text)
        , String.fromInt (add 1 2) ++ "," ++ String.fromInt (add3 1 2 3) ++ "," ++ String.fromInt (curried 6 7)
        , String.fromInt (alias 3 4) ++ "," ++ String.fromInt (partial 6) ++ "," ++ String.fromInt (power 2 10)
        , String.fromInt (List.foldl add 0 [ 1, 2, 3 ]) ++ "," ++ String.fromInt (List.foldl (add3 1) 0 [ 1, 2 ])
        , String.fromInt (add (add 1 2) (add3 (add 1 1) 2 3)) ++ "," ++ String.fromInt ((add3 1 2) 3)
        , text
        ]
"#,
    );
}

#[test]
fn sorting_every_kind_of_key() {
    // The JavaScript `List.sort` and `List.sortBy` pick a way to sort by what
    // they are sorting: 32-bit integers, other numbers, strings, or anything
    // else. Each is here, with ties that show whether the sort is stable.
    assert_str_prog(
        "sorting_keys",
        r#"module Test exposing (main)


ints : List Int -> String
ints xs =
    String.join "," (List.map String.fromInt xs)


floats : List Float -> String
floats xs =
    String.join "," (List.map String.fromFloat xs)


tagged : List ( Int, String ) -> String
tagged xs =
    String.join "," (List.map (\( k, v ) -> String.fromInt k ++ v) xs)


scrambled : Int -> List Int
scrambled n =
    List.map (\i -> modBy 1009 (i * 7919) - 500) (List.range 1 n)


main : String
main =
    let
        pairs =
            List.indexedMap (\i k -> ( k, String.fromInt i )) [ 3, 1, 2, 3, 1, 2, 3, -1, 0, -1 ]

        big =
            4294967296
    in
    String.join "|"
        [ ints (List.sort [])
        , ints (List.sort [ 5 ])
        , ints (List.sort [ 3, -1, 2, 2147483647, -2147483648, 0, 2, -1 ])
        , ints (List.sort [ 3 * big, 1, -2 * big, 2, big ])
        , floats (List.sort [ 1.5, -0.25, 3, 1.5, -100.125, 1.0e21, 1.0e-7 ])
        , String.join "," (List.sort [ "b", "", "a", "B", "ab", "é", "z", "a" ])
        , tagged (List.sort [ ( 2, "b" ), ( 1, "z" ), ( 2, "a" ), ( 1, "a" ) ])
        , String.fromList (List.sort [ 'z', 'a', 'M', '0', 'é' ])
        , String.join ";" (List.map ints (List.sort [ [ 2, 1 ], [ 1, 5 ], [], [ 1 ], [ 2 ] ]))
        , ints (List.take 12 (List.sort (scrambled 5000))) ++ ints (List.drop 4990 (List.sort (scrambled 5000)))
        , tagged (List.sortBy Tuple.first pairs)
        , tagged (List.sortBy (\( k, _ ) -> negate k) pairs)
        , tagged (List.sortBy (\( k, _ ) -> toFloat k / 2) pairs)
        , tagged (List.sortBy (\( k, _ ) -> k * big) pairs)
        , tagged (List.sortBy (\( k, _ ) -> String.fromInt (modBy 2 k)) pairs)
        , tagged (List.sortBy (\( k, _ ) -> ( modBy 2 k, k )) pairs)
        , tagged (List.sortBy (\( k, _ ) -> [ modBy 3 k ]) pairs)
        , tagged (List.sortBy (\( _, v ) -> v) pairs)
        , tagged (List.sortBy (\( k, _ ) -> Char.fromCode (100 - k)) pairs)
        , tagged (List.sortBy Tuple.first [])
        , tagged (List.sortBy Tuple.first [ ( 1, "only" ) ])
        , ints (List.take 12 (List.sortBy (\x -> modBy 7 x) (scrambled 5000)))
        , ints (List.take 12 (List.sortBy (\x -> toFloat (modBy 7 x) + 0.5) (scrambled 5000)))
        , ints (List.take 12 (List.sortBy (\x -> String.fromInt (modBy 7 x)) (scrambled 5000)))
        , ints (List.sortWith (\a b -> compare (modBy 3 b) (modBy 3 a)) (List.range 1 12))
        , ints (List.sort (List.range 1 40)) ++ ints (List.sort (List.reverse (List.range 1 40)))
        , ints (List.sort (List.range 1 40 ++ [ 0 ])) ++ ints (List.sort (40 :: List.range 1 39))
        , ints (List.sort [ 3, 3, 2, 2, 1, 1 ]) ++ ints (List.sort [ 2, 1, 3 ]) ++ ints (List.sort [ 2, 1 ])
        , floats (List.sort (List.map (\i -> toFloat i / 4) (List.reverse (List.range -20 20))))
        , tagged (List.sortBy Tuple.first (List.indexedMap (\i k -> ( k, String.fromInt i )) (List.range 1 20)))
        , tagged (List.sortBy Tuple.first (List.indexedMap (\i k -> ( k, String.fromInt i )) (List.reverse (List.range 1 20))))
        , tagged (List.sortBy Tuple.first (List.indexedMap (\i k -> ( k // 2, String.fromInt i )) (List.reverse (List.range 1 20))))
        , tagged (List.sortBy (\( k, _ ) -> toFloat (k // 2)) (List.indexedMap (\i k -> ( k, String.fromInt i )) (List.reverse (List.range 1 20))))
        , tagged (List.sortWith (\( a, _ ) ( b, _ ) -> compare (b // 2) (a // 2)) (List.indexedMap (\i k -> ( k, String.fromInt i )) (List.range 1 20)))
        , tagged (List.sortWith (\( a, _ ) ( b, _ ) -> compare (a // 2) (b // 2)) (List.indexedMap (\i k -> ( k, String.fromInt i )) (List.range 1 20)))
        , tagged (List.sortWith (\( a, _ ) ( b, _ ) -> compare b a) (List.indexedMap (\i k -> ( k, String.fromInt i )) (List.range 1 20)))
        , ints (List.sortWith (\a b -> compare (modBy 50 a) (modBy 50 b)) (List.range 1 200) |> List.take 30)
        , String.join "," (List.sort (List.map String.fromInt (List.range 10 40))) ++ String.join "," (List.sort (List.reverse (List.map String.fromInt (List.range 10 40))))
        , ints (List.foldr (\x acc -> x :: acc) [] (List.concat [ List.range 1 3, [], List.range 7 9 ]))
        ]
"#,
    );
}

#[test]
fn floats_of_every_size() {
    // The native back end keeps a Float in its value word when the number's
    // exponent allows, and on the heap otherwise: zero, the infinities, NaN
    // and magnitudes far from 1 are on one side of that line or the other,
    // and arithmetic and comparisons go between the two forms.
    assert_str_prog(
        "floats_every_size",
        r#"module Test exposing (main)


show : Float -> String
show x =
    if isNaN x then
        "nan"

    else if isInfinite x then
        if x > 0 then
            "inf"

        else
            "-inf"

    else
        String.fromFloat x


flag : Bool -> String
flag b =
    if b then
        "T"

    else
        "F"


samples : List Float
samples =
    [ 0, 1, -1, 0.5, -0.5, 3.25, 1.0e10, -1.0e10, 1.0e-10, 1.0e76, 1.0e78, -1.0e78, 1.0e-76, 1.0e-78, 1.0e150, 1.0e-150, 1.0e300, -1.0e300, 1.0e-300, 5.0e-324, 1.7976931348623157e308 ]


scale : Float -> Int -> Float
scale x n =
    if n <= 0 then
        x

    else
        scale (x * 1024) (n - 1)


shrink : Float -> Int -> Float
shrink x n =
    if n <= 0 then
        x

    else
        shrink (x / 1024) (n - 1)


main : String
main =
    let
        nan =
            0 / 0

        inf =
            1 / 0

        negZero =
            negate 0.0
    in
    String.join "|"
        [ String.join "," (List.map show samples)
        , String.join "," (List.map (\x -> show (x * x)) samples)
        , String.join "," (List.map (\x -> show (x + 1)) samples)
        , String.join "," (List.map (\x -> show (1 / x)) samples)
        , String.join "," (List.map (\x -> show (x - x)) samples)
        , String.join "," (List.map (\x -> show (sqrt (abs x))) samples)
        , String.join "," (List.map show (List.sort samples))
        , String.join "," (List.map (\x -> flag (x < 1.0e77) ++ flag (x >= 1.0e-77) ++ flag (x == 1.0e78) ++ flag (x /= 0)) samples)
        , String.join "," (List.map (\n -> show (scale 1.5 n)) [ 0, 1, 20, 25, 26, 60, 102, 103 ])
        , String.join "," (List.map (\n -> show (shrink 1.5 n)) [ 0, 1, 20, 25, 26, 60, 107, 108 ])
        , String.join "," (List.map (\n -> show (shrink (scale -2.5 n) n)) [ 0, 1, 20, 25, 26, 60, 102 ])
        , show nan ++ show inf ++ show (negate inf) ++ show (inf - inf) ++ show (inf * 0) ++ show (1 / negZero)
        , flag (nan < 1) ++ flag (nan <= 1) ++ flag (nan > 1) ++ flag (nan >= 1) ++ flag (nan == nan) ++ flag (nan /= nan)
        , flag (1 < nan) ++ flag (1 <= nan) ++ flag (1 > nan) ++ flag (1 >= nan) ++ flag (nan == 1) ++ flag (nan /= 1)
        , flag (inf > 1.0e300) ++ flag (negate inf < -1.0e300) ++ flag (inf == inf) ++ flag (negZero == 0) ++ flag (negZero < 0)
        , flag (1.0e300 < 1.0e301) ++ flag (1.0e-300 > 0) ++ flag (5.0e-324 > 0) ++ flag (1.0e300 == 1.0e300) ++ flag (-1.0e300 < 1.0e-300)
        , show (toFloat (round 2.5)) ++ show (toFloat (floor -2.5)) ++ show (toFloat 7 / 2) ++ show (2 * 3.5) ++ show (3.5 - 4)
        , show (List.sum samples) ++ show (List.foldl max -1 samples) ++ show (List.foldl min 1 samples)
        , show (Maybe.withDefault 0 (List.maximum samples)) ++ show (Maybe.withDefault 0 (List.minimum samples))
        , String.fromInt (List.length (List.filter (\x -> x > 0) samples)) ++ flag (List.member 1.0e150 samples) ++ flag (List.member 2 samples)
        , show (1.0e200 * 1.0e200) ++ show (1.0e-200 * 1.0e-200) ++ show (-1.0e200 * 1.0e200) ++ show (1.0e200 / 1.0e-200)
        , show (clamp 0 1 1.0e300) ++ show (clamp 0 1 -1.0e300) ++ show (abs -1.0e300) ++ show (negate 1.0e-300)
        ]
"#,
    );
}

#[test]
fn floats_through_generic_code() {
    // Floats where the runtime does not know it has one until it looks:
    // as keys, in equality of structures, through Debug.toString and JSON.
    assert_str_prog(
        "floats_generic",
        r#"module Test exposing (main)

import Dict
import Json.Decode as D
import Json.Encode as E
import Set


values : List Float
values =
    [ 2.5, -1.0e300, 0, 1.0e-300, 1.0e300, -2.5, 0.1, 1.0e90, -1.0e-90, 7 ]


main : String
main =
    let
        dict =
            Dict.fromList (List.indexedMap (\i x -> ( x, i )) values)

        set =
            Set.fromList (values ++ List.map (\x -> x * 1) values)
    in
    String.join "|"
        [ Debug.toString values
        , Debug.toString ( 1.5, -1.0e300, [ Just 1.0e-300, Nothing ] )
        , Debug.toString { x = 0.25, y = 1.0e200, z = -0.0 }
        , String.join "," (List.map (\( k, v ) -> String.fromFloat k ++ ":" ++ String.fromInt v) (Dict.toList dict))
        , String.join "," (List.map String.fromFloat (Set.toList set))
        , String.fromInt (Maybe.withDefault -1 (Dict.get 1.0e300 dict)) ++ String.fromInt (Maybe.withDefault -1 (Dict.get 0.1 dict)) ++ String.fromInt (Maybe.withDefault -1 (Dict.get 3 dict))
        , E.encode 0 (E.list E.float values)
        , E.encode 0 (E.object [ ( "a", E.float 1.0e-300 ), ( "b", E.float 2.5 ), ( "c", E.float 1.0e21 ) ])
        , Debug.toString (D.decodeString (D.list D.float) "[1.5, -2e300, 3e-300, 0, 4, 1e400]")
        , Debug.toString (List.map String.toFloat [ "1.5", "-1e300", "1e-300", "abc", "0" ])
        , Debug.toString (List.map round [ 2.5, -2.5, 1.0e15, 0.4 ]) ++ Debug.toString (List.map truncate [ 2.9, -2.9, 1.0e9 ])
        , Debug.toString (List.map floor [ 2.5, -2.5 ]) ++ Debug.toString (List.map ceiling [ 2.5, -2.5 ])
        , Debug.toString ([ 1.5, 1.0e300 ] == [ 1.5, 1.0e300 ]) ++ Debug.toString (( 0.5, 1.0e-300 ) == ( 0.5, 1.0e-300 )) ++ Debug.toString (Just 1.0e300 == Just 1.0e299)
        , Debug.toString (compare 1.0e300 1.0e-300) ++ Debug.toString (compare -1.0e300 2) ++ Debug.toString (compare 0.5 0.5) ++ Debug.toString (compare [ 1.5, 2 ] [ 1.5, 1.0e300 ])
        , Debug.toString (List.sortBy negate values) ++ Debug.toString (List.sortWith (\a b -> compare (abs a) (abs b)) values)
        , Debug.toString (List.map (\x -> ( x ^ 2, sqrt (abs x), logBase 10 (abs x + 1) )) [ 2.5, 1.0e160, 1.0e-160 ])
        , Debug.toString (List.map (\x -> ( min x 1, max x 1, clamp -1 1 x )) values)
        ]
"#,
    );
}

/// What a `main : String` module does when it crashes, on every back end:
/// crash. Nothing is said of the message.
fn assert_all_crash(test_name: &str, source: &str) {
    let dir = common::test_dir("alm-wasmgc", test_name);
    let entry = dir.join("Test.elm");
    std::fs::write(&entry, source).expect("write fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|errors| {
        panic!("check failed:\n{}", errors.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("write bundle");
    let js = Command::new("node")
        .arg("-e")
        .arg(format!("process.stdout.write(require({:?}).Elm.Test.main)", bundle.display()))
        .output()
        .expect("spawn node");
    assert!(!js.status.success(), "the JavaScript did not crash: {}", String::from_utf8_lossy(&js.stdout));

    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let runner = dir.join("run_str.cjs");
    std::fs::write(&runner, format!("{HOST_ENV}{STR_RUNNER_TAIL}")).expect("write runner");
    let wasm_out = Command::new("node").arg(&runner).arg(&wasm).output().expect("spawn node");
    assert!(!wasm_out.status.success(), "the wasm did not crash: {}", String::from_utf8_lossy(&wasm_out.stdout));

    let bin = dir.join("native_app");
    project::compile_project_native(&entry, &bin, generate::native::OptLevel::Release).unwrap_or_else(|e| {
        panic!("native build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let native = Command::new("timeout").arg("30").arg(&bin).output().expect("run native binary");
    assert!(!native.status.success(), "the native program did not crash: {}", String::from_utf8_lossy(&native.stdout));
}

// `Maybe.map`, `Result.andThen`, `Tuple.mapBoth` and their like, which the
// native and the WasmGC back ends write as the `case` each is and join to the
// next (`ir::fuse`): chains of them, the functions they are given (a lambda,
// one that captures, a function with some of its arguments, an operator, a
// constructor, a function nobody knows), and what is left of a value that was
// never made when a branch wants the whole of it.
#[test]
fn combinators_as_cases() {
    let out = str_prog("combinators", include_str!("fixtures/Combinators.elm"), true);
    assert!(out.starts_with("[1,0,0,2,0,3,4]\n[7,7,2,20,98,7,7]\n"), "{out}");
    assert!(out.contains("\nErr (Circle 16)\n"), "{out}");
}

// An argument is worked out even where the `case` has no use for it: the
// second `Maybe` of a `map2` whose first is `Nothing`, a default that is not
// wanted, and what an `Err` held when the `Err` is dropped.
#[test]
fn combinator_arguments_are_all_worked_out() {
    let program = |main: &str| {
        format!(
            "module Test exposing (main)\n\n\
             half : Int -> Maybe Int\n\
             half x =\n    if modBy 2 x == 0 then\n        Just (x // 2)\n\n    else\n        Nothing\n\n\
             boom : Int -> Maybe Int\n\
             boom x =\n    if x > 0 then\n        Debug.todo \"boom\"\n\n    else\n        Nothing\n\n\
             count : Int -> Int\n\
             count x =\n    if x > 0 then\n        Debug.todo \"count\"\n\n    else\n        x\n\n\
             main : String\n\
             main =\n    {main}\n"
        )
    };
    assert_all_crash("map2_second", &program("Debug.toString (Maybe.map2 (+) (half 3) (boom 1))"));
    assert_all_crash("map3_third", &program("Debug.toString (Maybe.map3 (\\a b c -> a + b + c) (half 2) (half 3) (boom 1))"));
    assert_all_crash("default_unused", &program("String.fromInt (Maybe.withDefault (count 1) (half 2))"));
    assert_all_crash("err_dropped", &program("String.fromInt (Result.withDefault 0 (Result.mapError count (Err 1)))"));
    assert_all_crash("function_first", &program("Debug.toString (Maybe.map (if count 1 > 0 then negate else abs) (half 3))"));
    // And where nothing crashes, nothing has changed.
    assert_str_prog("map2_neither", &program("Debug.toString (Maybe.map2 (+) (half 3) (boom 0))"));
}

// A name given to two things, one inside the other, which Elm does not allow
// and this compiler does: each is read as it was written. Moving a branch of
// a `case` into the `case` it asks about put it under the inner name.
#[test]
fn shadowed_names_are_read_as_written() {
    let out = str_prog("shadowed", include_str!("fixtures/Shadowed.elm"), true);
    assert_eq!(out, "8005 7000 Just 304 84");
}

// Functions that make what they give, written out where a `case` takes the
// result apart: every back end gives what JavaScript, which does none of
// this, gives.
#[test]
fn makers_written_out_where_taken_apart() {
    let out = str_prog("makers", include_str!("fixtures/Makers.elm"), true);
    assert!(out.starts_with("[1,2,0,0,3,11]\n[1,1,3,1,5]\n"), "{out}");
    assert!(out.contains("\n[10301,50302,90303]\n"), "{out}");
}

// And an argument of one is worked out though the function has no use for
// it, and a call that might not come back is made though what it gives is
// only read in a branch that is not taken.
#[test]
fn maker_arguments_are_all_worked_out() {
    let program = |main: &str| {
        format!(
            "module Test exposing (main)\n\n\
             half : Int -> Maybe Int\n\
             half x =\n    if modBy 2 x == 0 then\n        Just (x // 2)\n\n    else\n        Nothing\n\n\
             first : a -> b -> Maybe a\n\
             first a _ =\n    Just a\n\n\
             boom : Int -> Maybe Int\n\
             boom x =\n    if x > 0 then\n        Debug.todo \"boom\"\n\n    else\n        Nothing\n\n\
             count : Int -> Int\n\
             count x =\n    if x > 0 then\n        Debug.todo \"count\"\n\n    else\n        x\n\n\
             main : String\n\
             main =\n    {main}\n"
        )
    };
    assert_all_crash("maker_unused", &program("String.fromInt (Maybe.withDefault 0 (first 1 (count 1)))"));
    assert_all_crash("maker_argument", &program("String.fromInt (Maybe.withDefault 0 (half (count 1)))"));
    assert_all_crash(
        "maker_named",
        &program("let\n        m =\n            boom 1\n    in\n    case half 3 of\n        Just _ ->\n            Debug.toString m\n\n        Nothing ->\n            \"none\""),
    );
    assert_str_prog("maker_neither", &program("Debug.toString ( first 1 (count 0), Maybe.map2 (+) (half 3) (half 4) )"));
}

// `List.any` and `List.all` are a loop written at the call where the function
// is: the same answers as the kernel that calls a closure for each element.
#[test]
fn any_and_all_as_loops() {
    let out = str_prog("any_all", include_str!("fixtures/AnyAll.elm"), true);
    assert!(out.starts_with("[False,True,True,True,False]\n[True,False,False,False,True]\n(False,True)\n"), "{out}");
}

// A function given some of its arguments, and two functions joined, which
// the JavaScript and the WasmGC back ends write as one function that calls by
// name: what each gives, and that what is worked out to have the function is
// worked out once and in the order written.
#[test]
fn functions_short_of_arguments_and_joined() {
    // (`Debug.log` prints on JavaScript alone: the order is `e2e_test`'s.)
    let mut source = include_str!("fixtures/Partials.elm").to_string();
    for tag in ["r1", "r2", "l1", "l2", "curried", "step"] {
        source = source.replace(&format!("Debug.log \"{tag}\" "), "identity ");
    }
    let out = str_prog("partials", &source, true);
    assert_eq!(
        out,
        r#"["([29,35,19,-50,18,25],5,[-4,-7])","[2,2,5,3,4,8,4,6,11]","(20,38,[11,12])","([3,6,0],([2,5],[\"11\",\"55\"],182))"]"#
    );
    // An argument the function is given is worked out where the function is
    // made, called or not.
    let program = |main: &str| {
        format!(
            "module Test exposing (main)\n\n\
             adder : Int -> Int -> Int\n\
             adder k x =\n    x + k\n\n\
             count : Int -> Int\n\
             count x =\n    if x > 0 then\n        Debug.todo \"count\"\n\n    else\n        x\n\n\
             main : String\n\
             main =\n    {main}\n"
        )
    };
    assert_all_crash("partial_argument", &program("String.fromInt (List.length [ adder (count 1) ])"));
    assert_all_crash("joined_argument", &program("String.fromInt (List.length [ negate >> adder (count 1) ])"));
    assert_all_crash("joined_left", &program("String.fromInt (List.length [ adder (count 1) << negate ])"));
    assert_all_crash("local_partial", &program("let\n        f =\n            adder (count 1)\n    in\n    String.fromInt (List.length [ f ])"));
    assert_str_prog("partial_called", &program("String.fromInt ((adder (count 0) >> adder 2) 3)"));
}

// A list pattern of many names (a parser of UUIDs has one of 32): the WasmGC
// back end reserved fewer locals than taking such a list apart uses, and the
// program did not build.
#[test]
fn long_list_pattern() {
    let out = str_prog("long_list_pattern", include_str!("fixtures/LongListPattern.elm"), true);
    assert_eq!(out, "[528,-3,-1]");
}

// `Dict.update`, which every back end does in one walk down the tree where the
// function gives a value to keep: a key that is there or is not, kept or
// dropped, with numbers, strings and pairs for keys.
#[test]
fn dict_update_every_way() {
    let out = str_prog("dict_update", include_str!("fixtures/DictUpdate.elm"), true);
    assert!(out.ends_with("\n[]\n[(1,1),(2,-2),(3,3)]\n(True,True,False)"), "{out}");
}

// A `case` or a `let` in the middle of an expression. The JavaScript back end
// writes them as statements ahead of the statement they are in (it has no
// expression for them), so this is its test: what is worked out, and only
// when it is wanted, is the same as on the other two.
#[test]
fn case_and_let_inside_an_expression() {
    let out = str_prog("hoisted", include_str!("fixtures/Hoisted.elm"), true);
    assert!(out.starts_with("[[531,503,413,1161],[131,103,13,761]]\n[1,-3,7,3]\n"), "{out}");
    assert!(out.ends_with("\n[4,20,110]\n(13,[2,4,33,8,10,66,14])\n[24,2]\n[11,-2,-2]\n(5,127,[3,10,1,6])"), "{out}");
}

/// What a `main : String` module prints and how many times it called `sin`
/// on the way, as JavaScript and as wasm: `sin` is the host's on both, so the
/// count says how often a piece of the program ran, which nothing a program
/// can print does (and `Debug.log` prints nothing on wasm).
fn sines(test_name: &str, source: &str) -> ((String, usize), (String, usize)) {
    let dir = common::test_dir("alm-wasmgc", test_name);
    let entry = dir.join("Test.elm");
    std::fs::write(&entry, source).expect("write fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|errors| {
        panic!("check failed:\n{}", errors.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let counted = |out: String| {
        let (text, count) = out.rsplit_once("\n#sines ").expect("the count");
        (text.to_string(), count.parse::<usize>().expect("a number"))
    };

    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("write bundle");
    let js = run(Command::new("node").arg("-e").arg(format!(
        "let n = 0; const sin = Math.sin; Math.sin = (x) => {{ n++; return sin(x); }};\
         process.stdout.write(require({:?}).Elm.Test.main + '\\n#sines ' + n)",
        bundle.display()
    )));

    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let runner = dir.join("run_sines.cjs");
    let count = "let sines = 0; const sin = HM.math_sin; HM.math_sin = (x) => { sines++; return sin(x); };";
    let report = "process.stdout.write('\\n#sines ' + sines);";
    std::fs::write(&runner, format!("{HOST_ENV}{count}{STR_RUNNER_TAIL}{report}")).expect("write runner");
    let wasm_out = run(Command::new("node").arg(&runner).arg(&wasm));
    (counted(js), counted(wasm_out))
}

// A top-level constant is worked out once, however often it is used: the
// WasmGC back end called its definition at every use, so a table built from a
// list was built again each time something looked into it.
#[test]
fn constants_are_worked_out_once() {
    let (js, wasm) = sines("constants_once", include_str!("fixtures/ConstantsOnce.elm"));
    assert_eq!(js, wasm);
    assert_eq!(wasm.1, 10, "{}", wasm.0);
}

// A function that does work and then gives back a function (`mk a = let t =
// work a in \b -> t + b`) does the work when it is given `a`, once, however
// often what it gave back is called: held in a `let`, as a definition of its
// own, in a list, out of a local function or a lambda. The WasmGC back end
// gave every function a parameter for each arrow of its type, and did the
// work at each call of the function it returned. Counted in calls of `sin`,
// which JavaScript makes as often.
#[test]
fn work_before_a_function_is_returned_is_done_once() {
    let source = include_str!("fixtures/WrittenArity.elm");
    let (js, wasm) = sines("written_arity", source);
    assert_eq!(js, wasm);
    assert_eq!(wasm.1, 18, "{}", wasm.0);
    let all = str_prog("written_arity_values", source, true);
    assert_eq!(all, wasm.0);

    // And a crash in that work comes when the function is given its first
    // argument, called or not.
    let program = |main: &str| {
        format!(
            "module Test exposing (main)\n\n\ncheck : Int -> Int\ncheck n =\n    if n > 0 then\n        Debug.todo \"no\"\n\n    else\n        n\n\n\n\
             mk : Int -> Int -> Int\nmk a =\n    let\n        t =\n            check a\n    in\n    \\b -> t + b\n\n\n\
             held : Int -> Int\nheld =\n    mk 1\n\n\nmain : String\nmain =\n    {main}\n"
        )
    };
    assert_all_crash("returned_never_called", &program("String.fromInt (List.length [ mk 1 ])"));
    assert_all_crash("constant_never_called", &program("String.fromInt (List.length [ held ])"));
    assert_all_crash("mapped_never_called", &program("String.fromInt (List.length (List.map mk [ 0, 1 ]))"));
    assert_all_crash(
        "lambda_never_called",
        &program("String.fromInt (List.length (List.map (\\a -> let t = check a in \\b -> t + b) [ 0, 1 ]))"),
    );
    assert_str_prog("returned_and_fine", &program("String.fromInt (List.sum (List.map (mk 0) [ 1, 2 ]))"));
}

// A kernel that keeps a value in a scratch local of the function it is
// compiled into (`VirtualDom.on`, `Regex.contains`), passed as a function: the
// function made for that had no such local, and the module did not validate.
#[test]
fn kernel_with_a_scratch_local_as_a_function() {
    let dir = common::test_dir("alm-wasmgc", "kernel_scratch");
    let entry = dir.join("Test.elm");
    std::fs::write(
        &entry,
        "module Test exposing (main)\n\nimport Json.Decode as Decode\nimport VirtualDom\n\n\n\
         handlers : List (VirtualDom.Handler Int)\nhandlers =\n    [ VirtualDom.Normal (Decode.succeed 1), VirtualDom.Normal (Decode.succeed 2) ]\n\n\n\
         main : String\nmain =\n    String.fromInt (List.length (List.map2 VirtualDom.on [ \"click\", \"input\" ] handlers))\n",
    )
    .expect("write fixture");
    std::fs::write(
        dir.join("elm.json"),
        r#"{"type":"application","source-directories":["."],"elm-version":"0.19.1","dependencies":{"direct":{"elm/core":"1.0.5","elm/json":"1.1.3","elm/virtual-dom":"1.0.3"},"indirect":{}},"test-dependencies":{"direct":{},"indirect":{}}}"#,
    )
    .expect("write elm.json");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let runner = dir.join("run_str.cjs");
    std::fs::write(&runner, format!("{HOST_ENV}{STR_RUNNER_TAIL}")).expect("write runner");
    assert_eq!(run(Command::new("node").arg(&runner).arg(&wasm)), "2");
}

// `f >> g` and `g << f` in chains, of functions of the program given some of
// their arguments, lambdas, local functions, constructors, operators and
// kernels, over numbers, floats and strings: the native back end writes each
// chain as one function, which calls by name what it can.
#[test]
fn functions_joined_in_chains() {
    let out = str_prog("joined_chains", include_str!("fixtures/Joined.elm"), true);
    assert!(out.starts_with("[[1,-5,-19],[1,-5,-19],[5,-1,-15],[-2,-8,-22],[-3,0,7],[9,12,19],[27,0,147],"), "{out}");
    assert!(out.ends_with("\n[Just -2,Nothing]\n[2,42]"), "{out}");
    let program = |main: &str| {
        format!(
            "module Test exposing (main)\n\n\ncheck : Int -> Int\ncheck n =\n    if n > 0 then\n        Debug.todo \"no\"\n\n    else\n        n\n\n\n\
             adder : Int -> Int -> Int\nadder k x =\n    x + k\n\n\nmain : String\nmain =\n    {main}\n"
        )
    };
    // What is joined is worked out where the chain is written, called or not.
    assert_all_crash("chain_middle", &program("String.fromInt (List.length [ negate >> adder (check 1) >> negate ])"));
    assert_all_crash("chain_inner", &program("String.fromInt (List.length [ negate << (adder (check 1) >> negate) ])"));
    assert_str_prog("chain_fine", &program("String.fromInt ((negate >> adder (check 0) >> negate) 3)"));
}

// A function used at many types is compiled once for all the types its code
// cannot tell apart (custom types, `()`, what nothing settled), and once each
// for numbers, characters and strings, which are kept unboxed. What asks
// `Debug.toString` for a value of a type it was given is compiled for each.
// The fixture uses every such function at all of these.
#[test]
fn functions_shared_by_the_types_they_are_used_at() {
    let out = str_prog("shared_instances", include_str!("fixtures/SharedInstances.elm"), true);
    assert!(out.starts_with("((Red,Circle 1),(Green,2.5),((),Blue))\n"), "{out}");
    assert!(out.contains("\nRed/1 Box 1 2/Green \"s\"/2.5 Meters/Feet\n"), "{out}");
    assert!(out.contains("\nRed/Red;Green/Green Circle 1/Circle 1 1.5/1.5 Just Red/Just Red\n"), "{out}");
    assert!(out.ends_with("\n((\"Red\",Green),(\"Red\",Circle 1),(\"Red\",1))"), "{out}");
}

// A number literal nothing gives a type (`Debug.toString` takes anything) is
// an Int: the list of them is built as the list of unboxed numbers the
// function it is handed to was compiled for. It was built of boxed ones, and
// reading it was an illegal cast.
#[test]
fn a_number_nothing_settles_is_an_int() {
    let program = |main: &str| {
        format!(
            "module Test exposing (main)\n\n\nkeep : a -> List a -> List a\nkeep x xs =\n    x :: xs\n\n\n\
             firstOr : a -> List a -> a\nfirstOr fallback xs =\n    case xs of\n        [] ->\n            fallback\n\n        x :: _ ->\n            x\n\n\n\
             count : a -> List a -> Int\ncount x xs =\n    List.length (List.filter (\\y -> y == x) xs)\n\n\n\
             main : String\nmain =\n    {main}\n"
        )
    };
    assert_str_prog("unsettled_number_cons", &program("Debug.toString (keep 1 [ 2, 3 ])"));
    assert_str_prog("unsettled_number_empty", &program("Debug.toString ( firstOr 7 [], firstOr 7 [ 8 ] )"));
    assert_str_prog("unsettled_number_filter", &program("Debug.toString (count 2 [ 1, 2, 2, 2 ])"));
    assert_str_prog(
        "unsettled_number_local",
        &program("let\n        double x =\n            x * 2\n    in\n    Debug.toString ( keep (double 1) [ 2 ], double 1.5, List.map double [ 3 ] )"),
    );
}

/// `Html.map` reaches every handler under it, whatever the handler's kind and
/// whatever holds it (a lazy node, a keyed node, an attribute list in several
/// A function value is called whatever its arity: a record constructor with
/// ten fields handed its arguments one decoder at a time (`succeed Big |>
/// required … |> required …`, which is how every large record is decoded), a
/// function of nine parameters, one of two that captured seven. wasm-gc's
/// dispatcher stopped at eight, counting what was captured, and trapped.
#[test]
fn a_function_value_of_more_than_eight_arguments() {
    let shown = str_prog("wide_functions", include_str!("fixtures/WideFunctions.elm"), true);
    assert_eq!(shown, "10ten 90 22 5");
}

/// What a program shows when it is started with each of `flags` (JSON text;
/// None: no flags), on the JavaScript and the wasm-gc back end: the page, or
/// what stopped the program, which must be the same on both.
fn started_with_flags(test_name: &str, source: &str, flags: &[Option<&str>]) -> Vec<String> {
    let dir = common::test_dir("alm-wasmgc", test_name);
    let entry = dir.join("Test.elm");
    std::fs::write(&entry, source).expect("write fixture");
    let checked = project::check_project(&entry).unwrap_or_else(|errors| {
        panic!("check failed:\n{}", errors.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let support = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/browser_support");
    let bundle = dir.join("bundle.js");
    std::fs::write(&bundle, generate::generate_project(&checked.modules)).expect("bundle");
    let wasm = dir.join("app.wasm");
    project::compile_project_wasmgc(&entry, &wasm, false).unwrap_or_else(|e| {
        panic!("wasmgc build failed:\n{}", e.iter().map(|e| e.render()).collect::<Vec<_>>().join("\n"))
    });
    let given: Vec<String> = flags
        .iter()
        .map(|flags| match flags {
            Some(text) => format!("{text:?}"),
            None => "undefined".to_string(),
        })
        .collect();
    let script = dir.join("flags.cjs");
    std::fs::write(
        &script,
        format!(
            "const S={sup:?};\
             const {{Document,serializeBody}}=require(S+'/dom_stub.cjs');\
             const js=require(S+'/js_driver.cjs');const wg=require(S+'/wasmgc_driver.cjs');\
             function shown(start,file,flags){{try{{const doc=new Document();start(file,doc,undefined,flags);\
               return serializeBody(doc)+' title='+(doc.title||'');}}catch(e){{return 'STOPPED '+e.message;}}}}\
             const out=[];for(const flags of [{given}]){{out.push(shown(js.start,{b:?},flags),shown(wg.start,{w:?},flags));}}\
             process.stdout.write(out.join('\\u001e'));",
            sup = support,
            given = given.join(","),
            b = bundle.display(),
            w = wasm.display()
        ),
    )
    .expect("script");
    let out = run(Command::new("node").arg(&script));
    let parts: Vec<&str> = out.split('\u{1e}').collect();
    assert_eq!(parts.len(), flags.len() * 2, "unexpected output: {out}");
    let mut shown = Vec::new();
    for (pair, flags) in parts.chunks(2).zip(flags) {
        assert_eq!(pair[0], pair[1], "JavaScript and wasm-gc disagree on flags {flags:?}");
        shown.push(pair[0].to_string());
    }
    shown
}

const FLAGS: &str = r#"{"name":"ada","count":41,"ratio":1.25,"on":true,"tags":["a","b"],"numbers":[1,2,3],
    "weights":[0.5,1.5],"token":null,"limit":7,"pair":[3,"x"],"triple":[false,2.5,[1,2,3]],
    "nested":{"x":9,"ys":[1.5,2],"inner":{"deep":["p","q"]}},"raw":{"k":5,"z":[true,null]},
    "rows":[{"id":1,"label":"one"},{"id":2,"label":"two"}],"nothing":null}"#;

/// `init` is handed the flags the program was started with, as the Elm value
/// the type of `main` says they are: a record, a list (of numbers too, which
/// is a list of another kind inside), a `Maybe` from a null, a tuple from an
/// array, an `Array`, a `Json.Decode.Value` as it came. wasm-gc handed every
/// program `()`, and JavaScript the value as JavaScript had it (a `null` for
/// a `Maybe`, an array for a `List`).
#[test]
fn init_is_handed_its_flags() {
    let source = include_str!("fixtures/Flags.elm");
    let other = FLAGS
        .replace(r#""token":null"#, r#""token":"t0k""#)
        .replace(r#""limit":7"#, r#""limit":null"#)
        .replace(r#""deep":["p","q"]"#, r#""deep":null"#)
        .replace(r#""numbers":[1,2,3]"#, r#""numbers":[]"#)
        .replace(r#""rows":[{"id":1,"label":"one"},{"id":2,"label":"two"}]"#, r#""rows":[]"#);
    let shown = started_with_flags("flags_given", source, &[Some(FLAGS), Some(&other)]);
    for expected in [
        "name = ada", "count = 42", "ratio = 2.5", "on = yes", "tags = A,B", "numbers = 6 of 3", "weights = 2",
        "token = none", "limit = 14", "pair = 3/x", "triple = f2.53321", "nested = 9:3.5:2", "deep = p+q",
        "rawField = 5", "rows = 1one;2two",
    ] {
        assert!(shown[0].contains(expected), "no `{expected}` in {}", shown[0]);
    }
    for expected in ["token = t0k", "limit = unlimited", "deep = shallow", "numbers = 0 of 0", "rows = <"] {
        assert!(shown[1].contains(expected), "no `{expected}` in {}", shown[1]);
    }
}

/// Flags that are not of the type stop the program, with what elm says of
/// them: the first field that is wrong, asked for from the last name to the
/// first as elm's decoder does.
#[test]
fn flags_of_another_shape_stop_the_program() {
    let source = include_str!("fixtures/Flags.elm");
    let shown = started_with_flags(
        "flags_wrong",
        source,
        &[
            None,
            Some("7"),
            Some(r#"{"name":"ada","count":"41"}"#),
            Some(&FLAGS.replace(r#"["a","b"]"#, r#"["a",2]"#)),
            Some(&FLAGS.replace(r#"[3,"x"]"#, "[3]")),
            Some(&FLAGS.replace(r#""limit":7"#, r#""limit":7.5"#)),
            Some(&FLAGS.replace(r#""nothing":null"#, r#""nothing":1"#)),
            Some(&FLAGS.replace(r#""token":null,"#, "")),
            Some(&FLAGS.replace(r#""ys":[1.5,2]"#, r#""ys":"no""#)),
        ],
    );
    let problem = "STOPPED Problem with the flags given to your Elm program on initialization.\n\n";
    for stopped in &shown {
        assert!(stopped.starts_with(problem), "{stopped}");
    }
    assert!(shown[0].ends_with("Problem with the given value:\n\nnull\n\nExpecting an OBJECT with a field named `weights`"), "{}", shown[0]);
    assert!(shown[2].ends_with("Expecting an OBJECT with a field named `weights`"), "{}", shown[2]);
    assert!(shown[3].ends_with("Problem with the value at json.tags[1]:\n\n    2\n\nExpecting a STRING"), "{}", shown[3]);
    assert!(shown[4].ends_with("Expecting a LONGER array. Need index 1 but only see 1 entries"), "{}", shown[4]);
    assert!(shown[5].contains("The Json.Decode.oneOf at json.limit failed in the following 2 ways:"), "{}", shown[5]);
    assert!(shown[6].ends_with("Problem with the value at json.nothing:\n\n    1\n\nExpecting null"), "{}", shown[6]);
    assert!(shown[7].ends_with("Expecting an OBJECT with a field named `token`"), "{}", shown[7]);
    assert!(shown[8].contains("json.nested.ys"), "{}", shown[8]);
}

/// A `Browser.application` takes flags too, before the address; and a
/// program whose flags are `()` starts whatever it is given.
#[test]
fn flags_of_an_application_and_of_a_program_without_any() {
    let shown = started_with_flags(
        "flags_application",
        include_str!("fixtures/FlagsApplication.elm"),
        &[Some(r#"{"user":"ada","ids":[1,2,3]}"#), Some(r#"{"user":null,"ids":[]}"#), Some(r#"{"ids":[1]}"#)],
    );
    assert!(shown[0].contains("/ 10,20,30") && shown[0].ends_with("title=ada"), "{}", shown[0]);
    assert!(shown[1].ends_with("title=nobody"), "{}", shown[1]);
    assert!(shown[2].ends_with("Expecting an OBJECT with a field named `user`"), "{}", shown[2]);

    let unit = "module Test exposing (main)\n\n\
         import Browser\n\
         import Html exposing (text)\n\n\
         main : Program () Int msg\n\
         main =\n    \
            Browser.element { init = \\_ -> ( 7, Cmd.none ), update = \\_ m -> ( m, Cmd.none ), subscriptions = \\_ -> Sub.none, view = \\m -> text (String.fromInt m) }\n";
    let shown = started_with_flags("flags_unit", unit, &[None, Some("null"), Some(r#"{"anything":[1,2]}"#)]);
    for page in &shown {
        assert!(page.starts_with('7'), "{page}");
    }
}

/// chunks), and a node's `class` attributes are one attribute. elm-ui needs
/// all of it: a mapped `Input.button` used to trap.
#[test]
fn html_map_over_every_kind_of_node_and_handler() {
    assert_event_steps(
        "html_map_kinds",
        include_str!("fixtures/HtmlMap.elm"),
        &["plain", "prevented", "stopped", "both", "raw", "lazy", "a", "b", "c", "outer", "lazy"],
    );
}
