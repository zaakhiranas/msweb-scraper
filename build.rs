//! Windows: embed the app icon and version info into the .exe.
//! Linux/macOS: nothing to do (the icon is loaded at runtime).

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");

    #[cfg(windows)]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "MS-WEB document scraper");
        res.set("FileDescription", "MS-WEB document scraper");
        if let Err(e) = res.compile() {
            // A missing windres must not break the build: the app still runs.
            println!("cargo:warning=could not embed the Windows icon: {e}");
        }
    }
}
