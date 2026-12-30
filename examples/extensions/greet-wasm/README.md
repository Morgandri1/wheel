# greet-wasm: a script language as a WASI module

> **Not loadable yet.** No engine reads extension manifests or runs WASM
> today (milestone M2). The `wheel.call` import that `send` uses has a
> **proposed** signature that may change. This source has not been compiled.
> See [docs/EXTENSIONS.md](../../../docs/EXTENSIONS.md).

The same toy language as [greet-cli](../greet-cli/), compiled to
`wasm32-wasip1` and run inside the engine's WASM runner.

```sh
rustup target add wasm32-wasip1
./pack.sh https://example.com/greet-wasm-0.1.0.tar.gz
```

The last line printed is the manifest's SHA-256. Give the operator that hash and
the URL where you serve `dist/manifest.json`.
