use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("manifest directory"));
    let icon = manifest.join("assets").join("darkboard-app.ico");
    let resource_script = manifest.join("resources").join("darkboard-app.rc");

    println!("cargo:rerun-if-changed={}", icon.display());
    println!("cargo:rerun-if-changed={}", resource_script.display());
    println!(
        "cargo:rerun-if-changed={}",
        manifest
            .join("assets")
            .join("darkboard-window.svg")
            .display()
    );
    println!("cargo:rerun-if-env-changed=RC");
    println!("cargo:rerun-if-env-changed=WindowsSdkDir");
    println!("cargo:rerun-if-env-changed=WindowsSDKVersion");
    println!(
        "cargo:rerun-if-changed={}",
        manifest.join("ui").join("app.slint").display()
    );

    slint_build::compile("ui/app.slint").expect("failed to compile Slint UI");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return;
    }

    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "x86_64".into());
    let sdk_arch = match target_arch.as_str() {
        "x86_64" => "x64",
        "x86" => "x86",
        "aarch64" => "arm64",
        other => panic!("No Windows SDK resource compiler mapping for {other}."),
    };
    let rc = find_rc(sdk_arch).unwrap_or_else(|| {
        panic!(
            "Could not locate rc.exe to embed the Darkboard app icon. Install the Windows SDK, add rc.exe to PATH, or set the RC environment variable."
        )
    });

    let output_dir = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    let resource = output_dir.join("darkboard-app.res");
    let status = Command::new(&rc)
        .current_dir(&manifest)
        .arg("/nologo")
        .arg(format!("/fo{}", resource.display()))
        .arg(&resource_script)
        .status()
        .unwrap_or_else(|error| panic!("Could not execute {}: {error}", rc.display()));
    if !status.success() {
        panic!("Windows SDK resource compiler failed with status {status}.");
    }

    println!(
        "cargo:rustc-link-arg-bin=darkboard-poc={}",
        resource.display()
    );
}

fn find_rc(sdk_arch: &str) -> Option<PathBuf> {
    if let Some(rc) = env::var_os("RC").map(PathBuf::from) {
        if rc.is_file() {
            return Some(rc);
        }
    }

    if let Ok(output) = Command::new("where.exe").arg("rc.exe").output() {
        if output.status.success() {
            if let Some(path) = String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(PathBuf::from)
                .find(|path| path.is_file())
            {
                return Some(path);
            }
        }
    }

    let mut roots = Vec::new();
    if let Some(sdk_dir) = env::var_os("WindowsSdkDir") {
        roots.push(PathBuf::from(sdk_dir));
    }
    if let Some(program_files) = env::var_os("ProgramFiles(x86)") {
        roots.push(PathBuf::from(program_files).join("Windows Kits").join("10"));
    }
    roots.push(PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10"));

    for root in roots {
        if let Some(version) = env::var_os("WindowsSDKVersion") {
            let version = version.to_string_lossy();
            let version = version.trim_matches(|character| character == '\\' || character == '/');
            let candidate = root.join("bin").join(version).join(sdk_arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }

        let bin = root.join("bin");
        let Ok(entries) = fs::read_dir(&bin) else {
            continue;
        };
        let mut version_dirs = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect::<Vec<_>>();
        version_dirs.sort();
        version_dirs.reverse();
        for version_dir in version_dirs {
            let candidate = version_dir.join(sdk_arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        let candidate = bin.join(sdk_arch).join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
