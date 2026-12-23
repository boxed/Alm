module Test exposing (main)


half : Int -> Maybe Int
half x =
    if modBy 2 x == 0 then
        Just (x // 2)

    else
        Nothing


-- The inner pattern's x hides the parameter, which the outer branch reads.
f : Int -> Int
f x =
    case
        case half x of
            Just x ->
                Just (x + 1)

            Nothing ->
                Nothing
    of
        Just y ->
            y + x * 1000

        Nothing ->
            x * 1000


-- The lambda's a hides the parameter, which the second subject reads.
g : Int -> Maybe Int
g a =
    Maybe.map2 (\a b -> a + b) (Just (a + 1)) (Just (a * 100))


h : Int -> Int
h x =
    let
        r =
            case half x of
                Just x ->
                    x

                Nothing ->
                    0
    in
    r + x * 10


main : String
main =
    String.join " "
        [ String.fromInt (f 8)
        , String.fromInt (f 7)
        , Debug.toString (g 3)
        , String.fromInt (h 8)
        ]
