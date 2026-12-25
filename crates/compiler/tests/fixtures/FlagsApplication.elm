module Test exposing (main)

import Browser
import Browser.Navigation as Nav
import Html exposing (div, text)
import Url exposing (Url)


type alias Flags =
    { user : Maybe String, ids : List Int }


type alias Model =
    { flags : Flags, path : String }


type Msg
    = Asked Browser.UrlRequest
    | Moved Url


init : Flags -> Url -> Nav.Key -> ( Model, Cmd Msg )
init flags url _ =
    ( { flags = flags, path = url.path }, Cmd.none )


main : Program Flags Model Msg
main =
    Browser.application
        { init = init
        , update = \_ model -> ( model, Cmd.none )
        , subscriptions = \_ -> Sub.none
        , onUrlRequest = Asked
        , onUrlChange = Moved
        , view =
            \model ->
                { title = Maybe.withDefault "nobody" model.flags.user
                , body =
                    [ div []
                        [ text (model.path ++ " " ++ String.join "," (List.map (\id -> String.fromInt (id * 10)) model.flags.ids)) ]
                    ]
                }
        }
