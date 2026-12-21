module ListAppend exposing (..)

-- `++`, `List.concat` and `List.concatMap`: joining lists end to end.


bench : Int -> Int
bench n =
    let
        chunks =
            List.map (\i -> List.range i (i + 99)) (List.range 1 (n // 100))

        appended =
            List.foldr (\chunk acc -> chunk ++ acc) [] chunks

        concatenated =
            List.concat chunks

        expanded =
            List.concatMap (\x -> [ x, x + 1, x + 2 ]) (List.range 1 (n // 3))
    in
    List.length appended + List.sum concatenated + List.sum expanded + List.length ([ 1, 2, 3 ] ++ appended)


main : Int
main =
    bench 300000
