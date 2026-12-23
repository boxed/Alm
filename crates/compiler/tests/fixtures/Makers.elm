module Test exposing (main)

-- Small functions that make what they give (a `Just`, an `Err`, a pair),
-- called where the result is taken apart at once.


type Shape
    = Circle Int
    | Square Int
    | Blob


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


-- Gives names (`h`, `x`) that its callers have for other things.
quarter : Int -> Maybe Int
quarter n =
    let
        h =
            n // 2

        x =
            h // 2
    in
    if modBy 4 n == 0 then
        Just x

    else
        Nothing


pair : Int -> ( Int, Int )
pair i =
    ( modBy 17 i, i // 3 )


triple : Int -> ( Int, String, Int )
triple i =
    let
        twice =
            i * 2
    in
    ( twice, String.fromInt i, twice + 1 )


ordered : Int -> Int -> ( Int, Int )
ordered a b =
    if a <= b then
        ( a, b )

    else
        ( b, a )


-- One that calls the other, and the other it.
ping : Int -> Maybe Int
ping n =
    if n <= 0 then
        Nothing

    else
        pong (n - 1)


pong : Int -> Maybe Int
pong n =
    if n <= 0 then
        Just 0

    else
        ping (n - 1)


-- Gives what another makes, some of the time.
checked : Int -> Result String Int
checked x =
    if x == 13 then
        Err "unlucky"

    else
        small x


ratio : Float -> Float -> Maybe Float
ratio a b =
    if b == 0 then
        Nothing

    else
        Just (a / b)


adder : Int -> Maybe (Int -> Int)
adder x =
    if x > 0 then
        Just (\y -> x + y)

    else
        Nothing


shape : Int -> Shape
shape n =
    case modBy 3 n of
        0 ->
            Circle n

        1 ->
            Square (n * 2)

        _ ->
            Blob


first : a -> b -> Maybe a
first a _ =
    Just a


initial : String -> Maybe Char
initial word =
    case String.uncons word of
        Just ( c, _ ) ->
            Just c

        Nothing ->
            Nothing


chain : Int -> Int
chain i =
    half i
        |> Maybe.andThen half
        |> Maybe.map (\x -> x + 1)
        |> Maybe.withDefault 0


both : Int -> Int
both i =
    Maybe.map2 (+) (half i) (half (i + 2))
        |> Maybe.withDefault 1


validated : Int -> Int
validated i =
    positive (i - 10)
        |> Result.andThen small
        |> Result.map (\x -> x * 2)
        |> Result.mapError String.length
        |> Result.withDefault 7


-- `h` and `x` are this function's, not `quarter`'s.
named : Int -> Int -> Int
named h x =
    case quarter (h + x) of
        Just q ->
            q + h * 100 + x * 10000

        Nothing ->
            h * 100 + x * 10000


pairs : Int -> Int
pairs i =
    let
        ( a, b ) =
            pair i

        ( c, d ) =
            pair (i + a)

        ( e, s, f ) =
            triple (b + d)

        ( low, high ) =
            ordered c e
    in
    a + b * 10 + c * 100 + d * 1000 + f + String.length s + (high - low)


area : Int -> Int
area n =
    case shape n of
        Circle r ->
            3 * r * r

        Square side ->
            side * side

        Blob ->
            -1


-- A branch too big to write twice: `checked` gives an `Err` in two places.
describe : Int -> String
describe x =
    case checked x of
        Ok value ->
            "ok " ++ String.fromInt value

        Err reason ->
            String.join "/"
                [ "err"
                , reason
                , String.fromInt (String.length reason)
                , String.toUpper reason
                , String.reverse reason
                , String.fromInt x
                , String.fromInt (x * 2)
                , String.fromInt (x * 3)
                ]


loop : Int -> Int -> Int
loop i acc =
    if i <= 0 then
        acc

    else
        loop (i - 1) (acc + chain i + both i + validated i + Tuple.first (pair i))


answer : Int
answer =
    Maybe.withDefault 0 (half 84)


main : String
main =
    String.join "\n"
        [ Debug.toString (List.map chain [ 0, 4, 6, 7, 8, 40 ])
        , Debug.toString (List.map both [ 0, 1, 2, 3, 4 ])
        , Debug.toString (List.map validated [ 0, 10, 11, 30, 59, 60, 61 ])
        , Debug.toString (List.map (named 3) [ 1, 5, 9 ])
        , Debug.toString (List.map pairs [ 0, 1, 16, 17, 100 ])
        , Debug.toString (List.map ping [ 0, 1, 2, 5 ])
        , Debug.toString (List.map (\n -> Maybe.withDefault -1 (ping n)) [ 0, 1, 2, 5 ])
        , Debug.toString (List.map (\n -> Maybe.withDefault -1 (pong n)) [ 0, 1, 2, 6 ])
        , String.join "," (List.map describe [ 1, 13, 49, 50 ])
        , Debug.toString (List.map (\b -> Maybe.withDefault 0 (Maybe.map (\r -> r * 2) (ratio 3 b))) [ 0, 1.5, 4 ])
        , Debug.toString (List.map (\x -> Maybe.withDefault 0 (Maybe.map (\f -> f 10) (adder x))) [ -1, 0, 5 ])
        , Debug.toString (List.map area [ 0, 1, 2, 3, 4, 5 ])
        , Debug.toString (Maybe.withDefault "none" (first "a" 1))
        , Debug.toString (List.map (\w -> Maybe.withDefault '-' (initial w)) [ "", "x", "yz" ])
        , Debug.toString (List.filterMap half [ 1, 2, 3, 4 ])
        , Debug.toString (List.map pair [ 5, 50 ])
        , String.fromInt (loop 1000 0)
        , String.fromInt answer
        , Debug.toString (Result.map2 (+) (positive 1) (small 2))
        , Debug.toString (Result.map2 (+) (positive 0) (small 99))
        , Debug.toString (Result.map2 (+) (positive 1) (small 99))
        ]
