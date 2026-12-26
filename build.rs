fn main() {
    println!("cargo:rerun-if-changed=assets/uemon.ico");
    println!("cargo:rerun-if-changed=assets/uemon_icon.png");

    #[cfg(target_os = "windows")]
    {
        let icon_path = std::path::Path::new("assets/uemon.ico");
        if icon_path.exists() {
            let mut res = winres::WindowsResource::new();
            res.set_icon("assets/uemon.ico");
            res.set("ProductName", "UEMon");
            res.set("FileDescription", "Unreal Engine Build Monitor");
            let _ = res.compile();
        }
    }
}
