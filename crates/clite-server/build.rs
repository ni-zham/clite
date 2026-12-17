// The dashboard in `static/` is embedded with `include_dir!`, which stable Rust cannot track by
// itself: rebuild the crate whenever a file there changes (e.g. after `npm run build`).
fn main() {
    println!("cargo:rerun-if-changed=static");
    println!("cargo:rerun-if-changed=build.rs");
}
