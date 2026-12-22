use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const TERMINAL_TAG: &str = include_str!("../../../terminal.version");

fn run(command: &mut Command) -> Output {
    let description = format!("{command:?}");
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("failed to start {description}: {error}"));
    if !output.status.success() {
        panic!(
            "{description} failed with {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    output
}

fn stdout(command: &mut Command) -> String {
    let output = run(command);
    String::from_utf8(output.stdout)
        .expect("tool output was not UTF-8")
        .trim()
        .to_owned()
}

fn property<'a>(command: &'a mut Command, name: &str, value: impl AsRef<OsStr>) -> &'a mut Command {
    let mut argument = std::ffi::OsString::from(format!("/p:{name}="));
    argument.push(value);
    command.arg(argument)
}

fn ensure_terminal(root: &Path) -> PathBuf {
    let terminal = root.join("terminal");
    if !terminal.join("src/host/srvinit.cpp").is_file() {
        run(Command::new("git").arg("-C").arg(root).args([
            "submodule",
            "update",
            "--init",
            "--checkout",
            "--",
            "terminal",
        ]));
    }

    let tag = TERMINAL_TAG.trim();
    let rev = |dir: &Path, spec: &str| {
        stdout(
            Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["rev-parse", "--verify", spec]),
        )
    };
    let pinned = rev(root, "HEAD:terminal");
    let tagged = rev(&terminal, &format!("refs/tags/{tag}^{{commit}}"));
    assert_eq!(tagged, pinned, "{tag} does not match the terminal gitlink");
    assert_eq!(rev(&terminal, "HEAD"), pinned, "terminal must be at {tag}");
    println!(
        "cargo:rerun-if-changed={}",
        root.join("terminal.version").display()
    );
    let git_dir = stdout(
        Command::new("git")
            .arg("-C")
            .arg(&terminal)
            .args(["rev-parse", "--absolute-git-dir"]),
    );
    println!("cargo:rerun-if-changed={git_dir}/HEAD");
    terminal
}

fn package_version(config: &str, id: &str) -> String {
    let needle = format!("id=\"{id}\"");
    let start = config
        .find(&needle)
        .unwrap_or_else(|| panic!("{id} missing from packages.config"));
    let rest = &config[start..];
    let version = rest.find("version=\"").expect("package version missing") + 9;
    let rest = &rest[version..];
    rest[..rest.find('"').unwrap()].to_owned()
}

fn ensure_nuget_package(terminal: &Path, packages: &Path, id: &str) -> PathBuf {
    let config_path = terminal.join("dep/nuget/packages.config");
    let config = fs::read_to_string(config_path).unwrap();
    let nuget = terminal.join("dep/nuget/nuget.exe");
    let version = package_version(&config, id);
    let directory = packages.join(format!("{id}.{version}"));
    if !directory.is_dir() {
        run(Command::new(&nuget)
            .arg("install")
            .arg(id)
            .args(["-Version", &version, "-OutputDirectory"])
            .arg(packages)
            .args([
                "-Source",
                "https://api.nuget.org/v3/index.json",
                "-NonInteractive",
            ]));
    }
    directory
}

fn ensure_sparse_headers(
    dependencies: &Path,
    name: &str,
    tag: &str,
    repository: &str,
    marker: &str,
) -> PathBuf {
    let checkout = dependencies.join(name);
    if !checkout.join(marker).is_file() {
        if checkout.exists() {
            fs::remove_dir_all(&checkout).unwrap();
        }
        run(Command::new("git")
            .args([
                "clone",
                "--depth",
                "1",
                "--branch",
                tag,
                "--filter=blob:none",
                "--sparse",
                repository,
            ])
            .arg(&checkout));
        run(Command::new("git").arg("-C").arg(&checkout).args([
            "sparse-checkout",
            "set",
            "include",
        ]));
    }
    checkout.join("include")
}

fn ensure_headers(root: &Path, terminal: &Path, platform: &str) -> (PathBuf, PathBuf) {
    // Already restored headers can be consumed as plain files. No vcpkg
    // executable or its PowerShell bootstrap is involved in the build.
    let restored = terminal.join(format!(
        "obj/{platform}/vcpkg/{}-windows-static/include",
        platform.to_ascii_lowercase()
    ));
    let fmt = restored.join("fmt");
    let gsl = restored.join("gsl");
    if fmt.is_dir() && gsl.is_dir() {
        return (restored.clone(), restored);
    }

    let dependencies = root.join("artifacts/dependencies");
    fs::create_dir_all(&dependencies).unwrap();
    let fmt = ensure_sparse_headers(
        &dependencies,
        "fmt-12.1.0",
        "12.1.0",
        "https://github.com/fmtlib/fmt.git",
        "include/fmt/base.h",
    );
    let gsl = ensure_sparse_headers(
        &dependencies,
        "gsl-4.2.2",
        "v4.2.2",
        "https://github.com/microsoft/GSL.git",
        "include/gsl/pointers",
    );
    (fmt, gsl)
}

fn xml_value<'a>(input: &'a str, name: &str) -> &'a str {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = input.find(&open).unwrap() + open.len();
    let end = input[start..].find(&close).unwrap() + start;
    input[start..end].trim()
}

fn branding_stage(block: &str, element: &str, branding: &str) -> Option<bool> {
    let open = format!("<{element}>");
    let start = block.find(&open)? + open.len();
    let close = format!("</{element}>");
    let end = block[start..]
        .find(&close)
        .unwrap_or_else(|| panic!("feature overrides must not be self-closing: {element}"))
        + start;
    let token = format!("<brandingToken>{branding}</brandingToken>");
    block[start..end]
        .contains(&token)
        .then_some(element == "alwaysEnabledBrandingTokens")
}

fn generate_feature_header(terminal: &Path, output: PathBuf) {
    // Equivalent to upstream's Dev branding with a detached HEAD. Keeping this
    // here avoids the PowerShell-based GenerateFeatureFlags.proj target.
    let input = fs::read_to_string(terminal.join("src/features.xml")).unwrap();
    assert!(
        !input.contains("BranchTokens"),
        "branch feature overrides require extending the headless generator"
    );

    let mut features = Vec::new();
    for block in input.split("<feature>").skip(1) {
        let block = block.split("</feature>").next().unwrap();
        let name = xml_value(block, "name");
        let declared = xml_value(block, "stage");
        assert!(declared == "AlwaysEnabled" || declared == "AlwaysDisabled");
        let mut enabled = declared == "AlwaysEnabled";
        if let Some(value) = branding_stage(block, "alwaysDisabledBrandingTokens", "Dev") {
            enabled = value;
        }
        if let Some(value) = branding_stage(block, "alwaysEnabledBrandingTokens", "Dev") {
            enabled = value;
        }
        if name == "Feature_ReceiveIncomingHandoff" {
            enabled = false;
        }
        features.push((name.to_owned(), declared.to_owned(), enabled));
    }
    features.sort_by(|left, right| left.0.cmp(&right.0));

    let mut header = String::from("// Generated by native/build_common.rs\n");
    for (name, _, enabled) in &features {
        let name = name.to_uppercase();
        header.push_str(&format!(
            "#define TIL_{name}_ENABLED {}\n",
            u8::from(*enabled)
        ));
    }
    header.push_str("\n#if defined(__cplusplus)\n");
    for (name, declared, _) in features {
        header.push_str(&format!(
            "__pragma(detect_mismatch(\"ODR_violation_TIL_{}_ENABLED_mismatch\", \"{}\"))\nstruct {} {{ static constexpr bool IsEnabled() {{ return TIL_{}_ENABLED == 1; }} }};\n",
            name.to_uppercase(), declared, name, name.to_uppercase()
        ));
    }
    header.push_str("#endif\n");

    write_if_changed(output, &header);
}

fn write_if_changed(output: PathBuf, contents: &str) {
    if fs::read_to_string(&output).ok().as_deref() == Some(contents) {
        return;
    }
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(output, contents).unwrap();
}

fn msbuild_path(platform: &str) -> PathBuf {
    let component = if platform == "ARM64" {
        "Microsoft.VisualStudio.Component.VC.Tools.ARM64"
    } else {
        "Microsoft.VisualStudio.Component.VC.Tools.x86.x64"
    };
    let pattern = if cfg!(target_arch = "aarch64") {
        "MSBuild\\Current\\Bin\\MSBuild.exe"
    } else {
        "MSBuild\\Current\\Bin\\amd64\\MSBuild.exe"
    };
    let program_files_x86 = env::var_os("ProgramFiles(x86)").expect("ProgramFiles(x86) is missing");
    let vswhere =
        PathBuf::from(program_files_x86).join("Microsoft Visual Studio/Installer/vswhere.exe");
    let tools = stdout(Command::new(vswhere).args([
        "-latest",
        "-products",
        "*",
        "-requires",
        component,
        "-find",
        pattern,
    ]));
    PathBuf::from(
        tools
            .lines()
            .next()
            .unwrap_or_else(|| panic!("missing VS tool {pattern}")),
    )
}

fn msbuild(root: &Path, terminal: &Path, native: &Path, platform: &str) -> Command {
    let (fmt_include, gsl_include) = ensure_headers(root, terminal, platform);
    let msbuild = msbuild_path(platform);

    let mut command = Command::new(msbuild);
    command
        .arg(native.join("host.vcxproj"))
        .args(["/m", "/nologo", "/v:minimal", "/p:Configuration=Release"])
        .arg("/p:VcpkgEnabled=false");
    property(&mut command, "Platform", platform);
    property(&mut command, "SolutionDir", terminal.join(""));
    property(&mut command, "OpenConsoleDir", terminal.join(""));
    property(
        &mut command,
        "CustomAfterMicrosoftCommonProps",
        native.join("headless-deps.props"),
    );
    property(&mut command, "HeadlessFmtInclude", fmt_include);
    property(&mut command, "HeadlessGslInclude", gsl_include);
    command
}
