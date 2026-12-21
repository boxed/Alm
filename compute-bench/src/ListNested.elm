module ListNested exposing (..)

-- A list of lists: the outer map's function is itself a list operation.


bench : Int -> Int
bench n =
    let
        rows =
            List.map (\r -> List.range r (r + 499)) (List.range 1 (n // 500))

        doubled =
            List.map (List.map (\x -> x * 2)) rows

        totals =
            List.map List.sum doubled

        widest =
            List.foldl (\row best -> max best (List.length row)) 0 doubled
    in
    List.sum totals + widest + List.sum (List.concat doubled)


main : Int
main =
    bench 500000
