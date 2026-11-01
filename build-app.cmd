@echo off
rem Double-click to build FerryMic (double-clicking build-app.ps1 only opens it in Notepad).
rem The window stays open at the end so the result can be read.
rem ASCII only: cmd reads batch files in the system code page.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0build-app.ps1"
echo.
pause
