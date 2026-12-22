module JsonCodec exposing (..)

import Json.Decode as D
import Json.Encode as E

-- Json: values are encoded, written to a string, parsed back and decoded
-- into records.


type alias User =
    { id : Int, name : String, tags : List String, score : Float, admin : Bool, nick : Maybe String }


encode : Int -> E.Value
encode i =
    E.object
        [ ( "id", E.int i )
        , ( "name", E.string ("user " ++ String.fromInt i) )
        , ( "tags", E.list E.string [ "a", "bb", String.fromInt (modBy 7 i) ] )
        , ( "score", E.float (toFloat (modBy 100 i) / 4) )
        , ( "admin", E.bool (modBy 5 i == 0) )
        , ( "nick"
          , if modBy 3 i == 0 then
                E.null

            else
                E.string "nick"
          )
        ]


decoder : D.Decoder User
decoder =
    D.map6 User
        (D.field "id" D.int)
        (D.field "name" D.string)
        (D.field "tags" (D.list D.string))
        (D.field "score" D.float)
        (D.field "admin" D.bool)
        (D.field "nick" (D.nullable D.string))


weigh : User -> Int
weigh user =
    modBy 100 user.id
        + String.length user.name
        + List.length user.tags
        + round user.score
        + (if user.admin then
            1

           else
            0
          )
        + String.length (Maybe.withDefault "" user.nick)


bench : Int -> Int
bench n =
    let
        values =
            List.map encode (List.range 1 n)

        direct =
            List.foldl
                (\value acc ->
                    case D.decodeValue decoder value of
                        Ok user ->
                            acc + weigh user

                        Err _ ->
                            acc - 1
                )
                0
                values

        text =
            E.encode 0 (E.list identity values)

        parsed =
            case D.decodeString (D.list decoder) text of
                Ok users ->
                    List.foldl (\user acc -> acc + weigh user) 0 users

                Err _ ->
                    -1

        loose =
            case D.decodeString (D.list (D.oneOf [ D.at [ "missing", "deep" ] D.int, D.field "id" D.int |> D.andThen (\id -> D.succeed (id + 1)) ])) text of
                Ok ids ->
                    modBy 1000 (List.sum ids)

                Err _ ->
                    -1
    in
    direct + parsed + loose + String.length text


main : Int
main =
    bench 20000
