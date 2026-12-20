include!("../native/build_common.rs");

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let root = manifest.parent().unwrap();
    let terminal = ensure_terminal(root);
    for id in [
        "Microsoft.Windows.ImplementationLibrary",
        "Microsoft.Windows.CppWinRT",
    ] {
        ensure_nuget_package(&terminal, &terminal.join("packages"), id);
    }
    let cache_changed = write_if_changed(
        terminal.join("obj/Release/GenerateFeatureFlags/branch_branding_cache.txt"),
        "HEAD\r\nDev\r\n",
    );
    generate_feature_header(
        &terminal,
        &terminal.join("bin/Release/inc/TilFeatureStaging.h"),
        cache_changed,
        false,
    );
    run(&mut msbuild(
        root,
        &terminal,
        "native/openconsole-core.vcxproj",
    ));

    let native_output = root.join("artifacts/native/Release");
    let upstream_output = terminal.join("bin/x64/Release");
    let library = native_output.join("openconsole_core.lib");
    let mut merge = Command::new(vs_tool(r"VC\Tools\MSVC\*\bin\Hostx64\x64\lib.exe"));
    merge
        .arg("/NOLOGO")
        .arg(format!("/OUT:{}", library.display()));
    merge.arg(native_output.join("openconsole_core_parts.lib"));
    for name in [
        "ConTypes.lib",
        "ConBufferOut.lib",
        "ConTermAdapt.lib",
        "ConTermParser.lib",
        "TerminalInput.lib",
    ] {
        merge.arg(upstream_output.join(name));
    }
    run(&mut merge);

    println!("cargo:rustc-link-search=native={}", native_output.display());
    println!("cargo:rustc-link-arg={}", library.display());
    println!("cargo:rustc-link-lib=windowsapp");
    println!("cargo:rustc-link-lib=user32");
    for path in [root.join("native"), terminal.join("src")] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}
