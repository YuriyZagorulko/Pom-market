// `sqlx::migrate!` embeds these directories at compile time but cannot track them on stable
// Rust. Rebuild whenever a migration is added, removed or moved between them.
fn main() {
    println!("cargo:rerun-if-changed=migrations");
    println!("cargo:rerun-if-changed=migrations-capture-v2");
}
