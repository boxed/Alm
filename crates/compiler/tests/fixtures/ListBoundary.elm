module Test exposing (main)

import Array
import Dict
import Json.Decode as D
import Set


first : List Int -> Int
first xs =
    case xs of
        x :: rest ->
            x + List.length rest

        [] ->
            0


firstF : List Float -> Int
firstF xs =
    case xs of
        x :: rest ->
            round x + List.length rest

        [] ->
            0


firstC : List Char -> Int
firstC xs =
    case xs of
        x :: rest ->
            Char.toCode x + List.length rest

        [] ->
            0


rows : List (List Int)
rows =
    [ [ 1, 2, 3 ], [ 4, 5 ], [] ]


total : List (List Int) -> Int
total xss =
    List.foldl (\row acc -> acc + first row) 0 xss


applyFold : (a -> List Int -> List Int) -> List a -> List Int
applyFold step xs =
    List.foldl step [] xs


strs : List String -> Int
strs ws =
    case ws of
        w :: rest ->
            String.length w + 7 * List.length rest + String.length (String.concat (List.take 50 rest))

        [] ->
            0


pPartition : Int
pPartition =
    let ( a, b ) = List.partition (\x -> modBy 10 x < 4) (List.range 1 100) in first a + first b


pUnzip : Int
pUnzip =
    let ( a, b ) = List.unzip (List.map (\x -> ( x * 2, x + 1 )) (List.range 1 50)) in first a + first b


pUnzipF : Int
pUnzipF =
    let ( a, b ) = List.unzip (List.map (\x -> ( toFloat x, x + 1 )) (List.range 1 50)) in firstF a + first b


pNestedMap : Int
pNestedMap =
    total (List.map (List.map (\x -> x * 2)) rows)


pNestedReverse : Int
pNestedReverse =
    total (List.map List.reverse rows)


pNestedTake : Int
pNestedTake =
    total (List.map (List.take 2) rows)


pNestedSort : Int
pNestedSort =
    total (List.map List.sort rows)


pNestedLambda : Int
pNestedLambda =
    total (List.map (\r -> List.reverse r) rows)


pTail : Int
pTail =
    case List.tail (List.range 1 9) of
        Just t -> first t
        Nothing -> 0


pMaybeMap : Int
pMaybeMap =
    first (Maybe.withDefault [] (Maybe.map List.reverse (Just (List.range 1 9))))


pDecode : Int
pDecode =
    case D.decodeString (D.list D.int) "[1,2,3]" of
        Ok xs -> first xs
        Err _ -> -1


pDecodeF : Int
pDecodeF =
    case D.decodeString (D.list D.float) "[1.5,2,3]" of
        Ok xs -> firstF xs
        Err _ -> -1


pDecodeNested : Int
pDecodeNested =
    case D.decodeString (D.field "a" (D.list D.int)) "{\"a\":[1,2,3]}" of
        Ok xs -> first xs
        Err _ -> -1


pDictValues : Int
pDictValues =
    first (Dict.values (Dict.fromList [ ( 1, 2 ), ( 3, 4 ) ]))


pDictGet : Int
pDictGet =
    first (Maybe.withDefault [] (Dict.get 1 (Dict.fromList [ ( 1, [ 5, 6 ] ) ])))


pDictUpdate : Int
pDictUpdate =
    first (Maybe.withDefault [] (Dict.get 1 (Dict.update 1 (Maybe.map (List.map (\x -> x + 1))) (Dict.fromList [ ( 1, [ 5, 6 ] ) ]))))


pFoldAppend : Int
pFoldAppend =
    first (List.foldl (++) [] rows)


pFoldrAppend : Int
pFoldrAppend =
    first (List.foldr (++) [] rows)


pConcatMap : Int
pConcatMap =
    first (List.concatMap (\r -> List.map (\x -> x + 1) r) rows)


pConcatMapId : Int
pConcatMapId =
    first (List.concatMap identity rows)


pConcat : Int
pConcat =
    first (List.concat rows)


pRepeat : Int
pRepeat =
    total (List.repeat 3 (List.range 1 4))


pRepeatInt : Int
pRepeatInt =
    first (List.repeat 3 7)


pSetToList : Int
pSetToList =
    first (Set.toList (Set.fromList [ 3, 1, 2 ]))


pArrayToList : Int
pArrayToList =
    first (Array.toList (Array.fromList [ 3, 1, 2 ]))


pStringToList : Int
pStringToList =
    firstC (String.toList "hello")


pIndexes : Int
pIndexes =
    first (String.indexes "l" "hello")


pMap2 : Int
pMap2 =
    total (List.map2 (++) rows rows)


pMap2Pair : Int
pMap2Pair =
    let ps = List.map2 Tuple.pair rows rows in List.foldl (\( a, b ) acc -> acc + first a + first b) 0 ps


pTupleSecond : Int
pTupleSecond =
    first (Tuple.second ( 1, List.range 1 5 ))


pFilterMapLists : Int
pFilterMapLists =
    total (List.filterMap List.tail rows)


pIntersperse : Int
pIntersperse =
    first (List.intersperse 0 (List.range 1 5))


pSingleton : Int
pSingleton =
    total (List.map List.singleton (List.range 1 5))


pSortBy : Int
pSortBy =
    first (List.sortBy negate (List.range 1 5))


pIndexedMap : Int
pIndexedMap =
    first (List.indexedMap (\i x -> i + x) (List.range 1 5))


pScan : Int
pScan =
    first (List.reverse (List.foldl (\x acc -> x :: acc) [] (List.range 1 5)))


pMaybeCons : Int
pMaybeCons =
    first (List.filterMap identity [ Just 1, Nothing, Just 3 ])


pComposed : Int
pComposed =
    total (List.map (List.reverse >> List.take 2) rows)


pDrop : Int
pDrop =
    first (List.drop 2 (List.range 1 9)) + first (List.take 2 (List.range 1 9))


pAppendCons : Int
pAppendCons =
    first (0 :: (List.range 1 3 ++ List.range 5 9))


pDictInsert : Int
pDictInsert =
    first (Maybe.withDefault [] (Dict.get 1 (Dict.insert 1 [ 5, 6 ] Dict.empty)))


pDictListKey : Int
pDictListKey =
    Maybe.withDefault 0 (Dict.get [ 1, 2 ] (Dict.insert [ 1, 2 ] 7 (Dict.singleton [ 0 ] 1)))


pDictSingleton : Int
pDictSingleton =
    first (Maybe.withDefault [] (Dict.get 1 (Dict.singleton 1 [ 5, 6 ])))


pDictValuesLists : Int
pDictValuesLists =
    total (Dict.values (Dict.fromList [ ( 1, [ 5, 6 ] ), ( 2, [ 7 ] ) ]))


pDictFoldl : Int
pDictFoldl =
    Dict.foldl (\_ v acc -> acc + first v) 0 (Dict.insert 3 [ 9, 9 ] (Dict.fromList [ ( 1, [ 5, 6 ] ) ]))


pDictMap : Int
pDictMap =
    total (Dict.values (Dict.map (\_ v -> List.reverse v) (Dict.fromList [ ( 1, [ 5, 6 ] ) ])))


pArrayPush : Int
pArrayPush =
    total (Array.toList (Array.push [ 5, 6 ] (Array.fromList [ [ 1 ] ])))


pArrayRepeat : Int
pArrayRepeat =
    total (Array.toList (Array.repeat 3 [ 5, 6 ]))


pArrayGet : Int
pArrayGet =
    first (Maybe.withDefault [] (Array.get 0 (Array.fromList [ [ 4, 5 ] ])))


pArrayInts : Int
pArrayInts =
    first (Array.toList (Array.map (\x -> x + 1) (Array.fromList (List.range 1 5))))


pSetOfLists : Int
pSetOfLists =
    total (Set.toList (Set.insert [ 5, 6 ] (Set.fromList [ [ 1 ], [ 2, 3 ] ])))


pSetMember : Int
pSetMember =
    if Set.member [ 2, 3 ] (Set.fromList [ [ 1 ], [ 2, 3 ] ]) then 1 else 0


pDecodeSucceed : Int
pDecodeSucceed =
    case D.decodeString (D.succeed [ 4, 5 ]) "1" of
        Ok xs -> first xs
        Err _ -> -1


pDecodeMap2 : Int
pDecodeMap2 =
    case D.decodeString (D.map2 (\a b -> a ++ b) (D.field "a" (D.list D.int)) (D.succeed [ 9 ])) "{\"a\":[1,2,3]}" of
        Ok xs -> first xs
        Err _ -> -1


pDecodeNullable : Int
pDecodeNullable =
    case D.decodeString (D.nullable (D.list D.int)) "[7,8]" of
        Ok (Just xs) -> first xs
        _ -> -1


pDecodeListList : Int
pDecodeListList =
    case D.decodeString (D.list (D.list D.int)) "[[7,8],[1]]" of
        Ok xss -> total xss
        _ -> -1


pDecodeOneOf : Int
pDecodeOneOf =
    case D.decodeString (D.oneOf [ D.list D.int, D.succeed [] ]) "[7,8]" of
        Ok xs -> first xs
        _ -> -1


pDecodeKV : Int
pDecodeKV =
    case D.decodeString (D.keyValuePairs (D.list D.int)) "{\"a\":[7,8]}" of
        Ok kvs -> List.foldl (\( _, v ) acc -> acc + first v) 0 kvs
        _ -> -1


pDecodeAndThen : Int
pDecodeAndThen =
    case D.decodeString (D.list D.int |> D.andThen (\xs -> D.succeed (0 :: xs))) "[7,8]" of
        Ok xs -> first xs
        _ -> -1


pDecodeFloats : Int
pDecodeFloats =
    case D.decodeString (D.map (List.map (\x -> x * 2)) (D.list D.float)) "[7.5,8]" of
        Ok xs -> firstF xs
        _ -> -1


pDecodeValue : Int
pDecodeValue =
    case D.decodeString D.value "[7,8]" of
        Ok v -> (case D.decodeValue (D.list D.int) v of
            Ok xs -> first xs
            Err _ -> -2)
        _ -> -1


pFoldStep : Int
pFoldStep =
    first (applyFold (\x acc -> x :: acc) (List.range 1 5))


pFoldStepRows : Int
pFoldStepRows =
    first (applyFold (\r acc -> r ++ acc) rows)


pTuplePair : Int
pTuplePair =
    let ( a, b ) = Tuple.pair (List.range 1 3) (List.range 1 4) in first a + first b


pTupleMap : Int
pTupleMap =
    first (Tuple.first (Tuple.mapFirst List.reverse ( List.range 1 3, 0 )))


pIntersperseLists : Int
pIntersperseLists =
    total (List.intersperse [ 0, 0 ] rows)


pMemberLists : Int
pMemberLists =
    if List.member [ 4, 5 ] rows then first (List.concat rows) else 0


pHead : Int
pHead =
    Maybe.withDefault 0 (List.head (List.range 5 9)) + Maybe.withDefault 0 (List.head [])


pHeadRows : Int
pHeadRows =
    first (Maybe.withDefault [] (List.head rows))


pIsEmpty : Int
pIsEmpty =
    if List.isEmpty (List.range 1 3) || not (List.isEmpty (List.drop 3 (List.range 1 3))) then 0 else 1


pMapLength : Int
pMapLength =
    first (List.map List.length rows) + first (List.map List.sum rows)


pMapHead : Int
pMapHead =
    first (List.filterMap List.head rows)


pFilterRows : Int
pFilterRows =
    total (List.filter (not << List.isEmpty) rows) + (if List.all List.isEmpty rows then 1 else 0)


pSortByLength : Int
pSortByLength =
    total (List.sortBy List.length rows) + first (Maybe.withDefault [] (List.maximum rows))


pMaxLists : Int
pMaxLists =
    first (max [ 1, 2 ] [ 1, 3, 4 ]) + first (min [ 1, 2 ] [ 1, 3, 4 ])


pConcatMapTake : Int
pConcatMapTake =
    first (List.concatMap (List.take 2) rows)


pMaybeMapKernel : Int
pMaybeMapKernel =
    first (Maybe.withDefault [] (Maybe.map (List.drop 1) (List.head rows)))


pResultMap : Int
pResultMap =
    first (Result.withDefault [] (Result.map (List.take 2) (Ok (List.range 1 5))))


pIdentity : Int
pIdentity =
    first (identity (List.range 1 5)) + first (always (List.range 1 3) 0)


pPipeKernels : Int
pPipeKernels =
    List.range 1 20 |> List.drop 2 |> List.take 10 |> List.reverse |> List.tail |> Maybe.withDefault [] |> first


pAppendChain : Int
pAppendChain =
    first ([ 1 ] ++ [ 2, 3 ] ++ List.range 4 9 ++ [])


pAppendShared : Int
pAppendShared =
    let ys = List.range 1 5
        a = [ 10 ] ++ ys
        b = [ 20, 21 ] ++ ys
        c = 30 :: ys
    in first a + first b * 100 + first c * 10000 + first ys * 1000000 + List.sum a + List.sum b + List.sum c


pAppendSelf : Int
pAppendSelf =
    let ys = List.range 1 5
        a = ys ++ ys
        b = List.drop 2 a ++ a
    in first a + first b * 100 + List.sum b


pAppendBuild : Int
pAppendBuild =
    first (List.foldr (\x acc -> [ x, x + 1 ] ++ acc) [] (List.range 1 3000)) + List.sum (List.foldl (\x acc -> acc ++ [ x ]) [] (List.range 1 300))


pAppendFloats : Int
pAppendFloats =
    firstF (List.foldr (\x acc -> [ toFloat x, 0.5 ] ++ acc) [] (List.range 1 3000))


pStrAppendBuild : Int
pStrAppendBuild =
    let ws = List.foldr (\x acc -> [ String.fromInt x, "a" ] ++ acc) [] (List.range 1 3000)
        back = List.foldl (\x acc -> acc ++ [ x ]) [] (List.take 200 ws)
    in strs ws + strs back + strs (List.reverse ws) + strs (List.drop 2999 ws) + strs (List.take 4001 ws) + strs (List.sort ws) + List.length (List.filter (\w -> w == "a") ws) + strs (List.map (\w -> w ++ "b") ws) + strs ("x" :: ws) + strs (List.concat [ ws, back ]) + (if List.member "2999" ws then 1 else 0)


pStrAppendShared : Int
pStrAppendShared =
    let ys = [ "a", "bb", "ccc" ]
        a = [ "x" ] ++ ys
        b = [ "yy", "z" ] ++ ys
        c = "q" :: ys
        d = [ "1" ] ++ a
        e = [ "2" ] ++ a
    in strs a + strs b * 10 + strs c * 100 + strs ys * 1000 + strs d * 10000 + strs e * 100000


pStrTakeDrop : Int
pStrTakeDrop =
    let ws = List.foldl (\x acc -> String.fromInt x :: acc) [] (List.range 1 5000)
    in strs (List.take 3 ws) + strs (List.take 4999 ws) + strs (List.take 9000 ws) + strs (List.drop 4997 ws) + strs (List.drop 100 (List.take 300 ws)) + List.length (List.drop 5000 ws) + List.length (List.drop -1 ws) + List.length (List.take -1 ws) + strs (List.drop 1 (List.drop 4094 ws))


main : String
main =
    String.join " "
        [ "Partition=" ++ String.fromInt pPartition
        , "Unzip=" ++ String.fromInt pUnzip
        , "UnzipF=" ++ String.fromInt pUnzipF
        , "NestedMap=" ++ String.fromInt pNestedMap
        , "NestedReverse=" ++ String.fromInt pNestedReverse
        , "NestedTake=" ++ String.fromInt pNestedTake
        , "NestedSort=" ++ String.fromInt pNestedSort
        , "NestedLambda=" ++ String.fromInt pNestedLambda
        , "Tail=" ++ String.fromInt pTail
        , "MaybeMap=" ++ String.fromInt pMaybeMap
        , "Decode=" ++ String.fromInt pDecode
        , "DecodeF=" ++ String.fromInt pDecodeF
        , "DecodeNested=" ++ String.fromInt pDecodeNested
        , "DictValues=" ++ String.fromInt pDictValues
        , "DictGet=" ++ String.fromInt pDictGet
        , "DictUpdate=" ++ String.fromInt pDictUpdate
        , "FoldAppend=" ++ String.fromInt pFoldAppend
        , "FoldrAppend=" ++ String.fromInt pFoldrAppend
        , "ConcatMap=" ++ String.fromInt pConcatMap
        , "ConcatMapId=" ++ String.fromInt pConcatMapId
        , "Concat=" ++ String.fromInt pConcat
        , "Repeat=" ++ String.fromInt pRepeat
        , "RepeatInt=" ++ String.fromInt pRepeatInt
        , "SetToList=" ++ String.fromInt pSetToList
        , "ArrayToList=" ++ String.fromInt pArrayToList
        , "StringToList=" ++ String.fromInt pStringToList
        , "Indexes=" ++ String.fromInt pIndexes
        , "Map2=" ++ String.fromInt pMap2
        , "Map2Pair=" ++ String.fromInt pMap2Pair
        , "TupleSecond=" ++ String.fromInt pTupleSecond
        , "FilterMapLists=" ++ String.fromInt pFilterMapLists
        , "Intersperse=" ++ String.fromInt pIntersperse
        , "Singleton=" ++ String.fromInt pSingleton
        , "SortBy=" ++ String.fromInt pSortBy
        , "IndexedMap=" ++ String.fromInt pIndexedMap
        , "Scan=" ++ String.fromInt pScan
        , "MaybeCons=" ++ String.fromInt pMaybeCons
        , "Composed=" ++ String.fromInt pComposed
        , "Drop=" ++ String.fromInt pDrop
        , "AppendCons=" ++ String.fromInt pAppendCons
        , "DictInsert=" ++ String.fromInt pDictInsert
        , "DictListKey=" ++ String.fromInt pDictListKey
        , "DictSingleton=" ++ String.fromInt pDictSingleton
        , "DictValuesLists=" ++ String.fromInt pDictValuesLists
        , "DictFoldl=" ++ String.fromInt pDictFoldl
        , "DictMap=" ++ String.fromInt pDictMap
        , "ArrayPush=" ++ String.fromInt pArrayPush
        , "ArrayRepeat=" ++ String.fromInt pArrayRepeat
        , "ArrayGet=" ++ String.fromInt pArrayGet
        , "ArrayInts=" ++ String.fromInt pArrayInts
        , "SetOfLists=" ++ String.fromInt pSetOfLists
        , "SetMember=" ++ String.fromInt pSetMember
        , "DecodeSucceed=" ++ String.fromInt pDecodeSucceed
        , "DecodeMap2=" ++ String.fromInt pDecodeMap2
        , "DecodeNullable=" ++ String.fromInt pDecodeNullable
        , "DecodeListList=" ++ String.fromInt pDecodeListList
        , "DecodeOneOf=" ++ String.fromInt pDecodeOneOf
        , "DecodeKV=" ++ String.fromInt pDecodeKV
        , "DecodeAndThen=" ++ String.fromInt pDecodeAndThen
        , "DecodeFloats=" ++ String.fromInt pDecodeFloats
        , "DecodeValue=" ++ String.fromInt pDecodeValue
        , "FoldStep=" ++ String.fromInt pFoldStep
        , "FoldStepRows=" ++ String.fromInt pFoldStepRows
        , "TuplePair=" ++ String.fromInt pTuplePair
        , "TupleMap=" ++ String.fromInt pTupleMap
        , "IntersperseLists=" ++ String.fromInt pIntersperseLists
        , "MemberLists=" ++ String.fromInt pMemberLists
        , "Head=" ++ String.fromInt pHead
        , "HeadRows=" ++ String.fromInt pHeadRows
        , "IsEmpty=" ++ String.fromInt pIsEmpty
        , "MapLength=" ++ String.fromInt pMapLength
        , "MapHead=" ++ String.fromInt pMapHead
        , "FilterRows=" ++ String.fromInt pFilterRows
        , "SortByLength=" ++ String.fromInt pSortByLength
        , "MaxLists=" ++ String.fromInt pMaxLists
        , "ConcatMapTake=" ++ String.fromInt pConcatMapTake
        , "MaybeMapKernel=" ++ String.fromInt pMaybeMapKernel
        , "ResultMap=" ++ String.fromInt pResultMap
        , "Identity=" ++ String.fromInt pIdentity
        , "PipeKernels=" ++ String.fromInt pPipeKernels
        , "AppendChain=" ++ String.fromInt pAppendChain
        , "AppendShared=" ++ String.fromInt pAppendShared
        , "AppendSelf=" ++ String.fromInt pAppendSelf
        , "AppendBuild=" ++ String.fromInt pAppendBuild
        , "AppendFloats=" ++ String.fromInt pAppendFloats
        , "StrAppendBuild=" ++ String.fromInt pStrAppendBuild
        , "StrAppendShared=" ++ String.fromInt pStrAppendShared
        , "StrTakeDrop=" ++ String.fromInt pStrTakeDrop
        ]
