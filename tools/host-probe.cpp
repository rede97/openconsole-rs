// Native x64 or ARM64 tools: cl /nologo /std:c++17 /EHsc /O2 tools\host-probe.cpp
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <psapi.h>
#include <tlhelp32.h>
#pragma comment(lib, "user32.lib")
#include <clocale>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <memory>
#include <stdexcept>
#include <string>
#include <string_view>
#include <system_error>
#include <type_traits>

namespace fs = std::filesystem;
using Handle = std::unique_ptr<void, decltype(&CloseHandle)>;
constexpr COORD initial{80, 25}, resized{113, 37};
constexpr DWORD timeout = 5000;

static void require(bool ok, const char* what)
{
    if (!ok) throw std::runtime_error(what);
}

static void check(BOOL ok, const char* what)
{
    if (!ok) throw std::system_error(GetLastError(), std::system_category(), what);
}

static void success(HRESULT hr, const char* what)
{
    if (FAILED(hr)) throw std::system_error(hr, std::system_category(), what);
}

static HANDLE interrupted;
static BOOL WINAPI onControl(DWORD event)
{
    return event == CTRL_C_EVENT && SetEvent(interrupted);
}

// This branch runs inside the pseudoconsole, not on the probe's own stdio.
static void client(bool inherit)
{
    // Parent stdio may be redirected (e.g. CI). Open the attached console itself.
    const auto openConsole = [](const wchar_t* device) {
        auto h = CreateFileW(device, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                             nullptr, OPEN_EXISTING, 0, nullptr);
        check(h != INVALID_HANDLE_VALUE, "CreateFileW(console)");
        return Handle(h, CloseHandle);
    };
    const auto in = openConsole(L"CONIN$");
    const auto out = openConsole(L"CONOUT$");
    check(SetConsoleMode(in.get(), ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT), "SetConsoleMode");
    const auto readLine = [&](std::wstring_view expected) {
        wchar_t text[32];
        DWORD count;
        check(ReadConsoleW(in.get(), text, ARRAYSIZE(text), &count, nullptr), "ReadConsoleW");
        require(std::wstring_view(text, count) == expected, "wrong console input");
    };
    const auto print = [&](std::wstring_view text) {
        DWORD count;
        check(WriteConsoleW(out.get(), text.data(), static_cast<DWORD>(text.size()), &count, nullptr), "WriteConsoleW");
        require(count == text.size(), "short console write");
    };
    CONSOLE_SCREEN_BUFFER_INFO info;
    const auto hasSize = [&](COORD size) {
        check(GetConsoleScreenBufferInfo(out.get(), &info), "GetConsoleScreenBufferInfo");
        const auto& r = info.srWindow;
        return info.dwSize.X == size.X && info.dwSize.Y == size.Y &&
               r.Right - r.Left + 1 == size.X && r.Bottom - r.Top + 1 == size.Y;
    };
    require(hasSize(initial), "wrong initial size");
    const auto window = GetConsoleWindow();
    require(IsWindow(window) && !IsWindowVisible(window), "expected an invisible compatibility HWND");
    if (inherit) {
        require(info.dwCursorPosition.X == 6 && info.dwCursorPosition.Y == 3, "wrong inherited cursor");
    }
    print(L"READY\r\n");
    readLine(L"\u754c\u03a9\r\n");
    Handle interrupt(CreateEventW(nullptr, TRUE, FALSE, nullptr), CloseHandle);
    check(interrupt != nullptr, "CreateEventW");
    interrupted = interrupt.get();
    check(SetConsoleCtrlHandler(onControl, TRUE), "SetConsoleCtrlHandler");
    print(L"REPLY:\u65e5\u03bb\r\n");
    require(WaitForSingleObject(interrupted, timeout) == WAIT_OBJECT_0, "missing Ctrl+C");
    check(SetConsoleCtrlHandler(onControl, FALSE), "remove control handler");
    // Read back the host's cells via ConDrv, not a reconstruction of the
    // output pipe. No terminal emulator or renderer is attached to this PTY.
    const auto readCell = [&](SHORT x, SHORT y) {
        CHAR_INFO cell{};
        SMALL_RECT rect{x, y, x, y};
        check(ReadConsoleOutputW(out.get(), &cell, {1, 1}, {0, 0}, &rect), "ReadConsoleOutputW");
        require(rect.Left == x && rect.Top == y && rect.Right == x && rect.Bottom == y,
                "cell outside active viewport");
        return cell;
    };
    print(L"\x1b[2;4HOLD");
    require(readCell(3, 1).Char.UnicodeChar == L'O', "missing initial text");
    print(L"\x1b[2;4H\x1b[31mZ\x1b[0m\x1b[K");
    const auto updated = readCell(3, 1);
    require(updated.Char.UnicodeChar == L'Z' && (updated.Attributes & 0x0f) == FOREGROUND_RED,
            "VT overwrite or color missing");
    require(readCell(4, 1).Char.UnicodeChar == L' ', "erase did not update host cells");
    check(GetConsoleScreenBufferInfo(out.get(), &info), "read cursor");
    require(info.dwCursorPosition.X == 4 && info.dwCursorPosition.Y == 1, "wrong VT cursor position");
    print(L"\x1b[?1049h\x1b[2;4HALT_SCREEN");
    require(readCell(3, 1).Char.UnicodeChar == L'A', "missing alternate screen");
    print(L"\x1b[?1049l");
    require(readCell(3, 1).Char.UnicodeChar == L'Z', "main screen not restored");
    print(L"RESTORED\r\n");
    const auto deadline = GetTickCount64() + timeout;
    while (!hasSize(resized)) {
        require(GetTickCount64() < deadline, "resize not applied");
        Sleep(5);
    }
    for (int i = 0; i < 128; ++i) {
        print(L"scroll:0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\u754c\r\n");
    }
    require(hasSize(resized) && readCell(0, 0).Char.UnicodeChar == L's',
            "scrolled viewport did not replace the top row");
    print(L"DONE\r\n");
    readLine(L"q\r\n");
}

template<class T> static T load(HMODULE library, const char* name)
{
    const auto address = GetProcAddress(library, name);
    check(address != nullptr, name);
    return reinterpret_cast<T>(address);
}

struct Conpty {
    HMODULE library;
    decltype(&CreatePseudoConsole) create = load<decltype(create)>(library, "ConptyCreatePseudoConsole");
    decltype(&ResizePseudoConsole) resize = load<decltype(resize)>(library, "ConptyResizePseudoConsole");
    HRESULT (WINAPI* release)(HPCON) = load<decltype(release)>(library, "ConptyReleasePseudoConsole");
    decltype(&ClosePseudoConsole) close = load<decltype(close)>(library, "ConptyClosePseudoConsole");
};

static Handle attach(HPCON pty, bool inherit)
{
    wchar_t self[32768];
    const auto length = GetModuleFileNameW(nullptr, self, ARRAYSIZE(self));
    check(length && length < ARRAYSIZE(self), "GetModuleFileNameW");
    auto command = L"\"" + std::wstring(self) + (inherit ? L"\" --client-inherit" : L"\" --client");
    SIZE_T size = 0;
    InitializeProcThreadAttributeList(nullptr, 1, 0, &size);
    auto storage = std::make_unique<char[]>(size);
    STARTUPINFOEXW si{};
    si.StartupInfo.cb = sizeof(si);
    si.lpAttributeList = reinterpret_cast<PPROC_THREAD_ATTRIBUTE_LIST>(storage.get());
    check(InitializeProcThreadAttributeList(si.lpAttributeList, 1, 0, &size), "InitializeProcThreadAttributeList");
    const std::unique_ptr<std::remove_pointer_t<PPROC_THREAD_ATTRIBUTE_LIST>, decltype(&DeleteProcThreadAttributeList)>
        attrs(si.lpAttributeList, DeleteProcThreadAttributeList);
    check(UpdateProcThreadAttribute(attrs.get(), 0, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, pty,
                                    sizeof(pty), nullptr, nullptr), "UpdateProcThreadAttribute");
    PROCESS_INFORMATION pi{};
    check(CreateProcessW(self, command.data(), nullptr, nullptr, FALSE, EXTENDED_STARTUPINFO_PRESENT,
                         nullptr, nullptr, &si.StartupInfo, &pi), "CreateProcessW(client)");
    CloseHandle(pi.hThread);
    return Handle(pi.hProcess, CloseHandle);
}

static void waitForExit(HANDLE process, const char* name)
{
    if (WaitForSingleObject(process, timeout) != WAIT_OBJECT_0)
        throw std::runtime_error(std::string(name) + " exit timeout");
    DWORD code;
    check(GetExitCodeProcess(process, &code), "GetExitCodeProcess");
    if (code) throw std::runtime_error(std::string(name) + " exit code " + std::to_string(code));
}

static void sample(HANDLE host, const char* phase)
{
    PROCESS_MEMORY_COUNTERS_EX mem{};
    check(GetProcessMemoryInfo(host, reinterpret_cast<PROCESS_MEMORY_COUNTERS*>(&mem), sizeof(mem)),
          "GetProcessMemoryInfo");
    DWORD handles;
    check(GetProcessHandleCount(host, &handles), "GetProcessHandleCount");
    const auto pid = GetProcessId(host);
    Handle snapshot(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0), CloseHandle);
    check(snapshot.get() != INVALID_HANDLE_VALUE, "CreateToolhelp32Snapshot");
    PROCESSENTRY32W entry{};
    entry.dwSize = sizeof(entry);
    check(Process32FirstW(snapshot.get(), &entry), "Process32FirstW");
    while (entry.th32ProcessID != pid) check(Process32NextW(snapshot.get(), &entry), "Process32NextW(host)");
    std::printf("%s pid=%lu ws_bytes=%zu peak_ws_bytes=%zu private_bytes=%zu threads=%lu handles=%lu\n",
                phase, pid, mem.WorkingSetSize, mem.PeakWorkingSetSize, mem.PrivateUsage, entry.cntThreads, handles);
}

struct Pipe {
    Handle read{nullptr, CloseHandle}, write{nullptr, CloseHandle};
    Pipe()
    {
        HANDLE r, w;
        check(CreatePipe(&r, &w, nullptr, 0), "CreatePipe");
        read.reset(r);
        write.reset(w);
    }
    void send(std::string_view text) const
    {
        DWORD n;
        check(WriteFile(write.get(), text.data(), static_cast<DWORD>(text.size()), &n, nullptr), "WriteFile");
        require(n == text.size(), "short pipe write");
    }
};

// Only this thread reads. Peek first to keep a stalled host from blocking ReadFile.
static void expect(HANDLE pipe, std::string& pending, std::string_view marker)
{
    const auto deadline = GetTickCount64() + timeout;
    for (;;) {
        if (!marker.empty()) {
            const auto pos = pending.find(marker);
            if (pos != std::string::npos) {
                pending.erase(0, pos + marker.size());
                return;
            }
        }
        require(GetTickCount64() < deadline, "output timeout");
        DWORD available;
        if (!PeekNamedPipe(pipe, nullptr, 0, nullptr, &available, nullptr)) {
            check(GetLastError() == ERROR_BROKEN_PIPE, "PeekNamedPipe");
            require(marker.empty(), "unexpected output EOF");
            return;
        }
        if (!available) {
            Sleep(1);
            continue;
        }
        char bytes[8192];
        DWORD n;
        check(ReadFile(pipe, bytes, sizeof(bytes), &n, nullptr), "ReadFile");
        pending.append(bytes, n);
        require(pending.size() < 65536, "excessive output without marker");
    }
}

enum class Mode { normal, inheritCursor, closeActive };

static void probe(const Conpty& api, const fs::path& expected, Mode mode)
{
    const bool inherit = mode == Mode::inheritCursor;
    Pipe input, output;
    HPCON pty;
    success(api.create(initial, input.read.get(), output.write.get(), inherit ? PSEUDOCONSOLE_INHERIT_CURSOR : 0,
                       &pty), "ConptyCreatePseudoConsole");
    std::unique_ptr<void, decltype(api.close)> session(pty, api.close);
    input.read.reset();
    output.write.reset();

    // Pinned winconpty.h PseudoConsole ABI. The DLL owns all three handles until close.
    struct { HANDLE signal, reference, process; } abi;
    std::memcpy(&abi, pty, sizeof(abi));
    const auto host = abi.process;
    wchar_t image[32768];
    DWORD size = ARRAYSIZE(image);
    check(QueryFullProcessImageNameW(host, 0, image, &size), "QueryFullProcessImageNameW");
    require(fs::equivalent(image, expected), "ConPTY launched the wrong host");
    std::printf("inherit_cursor=%d pid=%lu image=%ls file_bytes=%llu\n", inherit, GetProcessId(host),
                image, fs::file_size(image));
    const auto process = attach(pty, inherit);
    success(api.release(pty), "ConptyReleasePseudoConsole");

    std::string pending;
    const auto receive = [&](std::string_view marker) {
        try {
            expect(output.read.get(), pending, marker);
        } catch (...) {
            for (char& c : pending) if (c < ' ' || c > '~') c = '.';
            const auto name = marker.empty() ? "EOF" : marker.front() == '\x1b' ? "VT handshake" : marker.data();
            std::fprintf(stderr, "waiting for %s; output tail: %.256s\n", name,
                         pending.c_str() + (pending.size() > 256 ? pending.size() - 256 : 0));
            throw;
        }
    };
    if (inherit) {
        receive("\x1b[6n");
        input.send("\x1b[4;7R");
    }
    receive("\x1b[c");
    input.send("\x1b[?61c");
    receive("READY");
    if (mode == Mode::closeActive) {
        HANDLE copy;
        check(DuplicateHandle(GetCurrentProcess(), host, GetCurrentProcess(), &copy,
                              0, FALSE, DUPLICATE_SAME_ACCESS), "DuplicateHandle");
        Handle closingHost(copy, CloseHandle);
        session.reset();
        receive({});
        require(WaitForSingleObject(process.get(), timeout) == WAIT_OBJECT_0, "client survived close");
        waitForExit(closingHost.get(), "host");
        std::puts("PASS close_active_session");
        return;
    }
    sample(host, "idle");
    input.send(u8"\u754c\u03a9\r");
    receive(u8"REPLY:\u65e5\u03bb");
    input.send("\x03");
    receive("\x1b[?1049h");
    receive("ALT_SCREEN");
    receive("\x1b[?1049l");
    receive("RESTORED");
    success(api.resize(pty, resized), "ConptyResizePseudoConsole");
    receive("scroll:0123456789");
    receive("DONE");
    sample(host, "after_output");
    input.send("q\r");
    receive({}); // Keep draining until the last client disconnects and the host closes stdout.
    waitForExit(process.get(), "client");
    waitForExit(host, "host");
    std::puts("PASS hidden_hwnd unicode ctrl_c cell_readback color erase cursor alternate_screen resize scroll clean_exit");
}

int wmain(int argc, wchar_t** argv)
{
    try {
        if (argc == 2 && (!wcscmp(argv[1], L"--client") || !wcscmp(argv[1], L"--client-inherit"))) {
            client(!wcscmp(argv[1], L"--client-inherit"));
            return 0;
        }
        std::setlocale(LC_ALL, ".UTF8");
        require(argc == 3, "usage: host-probe.exe <OpenConsole.exe> <conpty.dll>");
        const auto host = fs::absolute(argv[1]);
        const auto dll = fs::absolute(argv[2]);
        require(fs::equivalent(host, dll.parent_path() / L"OpenConsole.exe"),
                "OpenConsole.exe must be next to conpty.dll");
        const std::unique_ptr<std::remove_pointer_t<HMODULE>, decltype(&FreeLibrary)> lib(
            LoadLibraryExW(dll.c_str(), nullptr, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32),
            FreeLibrary);
        check(lib != nullptr, "LoadLibraryExW(conpty.dll)");
        const Conpty api{lib.get()};
        probe(api, host, Mode::normal);
        probe(api, host, Mode::inheritCursor);
        probe(api, host, Mode::closeActive);
        return 0;
    } catch (const std::exception& ex) {
        std::fprintf(stderr, "FAIL: %s\n", ex.what());
        return 1;
    }
}
