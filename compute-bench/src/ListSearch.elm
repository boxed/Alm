module ListSearch exposing (..)

-- Questions asked of a list without building another: member, any, all,
-- length, maximum, head of a filter — over a short list, many times.


count : Bool -> Int
count yes =
    if yes then
        1

    else
        0


rounds : Int -> List Int -> Int -> Int
rounds left xs acc =
    if left <= 0 then
        acc

    else
        rounds (left - 1)
            xs
            (acc
                + count (List.member (left * 2) xs)
                + count (List.any (\x -> x == left * 3) xs)
                + count (List.all (\x -> x /= left * 5) xs)
                + List.length xs
                + Maybe.withDefault 0 (List.maximum xs)
                + Maybe.withDefault 0 (List.head (List.filter (\x -> x > left) xs))
                + Maybe.withDefault 0 (List.head (List.drop (modBy 1000 left) xs))
            )


bench : Int -> Int
bench n =
    rounds n (List.range 1 1000) 0


main : Int
main =
    bench 2000
