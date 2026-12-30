// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! A program whose work runs in a WebAssembly guest, on a runtime this crate
//! embeds. The guest has no imports, a memory cap and a fuel limit.

use std::sync::Arc;

use wasmi::{Config, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder};
use wheel_core::{
    BoxFuture, Extensions, Program, ProgramError, ProgramInput, ProgramOutcome, ProgramSource,
    RegistryError,
};

/// The guest writes "hello, " followed by the name the host put at 1024.
const GUEST: &str = r#"
(module
  (memory (export "memory") 1)
  (data (i32.const 0) "hello, ")
  (func (export "greet") (param $len i32) (result i32)
    (memory.copy (i32.const 7) (i32.const 1024) (local.get $len))
    (i32.add (i32.const 7) (local.get $len))))
"#;

const NAME_AT: usize = 1024;
const MAX_NAME: usize = 512;
const MAX_MEMORY: usize = 64 * 1024;
const FUEL: u64 = 10_000;

/// The extension's one entry point.
pub fn register(ext: &mut Extensions) -> Result<(), RegistryError> {
    ext.register_program("greet-wasm", Arc::new(GreetWasm))?;
    Ok(())
}

struct GreetWasm;

impl Program for GreetWasm {
    fn language(&self) -> &str {
        "greet-wasm"
    }

    fn source(&self) -> Option<&ProgramSource> {
        None
    }

    fn run<'a>(
        &'a self,
        input: ProgramInput,
    ) -> BoxFuture<'a, Result<ProgramOutcome, ProgramError>> {
        Box::pin(async move {
            let name = input.args.first().map_or("world", String::as_str);
            run_guest(name)
                .map(ProgramOutcome::success)
                .map_err(|reason| ProgramError::runtime("greet-wasm", reason))
        })
    }
}

struct Host {
    limits: StoreLimits,
}

fn run_guest(name: &str) -> Result<String, String> {
    if name.len() > MAX_NAME {
        return Err(format!("the name is over {MAX_NAME} bytes"));
    }
    let mut config = Config::default();
    config.consume_fuel(true);
    let engine = Engine::new(&config);
    let module = Module::new(&engine, GUEST).map_err(|e| e.to_string())?;

    let limits = StoreLimitsBuilder::new().memory_size(MAX_MEMORY).build();
    let mut store = Store::new(&engine, Host { limits });
    store.limiter(|host| &mut host.limits);
    store.set_fuel(FUEL).map_err(|e| e.to_string())?;

    let instance = <Linker<Host>>::new(&engine)
        .instantiate_and_start(&mut store, &module)
        .map_err(|e| e.to_string())?;
    let memory = instance
        .get_memory(&store, "memory")
        .ok_or("the guest exports no memory")?;
    memory
        .write(&mut store, NAME_AT, name.as_bytes())
        .map_err(|e| e.to_string())?;
    let len = instance
        .get_typed_func::<i32, i32>(&store, "greet")
        .and_then(|greet| greet.call(&mut store, name.len() as i32))
        .map_err(|e| e.to_string())?;

    // The guest chose `len`: bound it before allocating for it.
    let len = usize::try_from(len)
        .ok()
        .filter(|len| *len <= MAX_MEMORY)
        .ok_or("the guest returned a bad length")?;
    let mut out = vec![0; len];
    memory
        .read(&store, 0, &mut out)
        .map_err(|e| e.to_string())?;
    String::from_utf8(out).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guest_greets() {
        assert_eq!(run_guest("ada").unwrap(), "hello, ada");
    }

    #[test]
    fn a_long_name_is_refused_before_the_guest_runs() {
        assert!(run_guest(&"a".repeat(MAX_NAME + 1)).is_err());
    }

    #[test]
    fn registers_under_its_language() {
        let mut ext = Extensions::new();
        ext.install("greet-wasm", register).unwrap();
        assert!(ext.program_for_language("greet-wasm").is_some());
    }
}
