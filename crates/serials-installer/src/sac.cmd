@echo off
rem Install the Special Administration Console (EMS and SAC) optional feature
rem from the offline packages on the tools media (add-capability ignores a
rem plain folder for features with satellites, so add the cabs as packages).
rem Needs an elevated prompt.
rem Run from the tools media with: sac    (for example: d: then sac)
set SRC=
for %%d in (D E F G H I J K L M N O P Q R S T U V W X Y Z) do if exist "%%d:\fod\Microsoft-Windows-EMS-SAC-Desktop-Tools-FoD-Package~31bf3856ad364e35~arm64~~.cab" set SRC=%%d:\fod
if "%SRC%"=="" (
  echo No fod folder found on any drive.
  goto :end
)
dism /online /add-package /packagepath:"%SRC%\Microsoft-Windows-EMS-SAC-Desktop-Tools-FoD-Package~31bf3856ad364e35~arm64~~.cab" /packagepath:"%SRC%\Microsoft-Windows-EMS-SAC-Desktop-Tools-FoD-Package~31bf3856ad364e35~arm64~en-us~.cab"
bcdedit /ems {current} on
bcdedit /set {default} recoveryenabled No
bcdedit /set {default} bootstatuspolicy IgnoreAllFailures
:end
if /i not "%1"=="nopause" pause
