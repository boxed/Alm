module Strings exposing (..)

-- Strings as programs handle them: numbers written out, pieces joined, split
-- again, searched, cut and changed case.


line : Int -> String
line i =
    "item-" ++ String.fromInt i ++ ": " ++ String.repeat (modBy 5 i) "ab" ++ " (" ++ String.fromInt (i * 7) ++ ")"


score : String -> Int
score s =
    let
        parts =
            String.split " " s

        upper =
            String.toUpper s

        number =
            String.dropLeft 5 (Maybe.withDefault "" (List.head parts))
                |> String.dropRight 1
                |> String.toInt
                |> Maybe.withDefault 0
    in
    List.length parts
        + String.length (String.trim (String.slice 2 12 upper))
        + (if String.contains "abab" s then
            3

           else
            0
          )
        + (if String.startsWith "ITEM-1" upper then
            5

           else
            0
          )
        + modBy 13 number
        + String.length (String.replace "ab" "c" s)


loop : Int -> Int -> Int
loop i acc =
    if i <= 0 then
        acc

    else
        loop (i - 1) (acc + score (line i))


bench : Int -> Int
bench n =
    let
        text =
            String.join "\n" (List.map line (List.range 1 (n // 10)))
    in
    loop n 0 + List.length (String.lines text) + List.length (String.words text) + String.length (String.padLeft 10 '.' (String.fromInt n))


main : Int
main =
    bench 50000
