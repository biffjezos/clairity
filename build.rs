//! Compiles the SCSS theme to CSS at build time, so the server can embed it
//! with `include_str!` and doesn't need a Node toolchain or a filesystem
//! asset directory at runtime.

fn main() {
    println!("cargo:rerun-if-changed=assets/scss/style.scss");

    let css = grass::from_path("assets/scss/style.scss", &grass::Options::default())
        .expect("Failed to compile assets/scss/style.scss");

    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR not set");
    std::fs::write(format!("{}/style.css", out_dir), css)
        .expect("Failed to write compiled style.css");
}
