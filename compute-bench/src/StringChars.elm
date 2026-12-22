module StringChars exposing (..)

-- A string taken apart character by character: a scanner written with
-- `String.uncons`, folds over characters, and the list-of-Char round trip.


type Token
    = Number Int
    | Word String
    | Symbol Char


scan : String -> List Token -> List Token
scan input acc =
    case String.uncons input of
        Nothing ->
            List.reverse acc

        Just ( c, rest ) ->
            if Char.isDigit c then
                number rest (Char.toCode c - 48) acc

            else if Char.isAlpha c then
                word rest [ c ] acc

            else if c == ' ' then
                scan rest acc

            else
                scan rest (Symbol c :: acc)


number : String -> Int -> List Token -> List Token
number input value acc =
    case String.uncons input of
        Just ( c, rest ) ->
            if Char.isDigit c then
                number rest (modBy 100000 (value * 10 + Char.toCode c - 48)) acc

            else
                scan input (Number value :: acc)

        Nothing ->
            List.reverse (Number value :: acc)


word : String -> List Char -> List Token -> List Token
word input chars acc =
    case String.uncons input of
        Just ( c, rest ) ->
            if Char.isAlphaNum c then
                word rest (c :: chars) acc

            else
                scan input (Word (String.fromList (List.reverse chars)) :: acc)

        Nothing ->
            List.reverse (Word (String.fromList (List.reverse chars)) :: acc)


weigh : Token -> Int -> Int
weigh token acc =
    case token of
        Number n ->
            acc + modBy 97 n

        Word w ->
            acc + String.length w

        Symbol c ->
            acc + modBy 7 (Char.toCode c)


statement : Int -> String
statement i =
    "let x" ++ String.fromInt i ++ " = (" ++ String.fromInt (i * 3) ++ " + y) * 42;"


bench : Int -> Int
bench n =
    let
        statements =
            List.map statement (List.range 1 n)

        text =
            String.join " " statements

        vowels =
            String.foldl
                (\c count ->
                    if c == 'e' || c == 'x' || c == 'y' then
                        count + 1

                    else
                        count
                )
                0
                text

        shouted =
            String.map Char.toUpper text
                |> String.filter (\c -> c /= ' ')

        digits =
            String.toList text
                |> List.filter Char.isDigit
                |> List.map (\c -> Char.toCode c - 48)
                |> List.sum
    in
    List.foldl (\one acc -> List.foldl weigh acc (scan one [])) 0 statements + vowels + String.length shouted + digits + String.length (String.reverse text)


main : Int
main =
    bench 20000
