module MaybeResult exposing (..)

-- Maybe, Result and tuples: the chains of `map`, `andThen` and `withDefault`
-- that validation code is made of, and matching on a pair.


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
        Err "not positive"


small : Int -> Result String Int
small x =
    if x < 5000 then
        Ok x

    else
        Err "too big"


classify : Int -> Int -> Int
classify a b =
    case ( modBy 3 a, modBy 2 b ) of
        ( 0, 0 ) ->
            1

        ( 0, _ ) ->
            2

        ( 1, 0 ) ->
            3

        ( _, 1 ) ->
            4

        _ ->
            5


pair : Int -> ( Int, Int )
pair i =
    ( modBy 17 i, i // 3 )


one : Int -> Int
one i =
    let
        viaMaybe =
            half i
                |> Maybe.andThen half
                |> Maybe.map (\x -> x + 1)
                |> Maybe.withDefault 0

        both =
            Maybe.map2 (+) (half i) (half (i + 2))
                |> Maybe.withDefault 1

        viaResult =
            positive (i - 100)
                |> Result.andThen small
                |> Result.map (\x -> x * 2)
                |> Result.mapError String.length
                |> Result.withDefault 7

        ( a, b ) =
            pair i

        ( c, d ) =
            Tuple.mapBoth (\x -> x + 1) (\y -> y - 1) ( a, b )
    in
    modBy 1000 viaMaybe + modBy 1000 both + modBy 1000 viaResult + classify i a + Tuple.first ( c, d ) + modBy 10 d


loop : Int -> Int -> Int
loop i acc =
    if i <= 0 then
        acc

    else
        loop (i - 1) (acc + one i)


bench : Int -> Int
bench n =
    loop n 0


main : Int
main =
    bench 500000
