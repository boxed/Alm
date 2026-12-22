module Closures exposing (..)

-- Functions as values: composition, partial application, functions kept in a
-- list and in a record, and a function that returns a function.


type alias Ops =
    { combine : Int -> Int -> Int, finish : Int -> Int }


adder : Int -> Int -> Int
adder k x =
    x + k


scaleThenAdd : Int -> Int -> Int -> Int
scaleThenAdd m k x =
    modBy 1000003 (x * m + k)


pipeline : Int -> List (Int -> Int)
pipeline i =
    [ adder i
    , scaleThenAdd 3 i
    , \x -> x - 1
    , adder 1 >> scaleThenAdd 2 5
    , max 0 << negate << adder -500000
    ]


applyAll : List (Int -> Int) -> Int -> Int
applyAll fs x =
    List.foldl (\f acc -> f acc) x fs


makeCounter : Int -> (Int -> Int)
makeCounter start =
    let
        base =
            start * 2
    in
    \x -> base + x


twice : (a -> a) -> a -> a
twice f x =
    f (f x)


loop : Ops -> Int -> Int -> Int
loop ops i acc =
    if i <= 0 then
        ops.finish acc

    else
        let
            counter =
                makeCounter i

            step =
                twice (adder 3 >> counter)
        in
        loop ops (i - 1) (ops.combine acc (applyAll (pipeline i) (step i)))


bench : Int -> Int
bench n =
    loop { combine = \a b -> modBy 1000003 (a + b), finish = \x -> x + 1 } n 0
        + (List.range 1 1000
            |> List.map scaleThenAdd
            |> List.map (\f -> f 2)
            |> List.map (\f -> f 3)
            |> List.sum
          )


main : Int
main =
    bench 300000
