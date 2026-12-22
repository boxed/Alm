module Test exposing (main)

import Dict exposing (Dict)
import Set exposing (Set)



sumPairs : List ( Int, Int ) -> Int
sumPairs pairs =
    List.foldl (\( k, v ) acc -> modBy 1000003 (acc * 31 + k * 7 + v)) 0 pairs


sumList : List Int -> Int
sumList xs =
    List.foldl (\x acc -> modBy 1000003 (acc * 31 + x)) 0 xs


dictSum : Dict Int Int -> Int
dictSum d =
    sumPairs (Dict.toList d)


setSum : Set Int -> Int
setSum s =
    sumList (Set.toList s)


a : Dict Int Int
a =
    Dict.fromList (List.map (\i -> ( modBy 1009 (i * 37), i )) (List.range 1 700))


b : Dict Int Int
b =
    List.foldl (\i d -> Dict.insert (modBy 1013 (i * 91)) (i * 2) d) Dict.empty (List.range 1 400)


small : Dict Int Int
small =
    Dict.fromList [ ( 37, 1 ), ( 74, 2 ), ( 5000, 3 ) ]


sa : Set Int
sa =
    Set.fromList (List.map (\i -> modBy 1009 (i * 37)) (List.range 1 700))


sb : Set Int
sb =
    List.foldl (\i s -> Set.insert (modBy 1013 (i * 91)) s) Set.empty (List.range 1 400)


words : Dict String Int
words =
    List.foldl
        (\i d -> Dict.update ("w" ++ String.fromInt (modBy 97 (i * 13))) (\m -> Just (Maybe.withDefault 0 m + i)) d)
        Dict.empty
        (List.range 1 900)


{-| Large enough that an operation which walks one collection for every
element of the other does not come back.
-}
large : Set Int
large =
    Set.fromList (List.range 1 30000)


largeDict : Dict Int Int
largeDict =
    Dict.fromList (List.map (\i -> ( i, i )) (List.range 1 30000))


bool : Bool -> Int
bool x =
    if x then
        1

    else
        0


pick : Int -> Int
pick k =
    case k of
        0 -> Dict.size a
        1 -> dictSum a
        2 -> sumList (Dict.keys a)
        3 -> sumList (Dict.values a)
        4 -> Dict.foldl (\key v acc -> modBy 1000003 (acc * 3 + key + v)) 0 a
        5 -> Dict.foldr (\key v acc -> modBy 1000003 (acc * 3 + key + v)) 0 a
        6 -> dictSum (Dict.map (\key v -> key + v) a)
        7 -> dictSum (Dict.filter (\key v -> modBy 3 (key + v) == 0) a)
        8 -> dictSum (Dict.filter (\_ _ -> True) a) + bool (Dict.filter (\_ _ -> True) a == a)
        9 -> Dict.size (Dict.filter (\_ _ -> False) a)
        10 -> dictSum (Dict.union a b)
        11 -> dictSum (Dict.union b a)
        12 -> dictSum (Dict.intersect a b)
        13 -> dictSum (Dict.intersect b a)
        14 -> dictSum (Dict.diff a b)
        15 -> dictSum (Dict.diff b a)
        16 -> dictSum (Dict.diff a small) + dictSum (Dict.intersect a small) + dictSum (Dict.diff small a)
        17 -> dictSum (Dict.diff a Dict.empty) + Dict.size (Dict.diff Dict.empty a) + Dict.size (Dict.intersect a Dict.empty)
        18 -> let ( yes, no ) = Dict.partition (\key _ -> modBy 2 key == 0) a in dictSum yes * 3 + dictSum no
        19 -> dictSum (List.foldl (\i d -> Dict.update (modBy 50 i) (\m -> Just (Maybe.withDefault 0 m + i)) d) Dict.empty (List.range 1 1000))
        20 -> dictSum (List.foldl (\i d -> Dict.update i (\m -> if modBy 3 i == 0 then Nothing else Maybe.map ((+) 1) m) d) a (List.range 1 1100))
        21 -> Dict.size words + Dict.foldl (\key v acc -> modBy 1000003 (acc * 7 + String.length key + v)) 0 words
        22 -> bool (Dict.member 37 a) + 2 * bool (Dict.member 2000 a) + 4 * bool (Dict.member "w5" words) + 8 * bool (Dict.member "nope" words)
        23 -> Maybe.withDefault -1 (Dict.get 74 a) + Maybe.withDefault -1 (Dict.get 2000 a)
        24 -> dictSum (List.foldl Dict.remove a (List.range 100 600))
        25 -> Dict.merge (\key v acc -> acc + key + v) (\key v w acc -> acc + key * v - w) (\key w acc -> acc - key + w) a b 0
        26 -> bool (Dict.isEmpty (Dict.diff a a)) + bool (Dict.fromList (Dict.toList a) == a) + bool (Dict.map (\_ v -> v) a == a)
        27 -> Set.size sa + Set.size sb
        28 -> setSum sa
        29 -> setSum (Set.union sa sb)
        30 -> setSum (Set.intersect sa sb)
        31 -> setSum (Set.intersect sb sa)
        32 -> setSum (Set.diff sa sb)
        33 -> setSum (Set.diff sb sa)
        34 -> Set.foldl (\x acc -> modBy 1000003 (acc * 3 + x)) 0 sa
        35 -> Set.foldr (\x acc -> modBy 1000003 (acc * 3 + x)) 0 sa
        36 -> setSum (Set.filter (\x -> modBy 3 x == 1) sa)
        37 -> setSum (Set.map (\x -> x // 3) sa)
        38 -> let ( yes, no ) = Set.partition (\x -> modBy 2 x == 0) sa in setSum yes * 3 + setSum no
        39 -> bool (Set.member 37 sa) + 2 * bool (Set.member 2000 sa)
        40 -> setSum (List.foldl Set.remove sa (List.range 100 600))
        41 -> bool (Set.isEmpty (Set.diff sa sa)) + bool (Set.fromList (Set.toList sa) == sa) + bool (Set.filter (\_ -> True) sa == sa)
        42 -> Set.size (Set.fromList (List.map String.fromInt (List.range 1 500))) + String.length (String.join "" (Set.toList (Set.fromList (List.map (\i -> String.fromInt (modBy 37 i)) (List.range 1 500)))))
        43 -> sumList (List.map Tuple.first (Dict.toList (Dict.fromList (List.map (\i -> ( i, () )) (List.range 1 300)))))
        44 -> Dict.size (Dict.singleton 1 2) + Set.size (Set.singleton 1) + Dict.size Dict.empty + Set.size Set.empty
        45 -> List.length (Dict.keys words) + List.length (Dict.values words) + List.length (Dict.toList words)
        46 -> setSum (Set.intersect large (Set.map (\x -> x * 3) large)) + setSum (Set.diff large (Set.map (\x -> x * 3) large)) + Set.size (Set.union large (Set.map negate large))
        _ -> Dict.size (Dict.intersect largeDict (Dict.map (\_ v -> v + 1) largeDict)) + Dict.size (Dict.diff largeDict (Dict.filter (\key _ -> modBy 2 key == 0) largeDict))


main : String
main =
    List.range 0 47
        |> List.map (\k -> String.fromInt k ++ ": " ++ String.fromInt (pick k))
        |> String.join "\n"
