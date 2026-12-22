module Interpreter exposing (..)

-- Custom types and pattern matching: an expression tree is built, simplified
-- and evaluated against an environment kept as a list of pairs.


type Expr
    = Num Int
    | Var String
    | Add Expr Expr
    | Mul Expr Expr
    | Neg Expr
    | Let String Expr Expr
    | IfZero Expr Expr Expr


build : Int -> Int -> Expr
build depth seed =
    if depth <= 0 then
        case modBy 3 seed of
            0 ->
                Num (modBy 10 seed)

            1 ->
                Var "x"

            _ ->
                Var "y"

    else
        case modBy 6 seed of
            0 ->
                Add (build (depth - 1) (seed + 1)) (build (depth - 1) (seed * 3 + 1))

            1 ->
                Mul (build (depth - 1) (seed + 5)) (Num (modBy 3 seed))

            2 ->
                Neg (build (depth - 1) (seed + 7))

            3 ->
                Let "y" (build (depth - 1) (seed + 2)) (build (depth - 1) (seed + 11))

            4 ->
                IfZero (Var "x") (build (depth - 1) (seed + 3)) (build (depth - 1) (seed + 13))

            _ ->
                Add (Num 0) (build (depth - 1) (seed + 17))


simplify : Expr -> Expr
simplify expr =
    case expr of
        Add (Num 0) e ->
            simplify e

        Add e (Num 0) ->
            simplify e

        Add a b ->
            Add (simplify a) (simplify b)

        Mul (Num 1) e ->
            simplify e

        Mul e (Num 1) ->
            simplify e

        Mul _ (Num 0) ->
            Num 0

        Mul a b ->
            Mul (simplify a) (simplify b)

        Neg (Neg e) ->
            simplify e

        Neg e ->
            Neg (simplify e)

        Let name value body ->
            Let name (simplify value) (simplify body)

        IfZero c a b ->
            IfZero (simplify c) (simplify a) (simplify b)

        _ ->
            expr


lookup : String -> List ( String, Int ) -> Int
lookup name env =
    case env of
        [] ->
            0

        ( n, v ) :: rest ->
            if n == name then
                v

            else
                lookup name rest


eval : List ( String, Int ) -> Expr -> Int
eval env expr =
    case expr of
        Num n ->
            n

        Var name ->
            lookup name env

        Add a b ->
            modBy 1000003 (eval env a + eval env b)

        Mul a b ->
            modBy 1000003 (eval env a * eval env b)

        Neg e ->
            negate (eval env e)

        Let name value body ->
            eval (( name, eval env value ) :: env) body

        IfZero c a b ->
            if eval env c == 0 then
                eval env a

            else
                eval env b


size : Expr -> Int
size expr =
    case expr of
        Num _ ->
            1

        Var _ ->
            1

        Add a b ->
            1 + size a + size b

        Mul a b ->
            1 + size a + size b

        Neg e ->
            1 + size e

        Let _ value body ->
            1 + size value + size body

        IfZero c a b ->
            1 + size c + size a + size b


rounds : Int -> Int -> Int
rounds i acc =
    if i <= 0 then
        acc

    else
        let
            tree =
                build 12 i

            small =
                simplify tree
        in
        rounds (i - 1)
            (modBy 1000003
                (acc
                    + size tree
                    + size small
                    + eval [ ( "x", modBy 2 i ), ( "y", 3 ) ] small
                )
            )


bench : Int -> Int
bench n =
    rounds n 0


main : Int
main =
    bench 300
