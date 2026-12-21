module ListZip exposing (..)

-- Two lists at once, and lists of pairs: map2, indexedMap, unzip.


bench : Int -> Int
bench n =
    let
        xs =
            List.range 1 n

        ys =
            List.map (\x -> x * 3) xs

        summed =
            List.map2 (\a b -> a + b) xs ys

        indexed =
            List.indexedMap (\i x -> modBy 7 (i * x)) xs

        ( evens, odds ) =
            List.unzip (List.map (\x -> ( x * 2, x * 2 + 1 )) xs)

        zipped =
            List.map2 Tuple.pair xs ys
    in
    List.sum summed
        + List.sum indexed
        + List.sum evens
        + List.sum odds
        + List.foldl (\( a, b ) acc -> acc + b - a) 0 zipped


main : Int
main =
    bench 300000
