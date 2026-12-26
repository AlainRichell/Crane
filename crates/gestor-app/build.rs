//! Copies the ANGLE EGL/GLES DLLs (vendored from Chromium, BSD-3) next to the
//! built executables so glutin can create the EGL(D3D11) display for runtime.rs.
//! Without them the app still works: glutin falls back to WGL.

fn main() {
    println!("cargo:rerun-if-changed=angle");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let Some(exe_dir) = out.ancestors().nth(3) else {
        return;
    };
    for name in ["libEGL.dll", "libGLESv2.dll"] {
        let source = std::path::Path::new("angle").join(name);
        if source.exists() {
            let _ = std::fs::copy(&source, exe_dir.join(name));
        }
    }
}
