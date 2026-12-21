module ListFunctions exposing (..)

-- The function argument is not a lambda written on the spot: a named
-- function, an operator section, a composition, a partial application.


double : Int -> Int
double x =
    x * 2


isEven : Int -> Bool
isEven x =
    modBy 2 x == 0


scale : Int -> Int -> Int
scale by x =
    by * x


bench : Int -> Int
bench n =
    List.range 1 n
        |> List.map ((+) 3)
        |> List.filter isEven
        |> List.map double
        |> List.map (double >> scale 3)
        |> List.map (scale 2)
        |> List.foldl (+) 0


main : Int
main =
    bench 500000
