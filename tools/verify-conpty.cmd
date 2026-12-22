@echo off
setlocal
set "VSROOT="
if "%~1"=="x64" set "TOOLS=x86.x64"
if "%~1"=="arm64" set "TOOLS=ARM64"
for /f "usebackq delims=" %%i in (`"%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.%TOOLS% -property installationPath`) do set "VSROOT=%%i"
if not defined VSROOT exit /b 1
call "%VSROOT%\Common7\Tools\VsDevCmd.bat" -no_logo -arch=%~1 || exit /b 1

rem Microsoft Corporation leaf certificate on this exact ConPTY release.
signtool.exe verify /pa /v /tw /sha1 AB172913A2960A224809EE8A0C371CD47A079B72 target\package\conpty.dll || exit /b 1
cl.exe /nologo /std:c++17 /EHsc /W4 /O2 /Fotarget\host-probe.obj /Fetarget\host-probe.exe tools\host-probe.cpp || exit /b 1
target\host-probe.exe target\package\OpenConsole.exe target\package\conpty.dll || exit /b 1
