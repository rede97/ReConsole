// Shared by the Windows CLI and the windowless startup launcher.
fn main() -> std::io::Result<()> {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return Ok(());
    }
    let (binary, description) = match env!("CARGO_PKG_NAME") {
        "reconsole-service" => ("reconsole", "ReConsole"),
        "reconsole-launcher" => ("luncher", "ReConsole Launcher"),
        _ => unreachable!(),
    };
    const ICON: &str = "../../assets/reconsole.ico";
    println!("cargo:rerun-if-changed={ICON}");
    winresource::WindowsResource::new()
        .set_icon(ICON)
        .set("ProductName", "ReConsole")
        .set("FileDescription", description)
        .set("OriginalFilename", &format!("{binary}.exe"))
        .compile_for(binary)
}
