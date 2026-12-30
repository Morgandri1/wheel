# greet-agent

An in-process agent that greets every turn back.

**Never compiled or tested.** It is written against the registry of task 30 M0, which is not on `main`, and the engine
does not run what it registers yet. To test it against a Wheel checkout that has task 30 M0:

```sh
cargo test --config 'patch."https://github.com/Morgandri1/wheel".wheel-core.path="/path/to/wheel/crates/wheel-core"'
```

To publish your own copy, put it at the root of its own repository. See [the guide](../../../docs/EXTENSIONS.md).
