use std::env;
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    // Embed resource file w/ icon and version info on Windows.
    let target_os = env::var("CARGO_CFG_TARGET_OS").expect("CARGO_CFG_TARGET_OS not set");
    if target_os == "windows" {
        set_windows_resource()?;
    }

    // Some SWFs have a large amount of recursion (particularly around `goto`s).
    // Increase the stack size on Windows to accommodate this.
    let target = env::var("TARGET").expect("TARGET not set");
    if target.contains("windows") {
        if target.contains("msvc") {
            println!("cargo:rustc-link-arg=/STACK:4000000");
        } else {
            println!("cargo:rustc-link-arg=-Xlinker");
            println!("cargo:rustc-link-arg=--stack");
            println!("cargo:rustc-link-arg=4000000");
        }
    }

    Ok(())
}

fn set_windows_resource() -> Result<(), Box<dyn Error>> {
    let mut res = winresource::WindowsResource::new();
    res.set_language(0x0409);

    let manifest_dir = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
    let icon_path = format!("{manifest_dir}/assets/favicon.ico");
    println!("cargo:rerun-if-changed={icon_path}");
    res.set_icon(&icon_path);

    if let Ok(profile) = env::var("PROFILE")
        && profile == "debug"
    {
        res.set_version_info(
            winresource::VersionInfo::FILEFLAGS,
            winresource::VersionInfo::VS_FF_DEBUG,
        );
    }

    res.compile()?;
    Ok(())
}
