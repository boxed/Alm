module Test exposing (main)


type alias Point =
    { x : Int, y : Int }


inc : Int -> Int
inc n =
    n + 1


{-| Nothing here to see into: the call stays a call.
-}
lone : Maybe Int -> Maybe Int
lone m =
    Maybe.map inc m


chain : Maybe Int -> Int
chain m =
    m |> Maybe.map inc |> Maybe.withDefault 0


withLambda : Maybe Int -> Maybe Int
withLambda m =
    Maybe.map (\x -> x * 2) m


half : Int -> Int -> Maybe Int
half scale n =
    if modBy 2 n == 0 then
        Just (scale * n // 2)

    else
        Nothing


{-| `half (…)` is short of an argument, and is worked out before the Maybe
is, and whether or not the Maybe holds anything.
-}
partial : Int -> Maybe Int -> Int
partial scale m =
    Maybe.andThen (half (Debug.log "scale" scale)) (Debug.log "subject" m)
        |> Maybe.withDefault -1


adder : Int -> Int -> Int
adder a =
    let
        b =
            Debug.log "adder" (a * 10)
    in
    \c -> b + c


{-| `adder` takes one argument: `adder 1` is called first, and once.
-}
curried : Maybe Int -> Int
curried m =
    Maybe.map (adder (Debug.log "one" 1)) (Debug.log "curried" m)
        |> Maybe.withDefault -1


parse : String -> Result String Int
parse s =
    case String.toInt s of
        Just n ->
            Ok n

        Nothing ->
            Err ("not a number: " ++ s)


point : String -> String -> Result Int Point
point a b =
    Result.map2 Point (parse a) (parse b)
        |> Result.mapError String.length


origin : Int -> Point
origin n =
    Point (Debug.log "px" n) (Debug.log "py" (n + 1))


onTheSpot : Int -> Int
onTheSpot n =
    (\( a, b ) -> a * b) ( Debug.log "first" n, Debug.log "second" (n + 1) )


{-| The default is worked out before the subject, as the call would have it.
-}
defaulted : Maybe Int -> Int
defaulted m =
    Maybe.withDefault (Debug.log "default" 7) (Maybe.map inc (Debug.log "defaulted" m))


{-| The value held is read in a function that outlives the turn of the loop
it is made in.
-}
thunks : Maybe Int -> Int -> List (() -> Int) -> List (() -> Int)
thunks m n acc =
    if n == 0 then
        acc

    else
        thunks (Maybe.map inc m)
            (n - 1)
            (Maybe.withDefault (\() -> 0) (Maybe.map (\v -> \() -> v) m) :: acc)


rebound : Maybe Int -> Int
rebound m =
    let
        x =
            Maybe.withDefault 0 (Maybe.map (\x -> x + 1) m)
    in
    x * 2


main : String
main =
    Debug.toString
        [ Debug.toString ( lone (Just 1), chain (Just 2), chain Nothing )
        , Debug.toString ( withLambda (Just 4), partial 3 (Just 4), partial 3 Nothing )
        , Debug.toString ( curried (Just 5), curried Nothing )
        , Debug.toString ( point "1" "2", point "1" "b", point "abc" "b" )
        , Debug.toString ( ( origin 1, onTheSpot 3 ), ( defaulted (Just 1), defaulted Nothing ) )
        , Debug.toString ( List.map (\f -> f ()) (thunks (Just 1) 3 []), rebound (Just 4), rebound Nothing )
        ]
