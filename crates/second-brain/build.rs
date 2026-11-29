//! Rebuilds the binary whenever the embedded starter Vault changes (`include_dir!` alone does
//! not track the files on stable Rust).

fn main() {
    println!("cargo:rerun-if-changed=../../examples/starter-vault");
    println!("cargo:rerun-if-changed=build.rs");
}
