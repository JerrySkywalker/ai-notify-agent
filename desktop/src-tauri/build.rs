fn main() {
    println!(
        "cargo:rustc-env=AINOTIFY_BUILD_TARGET={}",
        std::env::var("TARGET").unwrap()
    );
    tauri_build::build();
}
