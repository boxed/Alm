module Test exposing (main)

import Dict exposing (Dict)


{-| Counting: the key is put in, or its value replaced.
-}
tally : List comparable -> Dict comparable Int
tally =
    List.foldl
        (\k -> Dict.update k (\seen -> Just (Maybe.withDefault 0 seen + 1)))
        Dict.empty


{-| Every way `update` can go: a key that is there or not, kept or dropped.
-}
step : Int -> Dict Int Int -> Dict Int Int
step i =
    Dict.update (modBy 37 (i * 11))
        (\seen ->
            case seen of
                Just v ->
                    if modBy 3 (v + i) == 0 then
                        Nothing

                    else
                        Just (v + i)

                Nothing ->
                    if modBy 5 i == 0 then
                        Nothing

                    else
                        Just i
        )


word : Int -> String
word i =
    "k" ++ String.fromInt (modBy 23 (i * 7)) ++ "-" ++ String.fromInt (modBy 3 i)


main : String
main =
    let
        numbers =
            List.foldl step Dict.empty (List.range 1 400)

        words =
            tally (List.map word (List.range 1 500))

        pairs =
            tally (List.map (\i -> ( modBy 4 i, modBy 6 i )) (List.range 1 100))
    in
    String.join "\n"
        [ Debug.toString (Dict.toList numbers)
        , Debug.toString ( Dict.size numbers, Dict.member 0 numbers, Dict.get 11 numbers )
        , Debug.toString (Dict.toList words)
        , Debug.toString (Dict.toList pairs)
        , Debug.toString (Dict.toList (Dict.update "a" identity (Dict.update "a" (always Nothing) (Dict.singleton "a" 1))))
        , Debug.toString (Dict.toList (Dict.update 2 (Maybe.map negate) (Dict.fromList [ ( 1, 1 ), ( 2, 2 ), ( 3, 3 ) ])))
        , Debug.toString (numbers == List.foldl step Dict.empty (List.range 1 400), Dict.member "k1-1" words, Dict.member "k1-9" words)
        ]
