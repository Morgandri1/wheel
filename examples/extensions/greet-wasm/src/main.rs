// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The greet language as a WASI command module, one statement per line:
//! `# comment`, `say <text>`, `send <agent> <text>`. `{name}` in `<text>` is
//! replaced by the first run argument, or "world".

use std::process::ExitCode;

/// The import that reaches the board. PROPOSED SIGNATURE: the plan names
/// `wheel.call` but does not define it yet. Only this module depends on it.
mod host {
    #[cfg(target_arch = "wasm32")]
    #[link(wasm_import_module = "wheel")]
    extern "C" {
        fn call(
            request: *const u8,
            request_len: usize,
            response: *mut u8,
            response_cap: usize,
            response_len: *mut usize,
        ) -> i32;
    }

    /// Returns the HTTP status, or `None` if the host could not make the call.
    #[cfg(target_arch = "wasm32")]
    pub fn status_of(request: &str) -> Option<u16> {
        let mut response = [0u8; 4096];
        let mut response_len = 0usize;
        // SAFETY: each pointer is valid for the length passed with it, and the
        // host keeps none of them after returning.
        let status = unsafe {
            call(
                request.as_ptr(),
                request.len(),
                response.as_mut_ptr(),
                response.len(),
                &mut response_len,
            )
        };
        u16::try_from(status).ok()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn status_of(_request: &str) -> Option<u16> {
        None
    }
}

struct Failure {
    message: String,
    code: u8,
}

fn failure(code: u8, message: impl Into<String>) -> Failure {
    Failure {
        message: message.into(),
        code,
    }
}

fn json_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn send(agent: &str, text: &str) -> Result<(), Failure> {
    let request = format!(
        r#"{{"method":"POST","path":"/v1/cli/msg","body":{{"to":{},"body":{}}}}}"#,
        json_string(agent),
        json_string(text),
    );
    match host::status_of(&request) {
        Some(200..=299) => Ok(()),
        Some(403) => Err(failure(3, format!("no send wire to {agent}"))),
        Some(status) => Err(failure(1, format!("send to {agent}: status {status}"))),
        None => Err(failure(1, "the host could not make the call")),
    }
}

fn run(source: &str, name: &str) -> Result<(), Failure> {
    for (index, raw) in source.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
        let rest = rest.trim();
        match (verb, rest.split_once(' ')) {
            ("say", _) if !rest.is_empty() => println!("{}", rest.replace("{name}", name)),
            ("send", Some((agent, text))) => send(agent, &text.trim().replace("{name}", name))?,
            _ => {
                return Err(failure(
                    2,
                    format!(
                        "line {}: expected \"say <text>\" or \"send <agent> <text>\"",
                        index + 1
                    ),
                ))
            }
        }
    }
    Ok(())
}

fn greet() -> Result<(), Failure> {
    // Everything after "--" is ours, whatever precedes it in argv.
    let mut args = std::env::args().skip_while(|a| a != "--").skip(1);
    let file = args
        .next()
        .ok_or_else(|| failure(2, "usage: greet -- <file> [name]"))?;
    let name = args.next().unwrap_or_else(|| "world".into());
    let source = std::fs::read_to_string(&file)
        .map_err(|e| failure(1, format!("cannot read {file}: {e}")))?;
    run(&source, &name)
}

fn main() -> ExitCode {
    match greet() {
        Ok(()) => ExitCode::SUCCESS,
        Err(f) => {
            eprintln!("greet: {}", f.message);
            ExitCode::from(f.code)
        }
    }
}
