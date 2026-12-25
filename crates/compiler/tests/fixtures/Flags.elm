module Test exposing (main)

import Array exposing (Array)
import Browser
import Html exposing (Html, div, li, text, ul)
import Html.Attributes exposing (id)
import Json.Decode as Decode
import Json.Encode as Encode


type alias Flags =
    { name : String
    , count : Int
    , ratio : Float
    , on : Bool
    , tags : List String
    , numbers : List Int
    , weights : List Float
    , token : Maybe String
    , limit : Maybe Int
    , pair : ( Int, String )
    , triple : ( Bool, Float, List Int )
    , nested : { x : Int, ys : Array Float, inner : { deep : Maybe (List String) } }
    , raw : Decode.Value
    , rows : List { id : Int, label : String }
    , nothing : ()
    }


type alias Model =
    Flags


init : Flags -> ( Model, Cmd msg )
init flags =
    ( flags, Cmd.none )


line : String -> String -> Html msg
line name value =
    li [ id name ] [ text (name ++ " = " ++ value) ]


view : Model -> Html msg
view m =
    ul []
        [ line "name" m.name
        , line "count" (String.fromInt (m.count + 1))
        , line "ratio" (String.fromFloat (m.ratio * 2))
        , line "on" (if m.on then "yes" else "no")
        , line "tags" (String.join "," (List.map String.toUpper m.tags))
        , line "numbers" (String.fromInt (List.sum m.numbers) ++ " of " ++ String.fromInt (List.length m.numbers))
        , line "weights" (String.fromFloat (List.sum m.weights))
        , line "token" (Maybe.withDefault "none" m.token)
        , line "limit" (m.limit |> Maybe.map (\n -> String.fromInt (n * 2)) |> Maybe.withDefault "unlimited")
        , line "pair" (String.fromInt (Tuple.first m.pair) ++ "/" ++ Tuple.second m.pair)
        , line "triple"
            (case m.triple of
                ( b, f, ns ) ->
                    (if b then "t" else "f") ++ String.fromFloat f ++ String.fromInt (List.length ns) ++ String.join "" (List.map String.fromInt (List.reverse ns))
            )
        , line "nested" (String.fromInt m.nested.x ++ ":" ++ String.fromFloat (Array.foldl (+) 0 m.nested.ys) ++ ":" ++ String.fromInt (Array.length m.nested.ys))
        , line "deep" (m.nested.inner.deep |> Maybe.map (String.join "+") |> Maybe.withDefault "shallow")
        , line "raw" (Encode.encode 0 m.raw)
        , line "rawField" (Decode.decodeValue (Decode.field "k" Decode.int) m.raw |> Result.map String.fromInt |> Result.withDefault "no k")
        , line "rows" (String.join ";" (List.map (\r -> String.fromInt r.id ++ r.label) m.rows))
        , line "debug" (Debug.toString { m | raw = Encode.null })
        ]


main : Program Flags Model msg
main =
    Browser.element
        { init = init
        , update = \_ model -> ( model, Cmd.none )
        , subscriptions = \_ -> Sub.none
        , view = view
        }
