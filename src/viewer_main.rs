//! `safeai-remote`: see viewer.rs.
#[cfg(not(any(target_os = "android", target_os = "ios", feature = "flutter")))]
fn main() {
    librustdesk::viewer::main();
}

#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
fn main() {}
