module Test exposing (main)

import Array exposing (Array)
import Dict
import Json.Decode as D
import Json.Encode as E
import Set



sumList : List Int -> Int
sumList xs =
    List.foldl (\x acc -> modBy 1000003 (acc * 31 + x)) 7 xs


sum : Array Int -> Int
sum arr =
    sumList (Array.toList arr) + 1000 * Array.length arr


pushes : Int -> Array Int
pushes n =
    List.foldl (\i arr -> Array.push (i * 3) arr) Array.empty (List.range 1 n)


big : Array Int
big =
    Array.fromList (List.range 1 40000)


gets : Array Int -> Int
gets arr =
    List.foldl (\i acc -> modBy 1000003 (acc * 7 + Maybe.withDefault -1 (Array.get i arr))) 0 (List.range -2 (Array.length arr + 2))


sets : Array Int -> Int -> Array Int
sets arr step =
    List.foldl (\i a -> Array.set (modBy (max 1 (Array.length arr)) (i * step)) i a) arr (List.range 1 500)


{-| A sieve: about two writes for every element. Where a write copies the
array, this does not come back.
-}
primes : Int -> Int
primes n =
    let
        strike step i sieve =
            if i >= n then
                sieve

            else
                strike step (i + step) (Array.set i False sieve)

        from p sieve =
            if p * p >= n then
                sieve

            else if Array.get p sieve == Just True then
                from (p + 1) (strike p (p * p) sieve)

            else
                from (p + 1) sieve
    in
    Array.foldl
        (\isPrime count ->
            if isPrime then
                count + 1

            else
                count
        )
        0
        (from 2 (Array.initialize n (\i -> i >= 2)))


bool : Bool -> Int
bool x =
    if x then
        1

    else
        0


pick : Int -> Int
pick k =
    case k of
        0 -> sum Array.empty + bool (Array.isEmpty Array.empty) + bool (Array.isEmpty (pushes 1))
        1 -> sum (pushes 1) + sum (pushes 31) + sum (pushes 32) + sum (pushes 33)
        2 -> sum (pushes 64) + sum (pushes 65) + sum (pushes 1023) + sum (pushes 1024) + sum (pushes 1025)
        3 -> sum (pushes 1056) + sum (pushes 1057) + sum (pushes 2000)
        4 -> sum (pushes 32800) + sum (pushes 33000)
        5 -> gets (pushes 0) + gets (pushes 1) + gets (pushes 32) + gets (pushes 33) + gets (pushes 100)
        6 -> gets (pushes 1024) + gets (pushes 1100) + gets (pushes 3000)
        7 -> gets big
        8 -> sum (sets (pushes 10) 3) + sum (sets (pushes 32) 5) + sum (sets (pushes 33) 7)
        9 -> sum (sets (pushes 1500) 37) + sum (sets big 7919)
        10 -> sum big + sum (Array.fromList []) + sum (Array.fromList [ 1 ]) + sum (Array.fromList (List.range 1 32))
        11 -> sum (Array.fromList (List.range 1 33)) + sum (Array.fromList (List.range 1 1024)) + sum (Array.fromList (List.range 1 1056)) + sum (Array.fromList (List.range 1 1057))
        12 -> bool (Array.fromList (List.range 1 1057) == List.foldl Array.push Array.empty (List.range 1 1057))
        13 -> bool (Array.fromList (List.range 1 33000) == List.foldl Array.push Array.empty (List.range 1 33000))
        14 -> bool (pushes 40 == pushes 40) + 2 * bool (pushes 40 == pushes 41) + 4 * bool (Array.set 3 9 (pushes 40) == pushes 40) + 8 * bool (Array.set 3 9 (pushes 40) == Array.set 3 9 (pushes 40))
        15 -> sum (Array.map (\x -> x * 2) big) + sum (Array.indexedMap (\i x -> i + x) (pushes 100))
        16 -> sum (Array.filter (\x -> modBy 3 x == 0) big) + Array.length (Array.filter (\_ -> False) big)
        17 -> Array.foldl (\x acc -> modBy 1000003 (acc * 3 + x)) 1 big + Array.foldr (\x acc -> modBy 1000003 (acc * 3 + x)) 1 big
        18 -> sum (Array.append (pushes 40) (pushes 50)) + sum (Array.append Array.empty (pushes 5)) + sum (Array.append (pushes 5) Array.empty)
        19 -> sum (Array.slice 10 -10 big) + sum (Array.slice 0 5 big) + sum (Array.slice -5 40000 big) + sum (Array.slice 7 3 big)
        20 -> sum (Array.initialize 100 (\i -> i * i)) + sum (Array.initialize 0 identity) + sum (Array.initialize 33 identity)
        21 -> sum (Array.repeat 70 5) + sum (Array.repeat 0 5)
        22 -> List.foldl (\( i, x ) acc -> modBy 1000003 (acc * 5 + i + x)) 0 (Array.toIndexedList (pushes 70))
        23 -> sum (Array.push 1 big) + sum (Array.set 0 9 (Array.push 1 big)) + sum (Array.set 40000 9 (Array.push 1 big))
        24 -> sum (Array.set -1 9 big) + sum (Array.set 40000 9 big) + sum (Array.set 39999 9 big) + sum (Array.set 39968 9 big) + sum (Array.set 39967 9 big)
        25 -> String.length (E.encode 0 (E.array E.int (pushes 50)))
        26 -> case D.decodeString (D.array D.int) "[1,2,3,4,5]" of
                Ok arr -> sum arr + sum (Array.push 6 arr)
                Err _ -> -1
        27 -> case D.decodeValue (D.array D.int) (E.list E.int (List.range 1 100)) of
                Ok arr -> sum arr + Maybe.withDefault 0 (Array.get 99 arr)
                Err _ -> -1
        28 -> String.length (Debug.toString (pushes 5)) + String.length (Debug.toString (Array.fromList [ "a", "b" ]))
        29 -> let a = pushes 100 in sum (Array.set 5 0 a) + sum a + sum (Array.push 0 a) + sum a
        30 -> sumList (List.map (\i -> Maybe.withDefault 0 (Array.get i (Array.set i (i * 2) big))) (List.range 0 2000))
        31 -> sum (List.foldl (\i a -> Array.set i (i + 1) a) (Array.repeat 2000 0) (List.range 0 1999))
        32 -> Array.length (Array.fromList (List.map String.fromInt (List.range 1 100))) + String.length (String.join "," (Array.toList (Array.map (\s -> s ++ "!") (Array.fromList [ "a", "bc" ]))))
        33 -> sum (Array.map (\( a, b ) -> a + b) (Array.fromList (List.map (\i -> ( i, i * 2 )) (List.range 1 50))))
        34 -> List.sum (List.map Array.length [ Array.empty, pushes 3, big ])
        35 -> sum (Array.fromList (List.map (\x -> x + 1) (0 :: 1 :: List.range 2 100)))
        36 -> sum (Array.foldl (\x acc -> Array.push (x + 1) acc) Array.empty (pushes 70))
        37 -> Array.foldl (+) 0 (Array.map round (Array.fromList [ 1.5, 2.5, 3.2 ])) + round (Array.foldl (+) 0 (Array.fromList [ 1.5, 2.25 ]) * 100)
        38 -> bool (Array.toList (Array.fromList [ 1, 2, 3 ]) == [ 1, 2, 3 ]) + sumList (Array.toList (Array.slice 1 3 (Array.fromList [ 1, 2, 3, 4 ])))
        39 -> sum (Array.slice 0 33 (pushes 100)) + sum (Array.slice 32 64 (pushes 100)) + sum (Array.slice 0 0 (pushes 100))
        40 -> String.length (E.encode 0 (E.set E.int (Set.fromList (List.range 1 50))))
        41 -> String.length (E.encode 0 (E.dict identity E.int (Dict.fromList (List.map (\i -> ( String.fromInt i, i )) (List.range 1 50)))))
        42 -> String.length (E.encode 2 (E.list E.int (List.range 1 50)))
        43 -> primes 60000
        _ -> sum (List.foldl (\i a -> Array.push i a) Array.empty (List.range 1 100000))


main : String
main =
    List.range 0 44
        |> List.map (\k -> String.fromInt k ++ ": " ++ String.fromInt (pick k))
        |> String.join "\n"
