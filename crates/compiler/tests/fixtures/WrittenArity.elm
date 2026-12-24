module Test exposing (main)

-- Functions that do work and then give back a function. `sin` stands for the
-- work: the test counts the calls of it.


work : Int -> Int
work n =
    round (1000 * sin (toFloat n))


mk : Int -> Int -> Int
mk a =
    let
        t =
            work a
    in
    \b -> t + b


held : Int -> Int
held =
    mk 7


picked : Int -> Int -> Int
picked a =
    case work a > 0 of
        True ->
            (+) a

        False ->
            (-) a


three : Int -> Int -> Int -> Int
three a b =
    let
        t =
            work (a + b)
    in
    \c -> t + c


folded : List (Int -> Int) -> Int -> Int
folded fs =
    List.foldl (>>) identity fs


pointFree : List Int -> List Int
pointFree =
    List.map (mk 3)


plain : Int -> Int -> Int
plain a =
    (+) (a * 2)


viaPlain : Int -> Int
viaPlain =
    plain 4


times : Int -> (Int -> Int) -> Int
times n f =
    List.sum (List.map f (List.range 1 n))


main : String
main =
    let
        once =
            mk 1

        local a =
            let
                t =
                    work (a + 100)
            in
            \b -> t - b

        localOnce =
            local 2

        lambdaOnce =
            (\a ->
                let
                    t =
                        work (a + 200)
                in
                \b -> t * b
            )
                3

        asValues =
            List.map mk [ 10, 11 ]

        threeOnce =
            three 1 2

        composed =
            folded [ mk 20, mk 21, held ]
    in
    [ times 5 once
    , times 5 held
    , times 5 localOnce
    , times 5 lambdaOnce
    , List.sum (List.map (times 5) asValues)
    , times 5 (picked 4)
    , times 5 threeOnce
    , times 5 composed

    -- With every argument at once, the work is done at each call.
    , mk 30 1 + mk 30 2
    , local 31 1 + local 31 2
    , three 1 2 3 + three 1 2 4
    , picked 5 6
    , List.sum (pointFree [ 1, 2, 3 ])
    , times 5 viaPlain
    , times 5 (plain 6)
    ]
        |> List.map String.fromInt
        |> String.join ","
