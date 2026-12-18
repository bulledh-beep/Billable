//! Windows: put Billable's icon and version details into billable.exe, so
//! Explorer, the taskbar and the Start menu show them. Nothing on the Mac.

fn main() {
    println!("cargo:rerun-if-changed=../windows/billable.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("../windows/billable.ico")
        .set("ProductName", "Billable")
        .set("FileDescription", "Billable")
        .set("CompanyName", "Billable")
        .set("LegalCopyright", "Billable");
    if let Err(e) = res.compile() {
        // A missing resource compiler costs the icon, not the build.
        println!("cargo:warning=Couldn't add the Windows icon: {e}");
    }
}
