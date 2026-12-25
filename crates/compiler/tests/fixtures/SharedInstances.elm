module Test exposing (main)

-- Functions used at many types. A value whose type is a variable where the
-- function is written is only handed on, kept or compared: the wasm-gc back
-- end compiles one copy for all the custom types it is used at. `Debug.toString`
-- is the exception, and so is whatever hands it a value of a type it was given.

import Dict exposing (Dict)


type Color
    = Red
    | Green
    | Blue


type Shape
    = Circle Int
    | Box Int Int


type Wrap a
    = Wrap a
    | Empty


type Tree a
    = Leaf
    | Node (Tree a) a (Tree a)


type Phantom unit
    = Phantom Int


type Meters
    = Meters


type Feet
    = Feet


type alias Named a =
    { name : String, value : a }


type alias Codec a =
    { write : a -> String, read : String -> Maybe a }



-- HANDED ON, KEPT, COMPARED


pair : a -> b -> ( a, b )
pair a b =
    ( a, b )


twice : a -> List a
twice a =
    [ a, a ]


same : a -> a -> Bool
same a b =
    a == b


differ : a -> a -> Bool
differ a b =
    a /= b


count : a -> List a -> Int
count x xs =
    List.length (List.filter (\y -> y == x) xs)


firstOr : a -> List a -> a
firstOr fallback xs =
    case xs of
        [] ->
            fallback

        x :: _ ->
            x


named : String -> a -> Named a
named name value =
    { name = name, value = value }


rename : String -> { r | name : String } -> { r | name : String }
rename name record =
    { record | name = name }


valueOf : { r | value : a } -> a
valueOf record =
    record.value


wrapAll : List a -> List (Wrap a)
wrapAll =
    List.map Wrap


unwrapOr : a -> Wrap a -> a
unwrapOr fallback wrapped =
    case wrapped of
        Wrap a ->
            a

        Empty ->
            fallback


holds : a -> Wrap a -> Bool
holds a wrapped =
    case wrapped of
        Wrap b ->
            a == b

        Empty ->
            False


swapAll : List ( a, b ) -> List ( b, a )
swapAll pairs =
    let
        swap ( a, b ) =
            ( b, a )
    in
    List.map swap pairs


repeated : Int -> a -> List a
repeated n a =
    if n <= 0 then
        []

    else
        a :: repeated (n - 1) a


evens : List a -> List a
evens xs =
    case xs of
        [] ->
            []

        x :: rest ->
            x :: odds rest


odds : List a -> List a
odds xs =
    case xs of
        [] ->
            []

        _ :: rest ->
            evens rest


keep : a -> List a -> List a
keep x xs =
    x :: xs


sumWith : (a -> Int) -> List a -> Int
sumWith weigh xs =
    List.sum (List.map weigh xs)


largest : comparable -> List comparable -> comparable
largest first rest =
    List.foldl max first rest


lookup : String -> Dict String a -> Maybe a
lookup key dict =
    Dict.get key dict


index : (a -> comparable) -> List a -> Dict comparable a
index key xs =
    Dict.fromList (List.map (\x -> ( key x, x )) xs)


add : Phantom unit -> Phantom unit -> Phantom unit
add (Phantom a) (Phantom b) =
    Phantom (a + b)


amount : Phantom unit -> Int
amount (Phantom n) =
    n


none : List Never -> Int
none nevers =
    List.length (twice nevers)


through : Codec a -> a -> Maybe a
through codec a =
    codec.read (codec.write a)



-- TREES


insert : (a -> Int) -> a -> Tree a -> Tree a
insert weigh a tree =
    case tree of
        Leaf ->
            Node Leaf a Leaf

        Node left b right ->
            if weigh a < weigh b then
                Node (insert weigh a left) b right

            else
                Node left b (insert weigh a right)


flatten : Tree a -> List a
flatten tree =
    case tree of
        Leaf ->
            []

        Node left a right ->
            flatten left ++ a :: flatten right


mapTree : (a -> b) -> Tree a -> Tree b
mapTree f tree =
    case tree of
        Leaf ->
            Leaf

        Node left a right ->
            Node (mapTree f left) (f a) (mapTree f right)


sorted : (a -> Int) -> List a -> List a
sorted weigh xs =
    flatten (List.foldl (insert weigh) Leaf xs)



-- SHOWN: these are compiled for each type they are used at


show : a -> String
show a =
    Debug.toString a


showBoth : a -> b -> String
showBoth a b =
    show a ++ "/" ++ show b


showTwice : a -> String
showTwice a =
    showBoth a a


report : List a -> String
report xs =
    String.join ";" (List.map showTwice xs)


showAll : List a -> String
showAll xs =
    String.join "," (List.map Debug.toString xs)


showNamed : Named a -> String
showNamed record =
    record.name ++ "=" ++ show record.value


showLater : a -> () -> String
showLater a =
    let
        text () =
            Debug.toString ( a, a )
    in
    text


showWrapped : Wrap a -> String
showWrapped wrapped =
    case wrapped of
        Wrap a ->
            (\x -> "Wrap:" ++ Debug.toString x) a

        Empty ->
            "Empty"



-- HANDED WHAT SHOWS: one copy again


describe : (a -> String) -> a -> String
describe render a =
    "<" ++ render a ++ ">"


tagged : a -> ( String, a )
tagged a =
    ( show Red, a )



-- WHAT THINGS WEIGH


area : Shape -> Int
area shape =
    case shape of
        Circle r ->
            3 * r * r

        Box w h ->
            w * h


rank : Color -> Int
rank color =
    case color of
        Red ->
            1

        Green ->
            2

        Blue ->
            3


colorCodec : Codec Color
colorCodec =
    { write = Debug.toString
    , read =
        \text ->
            case text of
                "Red" ->
                    Just Red

                "Green" ->
                    Just Green

                "Blue" ->
                    Just Blue

                _ ->
                    Nothing
    }


meters : Int -> Phantom Meters
meters =
    Phantom


feet : Int -> Phantom Feet
feet =
    Phantom


fine : Shape -> Result String Shape
fine =
    Ok


noColor : Wrap Color
noColor =
    Empty


intCodec : Codec Int
intCodec =
    { write = String.fromInt, read = String.toInt }


main : String
main =
    String.join "\n"
        [ Debug.toString ( pair Red (Circle 1), pair Green 2.5, pair () Blue )
        , Debug.toString ( pair 'x' "s", pair 1 2, pair (Box 1 2) [ Red ] )
        , Debug.toString ( twice Red, twice (Circle 2), twice 3 )
        , Debug.toString ( twice 1.5, twice 'x', twice "s" )
        , Debug.toString ( twice (), twice { x = 1, y = Blue }, twice (Wrap Meters) )
        , Debug.toString ( List.length (twice []), List.length (twice Nothing), twice (Just Feet) )
        , Debug.toString [ same Red Red, same Red Blue, same (Box 1 2) (Box 1 2), same (Circle 1) (Circle 2), same Meters Meters ]
        , Debug.toString [ same 1 1, same 1.5 2.5, same "a" "a", same 'a' 'b', same () (), same [ Red ] [ Red ] ]
        , Debug.toString [ differ Red Red, differ (Wrap Green) (Wrap Blue), differ 2 2, differ { a = Red } { a = Green } ]
        , Debug.toString [ count Red [ Red, Blue, Red ], count (Circle 1) [ Circle 1 ], count 2 [ 1, 2, 2, 2 ], count 'a' [ 'a' ], count 0.5 [ 0.5, 0.5 ] ]
        , Debug.toString ( firstOr Red [], firstOr Red [ Blue ], firstOr (Circle 0) [ Box 1 1 ] )
        , Debug.toString ( firstOr 7 [], firstOr 1.5 [ 2.5 ], firstOr "none" [ "some" ] )
        , Debug.toString ( named "a" Red, named "b" (Circle 3), named "c" 4 )
        , Debug.toString ( rename "x" { name = "a", color = Red }, rename "y" { name = "b", shape = Circle 1, size = 2.5 } )
        , Debug.toString ( valueOf (named "a" Green), valueOf { value = 1.5, other = Red }, valueOf { value = Box 2 2 } )
        , Debug.toString ( wrapAll [ Red, Green ], wrapAll [ 1, 2 ], wrapAll [ Circle 1 ] )
        , Debug.toString ( unwrapOr Red Empty, unwrapOr Red (Wrap Blue), unwrapOr 1 (Wrap 2) )
        , Debug.toString [ holds Red (Wrap Red), holds (Circle 1) (Wrap (Circle 2)), holds 1 (Wrap 1), holds 1.5 Empty ]
        , Debug.toString ( swapAll [ ( Red, Circle 1 ) ], swapAll [ ( 1, 'a' ), ( 2, 'b' ) ], swapAll [ ( Meters, Feet ) ] )
        , Debug.toString ( repeated 2 Red, repeated 3 1, repeated 2 (Box 1 1) )
        , Debug.toString ( evens [ Red, Green, Blue ], odds [ Circle 1, Circle 2, Circle 3 ], evens [ 1, 2, 3, 4, 5 ] )
        , Debug.toString ( keep Red [ Blue ], List.sum (keep 1 [ 2, 3 ]), List.sum (keep 1.5 [ 2.5 ]) )
        , String.fromList (keep 'a' [ 'b', 'c' ])
        , Debug.toString [ sumWith area [ Circle 1, Box 2 3 ], sumWith rank [ Red, Green, Blue ], sumWith identity [ 1, 2, 3 ], sumWith String.length [ "a", "bc" ] ]
        , Debug.toString ( largest 1 [ 3, 2 ], largest 1.5 [ 0.5 ], largest "a" [ "c", "b" ] )
        , Debug.toString ( lookup "a" (Dict.fromList [ ( "a", Red ) ]), lookup "b" (Dict.fromList [ ( "a", Circle 1 ) ]), lookup "a" (Dict.fromList [ ( "a", 1 ) ]) )
        , Debug.toString ( Dict.keys (index rank [ Blue, Red ]), Dict.values (index area [ Box 2 2, Circle 1 ]), Dict.toList (index String.length [ "ab", "c" ]) )
        , Debug.toString ( amount (add (meters 1) (meters 2)), amount (add (feet 3) (feet 4)), none [] )
        , Debug.toString ( through colorCodec Green, through intCodec 12, through colorCodec Red )
        , Debug.toString ( sorted rank [ Blue, Red, Green ], sorted area [ Box 2 2, Circle 1, Box 1 1 ], sorted identity [ 3, 1, 2 ] )
        , Debug.toString ( flatten (mapTree rank (insert rank Blue (insert rank Red Leaf))), flatten (mapTree Circle (insert identity 2 Leaf)) )
        , Debug.toString (List.map (pair Red) [ Circle 1, Box 2 3 ])
        , Debug.toString ( List.map (same Blue) [ Red, Blue ], List.map (twice >> List.length) [ Red ], (pair Meters >> Tuple.second) Feet )
        , Debug.toString ( Maybe.map twice (Just Red), Maybe.withDefault Red (List.head []), Result.map twice (fine (Circle 1)) )
        , String.join " " [ show Red, show (Circle 1), show 1, show 1.5, show ( Red, 'c' ), show [ Blue ], show (), show "s" ]
        , String.join " " [ showBoth Red 1, showBoth (Box 1 2) Green, showBoth "s" 2.5, showBoth Meters Feet ]
        , String.join " " [ showTwice Blue, showTwice (Wrap (Circle 1)), showTwice 3 ]
        , String.join " " [ report [ Red, Green ], report [ Circle 1 ], report [ 1.5 ], report [ Just Red ] ]
        , String.join " " [ showAll [ Red, Blue ], showAll [ Box 1 2 ], showAll [ 1, 2 ], showAll [ 'a' ] ]
        , String.join " " [ showNamed (named "a" Red), showNamed (named "b" (Circle 3)), showNamed (named "c" 4) ]
        , String.join " " [ showLater Green (), showLater (Circle 4) (), showLater 5 () ]
        , String.join " " [ showWrapped (Wrap Red), showWrapped (Wrap (Box 1 1)), showWrapped (Wrap 1.5), showWrapped noColor ]
        , String.join " " [ describe Debug.toString Red, describe Debug.toString (Circle 1), describe String.fromInt 3, describe show Blue ]
        , Debug.toString ( tagged Green, tagged (Circle 1), tagged 1 )
        ]
