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
            // An inherited local server can already have a client waiting
            // when the IO thread starts. Initialize VT and glyph measurement
            // first; unlike ConPTY there is no external signal thread.
            (
                "const auto hThread = CreateThread(nullptr, 0, ConsoleIoThread, connectMessage, 0, nullptr);",
                "",
                "if (reconsole::local) { RETURN_IF_FAILED(g.getConsoleInformation().GetVtIo()->Initialize(args)); }\n    const auto hThread = CreateThread(nullptr, 0, ConsoleIoThread, connectMessage, 0, nullptr);",
            ),
            (
                "RETURN_IF_FAILED(gci.GetVtIo()->Initialize(args));",
                "",
                "if (!reconsole::local) { RETURN_IF_FAILED(gci.GetVtIo()->Initialize(args)); }",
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
    // Both standalone modes use the native VT state machine, without
    // inheriting the launching terminal's streams or creating a renderer.
    project(
        "host/ConsoleArguments.cpp",
        &[
            (
                "for (auto i = 1; i < argc; ++i)",
                "",
                "if (reconsole::standalone) { _headless = true; _width = 120; _height = 30; }\n    for (auto i = reconsole::firstConsoleArg; i < argc; ++i)",
            ),
            (
                "auto arg = args[i];",
                "",
                "auto arg = args[i];\n        RETURN_HR_IF(E_INVALIDARG, reconsole::local && arg == HEADLESS_ARG);",
            ),
            (
                "return IsValidHandle(_vtInHandle) ||",
                "",
                "return reconsole::standalone || IsValidHandle(_vtInHandle) ||",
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
                "if (reconsole::standalone) { reconsole::output(_front); return; }\n    // No point in calling WriteFile",
            ),
            (
                "// The reverse of what we did in StartIfNeeded.",
                "",
                "if (reconsole::standalone) { reconsole::finish(); return; }\n    // The reverse of what we did in StartIfNeeded.",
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
    if (reconsole::standalone)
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
            // ED 3 is meaningful even when the native viewport fills the
            // entire buffer and TextBuffer::ClearScrollback has nothing to do.
            (
                "page.Buffer().ClearScrollback(page.Top(), page.Height());",
                "",
                "page.Buffer().ClearScrollback(page.Top(), page.Height());\n    if (reconsole::trackRows) { reconsole::clearScrollback(page.Buffer()); }",
            ),
            (
                "// If in the alt buffer, switch back to main before doing anything else.",
                "",
                "if (reconsole::standalone) { reconsole::resetActivity(); }\n    // If in the alt buffer, switch back to main before doing anything else.",
            ),
            (
                "_pages.ActivePage().Buffer().StartOutput();",
                "",
                "if (reconsole::standalone) { reconsole::commandStarted(); }\n            _pages.ActivePage().Buffer().StartOutput();",
            ),
            (
                "_pages.ActivePage().Buffer().EndCurrentCommand(error);",
                "",
                "if (reconsole::standalone) { reconsole::commandFinished(error); }\n            _pages.ActivePage().Buffer().EndCurrentCommand(error);",
            ),
        ],
    );
    project(
        "host/_stream.cpp",
        &[
            // Measure what the output parser consumed, not the optional front-end writer.
            (
                "stateMachine.ProcessString(str);",
                "",
                "stateMachine.ProcessString(str);\n    if (reconsole::standalone) { reconsole::recordVt(str); }",
            ),
            (
                "write(offset, injection.offset);",
                "",
                "if (reconsole::standalone) { break; }\n            write(offset, injection.offset);",
            ),
        ],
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
    if (reconsole::standalone && !_isEngineForInput)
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
            "if (reconsole::standalone) { reconsole::commit(); }\n        ProcessCtrlEvents();",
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
                "if (reconsole::trackRows) { reconsole::dirty(*this, index); }\n    _lastMutationId++;",
            ),
            (
                "GetMutableRowByOffset(0).Reset(fillAttributes);",
                "",
                "if (reconsole::trackRows) { reconsole::scrolling(*this); }\n    GetMutableRowByOffset(0).Reset(fillAttributes);",
            ),
            (
                "size = std::max(0, size);",
                "",
                "size = std::max(0, size);\n    if (reconsole::trackRows) { reconsole::scrollRows(*this, firstRow, size, delta); }",
            ),
            (
                "oldRowLimit = std::max(oldRowLimit, oldCursorPos.x + 1);",
                "",
                r#"if (!reconsole::standalone || !oldRow.WasWrapForced() || !oldRow.WasDoubleBytePadded())
            {
                oldRowLimit = std::max(oldRowLimit, oldCursorPos.x + 1);
            }"#,
            ),
        ],
    );
    // Upstream recognizes the Win32 shell clear operations only when it
    // has a VT writer. Local displays and detached recorders have no writer,
    // but need the same CUP + ED 2 + ED 3 semantics. Keep ordinary writes
    // and partial fills on their normal paths.
    project(
        "host/getset.cpp",
        &[
            (
                "if (writer)",
                "// GH#3126",
                "if (writer || reconsole::trackRows)\n        {\n            ",
            ),
            (
                "WriteClearScreen(context);",
                "const auto clipViewport = clip ?",
                "WriteClearScreen(context);\n                if (writer) writer.Submit();\n                return S_OK;\n            }\n        }\n\n        if (writer)\n        {\n            ",
            ),
        ],
    );
    project(
        "host/_output.cpp",
        &[
            (
                "if (auto writer = gci.GetVtWriterForBuffer(&OutContext))",
                "",
                "if (auto writer = gci.GetVtWriterForBuffer(&OutContext); writer || reconsole::trackRows)",
            ),
            (
                "WriteClearScreen(OutContext);",
                "cellsModified = lengthToWrite;",
                "WriteClearScreen(OutContext);\n                    if (writer) writer.Submit();\n                    ",
            ),
        ],
    );
    for file in [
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

    // MSVC /GL objects must reach the final linker unchanged. The search
    // path and native library propagate to consumers through the Rust rlib.
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static:-bundle=headless_host");
    // Consumers can opt into the same resources via DEP_OPENCONSOLE_CORE_*.
    // Only our OpenConsole binary gets these linker options automatically.
    let resource = out.join("obj/host.res");
    let manifest = src.join("host/exe/openconsole.exe.manifest");
    println!("cargo:resource={}", resource.display());
    println!("cargo:manifest={}", manifest.display());
    println!(
        "cargo:rustc-link-arg-bin=OpenConsole={}",
        resource.display()
    );
    println!("cargo:rustc-link-arg-bin=OpenConsole=/LTCG");
    println!("cargo:rustc-link-arg-bin=OpenConsole=/guard:cf");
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
    for lib in [
        "ntdll",
        "user32",
        "advapi32",
        "shell32",
        "ole32",
        "oleaut32",
        "imm32",
        "shlwapi",
        "uiautomationcore",
        "onecoreuap_apiset",
    ] {
        println!("cargo:rustc-link-lib={lib}");
    }
    for path in [native, src, terminal.join("dep/nuget/packages.config")] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}
