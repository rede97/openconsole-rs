// Adapted from Microsoft Terminal's Win32 ConsoleInputThread.cpp and windowio.cpp.
// Copyright (c) Microsoft Corporation. Licensed under the MIT license.

#include "interactivity/win32/precomp.h"

#include "host/handle.h"
#include "host/init.hpp"
#include "interactivity/inc/ServiceLocator.hpp"
#include "interactivity/win32/ConsoleInputThread.hpp"

using Microsoft::Console::Interactivity::ServiceLocator;
using Microsoft::Console::Interactivity::Win32::ConsoleInputThread;

namespace
{
    NTSTATUS InitializePseudoWindow(Globals& globals) noexcept
    try
    {
        InitEnvironmentVariables();

        LockConsole();
        const auto unlock = wil::scope_exit([] { UnlockConsole(); });
        auto& console = globals.getConsoleInformation();

        // Create the HWND on its pump thread, honoring any owner already sent
        // over the signal pipe before VtIo connects the first client.
        if (console.IsInVtIoMode())
        {
            console.GetVtIo()->CreatePseudoWindow();
        }
        const auto hwnd = ServiceLocator::LocatePseudoWindow();
        if (!hwnd)
        {
            return STATUS_UNSUCCESSFUL;
        }

        // The first client is marked as root before ConsoleAllocateConsole.
        // This win32k identity is separate from the terminal's owning HWND.
        const auto root = console.ProcessHandleList.GetRootProcess();
        FAIL_FAST_IF_NULL(root);
        ServiceLocator::LocateConsoleControl()->SetWindowOwner(hwnd, root->dwProcessId, root->dwThreadId);
        return STATUS_SUCCESS;
    }
    NT_CATCH_RETURN()

    DWORD WINAPI PumpPseudoWindow(void*)
    {
        auto& globals = ServiceLocator::LocateGlobals();
        const auto status = InitializePseudoWindow(globals);
        globals.ntstatusConsoleInputInitStatus = status;
        globals.hConsoleInputInitEvent.SetEvent();
        if (FAILED_NTSTATUS(status))
        {
            return static_cast<DWORD>(status);
        }

        // Keyboard input comes from VT, not this window. Its owner still needs
        // synchronous messages (including DPI changes) to be serviced.
        MSG msg;
        while (const auto result = GetMessageW(&msg, nullptr, 0, 0))
        {
            if (result == -1)
            {
                return GetLastError();
            }
            DispatchMessageW(&msg);
        }
        return 0;
    }
}

HANDLE ConsoleInputThread::Start()
{
    // ConsoleAllocateConsole closes the handle once initialization completes.
    _hThread = CreateThread(nullptr, 0, PumpPseudoWindow, nullptr, 0, &_dwThreadId);
    return _hThread;
}
