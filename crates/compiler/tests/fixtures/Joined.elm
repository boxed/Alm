module Test exposing (main)

-- Functions joined with `>>` and `<<`, in chains and in every position: the
-- native back end writes a chain as one function.


adder : Int -> Int -> Int
adder k x =
    x + k


scale : Int -> Int -> Int -> Int
scale m k x =
    x * m + k


type Shape
    = Circle Int
    | Box Int Int


area : Shape -> Int
area shape =
    case shape of
        Circle r ->
            3 * r * r

        Box w h ->
            w * h


chains : Int -> List (Int -> Int)
chains n =
    let
        local =
            \x -> x - n

        counter =
            adder (n * 2)
    in
    [ adder 1 >> scale 2 3 >> negate
    , negate << scale 2 3 << adder 1
    , adder 1 >> (negate << scale 2 3) >> adder n
    , (adder 1 >> negate) << (scale 2 3 >> adder n)
    , local >> counter >> local
    , counter << local << counter
    , Circle >> area
    , Box n >> area >> adder 1
    , max 0 << negate << adder -5
    , abs >> min n >> (+) 1 >> (*) 2 >> (-) 100
    , identity >> adder 1 >> identity
    , (\x -> x * x) >> (\x -> x + n) >> (\x -> x // 2)
    , Tuple.pair n >> Tuple.second >> adder 1
    ]


floats : Float -> List (Float -> Float)
floats k =
    [ (+) 1.5 >> (*) k
    , (\x -> x / 2) >> sqrt >> (+) k
    , toFloat << round << (*) k
    ]


strings : String -> List (String -> String)
strings sep =
    [ String.toUpper >> String.append sep
    , String.reverse << String.append sep << String.trim
    , String.length >> String.fromInt >> (++) sep
    ]


twice : (a -> a) -> a -> a
twice f x =
    f (f x)


stored : Int -> Int
stored n =
    let
        both =
            adder n >> scale 2 n
    in
    List.sum (List.map both (List.range 1 5)) + twice both 1 + twice (both >> both) 2


main : String
main =
    String.join "\n"
        [ Debug.toString (List.map (\f -> List.map f [ -3, 0, 7 ]) (chains 4))
        , Debug.toString (List.map (\f -> List.map f [ 0.5, 2, 9 ]) (floats 2.5))
        , Debug.toString (List.map (\f -> f " ab ") (strings "-"))
        , String.fromInt (stored 3)
        , Debug.toString (List.map (Maybe.map (adder 1 >> negate)) [ Just 1, Nothing ])
        , Debug.toString (List.filterMap (String.toInt >> Maybe.map (adder 1)) [ "1", "x", "41" ])
        ]
