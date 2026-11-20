# LintDrive for desktop

The desktop app saves folders on your computer to your drive at
[drive.lintlabs.org](https://drive.lintlabs.org/), the way Google Drive's
"folders from your computer" does, and can mount a volume you host as a
folder. On macOS it needs no macFUSE or kernel extension.

## Install on a Mac

1. Open `LintDrive.dmg` and drag **LintDrive** to **Applications**.
2. Open LintDrive from Applications. Until the app is signed with a Developer ID
   (see [Signing](#signing-and-notarization)), macOS says it cannot check the app:
   open **System Settings > Privacy & Security** and click **Open Anyway**, once.
3. Click **Connect this computer**. Your browser opens the drive; sign in and
   approve the computer. The app shows the same code as the page.
4. Click **Add folder** and choose a folder, such as Documents. Add as many as you like.

The app remembers the session, so it opens on the folder list next time.

## What syncs, and how

- Each folder appears on the drive as a top-level folder with the same name,
  keeping its subfolders. Two local folders with the same name become
  `Notes` and `Notes (2)`.
- New and changed files are sent about 1.5 seconds after the folder goes
  quiet, and at most 10 seconds after a change while it stays busy. Files over
  64 MiB go straight to storage in parts (up to 10 GB on the hosted drive).
- Skipped: `.DS_Store` and other system files, `.git`, `.hg`, `.svn`,
  `node_modules`, `__pycache__`, `.venv`, and editor scratch files such as
  `*.swp`, `*~`, `~$*`, `.#*` and partial downloads. Symbolic links are not followed.
- **Deleting** a file on the computer keeps its drive copy. Turn on **Also delete
  from the drive when I delete here** for a folder to change that. Even then, a
  drive copy that someone changed elsewhere is kept.
- **Removing** a folder from the list stops syncing it. Its files stay on the drive.
- **Renaming** a file is a new file under the new name. The old name stays on the
  drive unless deletion is turned on.
- **Conflicts.** This computer's folder is the source for its drive folder: a local
  edit replaces the drive copy. The exception is a drive copy that changed since
  this computer last saved it, for example in the browser or from another
  computer. That copy is left alone and this computer's version is saved beside
  it as `name (from COMPUTER).ext`; later edits keep going to that copy and the
  folder shows the conflict. Changes made on the drive are not downloaded.
- **Restarts.** Every folder is compared with what was last saved when the app
  starts and every 15 minutes, so work interrupted by a quit, crash or sleep
  resumes. A file that was uploading starts again from the beginning.

The drive tells files apart by path and size. An edit elsewhere that keeps a
file's size exactly is not noticed as a conflict.

## Without a window

`lintdrive-sync` (inside the app at `LintDrive.app/Contents/MacOS/`) runs the
same sync and shares the app's settings. Run one of them at a time.

```sh
lintdrive-sync connect [PORTAL_URL] [DEVICE_NAME]
lintdrive-sync add ~/Documents
lintdrive-sync deletes ~/Documents on
lintdrive-sync run          # prints each folder's state as it changes
lintdrive-sync ls Documents # lists the drive folder
```

Settings live in `~/Library/Application Support/LintDrive` on macOS,
`~/.config/lintdrive` on Linux and `%APPDATA%\LintDrive` on Windows, or in
`LINTDRIVE_CONFIG_DIR`. `session.json` there is readable only by you.

## Portal routes used

Paired devices use `GET /api/files/{store}?prefix=&after=` to list a folder,
`PUT` and `DELETE /api/files/{store}/{path}` to replace or delete a file by
path, and `POST /api/uploads/{store}` with `"replace": true` for large files.
Paths are `/`-separated names of up to 255 bytes each, 1024 in all, with no
control characters or backslashes.

## Build the Mac app

On a Mac with Rust and Go 1.25 or later:

```sh
packaging/macos/build-dmg.sh            # writes target/macos/LintDrive.app and LintDrive.dmg
LINTDRIVE_JUICEFS=/path/to/lintdrive-juicefs packaging/macos/build-dmg.sh  # reuse a built server
```

### Signing and notarization

With no identity the script signs ad hoc, which runs on the Mac that built it
and needs **Open Anyway** elsewhere. To ship a download that opens normally:

1. Enroll in the Apple Developer Program and create a **Developer ID
   Application** certificate in Xcode or at developer.apple.com. Install it in
   the build Mac's login keychain. `security find-identity -v -p codesigning`
   should list it.
2. Create an app-specific password for the Apple ID, then save notary
   credentials once:
   `xcrun notarytool store-credentials lintdrive --apple-id YOU@EXAMPLE --team-id TEAMID`.
3. Build with both set:
   `LINTDRIVE_SIGN_IDENTITY="Developer ID Application: Lint Labs (TEAMID)" LINTDRIVE_NOTARY_PROFILE=lintdrive packaging/macos/build-dmg.sh`.
   The script signs each binary and the app with the hardened runtime, signs the
   disk image, submits it to Apple, waits, and staples the ticket.
4. Check: `spctl -a -vv -t install target/macos/LintDrive.dmg` reports
   `source=Notarized Developer ID`.
