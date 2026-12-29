fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/icon.ico")
        .set("FileDescription", "TinyASR Tool")
        .set("ProductName", "TinyASR Tool");
    if let Err(e) = res.compile() {
        // The program works the same without the icon.
        println!("cargo:warning=the icon is not embedded: {e}");
    }
}
