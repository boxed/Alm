#!/usr/bin/env bash
# Compile every workload in src/ to js, wasm-gc, and native, plus an
# official-elm harness for the compute comparison.
set -e
cd "$(dirname "$0")"
ALM=../target/release/alm
mkdir -p build
for f in src/*.elm; do
    m=$(basename "$f" .elm)
    [ "$m" = "ElmBench" ] && continue   # elm-only harness, not an alm workload
    echo "building $m ..."
    # A bundle publishes its `main` and nothing else; the runner calls `bench`,
    # which this has it publish besides.
    ALM_KEEP_UNREACHED=1 "$ALM" make "$f" --target=js --output="build/$m.js" >/dev/null
    "$ALM" make "$f" --target=wasm-gc      --output="build/$m.wasm"   >/dev/null
    # alm's native backend as it ships: the uniform boxed one. The unboxed,
    # monomorphized backend earlier figures were taken with was
    # `--target=native-typed`, deleted along with generate/typed.rs in
    # d6eb21c, so this is a different and slower compiler than those numbers
    # describe. It is the one users actually get.
    "$ALM" make "$f" --target=native       --output="build/$m.native" >/dev/null
done

# Official elm, for the compute comparison. `elm make` rejects `main : Int`, so
# strip each workload's `main` into an elm-only source dir; ElmBench.elm (a
# Platform.worker) drives each workload's `bench` through ports.
echo "building official-elm harness ..."
rm -rf elm-src && mkdir elm-src
for f in src/*.elm; do
    m=$(basename "$f" .elm)
    case "$m" in
        ElmBench) cp "$f" elm-src/ ;;
        Noop) ;;  # alm-only startup probe
        *) sed '/^main :/,$d' "$f" > "elm-src/$m.elm" ;;
    esac
done
# Built with whichever elm is installed: the comparison is against the
# official compiler, not against one release of it, and `elm make` refuses an
# elm.json that names another version than its own. So the harness gets an
# elm.json of its own, saying the version that is here.
mkdir -p build/elm-harness
sed "s/\"elm-version\": \"[^\"]*\"/\"elm-version\": \"$(elm --version)\"/; s#\"elm-src\"#\"../../elm-src\"#" \
    elm.json > build/elm-harness/elm.json
(cd build/elm-harness && elm make ../../elm-src/ElmBench.elm --optimize --output=../ElmBench.js >/dev/null)
echo "done."
