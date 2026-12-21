module ListFoldr exposing (..)

-- Folds that build a list rather than a number: the accumulator is consed
-- onto, from the right and from the left.


bench : Int -> Int
bench n =
    let
        xs =
            List.range 1 n

        kept =
            List.foldr
                (\x acc ->
                    if modBy 3 x == 0 then
                        acc

                    else
                        x :: acc
                )
                []
                xs

        reversed =
            List.foldl (\x acc -> (x * 2) :: acc) [] xs
    in
    List.sum kept + List.sum reversed + List.length kept


main : Int
main =
    bench 500000
