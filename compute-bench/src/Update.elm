module Update exposing (..)

import Dict exposing (Dict)

-- The shape of an Elm application without the view: a model record, a Msg
-- type, and `update` run over a long stream of messages.


type alias Todo =
    { id : Int, title : String, done : Bool }


type alias Model =
    { todos : List Todo
    , nextId : Int
    , counts : Dict String Int
    , filter : Filter
    , field : String
    , clicks : Int
    }


type Filter
    = All
    | Active
    | Completed


type Msg
    = Add String
    | Toggle Int
    | Delete Int
    | SetFilter Filter
    | Typed String
    | Click
    | ClearCompleted


init : Model
init =
    { todos = [], nextId = 1, counts = Dict.empty, filter = All, field = "", clicks = 0 }


update : Msg -> Model -> Model
update msg model =
    case msg of
        Add title ->
            { model
                | todos = { id = model.nextId, title = title, done = False } :: model.todos
                , nextId = model.nextId + 1
                , counts = Dict.update title (\n -> Just (Maybe.withDefault 0 n + 1)) model.counts
                , field = ""
            }

        Toggle id ->
            { model
                | todos =
                    List.map
                        (\todo ->
                            if todo.id == id then
                                { todo | done = not todo.done }

                            else
                                todo
                        )
                        model.todos
            }

        Delete id ->
            { model | todos = List.filter (\todo -> todo.id /= id) model.todos }

        SetFilter filter ->
            { model | filter = filter }

        Typed text ->
            { model | field = text }

        Click ->
            { model | clicks = model.clicks + 1 }

        ClearCompleted ->
            { model | todos = List.filter (\todo -> not todo.done) model.todos }


visible : Model -> Int
visible model =
    case model.filter of
        All ->
            List.length model.todos

        Active ->
            List.length (List.filter (\todo -> not todo.done) model.todos)

        Completed ->
            List.length (List.filter .done model.todos)


message : Int -> Msg
message i =
    case modBy 16 i of
        0 ->
            Add ("todo " ++ String.fromInt (modBy 50 i))

        1 ->
            Toggle (i // 16 - 3)

        2 ->
            Typed "ab"

        3 ->
            Toggle (i // 16 - 30)

        4 ->
            SetFilter Active

        5 ->
            Delete (i // 16 - 60)

        6 ->
            SetFilter Completed

        7 ->
            if modBy 640 i == 7 then
                ClearCompleted

            else
                Click

        8 ->
            SetFilter All

        _ ->
            Click


run : Int -> Int -> Model -> Int -> Int
run i n model acc =
    if i > n then
        acc + model.clicks + model.nextId + Dict.size model.counts + String.length model.field

    else
        let
            next =
                update (message i) model
        in
        run (i + 1) n next (modBy 1000003 (acc + visible next))


bench : Int -> Int
bench n =
    run 1 n init 0


main : Int
main =
    bench 200000
