# Contributing

Report bugs and propose changes on [GitHub](https://github.com/andrewfitz/mmrc/issues). For a bug,
add the output of `mmrc doctor`. For a security problem, follow [SECURITY.md](SECURITY.md).

## Check a change

```sh
cargo fmt --check
cargo clippy --all-targets --features test-hooks -- -D warnings
cargo test --features test-hooks
scripts/check-release-hooks.sh
```

The integration tests need the `test-hooks` feature. The script checks that a release binary has no
test hooks.

To run only the tests that a change affects:

```sh
# the unit tests of one module
cargo test --lib key::
# one file of integration tests, tests/pool.rs
cargo test --features test-hooks --test local pool::
# one test
cargo test --features test-hooks --test remote remote_job::clippy_unit_runs_on_peer
```

## Where the tests are

The files in `tests/` are modules of four test binaries. `tests/roots/` lists the files of each
binary, so add a new file there.

| Binary | Tests |
|---|---|
| `local` | one machine |
| `remote` | peers and farms |
| `agent_scale` | hundreds of wrappers at once |
| `build_info` | version and build information |

`tests/remote_real.rs` uses a real peer, and cargo ignores it by default. The file says how to run it.

`scripts/soak-agents.py` tests many agents at once on macOS. `scripts/flake-watch.sh` runs tests again
that were unstable under load.

## Text

Write short sentences in the active voice, and use one term for one thing. Labels in the app follow
the style of the platform, such as **Pause Work from Other Machines**. A message says what happened
and then what to do.

## License

Your contribution has the same license as mmrc: MIT or Apache-2.0, at the user's option.
