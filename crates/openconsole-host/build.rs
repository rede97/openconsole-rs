include!("native/build_common.rs");

// Specialize only the affected translation units in OUT_DIR. Keep relative
// includes anchored at the corresponding source directory in host.vcxproj.
fn overlays(src: &Path, out: &Path) {
    let mut items = String::from(
        "<Project xmlns=\"http://schemas.microsoft.com/developer/msbuild/2003\"><ItemGroup>\n",
    );
    let mut project = |file: &str, edits: &[(&str, &str, &str)]| {
        let mut source = fs::read_to_string(src.join(file)).unwrap();
        for &(start, end, replacement) in edits {
            let from = source
                .find(start)
                .unwrap_or_else(|| panic!("{file}: missing {start}"));
            let to = if end.is_empty() {
                from + start.len()
            } else {
                from + source[from..]
                    .find(end)
                    .unwrap_or_else(|| panic!("{file}: missing {end}"))
            };
            source.replace_range(from..to, replacement);
        }
        // All buffers are constructed with a null Renderer*. Discard guarded
        // invalidations at compile time rather than linking an empty renderer.
        for guard in [
            "if (_isActiveBuffer && _renderer)",
            "if (redrawRequired && _renderer)",
            "if (_renderer)",
            "if (ServiceLocator::LocateGlobals().pRender != nullptr)",
            "if (globals.pRender != nullptr)",
            "if (const auto renderer = ServiceLocator::LocateGlobals().pRender)",
            "if (const auto pRender = ServiceLocator::LocateGlobals().pRender)",
            "if (auto* pRender{ ServiceLocator::LocateGlobals().pRender })",
            "if (pRender)",
        ] {
            if source.contains(guard) {
                source = source.replace(guard, &format!("if constexpr (false) {guard}"));
            }
        }
        if source.contains("reconsole::") {
            let insertion = source.find("#include \"precomp.h\"").expect("missing PCH")
                + "#include \"precomp.h\"".len();
            source.insert_str(insertion, "\n#include \"session.h\"");
        }
        write_if_changed(out.join(file), &source);
        let (component, _) = file.rsplit_once('/').unwrap();
        let component = component.replace('/', "\\");
        let file = file.replace('/', "\\");
        items.push_str(&format!("<Unit Remove=\"$(Src){file}\"/><Unit Include=\"$(OutDir){file}\" Component=\"{component}\"/>\n"));
    };

    // The host is never a desktop renderer or a COM handoff target. The real
    // ConDrv initialization, VT worker threads and pseudo HWND remain intact.
    project(
        "host/srvinit.cpp",
        &[
            (
                "// Check if this conhost is allowed to delegate",
                "return S_OK;",
                "",
            ),
            (
                "// No matter what, create a renderer.",
                "auto Status = SetUpConsole",
                "",
            ),
            (
                "// Allow the renderer to paint",
                "if (SUCCEEDED_NTSTATUS(Status) && ConsoleConnectionDeservesVisibleWindow",
                "",
            ),
        ],
    );
    project(
        "server/IoDispatchers.cpp",
        &[
            ("#include \"IConsoleHandoff.h\"", "", ""),
            (
                "static bool _isInteractiveUserSession()",
                "PCONSOLE_API_MSG IoDispatchers::ConsoleHandleConnectionRequest",
                "",
            ),
            ("attemptHandoff(Globals, gci, Cac, pReceiveMsg);", "", ""),
        ],
    );

    // On a failed spawn the last ConDrv reference must not close before the
    // error is reported: the IO worker treats a disconnect as a successful exit.
    // On success, unwind the launch scope and let Rust retire the initial thread.
    project(
        "server/Entrypoints.cpp",
        &[
            (
                "RETURN_IF_WIN32_BOOL_FALSE(CreateProcessW",
                "",
                "if (!CreateProcessW",
            ),
            (
                "ProcessInformation.addressof()));",
                "#pragma warning(pop)",
                "ProcessInformation.addressof()))\n        {\n            ExitProcess(HRESULT_FROM_WIN32(GetLastError()));\n        }\n    }\n    return S_OK;\n}\n",
            ),
        ],
    );
    project(
        "interactivity/win32/SystemConfigurationProvider.cpp",
        &[(
            "// Go get the icon",
            "if (!IsValidCodePage",
            "UNREFERENCED_PARAMETER(pwszCurrDir);\n    UNREFERENCED_PARAMETER(pwszAppName);\n    UNREFERENCED_PARAMETER(iconInfo);\n    ",
        )],
    );
    // Only East Asian code page detection is needed. Use the upstream OneCore
    // mapping instead of importing GDI's TranslateCharsetInfo.
    project(
        "host/dbcs.cpp",
        &[
            ("if (!TranslateCharsetInfo", "switch (uiCodePage)", ""),
            (
                "csi.ciCharset = CHINESEBIG5_CHARSET;",
                "return (BYTE)csi.ciCharset;",
                "csi.ciCharset = CHINESEBIG5_CHARSET;\n        break;\n    }\n    ",
            ),
        ],
    );
    // Persistent sessions use the VT state machine without inheriting a
    // terminal's handles. The Rust entry point has already validated NAME.
    project(
        "host/ConsoleArguments.cpp",
        &[
            (
                "for (auto i = 1; i < argc; ++i)",
                "",
                "if (reconsole::persistent) { _headless = true; _width = 120; _height = 30; }\n    for (auto i = reconsole::firstConsoleArg; i < argc; ++i)",
            ),
            (
                "return IsValidHandle(_vtInHandle) ||",
                "",
                "return reconsole::persistent || IsValidHandle(_vtInHandle) ||",
            ),
        ],
    );
    project(
        "host/consoleInformation.cpp",
        &[
            (
                "const auto ok = _vtIo.IsUsingVt();",
                "",
                "const auto ok = _vtIo.IsUsingVt() && reconsole::forwarding();",
            ),
            (
                "const auto ok = _vtIo.IsUsingVt() && (pCurrentScreenBuffer",
                "",
                "const auto ok = _vtIo.IsUsingVt() && reconsole::forwarding() && (pCurrentScreenBuffer",
            ),
        ],
    );
    project(
        "host/VtIo.cpp",
        &[
            (
                "// No point in calling WriteFile",
                "",
                "if (reconsole::persistent) { reconsole::output(_front); return; }\n    // No point in calling WriteFile",
            ),
            (
                "// The reverse of what we did in StartIfNeeded.",
                "",
                "if (reconsole::persistent) { reconsole::finish(); return; }\n    // The reverse of what we did in StartIfNeeded.",
            ),
        ],
    );
    project(
        "host/outputStream.cpp",
        &[
            (
                "// ConPTY should not respond to requests.",
                "return;",
                "if (gci.IsInVtIoMode() && reconsole::forwarding())\n    {\n        ",
            ),
            (
                "void ConhostInternalGetSet::SetTaskbarProgress(const DispatchTypes::TaskbarState /*state*/, const size_t /*progress*/)",
                "}",
                r#"void ConhostInternalGetSet::SetTaskbarProgress(const DispatchTypes::TaskbarState state, const size_t progress)
{
    if (reconsole::persistent)
    {
        reconsole::setActivity(static_cast<reconsole::Activity>(state), static_cast<uint8_t>(progress));
    }
"#,
            ),
        ],
    );
    // WriteCharsVT parses before forwarding, even with a live writer. Use the
    // same validated OSC parameters and exit status as the native terminal.
    project(
        "terminal/adapter/adaptDispatch.cpp",
        &[
            (
                "// If in the alt buffer, switch back to main before doing anything else.",
                "",
                "if (reconsole::persistent) { reconsole::setActivity(reconsole::Activity::Idle); }\n    // If in the alt buffer, switch back to main before doing anything else.",
            ),
            (
                "_pages.ActivePage().Buffer().StartOutput();",
                "",
                "if (reconsole::persistent) { reconsole::commandStarted(); }\n            _pages.ActivePage().Buffer().StartOutput();",
            ),
            (
                "_pages.ActivePage().Buffer().EndCurrentCommand(error);",
                "",
                r#"if (reconsole::persistent)
            {
                using reconsole::Activity;
                reconsole::setActivity(!error ? Activity::Finished : (*error ? Activity::Failed : Activity::Succeeded));
            }
            _pages.ActivePage().Buffer().EndCurrentCommand(error);"#,
            ),
        ],
    );
    project(
        "host/_stream.cpp",
        &[(
            "write(offset, injection.offset);",
            "",
            "if (reconsole::persistent) { break; }\n            write(offset, injection.offset);",
        )],
    );
    // The parser state is private. Bind a read-only accessor inside its
    // constructor rather than maintaining a second copy across resets, macros
    // and screen buffer switches. No callbacks in the parsing hot path.
    project(
        "terminal/parser/stateMachine.cpp",
        &[(
            "_parserMode.set(Mode::AcceptC1, _isEngineForInput);",
            "",
            r#"_parserMode.set(Mode::AcceptC1, _isEngineForInput);
    if (reconsole::persistent && !_isEngineForInput)
    {
        reconsole::atGround = [](const StateMachine& parser) noexcept {
            return parser._state == VTStates::Ground;
        };
    }"#,
        )],
    );
    // ProcessCtrlEvents releases the last level of the console lock. At
    // this point nested writes, viewport changes and VT writers have ended.
    project(
        "host/handle.cpp",
        &[(
            "ProcessCtrlEvents();",
            "",
            "if (reconsole::persistent) { reconsole::commit(); }\n        ProcessCtrlEvents();",
        )],
    );
    // DECRST 1049 can restore the cursor onto the padding cell before a
    // wrapped wide glyph. Extending the line to include that cell during
    // reflow would insert a space that was never written by the application.
    project(
        "buffer/out/textBuffer.cpp",
        &[
            (
                "_lastMutationId++;",
                "",
                "if (reconsole::historyEnabled) { reconsole::dirty(*this, index); }\n    _lastMutationId++;",
            ),
            (
                "GetMutableRowByOffset(0).Reset(fillAttributes);",
                "",
                "if (reconsole::historyEnabled) { reconsole::scrolling(*this); }\n    GetMutableRowByOffset(0).Reset(fillAttributes);",
            ),
            (
                "size = std::max(0, size);",
                "",
                "size = std::max(0, size);\n    if (reconsole::historyEnabled) { reconsole::scrollRows(*this, firstRow, size, delta); }",
            ),
            (
                "oldRowLimit = std::max(oldRowLimit, oldCursorPos.x + 1);",
                "",
                r#"if (!reconsole::persistent || !oldRow.WasWrapForced() || !oldRow.WasDoubleBytePadded())
            {
                oldRowLimit = std::max(oldRowLimit, oldCursorPos.x + 1);
            }"#,
            ),
        ],
    );
    for file in [
        "host/_output.cpp",
        "host/getset.cpp",
        "host/screenInfo.cpp",
        "host/selection.cpp",
        "terminal/adapter/PageManager.cpp",
    ] {
        project(file, &[]);
    }
    items.push_str("</ItemGroup></Project>\n");
    write_if_changed(out.join("overlays.props"), &items);
}

fn main() {
    let platform = match env::var("TARGET").unwrap().as_str() {
        "x86_64-pc-windows-msvc" => "x64",
        "aarch64-pc-windows-msvc" => "ARM64",
        other => panic!("unsupported Windows host target: {other}"),
    };
    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = package.parent().unwrap().parent().unwrap();
    let native = package.join("native");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let terminal = ensure_terminal(root);
    let src = terminal.join("src");
    let wil = "Microsoft.Windows.ImplementationLibrary";
    let packages = terminal.join("packages");
    let config = fs::read_to_string(terminal.join("dep/nuget/packages.config")).unwrap();
    let restored = packages.join(format!("{wil}.{}", package_version(&config, wil)));
    let wil_dir = if restored.is_dir() {
        restored
    } else {
        ensure_nuget_package(&terminal, &root.join("artifacts/packages"), wil)
    };
    generate_feature_header(&terminal, out.join("TilFeatureStaging.h"));
    overlays(&src, &out);
    let mut build = msbuild(root, &terminal, &native, platform);
    property(&mut build, "HostBuild", &out);
    property(&mut build, "WilInclude", wil_dir.join("include"));
    run(&mut build);

    for file in [out.join("headless_host.lib"), out.join("obj/host.res")] {
        println!("cargo:rustc-link-arg-bin=OpenConsole={}", file.display());
    }
    for lib in [
        "ntdll",
        "user32",
        "advapi32",
        "shell32",
        "ole32",
        "oleaut32",
        "imm32",
        "shlwapi",
        "delayimp",
        "uiautomationcore",
        "onecoreuap_apiset",
    ] {
        println!("cargo:rustc-link-lib={lib}");
    }
    println!("cargo:rustc-link-arg-bin=OpenConsole=/LTCG");
    println!("cargo:rustc-link-arg-bin=OpenConsole=/guard:cf");
    // Shortcut properties and accessibility are optional in a PTY session.
    // Keep the APIs available without loading their DLLs for every shell.
    for dll in ["icu", "UIAutomationCore", "ole32", "oleaut32", "propsys"] {
        println!("cargo:rustc-link-arg-bin=OpenConsole=/DELAYLOAD:{dll}.dll");
    }
    println!("cargo:rustc-link-arg-bin=OpenConsole=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bin=OpenConsole=/MANIFESTINPUT:{}",
        src.join("host/exe/openconsole.exe.manifest").display()
    );
    println!(
        "cargo:rustc-link-arg-bin=OpenConsole=/MAP:{}",
        out.join("host.map").display()
    );
    for path in [native, src, terminal.join("dep/nuget/packages.config")] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}
