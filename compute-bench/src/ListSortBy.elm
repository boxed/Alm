module ListSortBy exposing (..)

-- Sorting by a key and with a comparison function, on records.


type alias Item =
    { key : Int, weight : Int }


items : Int -> Int -> List Item -> List Item
items left seed acc =
    if left <= 0 then
        acc

    else
        let
            next =
                modBy 2147483647 (seed * 16807)
        in
        items (left - 1) next ({ key = modBy 100000 next, weight = left } :: acc)


checksum : List Item -> Int
checksum sorted =
    List.foldl (\item acc -> modBy 1000003 (acc * 31 + item.key + item.weight)) 7 sorted


bench : Int -> Int
bench n =
    let
        unsorted =
            items n 42 []
    in
    checksum (List.sortBy .key unsorted)
        + checksum (List.sortWith (\a b -> compare b.weight a.weight) unsorted)


main : Int
main =
    bench 100000
