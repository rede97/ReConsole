use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=OPENCONSOLE_CORE_SDK");
    let sdk = PathBuf::from(
        env::var_os("OPENCONSOLE_CORE_SDK")
            .expect("supply the prebuilt Windows Core SDK with cargo --config PATH/TO/core.toml"),
    );
    println!("cargo:rustc-check-cfg=cfg(core_title)");
    let features = sdk.join("features");
    if features.is_file() {
        println!("cargo:rerun-if-changed={}", features.display());
        let features = std::fs::read_to_string(features).expect("cannot read Core SDK features");
        if features.lines().any(|feature| feature == "title") {
            println!("cargo:rustc-cfg=core_title");
        }
    }
    let resource = sdk.join("host.res");
    let manifest = sdk.join("openconsole.exe.manifest");
    for file in [&resource, &manifest] {
        assert!(file.is_file(), "missing Core SDK input: {}", file.display());
        println!("cargo:rerun-if-changed={}", file.display());
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    println!(
        "cargo:rustc-link-arg-bin=OpenConsole={}",
        resource.display()
    );
    println!("cargo:rustc-link-arg-bin=OpenConsole=/LTCG");
    println!("cargo:rustc-link-arg-bin=OpenConsole=/guard:cf");
    // Do not load optional accessibility and shortcut DLLs for every shell.
    println!("cargo:rustc-link-arg-bin=OpenConsole=delayimp.lib");
    for dll in ["icu", "UIAutomationCore", "ole32", "oleaut32", "propsys"] {
        println!("cargo:rustc-link-arg-bin=OpenConsole=/DELAYLOAD:{dll}.dll");
    }
    println!("cargo:rustc-link-arg-bin=OpenConsole=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bin=OpenConsole=/MANIFESTINPUT:{}",
        manifest.display()
    );
    println!(
        "cargo:rustc-link-arg-bin=OpenConsole=/MAP:{}",
        out.join("host.map").display()
    );
}
