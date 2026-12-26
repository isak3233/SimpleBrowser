@echo off
setlocal
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat" >nul || exit /b 1

echo Bygger simplebrowser (release)...
cargo build --release -p simplebrowser || exit /b 1

echo Bygger installationsprogrammet (release)...
cargo build --release -p simplebrowser-setup --bin SimpleBrowser-Setup --example pack || exit /b 1

set "ROOT=%~dp0.."
set "RELEASE=%ROOT%\target\release"
set "STUB=%RELEASE%\SimpleBrowser-Setup.stub.exe"
set "OUT=%RELEASE%\SimpleBrowser-Setup.exe"
set "APP_EXE=%RELEASE%\simplebrowser.exe"
set "MPV_DLL=%ROOT%\third_party\mpv\libmpv-2.dll"

if not exist "%APP_EXE%" (
    echo Saknar %APP_EXE%
    exit /b 1
)
if not exist "%MPV_DLL%" (
    echo Saknar %MPV_DLL% - kor scripts\fetch-mpv.ps1 forst.
    exit /b 1
)

copy /y "%OUT%" "%STUB%" >nul || exit /b 1

echo Packar SimpleBrowser-Setup.exe...
"%RELEASE%\examples\pack.exe" "%STUB%" "%OUT%" "%APP_EXE%" "%MPV_DLL%" || (
    del /f /q "%STUB%" >nul 2>&1
    exit /b 1
)
del /f /q "%STUB%" >nul 2>&1

echo Klart: %OUT%
endlocal
