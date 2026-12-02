use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=windows.manifest");
    println!("cargo:rerun-if-changed=windows.rc");
    if cfg!(windows) || env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    // GPUI 0.2.2 embeds the Common Controls manifest only when its build
    // script runs on Windows. Add the executable resource for cross builds.
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let manifest =
            PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("windows.manifest");
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());
    } else {
        let resource = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("phase0-windows.o");
        let status = Command::new("x86_64-w64-mingw32-windres")
            .args([
                "--input",
                "windows.rc",
                "--output-format",
                "coff",
                "--output",
            ])
            .arg(&resource)
            .status()
            .expect("x86_64-w64-mingw32-windres must be on PATH for the Windows GNU cross build");
        assert!(
            status.success(),
            "could not build the Common Controls resource"
        );
        println!("cargo:rustc-link-arg={}", resource.display());
    }
}
