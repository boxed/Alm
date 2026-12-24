module Test exposing (main)

import Dict exposing (Dict)


table : List Float
table =
    List.map (\i -> sin (toFloat i)) (List.range 1 10)


scale : Float
scale =
    List.sum table


byIndex : Dict Int Float
byIndex =
    Dict.fromList (List.indexedMap Tuple.pair table)


viaFunction : Int -> Float
viaFunction i =
    toFloat i * scale + List.sum table + Maybe.withDefault 0 (Dict.get (modBy 10 i) byIndex)


main : String
main =
    List.range 1 50
        |> List.map viaFunction
        |> List.sum
        |> (*) 1000
        |> round
        |> String.fromInt
