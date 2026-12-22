module Queens exposing (..)

-- A small search program: every solution of N queens, the board kept as a
-- list of columns. Recursion, list consing and integer tests.


safe : Int -> Int -> List Int -> Bool
safe col dist placed =
    case placed of
        [] ->
            True

        q :: rest ->
            q /= col && abs (q - col) /= dist && safe col (dist + 1) rest


place : Int -> Int -> Int -> List Int -> Int
place n row col placed =
    if row == n then
        1

    else if col >= n then
        0

    else
        (if safe col 1 placed then
            place n (row + 1) 0 (col :: placed)

         else
            0
        )
            + place n row (col + 1) placed


bench : Int -> Int
bench n =
    place n 0 0 []


main : Int
main =
    bench 9
