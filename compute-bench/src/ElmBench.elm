port module ElmBench exposing (main)

-- Headless harness so the OFFICIAL elm compiler's output can be benchmarked on
-- the same workloads. Official elm exposes only `Elm.X.init` (not arbitrary
-- top-level values the way alm does), so we drive each workload's `bench`
-- through a Platform.worker: JS sends {name,size} on an incoming port, we
-- compute and send the result back out. elm 0.19 processes port sends
-- synchronously, so the JS harness can time each round-trip warm.

import Arrays
import BinaryTrees
import Closures
import DictOps
import DictStrings
import Fib
import FloatSum
import Interpreter
import JsonCodec
import ListAppend
import ListChunks
import ListCons
import ListFilter
import ListFold
import ListFoldr
import ListFunctions
import ListMap
import ListMaybe
import ListNested
import ListRecords
import ListRecursive
import ListSearch
import ListSortBy
import ListStrings
import ListZip
import Mandelbrot
import MaybeResult
import Platform
import Queens
import Records
import Sets
import Sort
import StringChars
import Strings
import Update


port toBench : ({ name : String, size : Int } -> msg) -> Sub msg


port fromBench : Int -> Cmd msg


run : String -> Int -> Int
run name size =
    case name of
        "Fib" ->
            Fib.bench size

        "BinaryTrees" ->
            BinaryTrees.bench size

        "ListMap" ->
            ListMap.bench size

        "ListFilter" ->
            ListFilter.bench size

        "ListFold" ->
            ListFold.bench size

        "DictOps" ->
            DictOps.bench size

        "Mandelbrot" ->
            Mandelbrot.bench size

        "Sort" ->
            Sort.bench size

        "FloatSum" ->
            FloatSum.bench size

        "ListCons" ->
            ListCons.bench size

        "ListRecursive" ->
            ListRecursive.bench size

        "ListAppend" ->
            ListAppend.bench size

        "ListRecords" ->
            ListRecords.bench size

        "ListStrings" ->
            ListStrings.bench size

        "ListFoldr" ->
            ListFoldr.bench size

        "ListZip" ->
            ListZip.bench size

        "ListSortBy" ->
            ListSortBy.bench size

        "ListSearch" ->
            ListSearch.bench size

        "ListChunks" ->
            ListChunks.bench size

        "ListFunctions" ->
            ListFunctions.bench size

        "ListMaybe" ->
            ListMaybe.bench size

        "ListNested" ->
            ListNested.bench size

        "Strings" ->
            Strings.bench size

        "StringChars" ->
            StringChars.bench size

        "DictStrings" ->
            DictStrings.bench size

        "Sets" ->
            Sets.bench size

        "Arrays" ->
            Arrays.bench size

        "Interpreter" ->
            Interpreter.bench size

        "Records" ->
            Records.bench size

        "Closures" ->
            Closures.bench size

        "MaybeResult" ->
            MaybeResult.bench size

        "Update" ->
            Update.bench size

        "JsonCodec" ->
            JsonCodec.bench size

        "Queens" ->
            Queens.bench size

        _ ->
            0


main : Program () () { name : String, size : Int }
main =
    Platform.worker
        { init = \_ -> ( (), Cmd.none )
        , update = \msg model -> ( model, fromBench (run msg.name msg.size) )
        , subscriptions = \_ -> toBench identity
        }
