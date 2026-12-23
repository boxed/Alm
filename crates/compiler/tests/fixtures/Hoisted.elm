module Test exposing (main)

-- A `case` or a `let` in the middle of an expression: an argument, an operand,
-- a field, an element, a condition, the right of `&&`, the argument of a call
-- a function makes to itself. JavaScript has statements for these and no
-- expression, so they are written ahead of the statement they are part of.


type Shape
    = Circle Int
    | Square Int
    | Blob


area : Shape -> Int
area shape =
    case shape of
        Circle r ->
            3 * r * r

        Square s ->
            s * s

        Blob ->
            0


add3 : Int -> Int -> Int -> Int
add3 a b c =
    a * 100 + b * 10 + c


inCall : Maybe Int -> Shape -> Int
inCall m shape =
    add3
        (case m of
            Just x ->
                x

            Nothing ->
                0
        )
        (let
            a =
                area shape
         in
         a + 1
        )
        (if area shape > 10 then
            case shape of
                Circle _ ->
                    1

                _ ->
                    2

         else
            3
        )


inOperands : Maybe Int -> Maybe Int -> Int
inOperands m n =
    (case m of
        Just x ->
            x

        Nothing ->
            1
    )
        * 2
        + (case n of
            Just y ->
                y

            Nothing ->
                10
          )
        - (let
            k =
                3
           in
           k * k
          )


inRecord : Maybe Int -> { a : Int, b : String, c : ( Int, Int ), d : Int }
inRecord m =
    { a =
        case m of
            Just x ->
                x

            Nothing ->
                -1
    , b =
        let
            s =
                String.fromInt (Maybe.withDefault 0 m)
        in
        s ++ s
    , c =
        ( area (Square 3)
        , case m of
            Just x ->
                x * 2

            Nothing ->
                7
        )
    , d = area (Circle 1)
    }


inUpdate : { a : Int, b : String, c : ( Int, Int ), d : Int } -> Maybe Int -> { a : Int, b : String, c : ( Int, Int ), d : Int }
inUpdate r m =
    { r
        | d = area (Square r.a)
        , a =
            case m of
                Just x ->
                    x + r.a

                Nothing ->
                    r.a
    }


inList : Maybe Int -> List Int
inList m =
    [ area Blob
    , case m of
        Just x ->
            x

        Nothing ->
            0
    , area (Square 2)
    , let
        y =
            5
      in
      y * y
    ]


inCondition : Maybe Int -> String
inCondition m =
    if
        (case m of
            Just x ->
                x > 2

            Nothing ->
                False
        )
    then
        "big"

    else if
        (case m of
            Just x ->
                x > 0

            Nothing ->
                False
        )
    then
        "small"

    else
        "none"


andOr : Maybe Int -> Int -> Bool
andOr m n =
    (n > 0
        && (case m of
                Just x ->
                    x > n

                Nothing ->
                    False
           )
    )
        || (let
                d =
                    n * 2
            in
            d > 100
           )


-- What is on the right of `&&`, or in a branch not taken, is not worked out.
unwrap : Maybe Int -> Int
unwrap m =
    case m of
        Just x ->
            x

        Nothing ->
            Debug.todo "nothing there"


notWorkedOut : Maybe Int -> Int
notWorkedOut m =
    let
        wanted =
            m /= Nothing && (case m of
                                Just x ->
                                    x > 0

                                Nothing ->
                                    unwrap m > 0
                            )

        other =
            m == Nothing || (let
                                x =
                                    unwrap m
                             in
                             x > 5
                            )
    in
    (if wanted then
        1

     else
        0
    )
        + (if other then
            10

           else
            0
          )
        + (if m == Nothing then
            100

           else
            add3 0
                0
                (let
                    y =
                        unwrap m
                 in
                 y
                )
          )


-- The argument of the call that goes round the loop.
sumShapes : List Shape -> Int -> Int
sumShapes shapes acc =
    case shapes of
        [] ->
            acc

        s :: rest ->
            sumShapes rest
                (acc
                    + (case s of
                        Circle r ->
                            r

                        Square q ->
                            q * 2

                        Blob ->
                            0
                      )
                )


-- A function made on a turn of a loop sees that turn's value.
closures : Int -> List (() -> Int) -> List (() -> Int)
closures n acc =
    if n <= 0 then
        acc

    else
        let
            v =
                case modBy 3 n of
                    0 ->
                        n * 10

                    _ ->
                        n
        in
        closures (n - 1) ((\_ -> v + n) :: acc)


-- The name being defined is one its own value has for something else.
shadow : Maybe Int -> Int
shadow m =
    let
        x =
            case m of
                Just x ->
                    5

                Nothing ->
                    0

        y =
            let
                z =
                    case m of
                        Just y ->
                            7

                        Nothing ->
                            1
            in
            z * 2
    in
    x * 2 + y


nested : Maybe (Maybe Int) -> Int
nested mm =
    case
        (case mm of
            Just inner ->
                inner

            Nothing ->
                Just -1
        )
    of
        Just x ->
            let
                twice =
                    let
                        t =
                            x * 2
                    in
                    t + (case mm of
                            Just _ ->
                                1

                            Nothing ->
                                0
                        )
            in
            twice

        Nothing ->
            -2


top : Int
top =
    1
        + (case List.head [ 4, 5 ] of
            Just x ->
                x

            Nothing ->
                0
          )


piped : Maybe Int -> Int
piped m =
    (case m of
        Just x ->
            x

        Nothing ->
            0
    )
        |> add3 1 2


inLambda : List Shape -> List Int
inLambda shapes =
    List.map
        (\s ->
            1
                + (case s of
                    Circle r ->
                        r

                    _ ->
                        area s
                  )
        )
        shapes


shapes : List Shape
shapes =
    [ Circle 2, Square 3, Blob, Circle 5 ]


main : String
main =
    String.join "\n"
        [ Debug.toString (List.map (\m -> List.map (inCall m) shapes) [ Just 4, Nothing ])
        , Debug.toString [ inOperands (Just 3) (Just 4), inOperands Nothing (Just 4), inOperands (Just 3) Nothing, inOperands Nothing Nothing ]
        , Debug.toString [ inRecord (Just 5), inRecord Nothing, inUpdate (inRecord (Just 2)) (Just 3), inUpdate (inRecord Nothing) Nothing ]
        , Debug.toString [ inList (Just 9), inList Nothing ]
        , Debug.toString (List.map inCondition [ Just 3, Just 1, Just 0, Nothing ])
        , Debug.toString [ andOr (Just 3) 2, andOr (Just 3) 4, andOr Nothing 1, andOr Nothing 60, andOr (Just 3) 0 ]
        , Debug.toString [ notWorkedOut (Just 3), notWorkedOut (Just 9), notWorkedOut Nothing ]
        , Debug.toString ( sumShapes shapes 0, List.map (\f -> f ()) (closures 7 []) )
        , Debug.toString [ shadow (Just 1), shadow Nothing ]
        , Debug.toString [ nested (Just (Just 5)), nested (Just Nothing), nested Nothing ]
        , Debug.toString ( top, piped (Just 7), inLambda shapes )
        ]
