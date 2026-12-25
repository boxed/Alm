module Main exposing (main)

{-| An elm-ui program that uses what a real one does: pages with a message
type each, text inputs, a checkbox, radio buttons, a slider, a table, keyed
and lazy lists, an SVG icon, key presses, a form in plain Html. The harness
runs it compiled to JavaScript and to wasm-gc in the same browser, does the
same things to both, and compares what is on the page.
-}

import Browser
import Element exposing (..)
import Element.Background as Background
import Element.Border as Border
import Element.Events as Events
import Element.Font as Font
import Element.Input as Input
import Element.Keyed as Keyed
import Element.Lazy as Lazy
import Element.Region as Region
import Html exposing (Html)
import Html.Attributes
import Html.Events
import Json.Decode as Decode
import Json.Encode as Encode
import Svg
import Svg.Attributes


type Page
    = Counter
    | Form
    | Names
    | Plain


type CounterMsg
    = Up
    | Down
    | Reset


type FormMsg
    = Typed String
    | Notes String
    | Agreed Bool
    | Sized Size
    | Slid Float
    | Password String


type NamesMsg
    = Draft String
    | Add
    | Remove Int
    | Pick (Maybe Int)
    | Reverse


type PlainMsg
    = Entered String
    | Submitted
    | Chosen String
    | Key String
    | Digits String
    | Checked Bool
    | At Int Int
    | Pick3


type Size
    = Small
    | Medium
    | Large


type Msg
    = Go Page
    | CounterMsg CounterMsg
    | FormMsg FormMsg
    | NamesMsg NamesMsg
    | PlainMsg PlainMsg
    | Toggle


type alias Model =
    { page : Page
    , dark : Bool
    , count : Int
    , name : String
    , notes : String
    , password : String
    , agreed : Bool
    , size : Size
    , level : Float
    , draft : String
    , names : List String
    , picked : Maybe Int
    , entry : String
    , sent : List String
    , choice : String
    , keys : List String
    , digits : String
    , flag : Bool
    , at : ( Int, Int )
    , footer : String
    }


{-| What the page starts the program with: a list, a `Maybe` that is a null
on the page, a record inside, numbers of both kinds.
-}
type alias Flags =
    { names : List String
    , start : Maybe Int
    , dark : Bool
    , level : Float
    , page : { footer : String, sizes : List Int }
    }


init : Flags -> Model
init flags =
    { page = Counter
    , dark = flags.dark
    , count = Maybe.withDefault 0 flags.start
    , footer = flags.page.footer ++ " " ++ String.join "/" (List.map String.fromInt flags.page.sizes)
    , name = ""
    , notes = ""
    , password = ""
    , agreed = False
    , size = Medium
    , level = flags.level
    , draft = ""
    , names = flags.names
    , picked = Nothing
    , entry = ""
    , sent = []
    , choice = "b"
    , keys = []
    , digits = ""
    , flag = False
    , at = ( 0, 0 )
    }


update : Msg -> Model -> Model
update msg model =
    case msg of
        Go page ->
            { model | page = page }

        Toggle ->
            { model | dark = not model.dark }

        CounterMsg Up ->
            { model | count = model.count + 1 }

        CounterMsg Down ->
            { model | count = model.count - 1 }

        CounterMsg Reset ->
            { model | count = 0 }

        FormMsg (Typed name) ->
            { model | name = name }

        FormMsg (Notes notes) ->
            { model | notes = notes }

        FormMsg (Password password) ->
            { model | password = password }

        FormMsg (Agreed agreed) ->
            { model | agreed = agreed }

        FormMsg (Sized size) ->
            { model | size = size }

        FormMsg (Slid level) ->
            { model | level = level }

        NamesMsg (Draft draft) ->
            { model | draft = draft }

        NamesMsg Add ->
            if model.draft == "" then
                model

            else
                { model | names = model.names ++ [ model.draft ], draft = "" }

        NamesMsg (Remove at) ->
            { model | names = List.take at model.names ++ List.drop (at + 1) model.names, picked = Nothing }

        NamesMsg (Pick at) ->
            { model | picked = at }

        NamesMsg Reverse ->
            { model | names = List.reverse model.names, picked = Nothing }

        PlainMsg (Entered entry) ->
            { model | entry = entry }

        PlainMsg Submitted ->
            { model | sent = model.entry :: model.sent, entry = "" }

        PlainMsg (Chosen choice) ->
            { model | choice = choice }

        PlainMsg (Key key) ->
            { model | keys = key :: List.take 4 model.keys }

        PlainMsg (Digits digits) ->
            -- what is not a digit is not let in: the input must show what
            -- the model has, not what was typed
            { model | digits = String.filter Char.isDigit digits }

        PlainMsg (Checked flag) ->
            { model | flag = flag }

        PlainMsg (At x y) ->
            { model | at = ( x, y ) }

        PlainMsg Pick3 ->
            { model | choice = "c" }


htmlId : String -> Attribute msg
htmlId label =
    Element.htmlAttribute (Html.Attributes.id (String.replace " " "-" label))


button : String -> msg -> Element msg
button label msg =
    Input.button
        [ padding 8
        , Border.width 1
        , Border.rounded 4
        , Background.color (rgb255 230 230 240)
        , mouseOver [ Background.color (rgb255 210 210 230) ]
        , focused [ Border.color (rgb255 0 120 215) ]
        , htmlId label
        ]
        { onPress = Just msg, label = text label }


card : List (Attribute msg) -> String -> List (Element msg) -> Element msg
card attributes title body =
    column ([ spacing 8, padding 12, Border.width 1, width fill ] ++ attributes)
        (el [ Font.bold, Font.size 18, Region.heading 2 ] (text title) :: body)


icon : Element msg
icon =
    Element.html
        (Svg.svg [ Svg.Attributes.width "24", Svg.Attributes.height "24", Svg.Attributes.viewBox "0 0 24 24", Svg.Attributes.id "icon" ]
            [ Svg.circle [ Svg.Attributes.cx "12", Svg.Attributes.cy "12", Svg.Attributes.r "10", Svg.Attributes.fill "none", Svg.Attributes.stroke "currentColor", Svg.Attributes.strokeWidth "2" ] []
            , Svg.path [ Svg.Attributes.d "M8 12l3 3 5-6", Svg.Attributes.fill "none", Svg.Attributes.stroke "currentColor" ] []
            ]
        )


viewCounter : Int -> Element CounterMsg
viewCounter count =
    card [ Background.color (rgb255 250 250 250) ]
        "Counter"
        [ row [ spacing 8 ]
            [ button "down" Down
            , el [ centerY, Font.size 24, htmlId "count", Font.family [ Font.monospace ] ] (text (String.fromInt count))
            , button "up" Up
            , icon
            ]
        , if count == 0 then
            none

          else
            button "reset" Reset
        , paragraph [ width (px 220), spacing 4 ]
            [ text "The count is "
            , el [ Font.italic ] (text (if count < 0 then "negative" else "not negative"))
            , text " and it is "
            , el [ Font.underline ] (text (if modBy 2 count == 0 then "even." else "odd."))
            ]
        , el
            [ width (px (40 + 10 * abs count))
            , height (px 12)
            , Background.color (if count < 0 then rgb255 220 80 80 else rgb255 80 160 80)
            , Border.rounded 6
            , htmlId "bar"
            ]
            none
        ]


viewForm : Model -> Element FormMsg
viewForm model =
    card []
        "Form"
        [ Input.text [ htmlId "name", width (px 240) ]
            { onChange = Typed
            , text = model.name
            , placeholder = Just (Input.placeholder [] (text "your name"))
            , label = Input.labelAbove [ Font.size 14 ] (text "Name")
            }
        , Input.currentPassword [ htmlId "password", width (px 240) ]
            { onChange = Password
            , text = model.password
            , placeholder = Nothing
            , label = Input.labelLeft [] (text "Password")
            , show = False
            }
        , Input.multiline [ htmlId "notes", width (px 240), height (px 80) ]
            { onChange = Notes
            , text = model.notes
            , placeholder = Nothing
            , label = Input.labelAbove [ Font.size 14 ] (text "Notes")
            , spellcheck = False
            }
        , Input.checkbox [ htmlId "agree" ]
            { onChange = Agreed
            , icon = Input.defaultCheckbox
            , checked = model.agreed
            , label = Input.labelRight [] (text "I agree")
            }
        , Input.radioRow [ spacing 12, htmlId "size" ]
            { onChange = Sized
            , selected = Just model.size
            , label = Input.labelAbove [ Font.size 14 ] (text "Size")
            , options =
                [ Input.option Small (text "small")
                , Input.option Medium (text "medium")
                , Input.option Large (text "large")
                ]
            }
        , Input.slider
            [ htmlId "level"
            , width (px 240)
            , height (px 24)
            , behindContent (el [ width fill, height (px 2), centerY, Background.color (rgb255 150 150 150) ] none)
            ]
            { onChange = Slid
            , label = Input.labelAbove [ Font.size 14 ] (text ("Level " ++ String.fromFloat model.level))
            , min = 0
            , max = 10
            , value = model.level
            , thumb = Input.defaultThumb
            , step = Just 1
            }
        , el [ htmlId "summary", Font.size 14 ]
            (text
                (String.join " / "
                    [ model.name
                    , String.fromInt (String.length model.password)
                    , model.notes
                    , if model.agreed then "agreed" else "not agreed"
                    , case model.size of
                        Small ->
                            "S"

                        Medium ->
                            "M"

                        Large ->
                            "L"
                    , String.fromFloat model.level
                    ]
                )
            )
        ]


viewName : Maybe Int -> Int -> String -> Element NamesMsg
viewName picked at name =
    el
        [ padding 4
        , Events.onClick (Pick (Just at))
        , Background.color (if picked == Just at then rgb255 200 220 255 else rgb255 255 255 255)
        , htmlId ("name " ++ String.fromInt at)
        , pointer
        ]
        (text name)


viewNames : Model -> Element NamesMsg
viewNames model =
    card []
        "Names"
        [ row [ spacing 8 ]
            [ Input.text [ htmlId "draft", width (px 160), onEnter Add ]
                { onChange = Draft, text = model.draft, placeholder = Nothing, label = Input.labelHidden "new name" }
            , button "add" Add
            , button "reverse" Reverse
            ]
        , Keyed.row [ spacing 4, htmlId "keyed" ]
            (List.indexedMap (\at name -> ( name, Lazy.lazy3 viewName model.picked at name )) model.names)
        , case model.picked of
            Just at ->
                row [ spacing 8 ] [ button "remove" (Remove at), button "none" (Pick Nothing) ]

            Nothing ->
                el [ Font.color (rgb255 120 120 120) ] (text "pick a name")
        , table [ spacing 2, htmlId "table" ]
            { data = List.indexedMap Tuple.pair model.names
            , columns =
                [ { header = el [ Font.bold ] (text "#"), width = shrink, view = \( at, _ ) -> text (String.fromInt at) }
                , { header = el [ Font.bold ] (text "name"), width = fill, view = \( _, name ) -> el [ alignRight ] (text name) }
                , { header = el [ Font.bold ] (text "length"), width = px 60, view = \( _, name ) -> text (String.fromInt (String.length name)) }
                ]
            }
        , el [ height (px 60), width (px 200), scrollbarY, Border.width 1, htmlId "scroller" ]
            (column [] (List.map (\name -> el [ padding 6 ] (text name)) (model.names ++ model.names)))
        ]


onEnter : msg -> Attribute msg
onEnter msg =
    Element.htmlAttribute
        (Html.Events.on "keyup"
            (Decode.field "key" Decode.string
                |> Decode.andThen
                    (\key ->
                        if key == "Enter" then
                            Decode.succeed msg

                        else
                            Decode.fail "not enter"
                    )
            )
        )


{-| Plain Html: a form that must not navigate, a controlled input that is
emptied when it is sent, a select, and key presses read off the event.
-}
viewPlain : Model -> Html PlainMsg
viewPlain model =
    Html.div [ Html.Attributes.id "plain", Html.Attributes.style "padding" "12px" ]
        [ Html.form [ Html.Events.onSubmit Submitted, Html.Attributes.id "form" ]
            [ Html.input
                [ Html.Attributes.id "entry"
                , Html.Attributes.value model.entry
                , Html.Events.onInput Entered
                , Html.Attributes.placeholder "say something"
                , Html.Attributes.required True
                , Html.Events.on "keydown" (Decode.map Key (Decode.map2 (\key shift -> if shift then "shift+" ++ key else key) (Decode.field "key" Decode.string) (Decode.field "shiftKey" Decode.bool)))
                ]
                []
            , Html.button [ Html.Attributes.id "send", Html.Attributes.type_ "submit", Html.Attributes.disabled (model.entry == "") ] [ Html.text "send" ]
            ]
        , Html.select [ Html.Attributes.id "choice", Html.Events.onInput Chosen ]
            (List.map
                (\value -> Html.option [ Html.Attributes.value value, Html.Attributes.selected (value == model.choice) ] [ Html.text ("option " ++ value) ])
                [ "a", "b", "c" ]
            )
        , Html.ul [ Html.Attributes.id "sent" ] (List.map (\line -> Html.li [] [ Html.text line ]) model.sent)
        , Html.p [ Html.Attributes.id "keys" ] [ Html.text (String.join " " model.keys) ]
        , Html.p [ Html.Attributes.id "chosen", Html.Attributes.classList [ ( "chosen", True ), ( "is-" ++ model.choice, True ) ] ] [ Html.text model.choice ]
        , Html.input [ Html.Attributes.type_ "checkbox", Html.Attributes.id "flag", Html.Attributes.checked (model.choice == "c") ] []
        , Html.input [ Html.Attributes.id "digits", Html.Attributes.value model.digits, Html.Events.onInput Digits, Html.Attributes.maxlength 6 ] []
        , Html.label []
            [ Html.input [ Html.Attributes.type_ "checkbox", Html.Attributes.id "check", Html.Attributes.checked model.flag, Html.Events.onCheck Checked ] []
            , Html.text (if model.flag then "on" else "off")
            ]
        , Html.div
            [ Html.Attributes.id "pad"
            , Html.Attributes.style "width" "120px"
            , Html.Attributes.style "height" "40px"
            , Html.Attributes.style "background" "#eee"
            , Html.Attributes.hidden model.flag
            , Html.Attributes.property "tabIndex" (Encode.int 5)
            , Html.Attributes.property "title" (Encode.string ("at " ++ String.fromInt (Tuple.first model.at)))
            , Html.Attributes.attribute "data-at" (String.fromInt (Tuple.second model.at))
            , Html.Attributes.draggable "true"
            , Html.Attributes.contenteditable False
            , Html.Events.on "mousedown" (Decode.map2 At (Decode.field "clientX" Decode.int) (Decode.field "clientY" Decode.int))
            ]
            [ Html.text (String.fromInt (Tuple.first model.at) ++ "," ++ String.fromInt (Tuple.second model.at)) ]
        , Html.button [ Html.Attributes.id "pick3", Html.Events.onClick Pick3 ] [ Html.text "pick c" ]
        , Html.textarea [ Html.Attributes.id "area", Html.Attributes.value (String.join "\n" model.sent), Html.Attributes.rows 3, Html.Attributes.readonly True ] []
        , Html.a [ Html.Attributes.href "#there", Html.Attributes.id "anchor", Html.Attributes.tabindex 3, Html.Attributes.title "a title" ] [ Html.text "there" ]
        ]


view : Model -> Html Msg
view model =
    layout
        [ Background.color (if model.dark then rgb255 30 30 30 else rgb255 255 255 255)
        , Font.color (if model.dark then rgb255 235 235 235 else rgb255 20 20 20)
        , Font.size 16
        , inFront (el [ alignRight, alignTop, padding 4 ] (button "theme" Toggle))
        ]
        (column [ spacing 12, padding 16, width (maximum 640 fill), centerX ]
            [ row [ spacing 8, Region.navigation ]
                [ button "counter" (Go Counter)
                , button "form" (Go Form)
                , button "names" (Go Names)
                , button "plain" (Go Plain)
                ]
            , case model.page of
                Counter ->
                    Element.map CounterMsg (viewCounter model.count)

                Form ->
                    Element.map FormMsg (viewForm model)

                Names ->
                    Element.map NamesMsg (viewNames model)

                Plain ->
                    Element.html (Html.map PlainMsg (viewPlain model))
            , el [ Font.size 12, htmlId "footer", below (el [ padding 2, Font.size 10 ] (text "below")) ]
                (text ("page " ++ pageName model.page ++ ", " ++ model.footer))
            ]
        )


pageName : Page -> String
pageName page =
    case page of
        Counter ->
            "counter"

        Form ->
            "form"

        Names ->
            "names"

        Plain ->
            "plain"


main : Program Flags Model Msg
main =
    Browser.element
        { init = \flags -> ( init flags, Cmd.none )
        , update = \msg model -> ( update msg model, Cmd.none )
        , subscriptions = \_ -> Sub.none
        , view = view
        }
