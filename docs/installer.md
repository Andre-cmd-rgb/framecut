# Windows installation

How Framecut gets onto a Windows machine, and how to build, sign and test that. The code is
`crates/fc-installer`; packaging is `scripts/package.ps1`.

## What users get

`dist/Framecut-Setup-windows-x64.exe`: one file. Running it installs Framecut for the current
user, without administrator rights, into `%LOCALAPPDATA%\Programs\Framecut`:

```text
Framecut.exe          launcher: checks app\ against manifest.txt, then starts the app
app\framecut.exe      the app (static C runtime) and the FFmpeg DLLs it imports
licenses\             our notice; FFmpeg's LGPLv3 and GPLv3, source and libraries; font licenses;
                      Rust crate and standard library notices
uninstall.exe         the setup without program files
setup\                a copy of the full setup, so Repair works offline
build.txt             version, commit, toolchain, system DLLs each module imports
manifest.txt          every file's size and SHA-256
```

Setup also registers, all under `HKEY_CURRENT_USER` and the user's Start menu:

- a Start menu shortcut to `Framecut.exe` (application user model ID `Framecut.Framecut`),
- the `.framecut` file type (ProgID `Framecut.Project`, opens with `Framecut.exe "%1"`). If
  another program that is still installed already owns `.framecut`, setup leaves it the
  default and only adds Framecut to Open with;
- an Add/Remove Programs entry: Uninstall, and Modify (Repair or Uninstall).

Projects, settings, autosaves and caches live in `%APPDATA%\Framecut` and
`%LOCALAPPDATA%\Framecut`, never in the program folder, so neither updating nor uninstalling
touches them. Setup refuses to install inside those folders, on a network path (also a mapped
drive), in the Windows folder, directly in one of the user's own folders or Windows' program
folders (the profile, Desktop, Documents, Downloads, `%LOCALAPPDATA%`, Program Files…: a
folder inside one is fine), in a folder that already holds files that aren't Framecut's, or
where any installed file's path would exceed 259 characters (Windows can't start programs from
longer paths, whatever the long-path setting). Folders are compared as Windows reaches them
(8.3 short names and junctions resolved).

`dist/Framecut-windows-x64.zip` holds the same folder for people who prefer no installer; the
launcher works the same there (without Repair).

## How it behaves

**Install, update, repair, downgrade.** Running a setup compares its version with the
installed one: install, update (`Update Framecut 0.1.0 to 0.2.0`), repair (same version, or
Uninstall), or a warned downgrade. Files are unpacked into `.setup-new`, checked against their
SHA-256, then swapped in file by file, each replaced file moving to `.setup-old`; if any step
fails, every move is undone, so the folder holds the old version or the new one, never a mix.
(Should undoing itself fail, say because antivirus software holds a file, setup says so,
keeps the replaced files in `.setup-old` and asks to run it again, which repairs.) The manifest
is replaced last, in one step: when the power fails or someone ends setup halfway, the next run
of any setup, or the uninstaller, still knows every file either version put there. Files that
already match are left alone (a repair of an intact installation writes nothing; an update
rewrites only what changed). Files of the old version the new one lacks are removed. Setup asks
to close Framecut first and retries. Only one setup or uninstaller works at a time; a second one
asks to finish the first.

Each user has one installation; `--dir` with another folder is refused while it is there. One
that is out of reach holds nothing up: when its drive isn't connected, setup says so and installs
in the default folder (or `--dir`), and `--dir` also works when its folder was deleted. The
installation left on the drive can still be uninstalled from its own folder later.

**What setup never touches.** It replaces or removes only files the installation's
`manifest.txt` lists (plus the manifest and the cached setup), checked before anything is
written: when an update would put a file where a file it didn't install is, it stops and
changes nothing. Without a readable manifest it uses a folder only if it is empty or holds
nothing but files identical to the ones it installs (what an interrupted run left). It never
follows a symbolic link or junction inside the installation: a file reached through one is
neither replaced nor removed. Of whole folders it removes only its own `.setup-new`,
`.setup-old` and `.setup-old-<n>`, and folders it emptied.

**Uninstall** removes exactly the files `manifest.txt` names, the cached setup, the
registrations that still point at this installation, and folders that became empty. It acts
only on an installation: the folder must hold a readable `manifest.txt` or be the registered
one (`--dir` naming any other folder changes nothing). The running `uninstall.exe` renames
itself into `%TEMP%` (a running program can be renamed but not deleted) and the next setup run
deletes it. When `%TEMP%` is on another drive than the installation, it goes next to the
installation folder instead (`.Framecut-uninstall-<n>.tmp`), and only setup runs for the
default folder clean that place up.

**Launcher.** `Framecut.exe` checks that every file in `app\` exists with the size the
manifest records (a few metadata reads, no hashing), starts `app\framecut.exe` with the same
arguments and without a console window, and exits. Problems get a dialog instead of Windows'
loader error:

- *missing files* (say, quarantined by antivirus): names them, offers Repair;
- *changed files* (a different FFmpeg build): names them, offers Repair or Start anyway (the
  LGPL lets users run their own build of the libraries);
- *Windows refused to load the app* within ten seconds (a DLL or entry point missing, a damaged
  image): walks the import tables to name the missing DLL and what needs it, offers Repair.
  The launcher sets `SEM_FAILCRITICALERRORS`, which the app inherits, so Windows' own message
  box doesn't come first.
- *the app stopped right after starting* (an error exit within those ten seconds, say a
  panic): says so, with the exit code, instead of nothing happening.
  Except with exit code 70: the app couldn't open its window and has said so itself.

Repair runs `uninstall.exe --repair --dir <this installation>`, which restores files from
`setup\Framecut-Setup.exe`.

The check is a diagnosis, not a security boundary: whoever can change files in the user's
installation folder runs code as that user anyway. What matters is that the app never picks up
a different FFmpeg: `app\framecut.exe` is linked with `/DEPENDENTLOADFLAG:0xA00` (in package
builds, `FRAMECUT_PACKAGE=1`), so Windows resolves its imports only in `app\` and System32,
never the current folder or `PATH`; a DLL missing from `app\` stops the start with the
explained loader error. The launcher and the setup use `0x800` (System32 only), so a DLL
planted next to a downloaded setup isn't loaded. `package.ps1` checks all three flags.

## Command line

```text
Framecut-Setup-windows-x64.exe [--quiet] [--dir <folder>] [--log <file>] [--allow-downgrade]
uninstall.exe --uninstall | --repair | --maintain | --verify [--quiet] [--log <file>]
```

`--quiet` (or `/S`) shows no dialogs; the exit code tells the result (`fc_installer::exit`:
0 done, 3 cancelled, 4 Framecut or another setup is running, 5 a newer version is installed,
6 damaged files found by `--verify`, 7 incomplete, 8 unusable folder). For the setup, `--dir`
chooses the folder of a new installation; for `uninstall.exe` it names the installation to act on, which
must hold a readable `manifest.txt` or be the registered one (else exit 1, nothing changed).
For support: `uninstall.exe --verify` checks every file's SHA-256.

The launcher reads two variables for tests: `FRAMECUT_LAUNCHER_REPORT=<file>` writes the
outcome there instead of showing dialogs (exit codes in `fc_installer::launcher_exit`),
`FRAMECUT_LAUNCHER_CHECK_ONLY=1` checks without starting the app.

## Building

```text
powershell -ExecutionPolicy Bypass -File scripts/package.ps1
```

It builds `fc-app` and `fc-installer` with the static C runtime and exactly `Cargo.lock`'s
crates (`target/package`), checks that each executable has its application manifest and version
information, lays out `dist/Framecut/`, checks each executable's DependentLoadFlags (see
Launcher), and copies the FFmpeg DLLs the app imports. It fails if those aren't exactly the
five it lists, if they aren't the pinned version or have GPL or nonfree parts, or if any module
imports, directly or delay-loaded, a DLL that is neither packaged nor in System32, or that
comes with a Visual C++ redistributable, a GPU driver or an old DirectX runtime rather than with
every Windows. Then it writes the licenses and notices (FFmpeg's from
[`third_party/`](../third_party/README.md), the crates' with `framecut-pack notices`, which
reads `cargo metadata`) and `build.txt`, checks that nothing else got in, writes the manifest,
zips the folder, appends the folder to `framecut-setup.exe` (`framecut-pack setup`) and checks
the result (`framecut-pack verify`). Not for users: `dist/Framecut-symbols-windows-x64.zip`
(debug symbols of these executables, for reading crash reports) and `dist/test-tools`, also
zipped (`framecut-pack.exe`, the bare setup and a test movie, for the installer test). It runs
unattended, so it runs on a GitHub Windows runner (`scripts/remote.sh --artifact package`) and
the tests use the downloaded package. The setup's program files are zlib streams appended
after the executable's image (`payload.rs`); Authenticode signing covers them.

No outside tools: no MSI, WiX or NSIS. The installer is three small Rust programs using
crates already in the tree (`windows-sys`, `flate2`, `sha2`, `serde_json`, `embed-resource`).
An MSI would add a toolchain for features Framecut doesn't need (per-machine installs,
patches, group-policy deployment) while still needing custom code for the launcher's checks.

## Signing (owner)

Unsigned setups work, but SmartScreen warns about them ("Windows protected your PC", More info,
Run anyway) until the file has a reputation. To sign, get a code-signing certificate
(an OV or EV certificate from a certificate authority, or Azure Trusted Signing), install the
Windows SDK's signing tools, and set before packaging:

```text
FRAMECUT_SIGN_PFX=C:\path\to\certificate.pfx    and FRAMECUT_SIGN_PASSWORD=...
or FRAMECUT_SIGN_THUMBPRINT=<SHA-1 of a certificate in the user's store>
FRAMECUT_SIGN_TIMESTAMP=<RFC 3161 server>          (optional; default DigiCert's)
```

`package.ps1` then signs `Framecut.exe`, `uninstall.exe` and `app\framecut.exe` before writing
the manifest, and the setup after appending its program files, and verifies each signature.
Never sign the setup before `framecut-pack setup`: the packer strips any signature from the
stub and the result needs a fresh one.

## Testing

**On GitHub, for every pull request and `main`** (`.github/workflows/package.yml`): one job
builds the package, a second one on a fresh machine without Rust, LLVM or FFmpeg downloads only
that package and runs the two scripts below, first headless in a Unicode folder, then as a user
installs it (default folder, the app started, its real settings and data folders). The run's
artifacts hold the package (`framecut-package`), its debug symbols and the test's logs and
screenshots (`package-test`). That machine is Windows Server with an administrator account, the
Visual C++ runtime in System32 and no graphics card or sound; what needs a real Windows 10 or 11
is under *Still manual*.

`scripts/installer-test.ps1` runs the whole cycle against `dist/` and writes PASS/FAIL lines:
install to a Unicode folder, the registrations, the files, versions and licenses installed, the
launcher's check, a missing DLL, a wrong DLL, an unloadable app (the loader's error, explained), repair from `uninstall.exe` and from
the setup, a running Framecut blocking setup, an update that changes, removes and adds files
while keeping a user's file, downgrade refusal and `--allow-downgrade`, uninstall (user data
folders unchanged), and the 259/260-character path limit; and what setup must never touch: a
folder holding other files, `--dir` naming a folder that isn't an installation, someone's file
where an update puts a new one, files behind a junction inside the installation (repair and
uninstall), another program's `.framecut` file type, and a missing DLL that is on `PATH` and
in the current folder (the app must still refuse to load). It removes everything it
registered, also on failure, and refuses to run if Framecut is installed for the user.

```text
scripts/screen.sh powershell -ExecutionPolicy Bypass -File scripts/installer-test.ps1 -Work <scratch> [-Dist <dist>] [-LaunchApp [-Shots <folder>]]
```

`-Dist` defaults to the repository's `dist`; point it at a downloaded package instead
(`scripts/remote.sh --artifact package`, which holds the setup and the zips: the test unpacks
them). Nothing is compiled.

`-LaunchApp` also runs `scripts/app-smoke.ps1` on the installation. It starts the app through
the launcher, opens a project that uses a short movie by double click (accented and Chinese
names, then a path of 250 characters) and one with a path beyond 260 characters from the command
line. Each time it checks that the log names the viewer's graphics adapter, the window shows the
interface and the movie's picture (screenshots are saved), exactly the installation's FFmpeg DLLs
are loaded, no `ffmpeg.exe` or `ffprobe.exe` starts, and closing the window ends with exit code 0,
a log without Framecut errors and no crash marker. It needs nothing from the app but its log.
Settings and logs go to the scratch folder (`FRAMECUT_DATA_DIR`), except with `-DefaultDir`, which
is for machines that are thrown away.

`scripts/startup-stress.ps1` looks for crashes that only happen now and then while the app starts.
It starts the installed app many times (30 in CI, the last 8 under Windows' full page heap),
closes each a few seconds after its first decoded frame, prints every exit code, and fails on one other
than 0, a start that hangs, a crash dump or an error Windows reported for `framecut.exe`. Its
header says how to run it on a computer with a graphics card and a real project.

**Clean machine.** `scripts/sandbox-test.ps1` runs the same test in Windows Sandbox (a clean,
offline Windows; default install folder; the app launched) and copies the log and the
screenshots to `target\sandbox\out`. Windows Sandbox must be enabled once by an administrator, then reboot.
Without `-Dist` it takes the repository's `dist`, which exists only where the package was built:

```text
Enable-WindowsOptionalFeature -Online -FeatureName Containers-DisposableClientVM -All
scripts/remote.sh --artifact package
scripts/screen.sh powershell -ExecutionPolicy Bypass -File scripts/sandbox-test.ps1 -Dist target/remote-artifacts/package-<id>
```

Still manual: the dialogs themselves (install, update, repair, the launcher's messages), an
unsupported GPU, no audio device, mixed DPI, and a second physical machine.

## Releasing

The workflow **Release** (`.github/workflows/release.yml`; Actions > Release > Run workflow, or
push a tag `v<version>` matching `Cargo.toml`) builds the package, runs the tests above on a
fresh machine and puts the tested setup and zip, the debug symbols, `SHA256SUMS.txt` and
generated notes on a **draft** GitHub release. It never publishes: read the notes, try the setup,
then press Publish. It stops before building if that version already has a release or draft, or if
FFmpeg's source and build aren't where the package's `FFmpeg-SOURCE.txt` says (run **Mirror
FFmpeg** once per pin, see [`third_party/README.md`](../third_party/README.md)). Its packages
aren't signed: the runner has no certificate.
