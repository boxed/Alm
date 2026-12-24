module Test exposing (main)


type Shape
    = Box Int Int
    | Dot


type alias Ops =
    { combine : Int -> Int -> Int }


adder : Int -> Int -> Int
adder k x =
    x + k


scale : Int -> Int -> Int -> Int
scale m k x =
    x * m + k


{-| Takes one argument and gives a function: `curried 2` is a call, made
once, where it is written.
-}
curried : Int -> Int -> Int
curried k =
    let
        doubled =
            Debug.log "curried" (k * 2)
    in
    \x -> x + doubled


twice : (a -> a) -> a -> a
twice f x =
    f (f x)


{-| The functions are worked out left to right, once, when the whole is made,
whichever way the arrow points.
-}
joined : Int -> List (Int -> Int)
joined n =
    [ adder (Debug.log "r1" n) >> scale 2 (Debug.log "r2" 1)
    , adder (Debug.log "l1" n) << scale 3 (Debug.log "l2" 1)
    , curried n >> adder 1
    , (\x -> x * x) >> negate >> max -50
    , adder 1 >> (\x -> x - 3) >> curried 5
    , .combine { combine = scale 2 } 1 >> adder n
    ]


{-| Each function holds the `i` of its own turn of the loop.
-}
held : Int -> List (Int -> Int) -> List (Int -> Int)
held i acc =
    if i == 0 then
        acc

    else
        held (i - 1) (adder i :: scale i i :: (adder i >> scale 2 i) :: acc)


{-| A local that is a function short of arguments, called with the rest and
also handed on as it is.
-}
local : Int -> ( Int, Int, List Int )
local n =
    let
        step =
            twice (adder (Debug.log "step" n))

        both =
            scale n

        more =
            both 1
    in
    ( step 10, both 2 3 + more 4, List.map step [ 1, 2 ] )


shapes : Int -> List Shape
shapes n =
    List.map (Box n) [ 1, 2 ] ++ [ Dot ]


area : Shape -> Int
area shape =
    case shape of
        Box w h ->
            w * h

        Dot ->
            0


kernel : List Int -> ( List Int, List String, Int )
kernel xs =
    ( List.map (max 2) xs
    , List.map (String.repeat 2 << String.fromInt) xs
    , List.foldl (+) 0 (List.map ((*) 3 >> (-) 100) xs)
    )


{-| Values that are functions: nothing is worked out to have them.
-}
increment : Int -> Int
increment =
    adder 1


tripled : Int -> Int
tripled =
    scale 3 0 >> increment >> negate


main : String
main =
    Debug.toString
        [ Debug.toString ( List.map (\f -> f 10) (joined 4), increment 4, List.map tripled [ 1, 2 ] )
        , Debug.toString (List.map (\f -> f 1) (held 3 []))
        , Debug.toString (local 5)
        , Debug.toString ( List.map area (shapes 3), kernel [ 1, 5 ] )
        ]
