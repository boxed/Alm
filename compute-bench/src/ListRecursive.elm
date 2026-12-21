module ListRecursive exposing (..)

-- Structural recursion that is not a tail call: the textbook `map` and
-- `filter`, building the result on the way back up. Short lists, many times,
-- so no backend runs out of stack.


myMap : (a -> b) -> List a -> List b
myMap f xs =
    case xs of
        [] ->
            []

        x :: rest ->
            f x :: myMap f rest


myFilter : (a -> Bool) -> List a -> List a
myFilter keep xs =
    case xs of
        [] ->
            []

        x :: rest ->
            if keep x then
                x :: myFilter keep rest

            else
                myFilter keep rest


mySum : List Int -> Int
mySum xs =
    case xs of
        [] ->
            0

        x :: rest ->
            x + mySum rest


rounds : Int -> List Int -> Int -> Int
rounds left xs acc =
    if left <= 0 then
        acc

    else
        rounds (left - 1)
            xs
            (modBy 1000003 (acc + mySum (myFilter (\x -> modBy 3 x /= 0) (myMap (\x -> x + left) xs))))


bench : Int -> Int
bench n =
    rounds n (List.range 1 1000) 0


main : Int
main =
    bench 500
