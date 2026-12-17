@echo off
call C:\esp\esp-idf-v5.5.1\export.bat
cd /d D:\Projects\cpp\embed-dev\bar-tech\bar-face
set PATH=D:\Projects\cpp\embed-dev\bar-tech\bar-face\tools;%PATH%
idf.py build
exit /b %ERRORLEVEL%
