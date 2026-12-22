module Arrays exposing (..)

import Array exposing (Array)

-- Array: random-access reads and writes (a sieve), push, and the whole-array
-- functions.


strike : Int -> Int -> Int -> Array Bool -> Array Bool
strike step i limit sieve =
    if i >= limit then
        sieve

    else
        strike step (i + step) limit (Array.set i False sieve)


sieveFrom : Int -> Int -> Array Bool -> Array Bool
sieveFrom p limit sieve =
    if p * p >= limit then
        sieve

    else if Array.get p sieve == Just True then
        sieveFrom (p + 1) limit (strike p (p * p) limit sieve)

    else
        sieveFrom (p + 1) limit sieve


pushes : Int -> Array Int -> Array Int
pushes i arr =
    if i <= 0 then
        arr

    else
        pushes (i - 1) (Array.push (modBy 1009 (i * i)) arr)


walk : Int -> Array Int -> Int -> Int
walk i arr acc =
    if i < 0 then
        acc

    else
        walk (i - 1) arr (acc + Maybe.withDefault 0 (Array.get i arr))


bench : Int -> Int
bench n =
    let
        sieve =
            sieveFrom 2 n (Array.initialize n (\i -> i >= 2))

        primes =
            Array.foldl
                (\isPrime count ->
                    if isPrime then
                        count + 1

                    else
                        count
                )
                0
                sieve

        pushed =
            pushes n Array.empty

        doubled =
            Array.map (\x -> x * 2) pushed

        indexed =
            Array.indexedMap (\i x -> i + x) doubled
    in
    primes
        + walk (Array.length pushed - 1) pushed 0
        + Array.foldr (+) 0 indexed
        + List.length (Array.toList (Array.slice 10 -10 doubled))
        + Array.length (Array.append pushed (Array.fromList (List.range 1 1000)))
        + Array.length (Array.filter (\x -> modBy 2 x == 0) pushed)


main : Int
main =
    bench 200000
