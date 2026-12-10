# Coucou — Portable Build & Restore Guide (`personal/integrated`)

Step-by-step build, test, and install reference for **Coucou Desktop (`windows/`, v0.7.0)** and **Coucou Mobile (`android/`, v0.6.0 / versionCode 6)** on branch `personal/integrated`.

---

## Table of Contents
1. [Clone & Prerequisites](#1-clone--prerequisites)
2. [Windows Desktop Build & Install (v0.7.0)](#2-windows-desktop-build--install-v070)
3. [Mobile Android Build & Install (v0.6.0 / versionCode 6)](#3-mobile-android-build--install-v060--versioncode-6)
4. [Full Verification & Upstream Sync](#4-full-verification--upstream-sync)
5. [One-Shot Combined Build & Verify Script](#5-one-shot-combined-build--verify-script)
6. [Troubleshooting](#6-troubleshooting)

---

## 1. Clone & Prerequisites

Install these base tools on a fresh Windows PC:

| Component | Target | Requirement | Check Command |
| :--- | :--- | :--- | :--- |
| **Git** | Repo & upstream tracking | Git for Windows | `git --version` |
| **Node.js, npm & pnpm** | Windows UI, sidecars, Android i18n | Node 24+ & `pnpm` (`corepack enable` / standalone) | `node -v; npm -v; pnpm -v` |
| **Rust & Cargo** | Windows Desktop & Hook | Stable (`x86_64-pc-windows-msvc`) | `cargo --version` |
| **Visual Studio Build Tools** | Native C++ toolchain | **Desktop development with C++** workload | Visual Studio Installer |
| **WebView2 Runtime** | Windows UI Shell | Pre-installed on Windows 10/11 | Auto-checked at install |
| **JDK 17** | Mobile Android (`compileSdk 35`) | OpenJDK / Microsoft JDK 17 | `java -version` |
| **Android SDK** | Mobile Android | Platform `android-35`, `build-tools 35.0.0`, `platform-tools` (`adb`) | Set `android/local.properties` |
| **Ollama** *(optional)* | Local AI voice execution | `coucou-qwen3-8b-agent-v1:latest` / `qwen3:8b` | `ollama list` |

Clone cleanly into any folder (`<repo-root>`):

```powershell
git clone --branch personal/integrated https://github.com/Dev-Madhan/coucou.git coucou
Set-Location coucou
git remote add upstream https://github.com/Louis-CFM/coucou.git
```

> **Golden Rule:** Run all PowerShell commands from `<repo-root>` (`Set-Location "<repo-root>"`). Replace `<ANDROID_SDK>` below with your Android SDK folder (for example `$env:LOCALAPPDATA\Android\Sdk`). On Windows paths inside `android\local.properties`, escape the drive colon and use forward slashes (`sdk.dir=C\:/Users/.../Android/Sdk`).

---

## 2. Windows Desktop Build & Install (v0.7.0)

### Step 1: Close Running Coucou Processes & Install Node Dependencies

```powershell
Set-Location "<repo-root>"
Stop-Process -Name "coucou*" -Force -ErrorAction SilentlyContinue
npm --prefix windows ci
npm --prefix windows/sidecars/coucou-browser-mcp ci
```

### Step 2: Typecheck, Bundle, and Package Windows v0.7.0 Installers
Builds `coucou-hook.exe`, runs `tsc --noEmit` + Vite build, compiles `coucou.exe`, and stages NSIS + MSI installers into `windows\release\`:

```powershell
Set-Location "<repo-root>"
Stop-Process -Name "coucou*" -Force -ErrorAction SilentlyContinue
pnpm --dir windows run pack
```

*(If `pnpm` is unavailable, run `npm --prefix windows run pack`.)*

Outputs:
- `windows\release\Coucou-Windows-0.7.0-setup.exe`
- `windows\release\Coucou-Windows-0.7.0.msi`
- `windows\target\release\coucou.exe`
- `windows\target\release\coucou-hook.exe`

### Step 3: Silent Install (Preserves `%APPDATA%\Coucou` & `%LOCALAPPDATA%\Coucou`)

```powershell
Start-Process -FilePath ".\windows\release\Coucou-Windows-0.7.0-setup.exe" -ArgumentList "/S" -Wait
```

---

## 3. Mobile Android Build & Install (v0.6.0 / versionCode 6)

### Step 1: Configure `JAVA_HOME` & `android\local.properties`

```powershell
Set-Location "<repo-root>"
$env:JAVA_HOME = "$env:USERPROFILE\.gradle\jdks\ms-jdk-17"   # or your JDK 17 folder
$env:PATH = "$env:JAVA_HOME\bin;$env:PATH"

$sdkEscaped = ("<ANDROID_SDK>" -replace '\\', '/' -replace '^([A-Za-z]):', '$1\:')
[System.IO.File]::WriteAllText((Resolve-Path ".").Path + "\android\local.properties", "sdk.dir=$sdkEscaped`n")
node android/scripts/gen-strings.mjs --check
```

### Step 2: Build Debug APK & Verify Version (`0.6.0 / versionCode 6`)

```powershell
Set-Location "<repo-root>"
.\android\gradlew.bat -p android assembleDebug --no-daemon

$aapt2 = "<ANDROID_SDK>\build-tools\35.0.0\aapt2.exe"
& $aapt2 dump badging "android\app\build\outputs\apk\debug\app-debug.apk" | Select-String "^package:"
```

Expected: `package: name='com.coucou.android' versionCode='6' versionName='0.6.0' ...`

### Step 3: Install Debug APK via ADB (`--no-streaming` Compatible with Realme / ColorOS)

```powershell
Set-Location "<repo-root>"
$adb = "<ANDROID_SDK>\platform-tools\adb.exe"
$apk = "android\app\build\outputs\apk\debug\app-debug.apk"

& $adb devices -l
& $adb install --no-streaming -r $apk
& $adb shell dumpsys package com.coucou.android | Select-String "versionCode=|versionName="
& $adb shell am start -W -n com.coucou.android/.MainActivity
```

*(Note: To upgrade over an existing phone install without hitting `INSTALL_FAILED_UPDATE_INCOMPATIBLE`, restore your original `%USERPROFILE%\.android\debug.keystore` before building.)*

### Step 4: Build Release APK *(R8 Minified + Log-Stripped)*

```powershell
Set-Location "<repo-root>"
# Optional signing env vars (otherwise produces app-release-unsigned.apk)
# $env:COUCOU_KEYSTORE_FILE = "C:\path\to\release.jks"
# $env:COUCOU_KEYSTORE_PASSWORD = "..."
# $env:COUCOU_KEY_ALIAS = "..."
# $env:COUCOU_KEY_PASSWORD = "..."
.\android\gradlew.bat -p android assembleRelease verifyReleaseNoLogs --no-daemon
```

---

## 4. Full Verification & Upstream Sync

```powershell
Set-Location "<repo-root>"

# Check upstream/main commits & tags (read-only)
node scripts/check-upstream-sync.mjs --fetch

# Windows TypeScript, Node tests & Browser MCP check
.\windows\node_modules\.bin\tsc.cmd -p windows/tsconfig.json --noEmit
npm --prefix windows test
node windows/sidecars/coucou-browser-mcp/cdp-server.mjs --check

# Rust hook + target check + tests (hook binary must exist first)
cargo build --release --manifest-path windows/hook/Cargo.toml
cargo check --manifest-path windows/src-tauri/Cargo.toml --all-targets
cargo test --manifest-path windows/src-tauri/Cargo.toml --lib -- --test-threads=1

# Android i18n, Robolectric/JVM unit tests, R8 log check & Lint
node android/scripts/gen-strings.mjs --check
.\android\gradlew.bat -p android testDebugUnitTest verifyReleaseNoLogs lintDebug --no-daemon
```

---

## 5. One-Shot Combined Build & Verify Script

```powershell
$ErrorActionPreference = 'Stop'
Set-Location "<repo-root>"

Stop-Process -Name "coucou*" -Force -ErrorAction SilentlyContinue
npm --prefix windows test
pnpm --dir windows run pack

node android/scripts/gen-strings.mjs --check
.\android\gradlew.bat -p android testDebugUnitTest assembleDebug verifyReleaseNoLogs lintDebug --no-daemon

Get-Item `
  "windows/release/Coucou-Windows-0.7.0-setup.exe", `
  "windows/release/Coucou-Windows-0.7.0.msi", `
  "android/app/build/outputs/apk/debug/app-debug.apk" |
  ForEach-Object {
    [PSCustomObject]@{
      Name = $_.Name
      SizeMB = [Math]::Round($_.Length / 1MB, 2)
      SHA256 = (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower()
    }
  } | Format-Table -AutoSize
```

---

## 6. Troubleshooting

| Symptom / Error | Cause | Fix |
| :--- | :--- | :--- |
| `adb.exe: failed to install ...` with blank reason | Realme / ColorOS rejects streamed installs | Always pass `--no-streaming` to `adb install` |
| `PropertyEscape` lint error on `android\local.properties` | Unescaped colon (`C:/...`) or CRLF | Write `sdk.dir=C\:/...` with Unix LF |
| `'cargo' is not recognized` or `Path` mismatch | Missing Cargo on `PATH` | Use `pnpm --dir windows run pack` or prepend `$env:USERPROFILE\.cargo\bin` |
| `resource path '..\target\release\coucou-hook.exe' doesn't exist` | Running `cargo check`/`test` before hook build | Run `cargo build --release --manifest-path windows/hook/Cargo.toml` first |
| `INSTALL_FAILED_UPDATE_INCOMPATIBLE` | Fresh `debug.keystore` differs from phone's installed signature | Restore original `debug.keystore` or uninstall app first |
