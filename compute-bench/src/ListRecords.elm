module ListRecords exposing (..)

-- Lists whose elements are records rather than numbers: build, filter on a
-- field, update a field, fold a field out.


type alias Row =
    { id : Int, score : Int, active : Bool }


bench : Int -> Int
bench n =
    List.range 1 n
        |> List.map (\i -> { id = i, score = modBy 97 i, active = modBy 3 i /= 0 })
        |> List.filter .active
        |> List.map (\row -> { row | score = row.score * 2 })
        |> List.foldl (\row acc -> acc + row.score + modBy 2 row.id) 0


main : Int
main =
    bench 300000
