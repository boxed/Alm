module Test exposing (main)

{-| `Html.map` over everything a view can hold: handlers of each kind, a lazy
node, a keyed node, an attribute list built with `::`, and a node with several
`class` attributes that change between renders.
-}

import Browser
import Html exposing (Html)
import Html.Attributes exposing (class, id)
import Html.Events
import Html.Keyed
import Html.Lazy
import Json.Decode
import VirtualDom


type Inner
    = Plain
    | Prevented
    | Stopped
    | Both
    | Raw
    | Pressed String


type Msg
    = Got Inner
    | Outer


{-| The attributes are consed on to what the caller gives, as elm-ui does.
-}
button : String -> List (Html.Attribute msg) -> Maybe msg -> Html msg
button name attrs onPress =
    Html.button
        (id name
            :: class "button"
            :: Html.Attributes.tabindex 0
            :: (case onPress of
                    Nothing ->
                        Html.Attributes.disabled True :: attrs

                    Just msg ->
                        Html.Events.onClick msg
                            :: Html.Events.on "keyup" (Json.Decode.succeed msg)
                            :: attrs
               )
        )
        [ Html.text name ]


inner : Int -> Html Inner
inner count =
    Html.div
        [ class "inner"
        , class
            (if modBy 2 count == 0 then
                "even"

             else
                "odd"
            )
        , Html.Attributes.classList [ ( "many", count > 2 ), ( "some", True ), ( "none", False ) ]
        ]
        [ Html.button [ id "plain", Html.Events.onClick Plain ] [ Html.text "plain" ]
        , Html.button [ id "prevented", Html.Events.preventDefaultOn "click" (Json.Decode.succeed ( Prevented, True )) ] []
        , Html.button [ id "stopped", Html.Events.stopPropagationOn "click" (Json.Decode.succeed ( Stopped, True )) ] []
        , Html.button [ id "both", Html.Events.custom "click" (Json.Decode.succeed { message = Both, stopPropagation = True, preventDefault = True }) ] []
        , Html.button [ id "raw", VirtualDom.on "click" (VirtualDom.MayPreventDefault (Json.Decode.succeed ( Raw, True ))) ] []
        , Html.Lazy.lazy lazily count
        , Html.Keyed.node "div"
            [ class "keyed" ]
            [ ( "a", button "a" [ class "first", class "of two" ] (Just (Pressed "a")) )
            , ( "b", button "b" [] Nothing )
            , ( "c", Html.map Pressed (button "c" [ class "nested" ] (Just "c")) )
            ]
        ]


lazily : Int -> Html Inner
lazily count =
    Html.button [ id "lazy", class "lazy", class "node", Html.Events.onClick Plain ] [ Html.text (String.fromInt count) ]


view : List String -> Html Msg
view log =
    Html.div [ class "outer", Html.Events.onClick Outer, class "view" ]
        [ Html.map Got (inner (List.length log))
        , Html.button [ id "outer", Html.Events.onClick Outer ] []
        , Html.text (String.join "," log)
        ]


update : Msg -> List String -> List String
update msg log =
    log ++ [ Debug.toString msg ]


main : Program () (List String) Msg
main =
    Browser.sandbox { init = [], update = update, view = view }
