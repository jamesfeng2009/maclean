fn main() {
    #[cfg(target_os = "macos")]
    {
        println!("{:?}", maclean_core::platform::disk_capacity());
    }
    #[cfg(not(target_os = "macos"))]
    println!("macOS only");
}
