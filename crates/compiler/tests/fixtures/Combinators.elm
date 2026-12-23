module Test exposing (main)


type Shape
    = Circle Int
    | Square Int Int


half : Int -> Maybe Int
half x =
    if modBy 2 x == 0 then
        Just (x // 2)

    else
        Nothing


positive : Int -> Result String Int
positive x =
    if x > 0 then
        Ok x

    else
        Err ("not positive: " ++ String.fromInt x)


small : Int -> Result String Int
small x =
    if x < 50 then
        Ok x

    else
        Err "too big"


add3 : Int -> Int -> Int -> Int
add3 a b c =
    a + b * 10 + c * 100


chain : Int -> Int
chain i =
    half i
        |> Maybe.andThen half
        |> Maybe.map (\x -> x + 1)
        |> Maybe.withDefault 0


viaResult : Int -> Int
viaResult i =
    positive (i - 10)
        |> Result.andThen small
        |> Result.map (\x -> x * 2)
        |> Result.mapError String.length
        |> Result.withDefault 7


keepErr : Int -> String
keepErr i =
    positive i
        |> Result.map (\x -> x + 1)
        |> Result.andThen small
        |> Result.mapError (\e -> e ++ "!")
        |> Debug.toString


captured : Int -> Int -> Maybe Int
captured k i =
    half i |> Maybe.map (\x -> x * k + i)


partial : Int -> Maybe Int
partial i =
    half i |> Maybe.map (add3 1 i)


through : (Int -> Maybe Int) -> Int -> Maybe Int
through f i =
    Maybe.andThen f (half i)


nested : Int -> Maybe Int
nested i =
    Maybe.andThen (\x -> Maybe.map (\y -> x + y) (half x)) (half i)


sameName : Maybe Int -> Int
sameName m =
    case
        (case m of
            Just x ->
                Just (x + 1)

            Nothing ->
                Nothing
        )
    of
        Just x ->
            x * 2

        Nothing ->
            0


whole : Int -> String
whole i =
    case Maybe.map (\x -> x + 1) (half i) of
        (Just _) as j ->
            "whole " ++ Debug.toString j

        Nothing ->
            "none"


deep : Int -> String
deep i =
    case Maybe.map (\x -> positive (x - 3)) (half i) of
        Just (Ok n) ->
            "ok " ++ String.fromInt n

        Just (Err e) ->
            "err " ++ e

        Nothing ->
            "odd"


pairs : Int -> String
pairs i =
    let
        ( a, b ) =
            Tuple.mapBoth (\x -> x + 1) (\y -> y * 2) ( i, i + 1 )

        ( c, d ) =
            Tuple.mapFirst String.fromInt ( a, b ) |> Tuple.mapSecond (\y -> y - 1)

        p =
            Tuple.pair (Tuple.first ( c, d )) (Tuple.second ( a, b ))

        q =
            ( i, "q" )
    in
    Debug.toString ( a, b ) ++ Debug.toString p ++ c ++ String.fromInt d ++ Tuple.second q ++ String.fromInt (Tuple.first q)


sumTo : Int -> Int -> Int
sumTo i acc =
    if i <= 0 then
        acc

    else
        sumTo (i - 1) (modBy 100003 (acc + (half i |> Maybe.map (\x -> x + acc) |> Maybe.withDefault 1)))


firstEven : List Int -> Maybe Int
firstEven xs =
    case xs of
        [] ->
            Nothing

        x :: rest ->
            half x |> Maybe.map (\h -> h + List.length rest) |> orElse (\_ -> firstEven rest)


orElse : (() -> Maybe a) -> Maybe a -> Maybe a
orElse other m =
    case m of
        Just _ ->
            m

        Nothing ->
            other ()


main : String
main =
    String.join "\n"
        [ Debug.toString (List.map chain [ 0, 1, 2, 4, 6, 8, 12 ])
        , Debug.toString (List.map viaResult [ 0, 10, 11, 20, 59, 60, 100 ])
        , String.join ";" (List.map keepErr [ -1, 0, 1, 48, 49, 50 ])
        , Debug.toString (List.map (captured 3) [ 1, 2, 3, 4 ])
        , Debug.toString (List.map partial [ 1, 2, 3, 4 ])
        , Debug.toString (List.map (through half) [ 1, 2, 3, 4, 8 ])
        , Debug.toString (List.map nested [ 1, 2, 4, 8, 16 ])
        , Debug.toString (List.map sameName [ Just 1, Nothing, Just 20 ])
        , String.join ";" (List.map whole [ 1, 2 ])
        , String.join ";" (List.map deep [ 1, 2, 6, 10 ])
        , String.join ";" (List.map pairs [ 1, 7 ])
        , String.fromInt (sumTo 100 0)
        , Debug.toString ( firstEven [ 1, 3, 5 ], firstEven [ 1, 4, 5 ], firstEven [] )
        , Debug.toString (Maybe.map2 (+) (half 4) (half 6))
        , Debug.toString (Maybe.map2 (-) (half 4) (half 7))
        , Debug.toString (Maybe.map2 (\a b -> a * b) (half 3) (half 6))
        , Debug.toString (Maybe.map3 add3 (half 2) (half 4) (half 6))
        , Debug.toString (Maybe.map3 add3 (half 2) (half 5) (half 6))
        , Debug.toString (Maybe.map4 (\a b c d -> [ a, b, c, d ]) (Just 1) (half 4) (Just 3) (half 8))
        , Debug.toString (Maybe.map5 (\a b c d e -> a ++ b ++ c ++ d ++ e) (Just "a") (Just "b") (Just "c") (Just "d") (Just "e"))
        , Debug.toString (Result.map2 (+) (positive 1) (positive 2))
        , Debug.toString (Result.map2 (+) (positive -1) (positive -2))
        , Debug.toString (Result.map2 (+) (positive 1) (positive -2))
        , Debug.toString (Result.map3 add3 (positive 1) (small 2) (positive 3))
        , Debug.toString (Result.map3 add3 (positive 1) (small 200) (positive -3))
        , Debug.toString (Maybe.map Just (half 4))
        , Debug.toString (Maybe.map (Square 2) (half 8))
        , Debug.toString (Result.mapError Circle (Result.mapError String.length (positive -5)))
        , Debug.toString (Maybe.map String.fromInt (half 10))
        , Debug.toString (Maybe.map (\x -> x / 2) (Just 5))
        , Debug.toString (Maybe.withDefault (3 * 7) (half 3))
        , Debug.toString (Maybe.withDefault "d" (Maybe.map String.fromInt (half 3)))
        , Debug.toString (Result.toMaybe (positive 3), Result.toMaybe (positive -3))
        , Debug.toString (Result.fromMaybe "odd" (half 3), Result.fromMaybe "odd" (half 4))
        , Debug.toString (Result.withDefault 0 (Result.fromMaybe "odd" (half 12)))
        , Debug.toString (List.map (Maybe.withDefault 0) [ Just 1, Nothing ])
        , Debug.toString (List.filterMap (\i -> half i |> Maybe.map (\h -> h * i)) [ 1, 2, 3, 4 ])
        , Debug.toString (Maybe.andThen (\( a, b ) -> if a > b then Just a else Nothing) (Just ( 2, 1 )))
        , Debug.toString (Maybe.map (\{ x, y } -> x + y) (Just { x = 1, y = 2 }))
        , Debug.toString (Maybe.map (\_ -> "any") (half 2))
        , Debug.toString (Tuple.mapBoth negate String.length ( 1, "abc" ))
        , Debug.toString (Tuple.first (Tuple.mapSecond (\x -> x + 1) ( "k", 1 )))
        ]
