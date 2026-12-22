module Sets exposing (..)

import Set exposing (Set)

-- Set: built by insertion and from a list, asked for members, and combined.


build : Int -> Int -> Set Int -> Set Int
build i step set =
    if i <= 0 then
        set

    else
        build (i - 1) step (Set.insert (modBy 100003 (i * step)) set)


hits : Int -> Set Int -> Int -> Int
hits i set acc =
    if i <= 0 then
        acc

    else if Set.member (modBy 100003 (i * 13)) set then
        hits (i - 1) set (acc + 1)

    else
        hits (i - 1) set acc


bench : Int -> Int
bench n =
    let
        a =
            build n 7 Set.empty

        b =
            Set.fromList (List.map (\i -> modBy 100003 (i * 11)) (List.range 1 n))

        both =
            Set.intersect a b

        either =
            Set.union a b

        onlyA =
            Set.diff a b

        words =
            Set.fromList (List.map (\i -> String.fromInt (modBy 3000 i)) (List.range 1 n))
    in
    hits n a 0
        + Set.size both
        + Set.size either
        + Set.size onlyA
        + Set.foldl (\x acc -> modBy 1000003 (acc + x)) 0 either
        + List.length (Set.toList (Set.filter (\x -> modBy 2 x == 0) both))
        + Set.size (Set.map (\x -> x // 3) onlyA)
        + Set.size words


main : Int
main =
    bench 50000
