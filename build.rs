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

    // Embed the git commit SHA at compile time so the UI can show/cache-bust
    // on a build identifier even when RAILWAY_GIT_COMMIT_SHA isn't set at
    // runtime (e.g. local dev). Railway sets this same variable at runtime
    // too, which AppConfig prefers when present - see config.rs.
    let git_sha = std::env::var("RAILWAY_GIT_COMMIT_SHA")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
        })
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=GIT_COMMIT_SHA={}", git_sha);
    println!("cargo:rerun-if-env-changed=RAILWAY_GIT_COMMIT_SHA");
}
