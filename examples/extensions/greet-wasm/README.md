# greet-wasm: a script language as a WASI module

> **Not loadable yet.** No engine reads extension manifests or runs WASM
> today (milestone M2). `send` uses the v1 `wheel.call` ABI, which is not
> implemented yet. This source has not been compiled.
> See [docs/EXTENSIONS.md](../../../docs/EXTENSIONS.md).

The same toy language as [greet-cli](../greet-cli/), compiled to
`wasm32-wasip1` and run inside the engine's WASM runner.

```sh
rustup target add wasm32-wasip1
./pack.sh https://example.com/greet-wasm-0.1.0.tar.gz
```

The last line printed is the manifest's SHA-256. Give the operator that hash and
the URL where you serve `dist/manifest.json`.
