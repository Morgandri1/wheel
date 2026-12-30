// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

fn main() {
    // A binary target does not otherwise promise to keep an export for the host.
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        println!("cargo:rustc-link-arg=--export=wheel_alloc");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
