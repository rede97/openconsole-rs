use std::{env, path::PathBuf};

fn main() {
    let resource = env::var("DEP_OPENCONSOLE_CORE_RESOURCE").unwrap();
    let manifest = env::var("DEP_OPENCONSOLE_CORE_MANIFEST").unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    println!("cargo:rustc-link-arg-bin=OpenConsole={resource}");
    println!("cargo:rustc-link-arg-bin=OpenConsole=/LTCG");
    println!("cargo:rustc-link-arg-bin=OpenConsole=/guard:cf");
    // Do not load optional accessibility and shortcut DLLs for every shell.
    println!("cargo:rustc-link-lib=delayimp");
    for dll in ["icu", "UIAutomationCore", "ole32", "oleaut32", "propsys"] {
        println!("cargo:rustc-link-arg-bin=OpenConsole=/DELAYLOAD:{dll}.dll");
    }
    println!("cargo:rustc-link-arg-bin=OpenConsole=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bin=OpenConsole=/MANIFESTINPUT:{manifest}");
    println!(
        "cargo:rustc-link-arg-bin=OpenConsole=/MAP:{}",
        out.join("host.map").display()
    );
}
