// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The greet language as a WASI command module, one statement per line:
//! `# comment`, `say <text>`, `send <agent> <text>`. `{name}` in `<text>` is
//! replaced by the first run argument, or "world".

use std::process::ExitCode;

/// The `wheel.call` v1 ABI: one import, and the `wheel_alloc` export the runner
/// uses to hand back the response.
mod host {
    #[cfg(target_arch = "wasm32")]
    mod abi {
        use std::cell::RefCell;

        #[link(wasm_import_module = "wheel")]
        extern "C" {
            fn call(
                request: *const u8,
                request_len: usize,
                response_out: *mut *const u8,
                response_len_out: *mut usize,
            ) -> i32;
        }

        thread_local! {
            static RESPONSE: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
        }

        /// The runner calls this during `call` and writes the response into the
        /// returned buffer, which `RESPONSE` keeps alive. `call` reports its
        /// address and length; this program only needs the status.
        #[no_mangle]
        pub extern "C" fn wheel_alloc(len: usize) -> *mut u8 {
            RESPONSE.with(|response| {
                let mut response = response.borrow_mut();
                response.clear();
                response.resize(len, 0);
                response.as_mut_ptr()
            })
        }

        /// Returns the HTTP status, or the negative `wheel.call` code.
        pub fn status_of(request: &str) -> i32 {
            let mut response = std::ptr::null();
            let mut response_len = 0usize;
            // SAFETY: every pointer is valid for this call, and the host keeps
            // none of them after returning.
            unsafe {
                call(
                    request.as_ptr(),
                    request.len(),
                    &mut response,
                    &mut response_len,
                )
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub use abi::status_of;

    #[cfg(not(target_arch = "wasm32"))]
    pub fn status_of(_request: &str) -> i32 {
        -3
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
        200..=299 => Ok(()),
        403 => Err(failure(3, format!("no send wire to {agent}"))),
        -1 => Err(failure(1, "the call was refused before sending")),
        -3 => Err(failure(1, "the runner could not make the call")),
        -4 => Err(failure(
            1,
            "the reply was too large; the send may have happened",
        )),
        status => Err(failure(1, format!("send to {agent}: status {status}"))),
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
