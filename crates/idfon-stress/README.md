# idfon-stress

Stress input for every parser that takes bytes or text from another device: a
dev-dependency of the crates that have one, standard library only.

A test gives valid samples and a check. `text`, `bytes` and `rounds` run the
check on changed copies of them (cut, repeated, spliced, huge numbers, deep
nesting, bad UTF-8, up to a megabyte), the same ones on every run. A case fails
the test when it panics, takes too long, or makes one allocation far larger than
its input (with `Meter` as the test binary's allocator). A failure prints the
case, its seed and its input.

```sh
cargo test -p idfon-protocol --test stress                             # briefly, as in the suite
IDFON_STRESS_SECS=60 cargo test -p idfon-protocol --test stress        # a minute for each parser
IDFON_STRESS_SEED=7 IDFON_STRESS_CASE=1234 cargo test -p idfon-protocol --test stress blocks   # one case again
```

A new parser of remote input gets a test here in its own crate (`tests/stress.rs`,
or a `stress` module beside a private one).
