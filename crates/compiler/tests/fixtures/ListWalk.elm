module Test exposing (main)

-- Lists walked by hand, every way a hand can do it. Each function here has a
-- kernel or a plainer function that computes the same thing, and `main`
-- prints both, so a wrong walk shows up as a pair that differs.


-- THE LISTS

{-| One chunk. -}
dense : Int -> List Int
dense n =
    List.range 1 n


{-| Built one cons at a time: several chunks, growing. -}
consed : Int -> List Int
consed n =
    let
        go i acc =
            if i <= 0 then
                acc

            else
                go (i - 1) (i :: acc)
    in
    go n []


{-| Chunks of every size, joined: a walk crosses from one to the next often. -}
ragged : Int -> List Int
ragged n =
    List.concatMap (\i -> List.range (i * 10) (i * 10 + modBy 4 i)) (List.range 1 n)
        ++ consed 5
        ++ [ 7 ]
        ++ dense 3


lists : List (List Int)
lists =
    [ [], [ 1 ], [ 1, 2 ], dense 3, dense 40, consed 1, consed 2, consed 9, consed 70, ragged 12, 0 :: dense 20, List.drop 3 (dense 20), List.drop 5 (consed 30) ]



-- NOT IN TAIL POSITION


sum : List Int -> Int
sum xs =
    case xs of
        [] ->
            0

        x :: rest ->
            x + sum rest


{-| The call is given something that is not a local: it goes the ordinary way. -}
sumEveryOther : List Int -> Int
sumEveryOther xs =
    case xs of
        [] ->
            0

        x :: rest ->
            x + sumEveryOther (List.drop 1 rest)


count : (a -> Bool) -> List a -> Int
count keep xs =
    case xs of
        [] ->
            0

        x :: rest ->
            if keep x then
                1 + count keep rest

            else
                count keep rest



-- A CONS ONTO THE CALL


map : (a -> b) -> List a -> List b
map f xs =
    case xs of
        [] ->
            []

        x :: rest ->
            f x :: map f rest


filter : (a -> Bool) -> List a -> List a
filter keep xs =
    case xs of
        [] ->
            []

        x :: rest ->
            if keep x then
                x :: filter keep rest

            else
                filter keep rest


{-| Ends in a list that is not empty. -}
append : List a -> List a -> List a
append xs ys =
    case xs of
        [] ->
            ys

        x :: rest ->
            x :: append rest ys


{-| Two elements a round. -}
double : List a -> List a
double xs =
    case xs of
        [] ->
            []

        x :: rest ->
            x :: x :: double rest


{-| Two at a time, and three ways to stop. -}
pairSums : List Int -> List Int
pairSums xs =
    case xs of
        a :: b :: rest ->
            (a + b) :: pairSums rest

        [ a ] ->
            [ a, a ]

        [] ->
            [ -1 ]


{-| The two lists change places on every call. -}
interleave : List a -> List a -> List a
interleave xs ys =
    case xs of
        [] ->
            ys

        x :: rest ->
            x :: interleave ys rest


{-| What is in front of the call is itself made by walking a list. -}
tails : List a -> List (List a)
tails xs =
    case xs of
        [] ->
            [ [] ]

        _ :: rest ->
            xs :: tails rest


intersperse : a -> List a -> List a
intersperse sep xs =
    case xs of
        [] ->
            []

        [ x ] ->
            [ x ]

        x :: rest ->
            x :: sep :: intersperse sep rest


{-| A cons onto the call in one branch, the call alone in another, neither in a third. -}
squash : List Int -> List Int
squash xs =
    case xs of
        a :: b :: rest ->
            if a == b then
                squash (b :: rest)

            else if a > b then
                a :: squash (b :: rest)

            else
                a :: b :: squash rest

        _ ->
            xs


zipWith : (a -> b -> c) -> List a -> List b -> List c
zipWith f xs ys =
    case xs of
        [] ->
            []

        x :: xrest ->
            case ys of
                [] ->
                    []

                y :: yrest ->
                    f x y :: zipWith f xrest yrest


zipTupled : List a -> List b -> List ( a, b )
zipTupled xs ys =
    case ( xs, ys ) of
        ( x :: xrest, y :: yrest ) ->
            ( x, y ) :: zipTupled xrest yrest

        _ ->
            []


{-| Lists of lists: the head of one walk is the list of another. -}
flatten : List (List a) -> List a
flatten xss =
    case xss of
        [] ->
            []

        [] :: rest ->
            flatten rest

        (x :: xs) :: rest ->
            x :: flatten (xs :: rest)


firsts : List (List Int) -> List Int
firsts xss =
    case xss of
        [] ->
            []

        (x :: y :: _) :: rest ->
            (x * 100 + y) :: firsts rest

        (x :: _) :: rest ->
            x :: firsts rest

        [] :: rest ->
            0 :: firsts rest



-- IN TAIL POSITION


sumLoop : Int -> List Int -> Int
sumLoop acc xs =
    case xs of
        [] ->
            acc

        x :: rest ->
            sumLoop (acc + x) rest


reverseOnto : List a -> List a -> List a
reverseOnto acc xs =
    case xs of
        [] ->
            acc

        x :: rest ->
            reverseOnto (x :: acc) rest


{-| The list itself is the answer. -}
dropWhile : (a -> Bool) -> List a -> List a
dropWhile drop xs =
    case xs of
        [] ->
            []

        x :: rest ->
            if drop x then
                dropWhile drop rest

            else
                xs


{-| The list itself, wanted in more than one place. -}
dropUntilSorted : List Int -> List Int
dropUntilSorted xs =
    case xs of
        a :: b :: rest ->
            if a > b then
                dropUntilSorted (b :: rest)

            else if a == b then
                xs

            else if a + 1 == b then
                a :: xs

            else
                xs ++ xs

        _ ->
            xs


{-| The tail is matched on, handed on and kept, all three. -}
suffixes : List (List a) -> List a -> List (List a)
suffixes acc xs =
    case xs of
        [] ->
            acc

        _ :: rest ->
            suffixes (rest :: acc) rest


{-| The tail goes into a function that is called later. -}
laters : List (() -> Int) -> List Int -> List (() -> Int)
laters acc xs =
    case xs of
        [] ->
            acc

        x :: rest ->
            laters ((\() -> x + List.length rest + List.length xs) :: acc) rest


{-| A parameter that is not a list goes into a function that is called later. -}
countdown : List (() -> Int) -> Int -> Int -> List (() -> Int)
countdown acc step n =
    if n <= 0 then
        acc

    else
        countdown ((\() -> n * step) :: acc) step (n - step)


{-| The functions a loop makes, of three kinds that are still there after the
turn that made them, and one kind that is not. Each has to see `n` as it was
on its own turn.

  - `List.map` given a function of two arguments makes a list of functions,
    each holding the one it was given.
  - a function that returns a function.
  - a function that is only passed along, by name.
  - and the one called then and there, which makes nothing that lasts.

(A fourth kind, a function that is where a fold starts and so is what the fold
returns, is in the JavaScript tests: wasm-gc cannot yet call a function that
has been through a kernel as a plain value.)

-}
keepers : List (Int -> Int) -> Int -> List (Int -> Int)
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
                ++ List.map (always scaled) [ 0 ]
                ++ [ always (List.sum (List.map (\x -> x * n) [ 1, 2, 3 ]) + ([ 4, 5 ] |> List.filter (\x -> x > n) |> List.length)) ]
                ++ acc
            )
            (n - 1)


{-| The whole list under another name. -}
lastTwo : List a -> List a
lastTwo xs =
    case xs of
        _ :: ((_ :: _ :: _) as more) ->
            lastTwo more

        whole ->
            whole


member : a -> List a -> Bool
member wanted xs =
    case xs of
        [] ->
            False

        x :: rest ->
            x == wanted || member wanted rest


allBelow : Int -> List Int -> Bool
allBelow limit xs =
    case xs of
        [] ->
            True

        x :: rest ->
            x < limit && allBelow limit rest


{-| Both parameters are walked, and they change places. -}
alternate : List a -> List a -> List a -> List a
alternate acc xs ys =
    case xs of
        [] ->
            List.reverse acc ++ ys

        x :: rest ->
            alternate (x :: acc) ys rest


{-| The parameter is handed on as it is in one branch and stepped in another. -}
skip : Int -> List Int -> Int
skip n xs =
    if n > 0 then
        skip (n - 1) xs

    else
        case xs of
            [] ->
                0

            x :: rest ->
                if x < 0 then
                    skip 2 rest

                else
                    x + skip 0 rest


{-| A function of its own inside, tail calls and others. -}
runs : List Int -> List (List Int)
runs xs =
    let
        go current acc left =
            case left of
                [] ->
                    List.reverse (List.reverse current :: acc)

                x :: rest ->
                    case current of
                        [] ->
                            go [ x ] acc rest

                        c :: _ ->
                            if x == c + 1 then
                                go (x :: current) acc rest

                            else
                                go [ x ] (List.reverse current :: acc) rest

        total left =
            case left of
                [] ->
                    0

                x :: rest ->
                    x + total rest
    in
    if total xs < 0 then
        []

    else
        go [] [] xs


type Tree
    = Leaf
    | Node (List Tree)


{-| The list is inside something else. -}
size : Tree -> Int
size tree =
    case tree of
        Leaf ->
            1

        Node [] ->
            1

        Node (first :: rest) ->
            size first + size (Node rest)


type alias Model =
    { items : List Int, total : Int }


{-| The list is a field. -}
drain : Model -> Model
drain model =
    case model.items of
        [] ->
            model

        x :: rest ->
            drain { model | items = rest, total = model.total + x }



-- THE CHECKS


tree : Int -> Tree
tree depth =
    if depth <= 0 then
        Leaf

    else
        Node (List.map (\i -> tree (depth - 1 - modBy 2 i)) (List.range 1 3))


same : String -> a -> a -> String
same name got expected =
    if got == expected then
        name

    else
        name ++ " DIFFERS: " ++ Debug.toString got ++ " /= " ++ Debug.toString expected


each : String -> (List Int -> a) -> (List Int -> a) -> String
each name mine theirs =
    same name (List.map mine lists) (List.map theirs lists)


main : String
main =
    let
        even x =
            modBy 2 x == 0
    in
    String.join "\n"
        [ each "sum" sum List.sum
        , each "sumEveryOther" sumEveryOther (\xs -> List.sum (List.map Tuple.second (List.filter (\( i, _ ) -> even i) (List.indexedMap Tuple.pair xs))))
        , each "count" (count even) (\xs -> List.length (List.filter even xs))
        , each "map" (map (\x -> x * 3)) (List.map (\x -> x * 3))
        , each "filter" (filter even) (List.filter even)
        , each "append" (\xs -> append xs (consed 4)) (\xs -> xs ++ consed 4)
        , each "append to nothing" (\xs -> append xs []) identity
        , each "double" double (List.concatMap (\x -> [ x, x ]))
        , each "pairSums" pairSums
            (\xs ->
                let
                    go ys =
                        case List.take 2 ys of
                            [ a, b ] ->
                                (a + b) :: go (List.drop 2 ys)

                            [ a ] ->
                                [ a, a ]

                            _ ->
                                [ -1 ]
                in
                go xs
            )
        , each "interleave" (\xs -> interleave xs (List.map negate xs)) (List.concatMap (\x -> [ x, negate x ]))
        , each "interleave uneven" (\xs -> List.length (interleave xs (consed 3))) (\xs -> List.length xs + 3)
        , each "tails" tails (\xs -> List.map (\i -> List.drop i xs) (List.range 0 (List.length xs)))
        , each "intersperse" (intersperse 0) (List.intersperse 0)
        , each "squash" (\xs -> List.sum (squash (xs ++ List.reverse xs ++ xs))) (\xs -> List.sum (squashPlain (xs ++ List.reverse xs ++ xs)))
        , each "zipWith" (\xs -> zipWith (+) xs (List.drop 1 xs)) (\xs -> List.map2 (+) xs (List.drop 1 xs))
        , each "zipTupled" (\xs -> zipTupled xs (List.reverse xs)) (\xs -> List.map2 Tuple.pair xs (List.reverse xs))
        , each "flatten" (\xs -> flatten [ xs, [], List.reverse xs, consed 3, [] ]) (\xs -> List.concat [ xs, [], List.reverse xs, consed 3, [] ])
        , same "firsts" (firsts lists) (List.map (\xs -> Maybe.withDefault 0 (List.head xs) * (if List.length xs > 1 then 100 else 1) + (if List.length xs > 1 then Maybe.withDefault 0 (List.head (List.drop 1 xs)) else 0)) lists)
        , same "map floats" (map (\x -> x * 1.5) [ 1.5, -2, 3.25, 1.0e300 ]) (List.map (\x -> x * 1.5) [ 1.5, -2, 3.25, 1.0e300 ])
        , same "filter floats" (filter (\x -> x > 0) [ 1.5, -2, 3.25, 0 ]) [ 1.5, 3.25 ]
        , same "append floats" ( append [ 1.5, 2.5 ] [ 3.5, 4.5 ], append [] [ 0.5 ], append [ 0.5 ] [] ) ( [ 1.5, 2.5, 3.5, 4.5 ], [ 0.5 ], [ 0.5 ] )
        , same "append ints onto a long list" (List.sum (append (consed 3) (dense 500))) (List.sum (dense 500) + 6)
        , same "filter chars" (String.fromList (filter Char.isUpper (String.toList "aBcDeFg"))) "BDF"
        , same "double chars" (String.fromList (double (String.toList "abc"))) "aabbcc"
        , same "append chars" (String.fromList (append (String.toList "ab") (String.toList "cde"))) "abcde"
        , same "map strings" (map String.toUpper [ "a", "bc", "" ]) [ "A", "BC", "" ]
        , same "append strings" (append [ "a", "b" ] (map String.reverse [ "cd", "ef" ])) [ "a", "b", "dc", "fe" ]
        , same "intersperse strings" (String.concat (intersperse ", " [ "x", "y", "z" ])) "x, y, z"
        , same "map to records" (List.sum (List.map .n (map (\x -> { n = x, s = String.fromInt x }) (consed 9)))) 45
        , same "map to tuples" (map (\x -> ( x, toFloat x / 2 )) (dense 3)) [ ( 1, 0.5 ), ( 2, 1 ), ( 3, 1.5 ) ]
        , each "sumLoop" (sumLoop 0) List.sum
        , each "reverseOnto" (reverseOnto []) List.reverse
        , each "dropWhile" (dropWhile (\x -> x < 4)) (\xs -> List.drop (List.length (List.filter (\x -> x < 4) (takeWhilePlain (\x -> x < 4) xs))) xs)
        , each "dropUntilSorted" dropUntilSorted dropUntilSortedPlain
        , each "suffixes" (suffixes []) (\xs -> List.reverse (List.map (\i -> List.drop i xs) (List.range 1 (List.length xs))))
        , each "laters" (\xs -> List.map (\later -> later ()) (laters [] xs)) (\xs -> List.reverse (List.indexedMap (\i x -> x + 2 * (List.length xs - i) - 1) xs))
        , same "countdown" (List.map (\later -> later ()) (countdown [] 2 9)) [ 2, 6, 10, 14, 18 ]
        , same "keepers" (List.map (\keeper -> keeper 1) (keepers [] 3)) [ 102, 200, 1, 8, 103, 199, 2, 14, 104, 198, 3, 20 ]
        , each "lastTwo" lastTwo (\xs -> List.drop (max 0 (List.length xs - 2)) xs)
        , each "member" (\xs -> ( member 7 xs, member -3 xs )) (\xs -> ( List.member 7 xs, List.member -3 xs ))
        , each "allBelow" (\xs -> ( allBelow 41 xs, allBelow 100000 xs )) (\xs -> ( List.all (\x -> x < 41) xs, True ))
        , each "alternate" (\xs -> alternate [] xs (List.map negate xs)) (\xs -> alternatePlain xs (List.map negate xs))
        , each "skip" (\xs -> skip 3 (interleave xs (List.map negate xs))) (\xs -> skipPlain (interleave xs (List.map negate xs)))
        , each "runs" (\xs -> List.concat (runs xs)) identity
        , same "size" (List.map (\d -> size (tree d)) [ 0, 1, 2, 3, 5 ]) (List.map (\d -> sizePlain (tree d)) [ 0, 1, 2, 3, 5 ])
        , each "drain" (\xs -> (drain { items = xs, total = 5 }).total) (\xs -> List.sum xs + 5)
        ]



-- THE PLAINER ONES


squashPlain : List Int -> List Int
squashPlain xs =
    case ( List.head xs, List.head (List.drop 1 xs) ) of
        ( Just a, Just b ) ->
            if a == b then
                squashPlain (List.drop 1 xs)

            else if a > b then
                List.append [ a ] (squashPlain (List.drop 1 xs))

            else
                List.append [ a, b ] (squashPlain (List.drop 2 xs))

        _ ->
            xs


takeWhilePlain : (a -> Bool) -> List a -> List a
takeWhilePlain keep xs =
    List.foldl
        (\x ( taking, acc ) ->
            if taking && keep x then
                ( True, x :: acc )

            else
                ( False, acc )
        )
        ( True, [] )
        xs
        |> Tuple.second
        |> List.reverse


dropUntilSortedPlain : List Int -> List Int
dropUntilSortedPlain xs =
    case ( List.head xs, List.head (List.drop 1 xs) ) of
        ( Just a, Just b ) ->
            if a > b then
                dropUntilSortedPlain (List.drop 1 xs)

            else if a == b then
                xs

            else if a + 1 == b then
                List.append [ a ] xs

            else
                List.append xs xs

        _ ->
            xs


alternatePlain : List a -> List a -> List a
alternatePlain xs ys =
    -- `alternate [] xs ys` takes from each in turn until the one whose turn it is runs out
    let
        n =
            List.length xs

        m =
            List.length ys
    in
    if n <= m then
        List.concat (List.map2 (\x y -> [ x, y ]) xs ys) ++ List.drop n ys

    else
        List.concat (List.map2 (\x y -> [ x, y ]) xs ys) ++ List.drop m xs


skipPlain : List Int -> Int
skipPlain xs =
    -- counting `n` down takes nothing off the list
    List.sum (List.filter (\x -> x >= 0) xs)


sizePlain : Tree -> Int
sizePlain t =
    case t of
        Leaf ->
            1

        Node children ->
            1 + List.sum (List.map sizePlain children)
