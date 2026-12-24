module Test exposing (main)


{-| A modulus written at the call, by each of the ways it is compiled: with
a statement in front (a small modulus and one near 32 bits), where none can
go (the right of `&&`, a branch of an `if` that is an expression), and asked
only whether it is zero.
-}
small : Int -> Int
small n =
    modBy 7 n


large : Int -> Int
large n =
    modBy 2147483647 n


guarded : Int -> Bool
guarded n =
    n /= 0 && modBy 3 (100 // n) == 1


lazily : Int -> Bool
lazily n =
    Debug.log "left" (n > 0) && modBy 2 (Debug.log "right" n) == 1


branch : Int -> Int
branch n =
    1 + (if n < 0 then modBy 5 n else modBy 4 n)


ordered : Int -> Int
ordered n =
    Debug.log "first" n + modBy 10 (Debug.log "second" (n * 3))


chained : Int -> Int
chained n =
    List.foldl (\x a -> modBy 1000000007 (a * 31 + x)) 7 (List.range 1 n)


divides : Int -> ( Bool, Bool, Bool )
divides n =
    ( modBy 3 n == 0, 0 /= modBy 4 n, modBy 5 (Debug.log "asked" n) == 0 )


zero : Int -> Float
zero n =
    1 / toFloat (modBy 2 n) + 1 / toFloat (modBy 2147483647 n)


main : String
main =
    Debug.toString
        [ Debug.toString (List.map small [ -15, -14, -1, 0, 1, 6, 7, 8, 123456789012 ])
        , Debug.toString (List.map large [ -2147483648, -2147483647, -1, 0, 1, 2147483646, 2147483647, 2147483648, 36028797018963 ])
        , Debug.toString ( List.map guarded [ 0, 25, 3 ], lazily -3, lazily 3 )
        , Debug.toString ( List.map branch [ -6, -5, 6, 8 ], ordered 4, chained 1000 )
        , Debug.toString ( zero -4, zero 0 )
        , Debug.toString (List.map divides [ -12, -5, 0, 7, 60 ])
        ]
