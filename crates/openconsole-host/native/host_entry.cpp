// Adapted from Microsoft Terminal's host/exe/exemain.cpp.
// Copyright (c) Microsoft Corporation. Licensed under the MIT license.
#include "host/precomp.h"
#include "host/ConsoleArguments.hpp"
#include "interactivity/inc/ServiceLocator.hpp"
#include "server/Entrypoints.h"
#include "inc/conint.h"
#include "session.h"

// Globals owns an empty TSF handle. No TSF implementation can be created or
// linked in the headless host; keyboard composition belongs to the client.
Microsoft::Console::TSF::Handle::~Handle() = default;

extern "C" HRESULT start_headless_console(const wchar_t* command, HANDLE input, HANDLE output, int firstConsoleArg, bool historyEnabled) noexcept
try
{
    reconsole::firstConsoleArg = firstConsoleArg;
    reconsole::persistent = firstConsoleArg > 1;
    reconsole::historyEnabled = reconsole::persistent && historyEnabled;
    ConsoleArguments args{ command, input, output };
    RETURN_IF_FAILED(args.ParseCommandline());
    RETURN_HR_IF(E_INVALIDARG, !args.IsHeadless() || args.ShouldRunAsComServer() || args.GetForceV1());
    if (reconsole::persistent)
    {
        RETURN_HR_IF(E_INVALIDARG, !args.ShouldCreateServerHandle() || args.HasSignalHandle() ||
                     args.GetInheritCursor() || args.GetClientCommandline().empty() ||
                     args.GetWidth() < 2 || args.GetWidth() > 500 || args.GetHeight() < 2 || args.GetHeight() > 300);
    }

    TraceLoggingRegister(g_hConhostV2EventTraceProvider);
    wil::SetResultLoggingCallback(&Tracing::TraceFailure);
    Microsoft::Console::Interactivity::ServiceLocator::LocateGlobals().hInstance = GetModuleHandleW(nullptr);

    if (args.ShouldCreateServerHandle())
    {
        return Entrypoints::StartConsoleForCmdLine(args.GetClientCommandline().c_str(), &args);
    }

    // Only a console device is a legal inherited ConDrv server endpoint.
    const auto server = args.GetServerHandle();
    FILE_FS_DEVICE_INFORMATION info{};
    IO_STATUS_BLOCK io{};
    RETURN_IF_NTSTATUS_FAILED(NtQueryVolumeInformationFile(server, &io, &info, sizeof(info), FileFsDeviceInformation));
    RETURN_HR_IF(E_INVALIDARG, info.DeviceType != FILE_DEVICE_CONSOLE);
    return Entrypoints::StartConsoleForServerHandle(server, &args);
}
CATCH_RETURN()
