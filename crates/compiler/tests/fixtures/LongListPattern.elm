module Test exposing (main)


sum32 : List Int -> Int
sum32 xs =
    case xs of
        [ a1, a2, a3, a4, a5, a6, a7, a8, b1, b2, b3, b4, b5, b6, b7, b8, c1, c2, c3, c4, c5, c6, c7, c8, d1, d2, d3, d4, d5, d6, d7, d8 ] ->
            a1 + a2 + a3 + a4 + a5 + a6 + a7 + a8 + b1 + b2 + b3 + b4 + b5 + b6 + b7 + b8 + c1 + c2 + c3 + c4 + c5 + c6 + c7 + c8 + d1 + d2 + d3 + d4 + d5 + d6 + d7 + d8

        first :: second :: third :: fourth :: fifth :: sixth :: _ ->
            first - second + third - fourth + fifth - sixth

        _ ->
            -1


main : String
main =
    Debug.toString [ sum32 (List.range 1 32), sum32 (List.range 1 31), sum32 [ 1, 2, 3 ] ]
