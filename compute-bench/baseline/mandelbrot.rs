// src/Mandelbrot.elm in Rust, for a figure to hold alm's native code against:
// the same expressions, Ints as i64 and Floats as f64, a tail call as a loop.
//
//     mandelbrot <size> [zi-first]
//
// With no size it does nothing, which is what starting up costs.
//
// The two orders are the same program to anyone but the processor. A turn of
// the loop waits for the `zr` and `zi` of the turn before, and what it waits
// on is the three operations that make each. Written as the Elm is, the new
// `zr` is finished while the old one is still to be read for the new `zi`, so
// it is made in another register and copied over, and the copy is a fourth
// step in that wait. `zi-first` has no copy.

const MAX_ITER: i64 = 100;

fn iter<const ZI_FIRST: bool>(mut zr: f64, mut zi: f64, cr: f64, ci: f64, mut n: i64) -> i64 {
    loop {
        if n >= MAX_ITER {
            return 1;
        } else if zr * zr + zi * zi > 4.0 {
            return 0;
        } else if ZI_FIRST {
            let next_zi = 2.0 * zr * zi + ci;
            let next_zr = zr * zr - zi * zi + cr;
            zr = next_zr;
            zi = next_zi;
            n += 1;
        } else {
            let next_zr = zr * zr - zi * zi + cr;
            let next_zi = 2.0 * zr * zi + ci;
            zr = next_zr;
            zi = next_zi;
            n += 1;
        }
    }
}

fn row<const ZI_FIRST: bool>(size: i64, y: i64, mut x: i64, mut acc: i64) -> i64 {
    loop {
        if x >= size {
            return acc;
        }
        let cr = (x as f64 / size as f64) * 3.0 - 2.0;
        let ci = (y as f64 / size as f64) * 3.0 - 1.5;
        acc += iter::<ZI_FIRST>(0.0, 0.0, cr, ci, 0);
        x += 1;
    }
}

fn grid<const ZI_FIRST: bool>(size: i64, mut y: i64, mut acc: i64) -> i64 {
    loop {
        if y >= size {
            return acc;
        }
        acc = row::<ZI_FIRST>(size, y, 0, acc);
        y += 1;
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(size) = args.next() else {
        println!("0");
        return;
    };
    let size: i64 = size.parse().expect("a size");
    let count = match args.next().as_deref() {
        Some("zi-first") => grid::<true>(size, 0, 0),
        None => grid::<false>(size, 0, 0),
        Some(other) => panic!("not an order: {other}"),
    };
    println!("{count}");
}
