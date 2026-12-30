# greet-cli: a script language as an interpreter CLI

> **Not loadable yet.** No engine reads extension manifests today. Loading is
> milestone M2, and `wheel msg` from inside a script is M1a. See
> [docs/EXTENSIONS.md](../../../docs/EXTENSIONS.md).

A one-file interpreter for a toy language, run by the engine's own `node`.

| File | What it is |
|---|---|
| `bin/greet.cjs` | the interpreter; the artifact's entrypoint |
| `main.greet` | an example Script node source |
| `manifest.template.json` | the manifest before the URL, hash and size are filled in |
| `pack.sh` | builds the archive and the manifest |

```sh
./pack.sh https://example.com/greet-cli-0.1.0.tar.gz
```

The last line printed is the manifest's SHA-256. Give the operator that hash and
the URL where you serve `dist/manifest.json`.

To try the interpreter without an engine (the `send` line needs a board, so
keep only the `say` line):

```sh
grep '^say' main.greet > /tmp/say.greet
node bin/greet.cjs -- /tmp/say.greet Ada     # hello, Ada
```
