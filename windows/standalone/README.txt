MyNVR for Windows
===================

This folder runs MyNVR, the network video recorder, natively on Windows. It
is an unofficial build of a Windows port of MyNVR. The MyNVR project does
not support it, so please do not report problems with it to the MyNVR
maintainers.


Starting and stopping
---------------------

Double-click MyNVR.exe. MyNVR starts in the background, without a window,
and shows a camera icon next to the clock. Windows may put a new icon behind
the arrow (^) there, drag it next to the clock to keep it in view. Click the
icon to open MyNVR in the browser, or right-click it for a menu that also
opens the log and stops MyNVR. Starting MyNVR.exe again while MyNVR runs
opens it in the browser too.

The web UI is at https://localhost:8971, and on port 8971 of this computer from
other devices once Windows Firewall allows it. The certificate is self-signed,
so browsers warn about it until it is replaced.

On the first start MyNVR creates the admin user and prints its password in
the log, which "Open the log" in the menu of the icon shows. Sign in with it,
then add cameras in the UI or in C:\ProgramData\MyNVR\config\config.yml.

To stop MyNVR, right-click the icon and choose "Stop MyNVR". MyNVR
finishes the recordings it is writing before it exits, which takes a few
seconds, and the icon goes away once it has. When Windows signs out, restarts
or shuts down, the icon asks MyNVR to stop and waits up to 30 seconds for it,
but Windows may end MyNVR before it has finished.

MyNVRConsole.exe runs MyNVR with its log in a console window instead of the
icon, and closing that window stops MyNVR. It also runs commands at a prompt,
such as "MyNVRConsole.exe stop", which stops a running MyNVR.


What is where
-------------

MyNVR.exe         Runs MyNVR in the background with an icon next to the
                    clock.
MyNVRConsole.exe  Runs "python -m frigate_win" with the Python in this folder
                    and passes its arguments on.
app                 MyNVR, its Windows runtime, ffmpeg, go2rtc, the detection
                    models and the web UI.
python              Python 3.13 and the Python packages that MyNVR uses.

MyNVR keeps its config, database, recordings, logs and certificate in
C:\ProgramData\MyNVR, outside this folder. To update, stop MyNVR and
replace this folder with the new one.

Keep this folder at a short path, such as C:\MyNVR. Some files of the Python
packages have long paths, and Windows limits paths to 260 characters unless
long paths are enabled.

app\windows\README.md describes the Windows port: configuration notes, network
ports, environment variables, certificates, and how to start MyNVR with
Windows. Where it runs ".venv\Scripts\python.exe -m frigate_win", run
MyNVRConsole.exe instead.


Licenses
--------

MyNVR is under the MIT license in LICENSE.txt. "MyNVR" and the MyNVR logo
are trademarks of MyNVR, Inc. Python is under the license in
python\LICENSE.txt, ffmpeg under the GPL in app\windows\bin\ffmpeg\LICENSE.txt,
go2rtc under the MIT license, and each Python package under the license in its
.dist-info folder in python\Lib\site-packages. MyNVR.exe and
MyNVRConsole.exe are script launchers of distlib, under the license in
python\Lib\site-packages\pip\_vendor\distlib\LICENSE.txt.
