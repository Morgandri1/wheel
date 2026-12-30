//! Entry point. Everything it does lives in the library, where tests can reach it.

fn main() -> anyhow::Result<()> {
    if let Some(code) = wheel_engine::serve_as_node() {
        std::process::exit(code);
    }
    wheeld::cli_main(std::env::args().skip(1))
}
