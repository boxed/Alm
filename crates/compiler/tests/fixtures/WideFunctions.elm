module Test exposing (main)

import Json.Decode as D


type alias Big =
    { a : Int, b : Int, c : Int, d : Int, e : Int, f : Int, g : Int, h : Int, i : Int, j : String }


required : String -> D.Decoder a -> D.Decoder (a -> b) -> D.Decoder b
required name decoder =
    D.map2 (|>) (D.field name decoder)


big : D.Decoder Big
big =
    D.succeed Big
        |> required "a" D.int
        |> required "b" D.int
        |> required "c" D.int
        |> required "d" D.int
        |> required "e" D.int
        |> required "f" D.int
        |> required "g" D.int
        |> required "h" D.int
        |> required "i" D.int
        |> required "j" D.string


adder : Int -> Int -> Int -> Int -> Int -> Int -> Int -> (Int -> Int -> Int)
adder a b c d e g h =
    \x y -> a + b + c + d + e + g + h + x + y


nine : Int -> Int -> Int -> Int -> Int -> Int -> Int -> Int -> Int -> Int
nine a b c d e f g h i =
    a - b + c - d + e - f + g - h + i


apply : List (Int -> Int) -> Int -> Int
apply fs n =
    List.foldl (\f acc -> f acc) n fs


main : String
main =
        (String.join " "
            [ case D.decodeString big """{"a":1,"b":2,"c":3,"d":4,"e":5,"f":6,"g":7,"h":8,"i":9,"j":"ten"}""" of
                Ok r ->
                    String.fromInt (r.a + r.i) ++ r.j

                Err e ->
                    D.errorToString e
            , String.fromInt (List.foldl (adder 1 2 3 4 5 6 7) 0 [ 1, 2, 3 ])
            , String.fromInt (List.sum (List.map (nine 1 2 3 4 5 6 7 8) [ 10, 20 ]))
            , String.fromInt (apply [ nine 9 8 7 6 5 4 3 2 ] 1)
            ]
        )
