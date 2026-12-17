@echo off
call C:\esp\esp-idf-v5.5.1\export.bat
cd /d D:\Projects\cpp\embed-dev\bar-tech\bar-face
set PATH=D:\Projects\cpp\embed-dev\bar-tech\bar-face\tools;%PATH%
idf.py reconfigure
if errorlevel 1 exit /b 1
idf.py build
if errorlevel 1 exit /b 1
idf.py -p COM13 flash
exit /b %ERRORLEVEL%
