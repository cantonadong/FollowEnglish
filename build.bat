@echo off
setlocal
cd /d "%~dp0"

echo [1/2] Building frontend...
pushd frontend
call npm.cmd run build
if errorlevel 1 (
  popd
  goto :error
)
popd

echo [2/2] Building FollowEnglish.exe...
cargo build --release
if errorlevel 1 goto :error
copy /y "target\release\FollowEnglish.exe" "FollowEnglish.exe" >nul
if errorlevel 1 (
  echo FollowEnglish.exe could not be replaced. Quit it from the tray icon and try again.
  goto :error
)

echo.
echo EXE created successfully:
echo %~dp0FollowEnglish.exe
exit /b 0

:error
echo.
echo Failed to build FollowEnglish.exe.
exit /b 1