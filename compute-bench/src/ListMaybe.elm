module ListMaybe exposing (..)

-- filterMap and partition: one pass that decides and transforms.


bench : Int -> Int
bench n =
    let
        xs =
            List.range 1 n

        thirds =
            List.filterMap
                (\x ->
                    if modBy 3 x == 0 then
                        Just (x // 3)

                    else
                        Nothing
                )
                xs

        ( small, large ) =
            List.partition (\x -> modBy 10 x < 4) xs
    in
    List.sum thirds + List.length small + List.sum large


main : Int
main =
    bench 500000
