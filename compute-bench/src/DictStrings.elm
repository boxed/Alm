module DictStrings exposing (..)

import Dict exposing (Dict)

-- A Dict keyed by strings, used the way a program keeps a table: counting with
-- `update`, looking up, removing, merging and listing.


key : Int -> String
key i =
    "user:" ++ String.fromInt (modBy 5000 (i * 7919))


count : Int -> Dict String Int -> Dict String Int
count i table =
    if i <= 0 then
        table

    else
        count (i - 1)
            (Dict.update (key i)
                (\seen ->
                    case seen of
                        Just k ->
                            Just (k + 1)

                        Nothing ->
                            Just 1
                )
                table
            )


probe : Int -> Dict String Int -> Int -> Int
probe i table acc =
    if i <= 0 then
        acc

    else
        probe (i - 1)
            table
            (acc
                + Maybe.withDefault 0 (Dict.get (key (i * 3)) table)
                + (if Dict.member (key (i + 1)) table then
                    1

                   else
                    0
                  )
            )


bench : Int -> Int
bench n =
    let
        table =
            count n Dict.empty

        pairs =
            Dict.toList table

        rebuilt =
            Dict.fromList (List.map (\( k, v ) -> ( k ++ "!", v * 2 )) pairs)

        merged =
            Dict.union table rebuilt

        trimmed =
            List.foldl (\i d -> Dict.remove (key i) d) merged (List.range 1 1000)

        big =
            Dict.filter (\_ v -> v > 10) merged
    in
    probe n table 0
        + Dict.size merged
        + Dict.size trimmed
        + Dict.size big
        + Dict.foldl (\k v acc -> acc + String.length k + v) 0 merged
        + List.sum (Dict.values (Dict.map (\_ v -> v + 1) table))
        + List.length (Dict.keys trimmed)


main : Int
main =
    bench 100000
