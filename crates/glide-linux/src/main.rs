//! Glide for Linux (GTK 4 and libadwaita).

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("Glide for Linux only runs on Linux.");
}

#[cfg(target_os = "linux")]
fn main() {
    eprintln!("Glide for Linux: coming soon.");
}
