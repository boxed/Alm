module Test exposing (main)


add3 : Int -> Int -> Int -> Int
add3 a b c =
    a * 100 + b * 10 + c


order : Int -> String
order n =
    let
        r =
            add3 (Debug.log "a" n)
                (case Debug.log "m" (Just 2) of
                    Just x ->
                        Debug.log "x" x

                    Nothing ->
                        0
                )
                (Debug.log "c" 3)

        t =
            ( Debug.log "t1" 1
            , let
                k =
                    Debug.log "k" 2
              in
              k
            )

        l =
            [ Debug.log "l1" 1
            , case Debug.log "l2" (Just 1) of
                Just v ->
                    v

                Nothing ->
                    0
            , Debug.log "l3" 3
            ]

        rec =
            { p = Debug.log "p" 1
            , q =
                case Debug.log "q" (Just 1) of
                    Just v ->
                        v

                    Nothing ->
                        0
            }

        b =
            Debug.log "left" (n > 0)
                && (case Debug.log "right" (Just 1) of
                        Just _ ->
                            True

                        Nothing ->
                            False
                   )

        o =
            Debug.log "left2" (n > 0)
                || (case Debug.log "never" (Just 1) of
                        Just _ ->
                            True

                        Nothing ->
                            False
                   )

        s =
            Debug.log "s1" 1
                + (case Debug.log "s2" (Just 1) of
                    Just v ->
                        v

                    Nothing ->
                        0
                  )
                * Debug.log "s3" 2

        u =
            { rec
                | p = Debug.log "u1" 5
                , q =
                    let
                        w =
                            Debug.log "u2" 6
                    in
                    w
            }

        c =
            if Debug.log "c1" (n < 0) then
                0

            else if
                (case Debug.log "c2" (Just n) of
                    Just v ->
                        v > 100

                    Nothing ->
                        False
                )
            then
                1

            else
                Debug.log "c3" 2
    in
    Debug.toString ( ( r, t, l ), ( rec, b, o ), ( s, u, c ) )


main : String
main =
    order 1
