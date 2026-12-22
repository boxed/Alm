module Records exposing (..)

-- Records: read, updated a field at a time and nested, in a loop. A particle
-- system stepped many times.


type alias Vec =
    { x : Float, y : Float }


type alias Particle =
    { pos : Vec, vel : Vec, mass : Float, bounces : Int, alive : Bool }


start : Int -> Particle
start i =
    { pos = { x = toFloat (modBy 100 i), y = toFloat (modBy 37 i) }
    , vel = { x = toFloat (modBy 7 i) - 3, y = toFloat (modBy 5 i) - 2 }
    , mass = 1 + toFloat (modBy 3 i)
    , bounces = 0
    , alive = True
    }


add : Vec -> Vec -> Vec
add a b =
    { x = a.x + b.x, y = a.y + b.y }


scale : Float -> Vec -> Vec
scale k v =
    { x = v.x * k, y = v.y * k }


step : Particle -> Particle
step p =
    let
        moved =
            { p | pos = add p.pos (scale 0.5 p.vel) }

        vel =
            moved.vel
    in
    if moved.pos.x < 0 || moved.pos.x > 100 then
        { moved | vel = { vel | x = negate vel.x }, bounces = moved.bounces + 1 }

    else if moved.pos.y < 0 || moved.pos.y > 100 then
        { moved | vel = { vel | y = negate vel.y }, bounces = moved.bounces + 1 }

    else if moved.bounces > 40 then
        { moved | alive = False }

    else
        { moved | vel = { vel | y = vel.y - 0.25 / moved.mass } }


run : Int -> Particle -> Particle
run steps p =
    if steps <= 0 || not p.alive then
        p

    else
        run (steps - 1) (step p)


total : Int -> Int -> Int
total i acc =
    if i <= 0 then
        acc

    else
        let
            p =
                run 200 (start i)
        in
        total (i - 1) (acc + p.bounces + round p.pos.x + round p.pos.y)


bench : Int -> Int
bench n =
    total n 0


main : Int
main =
    bench 5000
