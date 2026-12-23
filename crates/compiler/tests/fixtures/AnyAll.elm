module Test exposing (main)

-- `List.any` and `List.all` with a function written at the call: lists of
-- every kind, of one chunk and of several, and an answer found at the start,
-- at the end and not at all.


type alias Point =
    { x : Int, y : Float }


isBig : Int -> Bool
isBig n =
    n > 100


ints : List Int
ints =
    List.range 1 50


chunks : Int -> List Int
chunks n =
    List.range 1 n ++ (0 :: List.range 200 (200 + n)) ++ List.map (\x -> x * 2) (List.range 1 n)


floats : List Float
floats =
    List.map (\i -> toFloat i / 2) ints


words : List String
words =
    [ "ant", "bee", "cat", "dormouse" ]


points : List Point
points =
    List.map (\i -> { x = i, y = toFloat i * 1.5 }) (List.range 1 20)


count : Bool -> Int
count yes =
    if yes then
        1

    else
        0


-- What the function reads from around it: a parameter, a local, both.
search : Int -> Float -> Int
search limit scale =
    let
        twice =
            limit * 2
    in
    count (List.any (\x -> x == limit) ints)
        + 2 * count (List.all (\x -> x < twice) ints)
        + 4 * count (List.any (\f -> f * scale > 40) floats)
        + 8 * count (List.all (\p -> p.x < limit && p.y < scale * 10) points)
        + 16 * count (List.any (\w -> String.length w > limit) words)
        + 32 * count (List.any (\x -> x == twice) (chunks limit))


loop : Int -> Int -> Int
loop i acc =
    if i <= 0 then
        acc

    else
        loop (i - 1) (acc + search i (toFloat i) + count (List.any (\x -> x == i * 3) ints))


main : String
main =
    String.join "\n"
        [ Debug.toString (List.map (\n -> List.any (\x -> x == n) ints) [ 0, 1, 25, 50, 51 ])
        , Debug.toString (List.map (\n -> List.all (\x -> x /= n) ints) [ 0, 1, 25, 50, 51 ])
        , Debug.toString ( List.any (\x -> x > 0) [], List.all (\x -> x > 0) [] )
        , Debug.toString (List.map (\n -> List.any (\x -> x == n) (chunks 5)) [ 0, 5, 10, 200, 205, 206, 7 ])
        , Debug.toString (List.map (\n -> List.all (\x -> x < n) (chunks 5)) [ 0, 11, 205, 206 ])
        , Debug.toString ( List.any (\f -> f > 24.5) floats, List.any (\f -> f > 25) floats, List.all (\f -> f >= 0.5) floats )
        , Debug.toString ( List.any (\w -> String.startsWith "d" w) words, List.all (\w -> String.length w == 3) words )
        , Debug.toString ( List.any (\p -> p.y > 29) points, List.all (\p -> toFloat p.x < p.y) points )
        , Debug.toString ( List.any isBig ints, List.all isBig (List.map (\x -> x + 100) ints), List.any isBig (chunks 3) )
        , Debug.toString (List.map (\n -> search n 2.5) [ 0, 1, 4, 10, 30, 60 ])
        , Debug.toString ( List.any (\( a, b ) -> a + b > 5) [ ( 1, 2 ), ( 3, 4 ) ], List.all (\c -> Char.isDigit c) [ '1', 'x' ] )
        , Debug.toString (List.any (\xs -> List.all (\x -> x > 2) xs) [ [ 1, 2 ], [ 3, 4 ], [] ])
        , String.fromInt (loop 200 0)
        ]
