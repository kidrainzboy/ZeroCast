fn main() {
    println!("cargo:rerun-if-changed=../../assets/zerocast.ico");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/zerocast.ico");
        res.set("ProductName", "ZeroCast");
        res.set(
            "FileDescription",
            "ZeroCast — Ultra-low-latency Remote Desktop, OBS Source & Delta Sync",
        );
        res.set("CompanyName", "ZeroCast");
        res.set("LegalCopyright", "Copyright (c) 2026 ZeroCast");
        let _ = res.compile();
    }
}
