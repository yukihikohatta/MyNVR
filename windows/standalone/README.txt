MyNVR for Windows
=================

This folder runs MyNVR, a network video recorder, natively on Windows. MyNVR is
a modified version of Frigate. The Frigate project does not support it, so
please do not report problems with it to the Frigate maintainers.


Starting and stopping
---------------------

Double-click MyNVR.exe. MyNVR starts in the background, without a window,
and shows a camera icon next to the clock. Windows may put a new icon behind
the arrow (^) there, drag it next to the clock to keep it in view. Click the
icon to open MyNVR in its own window, or right-click it for a menu that also
opens the log and stops MyNVR. Starting MyNVR.exe again while MyNVR runs
opens the window too.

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
MyNVRConsole.exe  Runs MyNVR in a console. "MyNVRConsole.exe stop" stops it.
app               MyNVR, its Windows runtime, ffmpeg, go2rtc, the detection
                  models and the web UI.
licenses          The licenses of the libraries in the programs and the web UI,
                  see Licenses below.
python            Python 3.13 and the Python packages that MyNVR uses.

MyNVR keeps its config, database, recordings, logs and certificate in
C:\ProgramData\MyNVR, outside this folder. To update, stop MyNVR and
replace this folder with the new one.

Keep this folder at a short path, such as C:\MyNVR. Some files of the Python
packages have long paths, and Windows limits paths to 260 characters unless
long paths are enabled.

app\windows\README.md describes the Windows port: configuration notes, network
ports, environment variables, certificates, and how to start MyNVR with
Windows. Where it runs "windows\mynvr\target\release\MyNVRConsole.exe", run
MyNVRConsole.exe instead.


Licenses
--------

MyNVR is a modified version of Frigate and is under the MIT license in
LICENSE.txt. "Frigate" and the Frigate logo are trademarks of Frigate, Inc.,
which does not make or endorse MyNVR. The source code of MyNVR is at
https://github.com/yukihikohatta/MyNVR.

The other software in this folder has its own licenses:

Python            python\LICENSE.txt
Python packages   The .dist-info folder of each package in
                  python\Lib\site-packages, or licenses\python-packages.txt for
                  those without a license text there.
ffmpeg            The GPL in app\windows\bin\ffmpeg\LICENSE.txt.
                  licenses\ffmpeg.txt says where its source code is.
go2rtc            licenses\go2rtc.txt, also for the libraries in it.
Detection models  licenses\models.txt
Web UI            licenses\web-ui.txt, for the libraries and the font in it.
MyNVR.exe and     licenses\rust-libraries.txt and
MyNVRConsole.exe  licenses\rust-standard-library.html, for the libraries in
                  them.
