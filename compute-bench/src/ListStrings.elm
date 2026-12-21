module ListStrings exposing (..)

-- Lists of strings: the element is a reference, and every step calls into the
-- string kernel.


bench : Int -> Int
bench n =
    let
        words =
            List.map String.fromInt (List.range 1 n)

        long =
            List.filter (\word -> String.length word > 4) words
    in
    String.length (String.join "," long) + List.sum (List.map String.length words)


main : Int
main =
    bench 200000
