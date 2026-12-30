//! Export `mmap` (src/steer.rs) from the program, so that libcuda finds it.

fn main() {
    println!("cargo:rustc-link-arg-bins=-rdynamic");
    println!("cargo:rerun-if-changed=build.rs");
}
