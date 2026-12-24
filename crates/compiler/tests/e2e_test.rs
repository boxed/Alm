//! End-to-end tests: compile Elm source to JavaScript and execute it with
//! node. Every fixture module is named `Test` and defines `main : String`;
//! the harness prints it and asserts on the output.

mod common;

fn run(body: &str) -> String {
    let source = format!("module Test exposing (..)\n\n{}", body);
    let javascript = common::compile_single("Test.elm", &source);
    let js_path = common::write_js("e2e", &javascript);
    common::run_node(
        &format!(
            "console.log(require({:?}).Elm['Test']['main']);",
            js_path.to_str().unwrap()
        ),
        &javascript,
    )
}

#[test]
fn arithmetic() {
    assert_eq!(run("main = String.fromInt (1 + 2 * 3 - 4)"), "3");
    assert_eq!(run("main = String.fromInt (10 // 3)"), "3");
    assert_eq!(run("main = String.fromInt (2 ^ 10)"), "1024");
    assert_eq!(run("main = String.fromFloat (10 / 4)"), "2.5");
    assert_eq!(run("main = String.fromInt (modBy 3 -1)"), "2");
    assert_eq!(run("main = String.fromInt (negate 5)"), "-5");
}

#[test]
fn precedence_and_associativity() {
    assert_eq!(run("main = String.fromInt (10 - 3 - 2)"), "5"); // left assoc
    assert_eq!(run("main = String.fromFloat (2 ^ 3 ^ 2)"), "512"); // right assoc
    assert_eq!(
        run("main = String.fromInt (1 + 2 * 3 ^ 2)"),
        "19"
    );
}

#[test]
fn recursion() {
    assert_eq!(
        run("fact n =\n    if n <= 1 then\n        1\n    else\n        n * fact (n - 1)\n\nmain = String.fromInt (fact 10)"),
        "3628800"
    );
    assert_eq!(
        run("fib n =\n    if n < 2 then\n        n\n    else\n        fib (n - 1) + fib (n - 2)\n\nmain = String.fromInt (fib 20)"),
        "6765"
    );
}

#[test]
fn mutual_recursion() {
    assert_eq!(
        run("isEven n =\n    if n == 0 then\n        True\n    else\n        isOdd (n - 1)\n\nisOdd n =\n    if n == 0 then\n        False\n    else\n        isEven (n - 1)\n\nmain = Debug.toString (isEven 10)"),
        "True"
    );
}

#[test]
fn lists() {
    assert_eq!(
        run("main = Debug.toString (List.map (\\x -> x * 2) [ 1, 2, 3 ])"),
        "[2,4,6]"
    );
    assert_eq!(
        run("main = String.fromInt (List.sum (List.range 1 100))"),
        "5050"
    );
    assert_eq!(
        run("main = Debug.toString (List.filter (\\x -> modBy 2 x == 0) (List.range 1 10))"),
        "[2,4,6,8,10]"
    );
    assert_eq!(
        run("main = String.fromInt (List.foldl (+) 0 [ 1, 2, 3, 4 ])"),
        "10"
    );
    assert_eq!(
        run("main = Debug.toString (List.sort [ 3, 1, 2 ])"),
        "[1,2,3]"
    );
    assert_eq!(run("main = Debug.toString (1 :: 2 :: [])"), "[1,2]");
    assert_eq!(
        run("main = Debug.toString ([ 1, 2 ] ++ [ 3 ])"),
        "[1,2,3]"
    );
}

#[test]
fn strings() {
    assert_eq!(run("main = \"Hello, \" ++ \"World!\""), "Hello, World!");
    assert_eq!(
        run("main = String.join \", \" (List.map String.fromInt [ 1, 2, 3 ])"),
        "1, 2, 3"
    );
    assert_eq!(run("main = String.toUpper \"alm\""), "ALM");
    assert_eq!(
        run("main = String.repeat 3 \"ab\""),
        "ababab"
    );
    assert_eq!(
        run("main = Debug.toString (String.toInt \"42\")"),
        "Just 42"
    );
    assert_eq!(
        run("main = Debug.toString (String.toInt \"4x\")"),
        "Nothing"
    );
}

#[test]
fn case_expressions() {
    assert_eq!(
        run("describe n =\n    case n of\n        0 ->\n            \"zero\"\n\n        1 ->\n            \"one\"\n\n        _ ->\n            \"many\"\n\nmain = describe 1"),
        "one"
    );
    assert_eq!(
        run("len list =\n    case list of\n        [] ->\n            0\n\n        _ :: rest ->\n            1 + len rest\n\nmain = String.fromInt (len [ 1, 2, 3 ])"),
        "3"
    );
    assert_eq!(
        run("first pair =\n    case pair of\n        ( a, _ ) ->\n            a\n\nmain = first ( \"win\", 2 )"),
        "win"
    );
}

#[test]
fn custom_types() {
    let tree = "type Tree\n    = Leaf\n    | Node Tree Int Tree\n\ninsert : Int -> Tree -> Tree\ninsert x tree =\n    case tree of\n        Leaf ->\n            Node Leaf x Leaf\n\n        Node left y right ->\n            if x < y then\n                Node (insert x left) y right\n            else if x > y then\n                Node left y (insert x right)\n            else\n                tree\n\ntoList : Tree -> List Int\ntoList tree =\n    case tree of\n        Leaf ->\n            []\n\n        Node left x right ->\n            toList left ++ (x :: toList right)\n\nmain = Debug.toString (toList (List.foldl insert Leaf [ 5, 3, 8, 1, 4, 9, 2, 7, 6 ]))";
    assert_eq!(run(tree), "[1,2,3,4,5,6,7,8,9]");
}

#[test]
fn maybe_and_result() {
    assert_eq!(
        run("safeDiv a b =\n    if b == 0 then\n        Nothing\n    else\n        Just (a // b)\n\nmain = Debug.toString (safeDiv 10 2)"),
        "Just 5"
    );
    assert_eq!(
        run("main = String.fromInt (Maybe.withDefault 0 (Just 42))"),
        "42"
    );
    assert_eq!(
        run("main = Debug.toString (Maybe.map (\\x -> x + 1) (Just 1))"),
        "Just 2"
    );
    assert_eq!(
        run("main = Debug.toString (Result.map String.length (Ok \"four\"))"),
        "Ok 4"
    );
}

#[test]
fn let_expressions() {
    assert_eq!(
        run("main =\n    let\n        x =\n            3\n\n        y =\n            4\n    in\n    String.fromFloat (sqrt (toFloat (x * x + y * y)))"),
        "5"
    );
    // Definitions used before they are defined (dependency sorting).
    assert_eq!(
        run("main =\n    let\n        a =\n            b + 1\n\n        b =\n            2\n    in\n    String.fromInt a"),
        "3"
    );
    // Destructuring.
    assert_eq!(
        run("main =\n    let\n        ( a, b ) =\n            ( \"al\", \"m\" )\n    in\n    a ++ b"),
        "alm"
    );
    // Recursive let function.
    assert_eq!(
        run("main =\n    let\n        go n acc =\n            if n == 0 then\n                acc\n            else\n                go (n - 1) (acc + n)\n    in\n    String.fromInt (go 100 0)"),
        "5050"
    );
}

#[test]
fn records() {
    assert_eq!(
        run("point = { x = 3, y = 4 }\n\nmain = String.fromInt (point.x + point.y)"),
        "7"
    );
    assert_eq!(
        run("move p = { p | x = p.x + 10 }\n\nmain = Debug.toString (move { x = 1, y = 2 })"),
        "{ x = 11, y = 2 }"
    );
    assert_eq!(
        run("main = String.concat (List.map .name [ { name = \"a\" }, { name = \"b\" } ])"),
        "ab"
    );
    assert_eq!(
        run("getX : { r | x : Int } -> Int\ngetX r = r.x\n\nmain = String.fromInt (getX { x = 7, y = 0 } + getX { x = 3 })"),
        "10"
    );
}

#[test]
fn higher_order_functions() {
    assert_eq!(
        run("apply f x = f x\n\nmain = String.fromInt (apply (\\n -> n * 2) 21)"),
        "42"
    );
    // Partial application / currying.
    assert_eq!(
        run("add a b = a + b\n\nincrement = add 1\n\nmain = String.fromInt (increment 41)"),
        "42"
    );
    // Operator sections.
    assert_eq!(
        run("main = String.fromInt (List.foldr (+) 0 [ 1, 2, 3 ])"),
        "6"
    );
    // Composition.
    assert_eq!(
        run("f = String.fromInt >> String.length\n\nmain = String.fromInt (f 12345)"),
        "5"
    );
}

#[test]
fn pipelines() {
    assert_eq!(
        run("main =\n    List.range 1 10\n        |> List.filter (\\n -> modBy 2 n == 0)\n        |> List.map (\\n -> n * n)\n        |> List.sum\n        |> String.fromInt"),
        "220"
    );
    assert_eq!(
        run("main = String.fromInt <| 1 + 2"),
        "3"
    );
}

#[test]
fn equality_is_structural() {
    assert_eq!(
        run("main = Debug.toString ([ 1, 2 ] == [ 1, 2 ])"),
        "True"
    );
    assert_eq!(
        run("main = Debug.toString ({ a = 1 } == { a = 2 })"),
        "False"
    );
    assert_eq!(
        run("main = Debug.toString (Just [ ( 1, \"a\" ) ] == Just [ ( 1, \"a\" ) ])"),
        "True"
    );
}

#[test]
fn comparisons_work_on_structures() {
    assert_eq!(
        run("main = Debug.toString (compare ( 1, \"b\" ) ( 1, \"a\" ))"),
        "GT"
    );
    assert_eq!(
        run("main = Debug.toString (List.sort [ ( 2, \"a\" ), ( 1, \"b\" ) ])"),
        "[(1,\"b\"),(2,\"a\")]"
    );
    assert_eq!(
        run("main = Debug.toString (List.maximum [ 3, 1, 4, 1, 5 ])"),
        "Just 5"
    );
}

#[test]
fn negation_and_unary_minus() {
    assert_eq!(run("main = String.fromInt -5"), "-5");
    assert_eq!(
        run("f x = x + 1\n\nmain = String.fromInt (f -3)"),
        "-2"
    );
    assert_eq!(
        run("x = 10\n\nmain = String.fromInt (5 - x)"),
        "-5"
    );
}

#[test]
fn chars() {
    assert_eq!(run("main = String.fromChar 'x'"), "x");
    assert_eq!(
        run("main = String.fromInt (Char.toCode 'A')"),
        "65"
    );
    // Chars render with single quotes, matching elm's dev-build Debug.toString.
    assert_eq!(
        run("main = Debug.toString (String.toList \"ab\")"),
        "['a','b']"
    );
}

#[test]
fn shadowed_names_in_branches() {
    assert_eq!(
        run("f x =\n    case x of\n        Just y ->\n            y\n\n        Nothing ->\n            0\n\nmain = String.fromInt (f (Just 3) + f Nothing)"),
        "3"
    );
}

#[test]
fn nested_patterns() {
    assert_eq!(
        run("f v =\n    case v of\n        Just ( x, [ y, z ] ) ->\n            x + y + z\n\n        _ ->\n            0\n\nmain = String.fromInt (f (Just ( 1, [ 2, 3 ] )))"),
        "6"
    );
    assert_eq!(
        run("f v =\n    case v of\n        ( Just x ) as whole ->\n            Debug.toString whole ++ \"/\" ++ String.fromInt x\n\n        Nothing ->\n            \"none\"\n\nmain = f (Just 9)"),
        "Just 9/9"
    );
}

#[test]
fn type_aliases_work() {
    assert_eq!(
        run("type alias Person =\n    { name : String, age : Int }\n\ngreet : Person -> String\ngreet person =\n    \"Hi \" ++ person.name\n\nmain = greet { name = \"Anders\", age = 40 }"),
        "Hi Anders"
    );
}

#[test]
fn booleans() {
    assert_eq!(
        run("main = Debug.toString (True && not False || xor True True)"),
        "True"
    );
    assert_eq!(
        run("main = Debug.toString (1 < 2 && 2 <= 2 && 3 > 2 && 3 >= 3 && 1 /= 2)"),
        "True"
    );
}

#[test]
fn tuples() {
    assert_eq!(
        run("main = String.fromInt (Tuple.first ( 1, \"a\" ) + Tuple.second ( \"b\", 2 ))"),
        "3"
    );
    assert_eq!(
        run("main = Debug.toString (List.unzip [ ( 1, \"a\" ), ( 2, \"b\" ) ])"),
        "([1,2],[\"a\",\"b\"])"
    );
}

#[test]
fn tail_calls_do_not_grow_the_stack() {
    // One million iterations would overflow the stack without TCO.
    assert_eq!(
        run("count : Int -> Int -> Int\ncount acc n =\n    if n == 0 then\n        acc\n    else\n        count (acc + 1) (n - 1)\n\nmain = String.fromInt (count 0 1000000)"),
        "1000000"
    );
    // Tail recursion through case branches and let bodies.
    assert_eq!(
        run("sumList : Int -> List Int -> Int\nsumList acc xs =\n    case xs of\n        [] ->\n            acc\n\n        x :: rest ->\n            let\n                newAcc =\n                    acc + x\n            in\n            sumList newAcc rest\n\nmain = String.fromInt (sumList 0 (List.range 1 100000))"),
        "5000050000"
    );
    // `f = \\x -> ...` style definitions also get the optimization.
    assert_eq!(
        run("loop : Int -> Int\nloop =\n    \\n ->\n        if n > 0 then\n            loop (n - 1)\n        else\n            n\n\nmain = String.fromInt (loop 500000)"),
        "0"
    );
}

#[test]
fn non_tail_recursion_still_works() {
    // The argument swap must use temporaries: `swap a b = swap b a` style.
    assert_eq!(
        run("gcd : Int -> Int -> Int\ngcd a b =\n    if b == 0 then\n        a\n    else\n        gcd b (modBy b a)\n\nmain = String.fromInt (gcd 1071 462)"),
        "21"
    );
}

/// A tail call assigns the loop's parameters one at a time, so an argument that
/// reads a parameter still to be assigned needs a temporary. An argument that
/// reads anything else does not, and skipping the temporary there is what keeps
/// `_v` out of the debugger's scope list — but only the *second* of those is
/// safe, and confusing the two silently corrupts the loop.
#[test]
fn a_tail_call_that_swaps_its_arguments_keeps_them_distinct() {
    // Bare parameters in swapped order: eliding here would assign `a = b` and
    // then `b = a`, leaving both holding the old `b`.
    assert_eq!(
        run("swap : Int -> Int -> Int -> Int\nswap a b n =\n    if n == 0 then\n        a * 100 + b\n    else\n        swap b a (n - 1)\n\nmain = String.fromInt (swap 1 2 3)"),
        "201"
    );
    // An even number of swaps must come back to where it started.
    assert_eq!(
        run("swap : Int -> Int -> Int -> Int\nswap a b n =\n    if n == 0 then\n        a * 100 + b\n    else\n        swap b a (n - 1)\n\nmain = String.fromInt (swap 1 2 4)"),
        "102"
    );
    // Locals and parameters mixed, with the local reading a parameter that is
    // itself reassigned: the local is computed first, so it must carry the old
    // value forward even though its own binding needs no temporary.
    assert_eq!(
        // (1,2) -> (2,2) -> (2,3) -> (3,3), so 3 * 100 + 3.
        run("go : Int -> Int -> Int -> Int\ngo a b n =\n    if n == 0 then\n        a * 100 + b\n    else\n        let\n            fromA =\n                a + 1\n        in\n        go b fromA (n - 1)\n\nmain = String.fromInt (go 1 2 3)"),
        "303"
    );
}

/// A tail-recursive function becomes a `while` loop that reassigns its
/// parameters, so a `let` in its body is entered afresh on every pass. A closure
/// made there must capture *that* pass's value — which is what Elm means, and
/// what block scoping gives. Function-scoped `var` would hand every closure the
/// one binding, so they would all report the last iteration's value.
#[test]
fn closures_made_in_a_loop_capture_their_own_iteration() {
    assert_eq!(
        run("adders : Int -> List (Int -> Int) -> List (Int -> Int)\nadders n acc =\n    if n == 0 then\n        acc\n\n    else\n        let\n            step =\n                n\n        in\n        adders (n - 1) ((\\x -> x + step) :: acc)\n\nmain = String.fromInt (List.sum (List.map (\\f -> f 0) (adders 3 [])))"),
        // 1 + 2 + 3, not 3 × the last value.
        "6"
    );
    // The same through a `case` branch's pattern bindings rather than a `let`.
    assert_eq!(
        run("collect : List Int -> List (() -> Int) -> List (() -> Int)\ncollect xs acc =\n    case xs of\n        [] ->\n            acc\n\n        first :: rest ->\n            collect rest ((\\_ -> first) :: acc)\n\nmain = String.fromInt (List.sum (List.map (\\f -> f ()) (collect [ 1, 2, 3 ] [])))"),
        "6"
    );
}

/// A `case` on a field path reads that path where it stands instead of aliasing
/// it, which is only sound because every read happens before anything is
/// reassigned. A tail-recursive function is where that could break: it assigns
/// its parameters on the way round the loop, so a path rooted at one would read
/// differently after. The bindings are emitted ahead of the branch body and the
/// assignment happens in tail position, so they cannot cross — this pins it.
#[test]
fn a_case_on_a_field_path_inside_a_loop_reads_the_current_value() {
    // 4 + 3 + 2 + 1, accumulated through a record that the loop replaces.
    assert_eq!(
        run("type Step\n    = Continue Int\n    | Stop Int\n\n\nloop : { step : Step, acc : Int } -> Int\nloop state =\n    case state.step of\n        Continue n ->\n            loop\n                { step =\n                    if n <= 1 then\n                        Stop (state.acc + n)\n\n                    else\n                        Continue (n - 1)\n                , acc = state.acc + n\n                }\n\n        Stop total ->\n            total\n\n\nmain = String.fromInt (loop { step = Continue 4, acc = 0 })"),
        "10"
    );
    // A nested path (`state.inner.step`) rooted at the same reassigned parameter.
    assert_eq!(
        run("type Step\n    = Continue Int\n    | Stop Int\n\n\nloop : { inner : { step : Step }, acc : Int } -> Int\nloop state =\n    case state.inner.step of\n        Continue n ->\n            loop\n                { inner =\n                    { step =\n                        if n <= 1 then\n                            Stop 0\n\n                        else\n                            Continue (n - 1)\n                    }\n                , acc = state.acc + n\n                }\n\n        Stop _ ->\n            state.acc\n\n\nmain = String.fromInt (loop { inner = { step = Continue 4 }, acc = 0 })"),
        "10"
    );
}

#[test]
fn dicts() {
    assert_eq!(
        run("main = Debug.toString (Dict.get \"b\" (Dict.fromList [ ( \"a\", 1 ), ( \"b\", 2 ) ]))"),
        "Just 2"
    );
    assert_eq!(
        run("main =\n    Dict.empty\n        |> Dict.insert 3 \"three\"\n        |> Dict.insert 1 \"one\"\n        |> Dict.insert 2 \"two\"\n        |> Dict.remove 2\n        |> Debug.toString"),
        "Dict.fromList [(1,\"one\"),(3,\"three\")]"
    );
    assert_eq!(
        run("main = Debug.toString (Dict.update \"k\" (Maybe.map (\\n -> n + 1)) (Dict.singleton \"k\" 1))"),
        "Dict.fromList [(\"k\",2)]"
    );
    assert_eq!(
        run("counts words =\n    List.foldl (\\w d -> Dict.update w (\\m -> Just (Maybe.withDefault 0 m + 1)) d) Dict.empty words\n\nmain = Debug.toString (counts [ \"a\", \"b\", \"a\" ])"),
        "Dict.fromList [(\"a\",2),(\"b\",1)]"
    );
    assert_eq!(
        run("main = Debug.toString (Dict.union (Dict.fromList [ ( 1, \"L\" ) ]) (Dict.fromList [ ( 1, \"R\" ), ( 2, \"R\" ) ]))"),
        "Dict.fromList [(1,\"L\"),(2,\"R\")]"
    );
}

#[test]
fn sets() {
    assert_eq!(
        run("main = Debug.toString (Set.toList (Set.fromList [ 3, 1, 2, 1, 3 ]))"),
        "[1,2,3]"
    );
    assert_eq!(
        run("main = Debug.toString (Set.member 2 (Set.fromList [ 1, 2 ]))"),
        "True"
    );
    assert_eq!(
        run("main = Debug.toString (Set.toList (Set.intersect (Set.fromList [ 1, 2, 3 ]) (Set.fromList [ 2, 3, 4 ])))"),
        "[2,3]"
    );
}

#[test]
fn arrays() {
    assert_eq!(
        run("main = Debug.toString (Array.get 1 (Array.fromList [ 10, 20, 30 ]))"),
        "Just 20"
    );
    assert_eq!(
        run("main = Debug.toString (Array.toList (Array.set 0 99 (Array.initialize 3 (\\i -> i * i))))"),
        "[99,1,4]"
    );
    assert_eq!(
        run("main = String.fromInt (Array.foldl (+) 0 (Array.push 4 (Array.fromList [ 1, 2, 3 ])))"),
        "10"
    );
}

#[test]
fn bitwise() {
    assert_eq!(
        run("main = String.fromInt (Bitwise.and 12 10)"),
        "8"
    );
    assert_eq!(
        run("main = String.fromInt (Bitwise.shiftLeftBy 4 1 + Bitwise.shiftRightZfBy 1 6)"),
        "19"
    );
}

#[test]
fn string_extras() {
    assert_eq!(
        run("main = Debug.toString (String.uncons \"abc\")"),
        "Just ('a',\"bc\")"
    );
    assert_eq!(
        run("main = Debug.toString (String.indexes \"a\" \"banana\")"),
        "[1,3,5]"
    );
    assert_eq!(
        run("main = Debug.toString (String.any Char.isDigit \"abc1\")"),
        "True"
    );
}

#[test]
fn codegen_branches() {
    // Char and negative-int patterns.
    assert_eq!(
        run("grade c =\n    case c of\n        'a' ->\n            \"top\"\n\n        _ ->\n            \"other\"\n\nsign n =\n    case n of\n        -1 ->\n            \"neg\"\n\n        _ ->\n            \"non-neg\"\n\nmain = grade 'a' ++ \"/\" ++ sign -1"),
        "top/neg"
    );
    // String patterns and unit patterns.
    assert_eq!(
        run("f s =\n    case s of\n        \"yes\" ->\n            1\n\n        _ ->\n            0\n\ng () = 2\n\nmain = String.fromInt (f \"yes\" + g ())"),
        "3"
    );
    // String escapes in generated literals.
    assert_eq!(
        run("main = String.length \"a\\tb\\r\\nc\\u{0007}\""),
        "7"
    );
    // Float scientific notation survives codegen.
    assert_eq!(run("main = String.fromFloat 1.0e21"), "1e+21");
    // Shadowing a recursive function's name inside a let.
    assert_eq!(
        run("f n =\n    let\n        g =\n            \\x -> x\n    in\n    if n == 0 then\n        0\n    else\n        f (g (n - 1))\n\nmain = String.fromInt (f 3)"),
        "0"
    );
    // Record pattern in a case branch.
    assert_eq!(
        run("f v =\n    case v of\n        { name } ->\n            name\n\nmain = f { name = \"rec\" }"),
        "rec"
    );
}

#[test]
fn lone_surrogate_escapes_round_trip_like_elm() {
    // Elm's strings are UTF-16 and accept lone surrogate escapes (e.g. the
    // regex ranges in wolfadex/elm-ansi). alm smuggles each lone surrogate
    // through as a private-use scalar and JS codegen re-emits it as `\uXXXX`.
    // Expected lengths verified against stock elm 0.19.1.
    assert_eq!(run("main = String.fromInt (String.length \"\\u{D800}\")"), "1");
    assert_eq!(
        run("main = String.fromInt (String.length \"[\\u{D800}-\\u{DBFF}]\")"),
        "5"
    );
    // Lone low surrogate and a lone high surrogate mixed with plain chars.
    assert_eq!(
        run("main = String.fromInt (String.length \"a\\u{D800}b\\u{DC00}c\")"),
        "5"
    );
    // A surrogate PAIR escape must still combine into one astral char (2 units).
    assert_eq!(run("main = String.fromInt (String.length \"\\u{1F600}\")"), "2");
    assert_eq!(
        run("main = String.fromInt (String.length (String.reverse \"a\\u{D800}c\"))"),
        "3"
    );

    // The generated JS must reproduce the lone surrogate as a `\uD800` escape,
    // byte-for-byte like stock elm (not a replacement char or raw UTF-8).
    let js = common::compile_single(
        "Test.elm",
        "module Test exposing (..)\n\nmain = \"a\\u{D800}b\\u{DC00}c\"",
    );
    assert!(
        js.contains("'a\\uD800b\\uDC00c'"),
        "expected lone surrogate escapes in generated JS, got a literal like: {}",
        js.lines().find(|l| l.contains("Main$main") || l.contains("Test$main")).unwrap_or("<none>")
    );
}

#[test]
fn dependency_sorting_walks_every_expression_shape() {
    // Every definition references ones defined later, through a different
    // expression form each time, so the reference walker visits them all.
    assert_eq!(
        run("viaUpdate = { viaRecord | a = viaAccess }\n\nviaRecord = { a = viaTuple }\n\nviaAccess = viaPair.first\n\nviaPair = { first = viaTuple }\n\nviaTuple = Tuple.first ( viaNegate, 0 )\n\nviaNegate = -viaIf\n\nviaIf =\n    if viaCase > 0 then\n        viaCase\n    else\n        0\n\nviaCase =\n    case viaList of\n        [ x ] ->\n            x\n\n        _ ->\n            0\n\nviaList = [ viaLet ]\n\nviaLet =\n    let\n        ( a, _ ) =\n            ( viaCall, 1 )\n    in\n    a\n\nviaCall = identity base\n\nbase = 42\n\nmain = String.fromInt viaUpdate.a"),
        "-42"
    );
    // The same shapes inside a let block (the direct-reference walker).
    assert_eq!(
        run("main =\n    let\n        viaUpdate =\n            { viaRecord | a = viaAccess }\n\n        viaRecord =\n            { a = 0 }\n\n        viaAccess =\n            viaPair.first\n\n        viaPair =\n            { first = viaTuple }\n\n        viaTuple =\n            Tuple.first ( viaNegate, 0 )\n\n        viaNegate =\n            -viaIf\n\n        viaIf =\n            if viaCase > 0 then\n                viaCase\n            else\n                0\n\n        viaCase =\n            case viaList of\n                [ x ] ->\n                    x\n\n                _ ->\n                    0\n\n        viaList =\n            [ base ]\n\n        base =\n            42\n    in\n    String.fromInt viaUpdate.a"),
        "-42"
    );
}

#[test]
fn sorting_numbers_the_engine_cannot_sort_for_us() {
    // `List.sort` and `List.sortBy` hand numbers to the engine's typed-array
    // sort, which orders -0 before 0 and puts NaN last. Elm's comparison says
    // -0 and 0 are equal (so they stay in the order they came) and that NaN is
    // greater than everything from either side, so lists holding either are
    // sorted the way elm sorts them. The expected text is elm 0.19's output.
    let out = run(
        r#"inv : List Float -> String
inv xs =
    String.join "," (List.map (\x -> String.fromFloat (1 / x)) xs)


show : List Float -> String
show xs =
    String.join "," (List.map String.fromFloat xs)


main =
    String.join "|"
        [ inv (List.sort [ 0, negate 0, -1 ])
        , inv (List.sort [ negate 0, 0, 1 ])
        , show (List.sort [ 2, 0 / 0, 1, 3, 0 ])
        , show (List.sort [ 0 / 0, 2, 1 ])
        , inv (List.sortBy identity [ 0, negate 0, -1 ])
        , inv (List.sortBy identity [ negate 0, 0, 1 ])
        , show (List.sortBy identity [ 2, 0 / 0, 1, 3, 0 ])
        , show (List.sortBy (\x -> x * 0.5) [ 0 / 0, 2, 1 ])
        , show (List.sortBy negate [ 3, 1, 2, 1.5 ])
        ]
"#,
    );
    assert_eq!(
        out,
        "-1,Infinity,-Infinity|-Infinity,Infinity,1|2,NaN,0,1,3|NaN,1,2|-1,Infinity,-Infinity|-Infinity,Infinity,1|2,NaN,0,1,3|NaN,1,2|3,2,1.5,1"
    );
}

#[test]
fn a_function_made_in_a_loop_sees_its_own_turn() {
    // A tail call is a jump that assigns the parameters, and a JS closure sees
    // the variable, not the value: a function made on one turn of the loop and
    // called after it must still see that turn's `n`. The parameter is copied
    // per turn for those, and only for those: the last element is a function
    // that `List.map` calls there and then, which needs no copy.
    let out = run(
        r#"keepers : List (Int -> Int) -> Int -> List (Int -> Int)
keepers acc n =
    if n <= 0 then
        acc

    else
        let
            scaled =
                \y -> y * n
        in
        keepers
            (List.map (\x y -> x + y + n) [ 100 ]
                ++ List.map (\x -> \y -> x + y - n) [ 200 ]
                ++ [ List.foldl (\_ f -> f) (\y -> y + 1000 * n) [ 1, 2 ] ]
                ++ List.map (always scaled) [ 0 ]
                ++ [ [ 5, 6 ] |> List.map (\x y -> x * y * n) |> List.foldl (\f g -> \y -> f y + g y) identity ]
                ++ [ always (List.sum (List.map (\x -> x * n) [ 1, 2, 3 ]) + ([ 4, 5 ] |> List.filter (\x -> x > n) |> List.length)) ]
                ++ acc
            )
            (n - 1)


main : String
main =
    keepers [] 3
        |> List.map (\keeper -> String.fromInt (keeper 1))
        |> String.join ","
"#,
    );
    assert_eq!(out, "102,200,1001,1,12,8,103,199,2001,2,23,14,104,198,3001,3,34,20");
}

#[test]
fn recursion_that_is_a_loop() {
    // A call to itself that a function makes last, or conses onto, or has on
    // the right of `||` or `&&`, is a jump: none of these runs out of stack,
    // however long the list.
    let out = run(
        r#"map f xs =
    case xs of
        [] ->
            []

        x :: rest ->
            f x :: map f rest


keep ok xs =
    case xs of
        [] ->
            []

        x :: rest ->
            if ok x then
                x :: keep ok rest

            else
                keep ok rest


join xs ys =
    case xs of
        [] ->
            ys

        x :: rest ->
            x :: join rest ys


between sep xs =
    case xs of
        x :: ((_ :: _) as rest) ->
            x :: sep :: between sep rest

        _ ->
            xs


has wanted xs =
    case xs of
        [] ->
            False

        x :: rest ->
            x == wanted || has wanted rest


sorted xs =
    case xs of
        a :: ((b :: _) as rest) ->
            a <= b && sorted rest

        _ ->
            True


main =
    let
        long =
            List.range 1 300000
    in
    [ List.sum (map (\x -> x + 1) long)
    , List.length (keep (\x -> modBy 3 x == 0) long)
    , List.length (join long long)
    , List.length (between 0 long)
    , if has 300000 long then 1 else 0
    , if has 0 long then 1 else 0
    , if sorted long then 1 else 0
    , if sorted (join long long) then 1 else 0
    ]
        |> List.map String.fromInt
        |> String.join ","
"#,
    );
    assert_eq!(out, "45000450000,100000,600000,599999,1,0,1,0");
}

#[test]
fn concat_of_a_long_list() {
    // `List.concat` passed each inner list to `push.apply`, as that many
    // arguments: a few hundred thousand overflowed the stack.
    let out = run(
        r#"main =
    String.fromInt (List.length (List.concat [ List.range 1 400000, [ 0 ], List.range 1 400000 ]))
        ++ ","
        ++ String.fromInt (List.sum (List.concatMap (\x -> List.range 1 x) [ 300000, 2 ]))
"#,
    );
    assert_eq!(out, "800001,45000150003");
}

// A `case` or a `let` in the middle of an expression is written as statements
// in front of the statement it is in. What was written before it is still
// worked out before it, which `Debug.log` shows.
#[test]
fn hoisted_statements_keep_the_order_things_are_worked_out_in() {
    let source = include_str!("fixtures/HoistOrder.elm");
    let javascript = common::compile_single("Test.elm", source);
    // No function is made and called on the spot for any of them.
    let order = javascript.lines().find(|l| l.starts_with("var $Test$order = ")).expect("order is there");
    assert!(!order.contains("(function () {"), "{order}");
    let js_path = common::write_js("e2e", &javascript);
    let out = common::run_node(
        &format!("console.log(require({:?}).Elm['Test']['main']);", js_path.to_str().unwrap()),
        &javascript,
    );
    let logged: Vec<&str> = out.lines().map(|l| l.split(':').next().unwrap()).collect();
    assert_eq!(
        logged[..logged.len() - 1],
        ["a", "m", "x", "c", "t1", "k", "l1", "l2", "l3", "p", "q", "left", "right", "left2", "s1", "s2", "s3", "u1", "u2", "c1", "c2", "c3"]
    );
    assert_eq!(out.lines().last().unwrap(), "((123,(1,2),[1,1,3]),({ p = 1, q = 1 },True,True),(3,{ p = 5, q = 6 },2))");
}

// `modBy` by a number written at the call is arithmetic, in one of three
// shapes: a remainder and a test, two remainders where no statement can go in
// front, and the remainder alone where the question is whether it is zero.
// Each gives what the call gave (but for the sign of a zero), and nothing on
// the right of `&&` is worked out ahead of the left.
#[test]
fn mod_by_a_number_written_there_is_arithmetic() {
    let source = include_str!("fixtures/ModBy.elm");
    let javascript = common::compile_via_project("Test", source);
    let line = |name: &str| {
        let start = format!("var $Test${name} = ");
        javascript.lines().find(|l| l.starts_with(&start)).unwrap_or_else(|| panic!("{name} is there"))
    };
    assert!(!javascript.lines().any(|l| l.starts_with("var $Test$") && l.contains("$Basics$modBy")));
    assert!(line("small").contains(" % 7); return (") && line("small").contains("< 0 ? "), "{}", line("small"));
    assert!(line("large").contains("< 0 ? "), "{}", line("large"));
    assert!(line("divides").contains("((n % 3) === 0)") && line("divides").contains("((n % 4) !== 0)"), "{}", line("divides"));
    assert!(line("lazily").contains(" % 2) + 2) % 2)"), "{}", line("lazily"));
    let js_path = common::write_js("e2e", &javascript);
    let out = common::run_node(
        &format!("console.log(require({:?}).Elm['Test']['main']);", js_path.to_str().unwrap()),
        &javascript,
    );
    let logged: Vec<&str> = out.lines().collect();
    assert_eq!(
        logged[..logged.len() - 1],
        ["left: False", "left: True", "right: 3", "first: 4", "second: 12", "asked: -12", "asked: -5", "asked: 0", "asked: 7", "asked: 60"]
    );
    assert_eq!(
        out.lines().last().unwrap(),
        r#"["[6,0,6,0,1,6,0,1,4]","[2147483646,0,2147483646,0,1,2147483646,0,1,463873244]","([False,True,False],False,True)","([5,1,3,1],6,943450445)","(Infinity,Infinity)","[(True,False,False),(False,True,True),(True,False,True),(False,True,False),(True,False,True)]"]"#
    );
}

// A function given some of its arguments, and two functions joined by `>>`
// or `<<`, are each one function that calls by name, where the function is
// known to do nothing until it has them all. What has to be worked out to
// have the function is worked out once, in the order written, and a function
// made in a loop holds the values of its own turn. A function of two given
// one is left as the call it is, which gives just such a function.
#[test]
fn functions_short_of_arguments_and_joined_are_one_function() {
    let source = include_str!("fixtures/Partials.elm");
    let javascript = common::compile_via_project("Test", source);
    let line = |name: &str| {
        let start = format!("var $Test${name} = ");
        javascript.lines().find(|l| l.starts_with(&start)).unwrap_or_else(|| panic!("{name} is there"))
    };
    for name in ["joined", "held", "local", "shapes", "kernel", "increment", "tripled"] {
        let line = line(name);
        assert!(!line.contains("$Basics$compose") && !line.contains("A2($Test$"), "{line}");
        assert!(!line.contains("$Test$scale("), "{line}");
    }
    assert!(line("held").contains("_List_Cons($Test$adder(i), "), "{}", line("held"));
    assert!(line("joined").contains("return $Test$scale.f(2, $c2, $Test$adder.f($c1, $c3));"), "{}", line("joined"));
    // `curried` takes one argument: it is called where it is written.
    assert!(line("joined").contains(" = $Test$curried(n);"), "{}", line("joined"));
    // The local that was only ever called is not made.
    assert!(!line("local").contains("let both") && line("local").contains("$Test$scale.f(n, 2, 3)"), "{}", line("local"));
    assert!(line("shapes").contains("$Test$Box(n)"), "{}", line("shapes"));
    assert!(line("tripled").starts_with("var $Test$tripled = function"), "{}", line("tripled"));
    let js_path = common::write_js("e2e", &javascript);
    let out = common::run_node(
        &format!("console.log(require({:?}).Elm['Test']['main']);", js_path.to_str().unwrap()),
        &javascript,
    );
    let logged: Vec<&str> = out.lines().collect();
    assert_eq!(
        logged[..logged.len() - 1],
        ["r1: 4", "r2: 1", "l1: 4", "l2: 1", "curried: 8", "curried: 10", "step: 5"]
    );
    assert_eq!(
        out.lines().last().unwrap(),
        r#"["([29,35,19,-50,18,25],5,[-4,-7])","[2,2,5,3,4,8,4,6,11]","(20,38,[11,12])","([3,6,0],([2,5],[\"11\",\"55\"],182))"]"#
    );
}

// `Maybe.map` and the like are written out as the `case` they are where that
// lets something be seen: a function written there, or a result taken apart at
// once. A call that neither applies to stays a call. What the call would have
// worked out first is still worked out first.
#[test]
fn maybe_and_result_functions_are_written_out_where_it_pays() {
    let source = include_str!("fixtures/JsCombinators.elm");
    // (As a project: that is where a module's own functions are known.)
    let javascript = common::compile_via_project("Test", source);
    let line = |name: &str| {
        let start = format!("var $Test${name} = ");
        javascript.lines().find(|l| l.starts_with(&start)).unwrap_or_else(|| panic!("{name} is there"))
    };
    let calls = ["$Maybe$map", "$Maybe$andThen", "$Maybe$withDefault", "$Result$map", "Missing case branch"];
    assert!(line("lone").contains("$Maybe$map.f($Test$inc, m)"), "{}", line("lone"));
    for name in ["chain", "withLambda", "partial", "curried", "point", "defaulted", "thunks"] {
        let line = line(name).replace("$Maybe$map.f($Test$inc, m)", "");
        assert!(calls.iter().all(|call| !line.contains(call)), "{line}");
    }
    // A constructor of a record given every field is the record, and a
    // function called where it is written is its body.
    assert!(line("origin").contains("return { x: ") && !line("origin").contains("_Record_ctor"), "{}", line("origin"));
    assert!(!line("onTheSpot").contains("function ("), "{}", line("onTheSpot"));
    // A function that outlives the turn of the loop reads a variable of that
    // turn, not the loop's own.
    assert!(line("thunks").contains("let v = m.a;"), "{}", line("thunks"));
    let js_path = common::write_js("e2e", &javascript);
    let out = common::run_node(
        &format!("console.log(require({:?}).Elm['Test']['main']);", js_path.to_str().unwrap()),
        &javascript,
    );
    let logged: Vec<&str> = out.lines().collect();
    assert_eq!(
        logged[..logged.len() - 1],
        [
            "scale: 3", "subject: Just 4", "scale: 3", "subject: Nothing",
            "one: 1", "adder: 10", "curried: Just 5", "one: 1", "adder: 10", "curried: Nothing",
            "px: 1", "py: 2", "first: 3", "second: 4",
            "default: 7", "defaulted: Just 1", "default: 7", "defaulted: Nothing",
        ]
    );
    assert_eq!(
        out.lines().last().unwrap(),
        r#"["(Just 2,3,0)","(Just 8,6,-1)","(15,-1)","(Ok { x = 1, y = 2 },Err 15,Err 17)","(({ x = 1, y = 2 },12),(2,7))","([3,2,1],10,0)"]"#
    );
}
