module ListCons exposing (..)

-- The shape most hand-written list code has: build by consing onto an
-- accumulator in a loop, take apart with `x :: rest`, reverse at the end.


build : Int -> List Int -> List Int
build n acc =
    if n <= 0 then
        acc

    else
        build (n - 1) (n :: acc)


walk : List Int -> Int -> Int
walk xs acc =
    case xs of
        [] ->
            acc

        x :: rest ->
            walk rest (acc + x)


pairs : List Int -> Int -> Int
pairs xs acc =
    case xs of
        a :: b :: rest ->
            pairs rest (modBy 1000003 (acc + a * b))

        [ a ] ->
            acc + a

        [] ->
            acc


keepOdd : List Int -> List Int -> List Int
keepOdd xs acc =
    case xs of
        [] ->
            List.reverse acc

        x :: rest ->
            if modBy 2 x == 1 then
                keepOdd rest (x :: acc)

            else
                keepOdd rest acc


bench : Int -> Int
bench n =
    let
        xs =
            build n []
    in
    walk xs 0 + pairs xs 0 + walk (keepOdd xs []) 0


main : Int
main =
    bench 500000
