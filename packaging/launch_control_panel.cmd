@echo off
setlocal DisableDelayedExpansion
rem The complete Python/Tk manager is the only desktop GUI on Windows.
if not "%~2"=="" goto usage
if "%~1"=="" goto classic
if /i "%~1"=="--classic" goto classic
:usage
echo Usage: %~nx0 [--classic]
echo The experimental Rust desktop GUI has been retired.
exit /b 2

:classic
rem Prefer a working Python Install Manager / launcher, not a Store alias.
where py.exe >nul 2>nul
if errorlevel 1 goto python
py -3 -B "%~dp0control_panel.py" --detach-window
if not errorlevel 1 exit /b 0
:python
python -B "%~dp0control_panel.py" --detach-window
if not errorlevel 1 exit /b 0
:pythonw
where pythonw.exe >nul 2>nul
if errorlevel 1 goto missing
start "" /wait pythonw.exe -B -c "import tkinter"
if errorlevel 1 goto missing
start "" pythonw.exe -B "%~dp0control_panel.py"
exit /b
:missing
echo A working Python 3 installation with Tk was not found.
if not exist "%LOCALAPPDATA%\Microsoft\WindowsApps\winget.exe" goto manual
echo Optional: install Python 3.13 from the WinGet community source.
"%SystemRoot%\System32\choice.exe" /C YN /N /M "Install Python using WinGet? [Y/N] "
if not errorlevel 1 goto manual
if errorlevel 2 goto manual
"%LOCALAPPDATA%\Microsoft\WindowsApps\winget.exe" install --id Python.Python.3.13 --exact --source winget --no-upgrade --scope user
if errorlevel 1 goto manual
echo WinGet finished. Open a fresh terminal and rerun this launcher to verify Tk.
pause
exit /b 0
:manual
echo Install or repair Python from python.org or WinGet, then rerun this launcher.
pause
exit /b 1
