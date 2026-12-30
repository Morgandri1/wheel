// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! A Script language compiled into the engine. One statement per line:
//! `# comment` or `say <text>`. `{name}` in `<text>` is the first run argument,
//! or "world".

use std::sync::Arc;

use wheel_core::{
    BoxFuture, Extensions, Program, ProgramError, ProgramInput, ProgramOutcome, ProgramSource,
    RegistryError,
};

/// The extension's one entry point.
pub fn register(ext: &mut Extensions) -> Result<(), RegistryError> {
    ext.register_program("greet", Arc::new(Greet))?;
    Ok(())
}

struct Greet;

impl Program for Greet {
    fn language(&self) -> &str {
        "greet"
    }

    fn source(&self) -> Option<&ProgramSource> {
        None
    }

    fn run<'a>(
        &'a self,
        input: ProgramInput,
    ) -> BoxFuture<'a, Result<ProgramOutcome, ProgramError>> {
        Box::pin(async move {
            // PROVISIONAL: how the engine hands a node's source to a registered
            // program is not decided. This example reads it from stdin.
            let source = input.stdin.ok_or_else(|| ProgramError::NoSource {
                language: "greet".into(),
            })?;
            let name = input.args.first().map_or("world", String::as_str);
            interpret(&source, name)
                .map(ProgramOutcome::success)
                .map_err(|reason| ProgramError::runtime("greet", reason))
        })
    }
}

fn interpret(source: &str, name: &str) -> Result<String, String> {
    let mut out = String::new();
    for (index, line) in source.lines().map(str::trim).enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let text = line
            .strip_prefix("say ")
            .ok_or_else(|| format!("line {}: expected \"say <text>\"", index + 1))?;
        out.push_str(&text.trim().replace("{name}", name));
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_each_line_with_the_name_filled_in() {
        let out = interpret("# c\nsay hello, {name}\n", "ada").unwrap();
        assert_eq!(out, "hello, ada\n");
    }

    #[test]
    fn an_unknown_statement_names_its_line() {
        assert!(interpret("say a\nshout b", "x")
            .unwrap_err()
            .starts_with("line 2"));
    }

    #[test]
    fn registers_under_its_language() {
        let mut ext = Extensions::new();
        ext.install("greet-program", register).unwrap();
        assert!(ext.program_for_language("greet").is_some());
    }
}
