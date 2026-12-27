//! Lets `bkpr-widget-gpu` find the Vulkan loader where it isn't installed system-wide.
fn main() {
    println!("cargo:rerun-if-env-changed=VULKAN_LOADER");
    if let Ok(path) = std::env::var("VULKAN_LOADER") {
        println!("cargo:rustc-link-arg-bin=bkpr-widget-gpu=-Wl,-rpath,{path}/lib");
    }
}
