# Coucou — Production Build & Release Guide

Authoritative step-by-step build reference for **Coucou Desktop (`windows/`, v0.8.4)**, **Coucou Brain (`brain/`, v0.16.2)**, and **Coucou Mobile (`android/`, v0.7.0 / versionCode 9)**.

> [!IMPORTANT]
> **Build From `D:\Madhan Kumar\Web Development Projects\coucou`**  
> The legacy worktree `D:\Madhan Kumar\coucou-worktrees\upstream-sync-20261206` (`personal/integrated`) no longer exists. Run all build, test, and install commands from the active repository folder `D:\Madhan Kumar\Web Development Projects\coucou` on your active feature/integration branch (`feat/android-premium-mobile-experience`, stacked on `fix/whatsapp-device-lifecycle` → `integration/upstream-android-0.7.0-windows-0.8.4` → `main`).

---

## Table of Contents
1. [Toolchain & Prerequisites](#1-toolchain--prerequisites)
2. [Workspace Layout & Golden Rule](#2-workspace-layout--golden-rule)
3. [Part I — Windows Desktop Build & Install (v0.8.4)](#3-part-i--windows-desktop-build--install-v084)
4. [Part II — Mobile Android Build & Install (v0.7.0 / versionCode 9)](#4-part-ii--mobile-android-build--install-v070--versioncode-9)
5. [Full Verification & Upstream Sync Commands](#5-full-verification--upstream-sync-commands)
6. [One-Shot Combined Build & Verify Script](#6-one-shot-combined-build--verify-script)
7. [Build Output Reference](#7-build-output-reference)
8. [Troubleshooting](#8-troubleshooting)

---

## 1. Toolchain & Prerequisites

Verify installed tools before building:

| Component | Target | Version / Requirement | Verification Command |
| :--- | :--- | :--- | :--- |
| **Node.js & npm** | Windows UI, Sidecars & Android i18n | Node 24+ & npm | `node -v; npm -v` |
| **pnpm** *(recommended)* | Windows Desktop pack | Installed via `%LOCALAPPDATA%\pnpm` | `pnpm -v` |
| **Rust & Cargo** | Windows Desktop & Hook | Stable (`x86_64-pc-windows-msvc`) | `cargo --version` |
| **MSVC Build Tools** | Windows Native / C++ | Visual Studio **Desktop development with C++** *(auto-loaded by `windows/scripts/build-step.mjs` for VS `18`, `2022`, `2019`, `2017`)* | Included with VS Build Tools |
| **WebView2 Runtime** | Windows UI Shell | Pre-installed on Windows 10/11 | Auto-bootstrapped in setup |
| **JDK 17** | Mobile Android (`compileSdk = 35`) | Microsoft OpenJDK 17 (`$env:USERPROFILE\.gradle\jdks\ms-jdk-17`) | `& "$env:USERPROFILE\.gradle\jdks\ms-jdk-17\bin\java.exe" -version` |
| **Android SDK & ADB** | Mobile Android | `android-35`, `buildToolsVersion = "35.0.0"`, `minSdk = 30`, `targetSdk = 35` (`D:\Madhan Kumar\Web Development Projects\coucou\android\.sdk`) | `& "D:\Madhan Kumar\Web Development Projects\coucou\android\.sdk\platform-tools\adb.exe" devices -l` |
| **Ollama** *(optional)* | Local AI voice/agent benchmark | `coucou-qwen3-8b-agent-v1:latest` / `qwen3:8b` | `ollama list` |

---

## 2. Workspace Layout & Golden Rule

```text
D:\Madhan Kumar\Web Development Projects\coucou\   (Desktop v0.8.4, Brain v0.16.2, Android v0.7.0 / code 9)
├── brain\                            # coucou-brain memory & agent service (v0.16.2)
├── android\                          # Coucou Mobile (Kotlin, Jetpack Compose, Material 3)
│   ├── local.properties              # Escaped Windows path: sdk.dir=D\:/Madhan Kumar/Web Development Projects/coucou/android/.sdk
│   ├── gradlew.bat
│   ├── scripts\gen-strings.mjs       # I18n string generator & sync checker (693 strings, 6 plurals, 16 translations)
│   └── app\build\outputs\apk\        # Built debug & release APKs (v0.7.0 / versionCode 9)
└── windows\                          # Coucou Desktop (Tauri v2, TypeScript, Vite, Rust)
    ├── Cargo.toml                    # Workspace version 0.8.4 (src-tauri + hook)
    ├── hook\                         # Native hook relay (coucou-hook.exe)
    ├── sidecars\coucou-browser-mcp   # Node Playwright CDP sidecar
    ├── scripts\build-step.mjs        # Windows PATH / Cargo / MSVC vcvars64 / pnpm env-safe wrapper
    ├── scripts\pack.mjs              # Stages final .exe / .msi installers
    ├── target\release\               # Standalone coucou.exe & coucou-hook.exe
    └── release\                      # Final packaged Windows v0.8.4 installers
```

> **Golden Rule:** Keep `Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"` at the top of build/install scripts, and check `git branch --show-current` so you know whether you are building the active feature branch (`feat/android-premium-mobile-experience`), `fix/whatsapp-device-lifecycle`, `integration/upstream-android-0.7.0-windows-0.8.4`, or legacy `main` (`a8009e57`).

---

## 3. Part I — Windows Desktop Build & Install (v0.8.4)

### Step 1: Close Any Running Coucou Instances
Windows locks binaries if `coucou.exe` or `coucou-hook.exe` is active:

```powershell
Stop-Process -Name "coucou*" -Force -ErrorAction SilentlyContinue
```

### Step 2: Install Dependencies *(Fresh Clone Only)*
If `windows/node_modules` or sidecar dependencies are missing:

```powershell
Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"
npm --prefix windows ci
npm --prefix windows/sidecars/coucou-browser-mcp ci
```

*(Note: Python `.venv` / `pip install` is **not** required for Desktop builds or Browser/UIA automation.)*

### Step 3: Typecheck & Bundle Production Frontend *(Optional Standalone Check)*
Compiles TypeScript (`tsc --noEmit`) and builds optimized Vite assets into `windows/dist/`:

```powershell
Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"
npm --prefix windows run build
```

### Step 4: Build & Package Windows v0.8.4 Installers *(Recommended One-Command Pipeline)*
Builds `coucou-hook.exe`, compiles TypeScript + Vite assets, builds the optimized Rust release binary (`coucou.exe`), creates NSIS (`-setup.exe`) and WiX (`.msi`) bundles, and stages clean `0.8.4` installers into `windows/release/`:

```powershell
Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"
Stop-Process -Name "coucou*" -Force -ErrorAction SilentlyContinue
pnpm --dir windows run pack
```

*(Or with `npm`: `npm --prefix windows run pack`. `windows/scripts/build-step.mjs` automatically locates and loads Visual Studio's `vcvars64.bat` if `link.exe` / `cl.exe` are not already on `PATH`.)*

### Step 5: Install Synchronized Windows v0.8.4 Build Safely *(With Cold Backup)*
Back up `%APPDATA%\Coucou` first, then run the silent NSIS installer into `D:\Madhan Kumar\Coucou`:

```powershell
Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"
Stop-Process -Name "coucou*" -Force -ErrorAction SilentlyContinue

# Cold backup settings & user data
$stamp = Get-Date -Format "yyyyMMdd-HHmmss"
Copy-Item "$env:APPDATA\Coucou" "D:\Madhan Kumar\_backups\Roaming-Coucou-$stamp" -Recurse -Force

# Install/upgrade Coucou Desktop 0.8.4
Start-Process -FilePath ".\windows\release\Coucou-Windows-0.8.4-setup.exe" -ArgumentList "/S" -Wait

# Verify installed binary version
(Get-Item "D:\Madhan Kumar\Coucou\coucou.exe").VersionInfo | Select-Object FileVersion, ProductVersion, FileName
```

### Step 6: Alternative Standalone / Dev Commands

```powershell
# A. Launch installed production Coucou Desktop:
Start-Process "D:\Madhan Kumar\Coucou\coucou.exe"

# B. Compile standalone release coucou.exe without installers:
Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"
npm --prefix windows run build
cargo build --release --manifest-path windows/hook/Cargo.toml
cargo build --release --manifest-path windows/src-tauri/Cargo.toml

# C. Launch Tauri full desktop live-reload dev mode:
Set-Location "D:\Madhan Kumar\Web Development Projects\coucou\windows"
npm run tauri dev

# D. Launch browser-only UI preview (Settings UI at http://127.0.0.1:1420/settings.html):
Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"
npm --prefix windows run test:browser
```

---

## 4. Part II — Mobile Android Build & Install (v0.7.0 / versionCode 9)

> Verify `git branch --show-current` is your intended integration/feature branch (for example `feat/android-premium-mobile-experience`) and verify the built APK reports **`versionName='0.7.0'` / `versionCode='9'`** before pushing to your phone.

### Step 1: Set JDK 17 & Verify Localized Strings
Ensures `app-strings.json`, all `16` translation JSONs, `strings.xml`, `locales_config.xml`, and `TextIds.kt` match:

```powershell
Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"
$env:JAVA_HOME = "$env:USERPROFILE\.gradle\jdks\ms-jdk-17"
$env:PATH = "$env:JAVA_HOME\bin;$env:PATH"
node android/scripts/gen-strings.mjs --check
```

*(If you edited strings under `android/i18n/`, regenerate with `node android/scripts/gen-strings.mjs` and `node android/scripts/gen-strings.mjs --review` first.)*

### Step 2: Build Debug APK (`0.7.0 / versionCode 9`) & Verify Embedded Version

```powershell
Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"
$env:JAVA_HOME = "$env:USERPROFILE\.gradle\jdks\ms-jdk-17"
$env:PATH = "$env:JAVA_HOME\bin;$env:PATH"
.\android\gradlew.bat -p android assembleDebug --no-daemon

# Confirm APK is strictly 0.7.0 (versionCode 9)
& "D:\Madhan Kumar\Web Development Projects\coucou\android\.sdk\build-tools\35.0.0\aapt2.exe" dump badging "android\app\build\outputs\apk\debug\app-debug.apk" | Select-String "^package:"
```

Expected output: `package: name='com.coucou.android' versionCode='9' versionName='0.7.0' platformBuildVersionName='15' platformBuildVersionCode='35' compileSdkVersion='35' compileSdkVersionCodename='15'`

### Step 3: Run Full Mobile Unit Tests, Release No-Log Check & Lint + Build Debug APK

```powershell
Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"
$env:JAVA_HOME = "$env:USERPROFILE\.gradle\jdks\ms-jdk-17"
$env:PATH = "$env:JAVA_HOME\bin;$env:PATH"
node android/scripts/gen-strings.mjs --check
.\android\gradlew.bat -p android testDebugUnitTest assembleDebug verifyReleaseNoLogs lintDebug --no-daemon
```

*(Optional — run Robolectric Compose UI smoke test only: `.\android\gradlew.bat -p android testDebugUnitTest --tests com.coucou.android.ui.RobolectricSmokeTest --no-daemon`.)*

### Step 4: Install v0.7.0 Debug APK onto Connected Android Phone (`USB Debugging` Enabled)
Realme / ColorOS devices (such as `RMX5003`) require **`--no-streaming`** (`Push Install`) instead of Gradle's default streamed `installDebug`:

```powershell
Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"
$adb = "D:\Madhan Kumar\Web Development Projects\coucou\android\.sdk\platform-tools\adb.exe"
$aapt2 = "D:\Madhan Kumar\Web Development Projects\coucou\android\.sdk\build-tools\35.0.0\aapt2.exe"
$apk = "android\app\build\outputs\apk\debug\app-debug.apk"

# 1. Pre-flight check: abort if APK is not 0.7.0 (9)
$badging = (& $aapt2 dump badging $apk | Select-String "^package:").Line
if ($badging -notmatch "versionCode='9'\s+versionName='0\.7\.0'") {
  throw "Wrong APK version detected: $badging"
}

# 2. Verify device attached and install using non-streaming push
& $adb devices -l
& $adb install --no-streaming -r $apk

# 3. Verify installed package version on phone & launch cleanly
& $adb shell dumpsys package com.coucou.android | Select-String "versionCode=|versionName="
& $adb shell am start -W -n com.coucou.android/.MainActivity
```

*(If replacing an older debug build with `versionCode > 9`, first back up app data via `& $adb exec-out run-as com.coucou.android tar -cf - shared_prefs files > coucou-android-data.tar` and pass `-d`: `& $adb install --no-streaming -r -d $apk`.)*

### Step 5: Build Signed Production Release APK *(R8 Minified + Log-Stripped)*
Supply release keystore credentials via environment variables (never store keys in Git):

```powershell
Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"
$env:JAVA_HOME = "$env:USERPROFILE\.gradle\jdks\ms-jdk-17"
$env:PATH = "$env:JAVA_HOME\bin;$env:PATH"
$env:COUCOU_KEYSTORE_FILE = "C:\path\to\your-release.jks"
$env:COUCOU_KEYSTORE_PASSWORD = "<store-password>"
$env:COUCOU_KEY_ALIAS = "<key-alias>"
$env:COUCOU_KEY_PASSWORD = "<key-password>"

.\android\gradlew.bat -p android assembleRelease verifyReleaseNoLogs --no-daemon
```

- Output: `android\app\build\outputs\apk\release\app-release.apk` *(or `app-release-unsigned.apk` when signing env vars are unset)*
- ProGuard/R8 mapping: `android\app\build\outputs\mapping\release\mapping.txt`

---

## 5. Full Verification & Upstream Sync Commands

Run verification or check for newer upstream commits safely from `D:\Madhan Kumar\Web Development Projects\coucou`:

```powershell
Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"

# 0. Check for new upstream/main commits without modifying any branch
git fetch upstream
git log --oneline HEAD..upstream/main

# 1. Windows TypeScript & Node tests (90 test files under windows/tests/*.test.mjs)
.\windows\node_modules\.bin\tsc.cmd -p windows/tsconfig.json --noEmit
npm --prefix windows test

# 2. Browser MCP CDP sidecar syntax & browser discovery check
node windows/sidecars/coucou-browser-mcp/cdp-server.mjs --check

# 3. Build hook & Rust checks (coucou-hook.exe must be built before cargo check/test)
cargo build --release --manifest-path windows/hook/Cargo.toml
cargo check --manifest-path windows/src-tauri/Cargo.toml --all-targets
cargo test --manifest-path windows/src-tauri/Cargo.toml --lib -- --test-threads=1

# 4. Focused Rust module suites
cargo test --manifest-path windows/src-tauri/Cargo.toml --lib whatsapp::
cargo test --manifest-path windows/src-tauri/Cargo.toml --lib yandex_music::
cargo test --manifest-path windows/src-tauri/Cargo.toml --lib voice:: -- --test-threads=1
cargo test --manifest-path windows/src-tauri/Cargo.toml --lib coudrop:: -- --test-threads=1
cargo test --manifest-path windows/src-tauri/Cargo.toml --lib phone_link::

# 5. Android string sync, unit tests, log-strip verification & lint
$env:JAVA_HOME = "$env:USERPROFILE\.gradle\jdks\ms-jdk-17"
$env:PATH = "$env:JAVA_HOME\bin;$env:PATH"
node android/scripts/gen-strings.mjs --check
.\android\gradlew.bat -p android testDebugUnitTest verifyReleaseNoLogs lintDebug --no-daemon
```

---

## 6. One-Shot Combined Build & Verify Script

Verify tests, build **Windows Desktop v0.8.4 installers**, and build + test **Mobile Android v0.7.0 (`versionCode 9`)** in one sequence:

```powershell
$ErrorActionPreference = 'Stop'
Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"
$branch = (git branch --show-current).Trim()
Write-Host "Building branch: $branch"

# 1. Stop any running desktop instance
Stop-Process -Name "coucou*" -Force -ErrorAction SilentlyContinue

# 2. Run Windows Node test suite & build NSIS + MSI v0.8.4 installers
npm --prefix windows test
pnpm --dir windows run pack

# 3. Verify strings, run Mobile tests, verify release log strip, lint & build Debug APK (0.7.0 / 9)
$env:JAVA_HOME = "$env:USERPROFILE\.gradle\jdks\ms-jdk-17"
$env:PATH = "$env:JAVA_HOME\bin;$env:PATH"
node android/scripts/gen-strings.mjs --check
.\android\gradlew.bat -p android testDebugUnitTest assembleDebug verifyReleaseNoLogs lintDebug --no-daemon

# 4. Print verified artifact versions, sizes & SHA-256 hashes
& "D:\Madhan Kumar\Web Development Projects\coucou\android\.sdk\build-tools\35.0.0\aapt2.exe" dump badging "android/app/build/outputs/apk/debug/app-debug.apk" | Select-String "^package:"
Get-Item `
  "windows/release/Coucou-Windows-0.8.4-setup.exe", `
  "windows/release/Coucou-Windows-0.8.4.msi", `
  "android/app/build/outputs/apk/debug/app-debug.apk" |
  ForEach-Object {
    [PSCustomObject]@{
      Name = $_.Name
      SizeMB = [Math]::Round($_.Length / 1MB, 2)
      SHA256 = (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower()
      Path = $_.FullName
    }
  } | Format-Table -AutoSize
```

---

## 7. Build Output Reference

All paths below are relative to `D:\Madhan Kumar\Web Development Projects\coucou\`:

| Platform | Artifact Type | Version | Output Path |
| :--- | :--- | :--- | :--- |
| **Windows Desktop** | NSIS Installer *(Versioned)* | `0.8.4` | `windows\release\Coucou-Windows-0.8.4-setup.exe` |
| **Windows Desktop** | NSIS Installer *(Rolling)* | `0.8.4` | `windows\release\Coucou-Windows-setup.exe` |
| **Windows Desktop** | WiX MSI Installer *(Versioned)* | `0.8.4` | `windows\release\Coucou-Windows-0.8.4.msi` |
| **Windows Desktop** | WiX MSI Installer *(Rolling)* | `0.8.4` | `windows\release\Coucou-Windows.msi` |
| **Windows Desktop** | Standalone Executable | `0.8.4` | `windows\target\release\coucou.exe` |
| **Windows Desktop** | Bundled Hook Relay | `0.8.4` | `windows\target\release\coucou-hook.exe` |
| **Mobile Android** | Debug APK *(ADB / Sideload)* | `0.7.0 (9)` | `android\app\build\outputs\apk\debug\app-debug.apk` |
| **Mobile Android** | Release APK *(Signed / Unsigned)* | `0.7.0 (9)` | `android\app\build\outputs\apk\release\app-release-unsigned.apk` *(or `app-release.apk` when signed)* |

---

## 8. Troubleshooting

| Symptom / Error | Cause | Resolution |
| :--- | :--- | :--- |
| `Cannot find path 'D:\Madhan Kumar\coucou-worktrees\upstream-sync-20261206'` | Old command snippet references a removed worktree. | Use `Set-Location "D:\Madhan Kumar\Web Development Projects\coucou"`. |
| `Wrong APK version detected: ... versionCode='9' versionName='0.7.0'` | Pre-flight check still expects legacy `0.6.0 (6)`. | Update the check to `versionCode='9'\s+versionName='0\.7\.0'` (Part II Step 4). |
| `adb.exe: failed to install ...` with blank reason | Realme / ColorOS rejects streamed installs. | Pass `--no-streaming`: `& "D:\Madhan Kumar\Web Development Projects\coucou\android\.sdk\platform-tools\adb.exe" install --no-streaming -r android\app\build\outputs\apk\debug\app-debug.apk`. |
| `adb devices -l` shows empty list | Phone disconnected, locked, or USB Debugging not authorized. | Reconnect cable in File Transfer / MTP mode, enable USB Debugging, accept the RSA prompt, and re-run `& $adb devices -l`. |
| `PropertyEscape` lint error on `android\local.properties` | Unescaped colon (`D:/...`) or CRLF in `local.properties`. | Keep escaped single line with LF: `sdk.dir=D\:/Madhan Kumar/Web Development Projects/coucou/android/.sdk`. |
| `linker 'link.exe' not found` | MSVC environment variables not loaded in shell. | Use `pnpm --dir windows run pack` (wraps `windows/scripts/build-step.mjs`, which auto-loads `vcvars64.bat`), or run from a Visual Studio Developer PowerShell. |
| `'cargo' is not recognized` or `Path`/`PATH` collision | `%USERPROFILE%\.cargo\bin` missing or mixed-case `Path`. | Use `pnpm --dir windows run pack` (wraps `windows/scripts/build-step.mjs`), or prepend `$env:USERPROFILE\.cargo\bin`. |
| `resource path '..\target\release\coucou-hook.exe' doesn't exist` | Running `cargo check` or `cargo test` before building `hook`. | Build hook first: `cargo build --release --manifest-path windows/hook/Cargo.toml`. |
| `Access is denied` / file lock during Windows build or setup | `coucou.exe` is still running. | Run `Stop-Process -Name "coucou*" -Force -ErrorAction SilentlyContinue`. |
| Gradle error about `jrt-fs.jar` / Java 17 toolchain | Wrong Java version in shell. | Set `$env:JAVA_HOME = "$env:USERPROFILE\.gradle\jdks\ms-jdk-17"` and prepend `$env:JAVA_HOME\bin` to `$env:PATH`. |
