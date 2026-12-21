module ListChunks exposing (..)

-- take and drop in a loop: cutting a list into groups, then a list of lists.


chunksOf : Int -> List a -> List (List a) -> List (List a)
chunksOf size xs acc =
    case xs of
        [] ->
            List.reverse acc

        _ ->
            chunksOf size (List.drop size xs) (List.take size xs :: acc)


bench : Int -> Int
bench n =
    let
        groups =
            chunksOf 10 (List.range 1 n) []
    in
    List.sum (List.map List.sum groups)
        + List.length groups
        + List.sum (List.map (\group -> List.length (List.map (\x -> x + 1) group)) groups)


main : Int
main =
    bench 300000
