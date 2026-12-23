// CouCou Desk: File Shelf Native Windows System Operations
// Provides native file picking (IFileOpenDialog with multi-select),
// default app launching (ShellExecute), Explorer reveal, metadata lookup,
// and native Windows OLE drag-and-drop (IDataObject + IDropSource + CF_HDROP
// + Preferred DropEffect=DROPEFFECT_COPY + optional IDragSourceHelper ghost image).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use serde::Serialize;
use tauri::AppHandle;

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct FileShelfItemInfo {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub exists: bool,
    pub extension: String,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DragOutResult {
    /// "copied" | "cancelled" | "no_target" | "error"
    pub status: String,
    /// Resulting OLE DROPEFFECT bitmask (1 = DROPEFFECT_COPY, 0 = none).
    pub effect: u32,
    /// Number of valid files offered in the drag operation.
    pub count: usize,
    /// Requested paths that were missing, relative, or inaccessible.
    pub missing: Vec<String>,
    /// Optional human-readable diagnostic when an error occurred.
    pub message: Option<String>,
}

/// Returns true while a native File Shelf OLE drag-and-drop loop is active.
pub fn is_dragging_out() -> bool {
    #[cfg(windows)]
    {
        ole_drag::is_dragging_out()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Normalizes a drag source path, stripping Windows extended-length prefixes
/// (`\\?\C:\...`, `\\?\UNC\...`) so legacy drop targets accept the path.
pub fn normalize_drag_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if let Some(rest) = trimmed.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        trimmed.to_string()
    };
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

/// Validates explicitly selected paths using metadata only (never reads file contents).
/// Deduplicates preserving order and separates existing absolute paths from missing ones.
pub fn validate_drag_paths(paths: &[String]) -> Result<(Vec<PathBuf>, Vec<String>), String> {
    if paths.is_empty() {
        return Err("No files selected to drag.".into());
    }
    let mut valid = Vec::new();
    let mut missing = Vec::new();
    let mut seen = HashSet::new();

    for raw in paths {
        let Some(norm) = normalize_drag_path(raw) else {
            continue;
        };
        let key = if cfg!(windows) {
            norm.replace('/', "\\").to_lowercase()
        } else {
            norm.clone()
        };
        if !seen.insert(key) {
            continue;
        }
        let p = PathBuf::from(&norm);
        if !p.is_absolute() {
            missing.push(norm);
            continue;
        }
        match std::fs::metadata(&p) {
            Ok(_) => valid.push(p),
            Err(_) => missing.push(norm),
        }
    }

    if valid.is_empty() {
        return Err("Selected file(s) could not be found or accessed on disk.".into());
    }
    Ok((valid, missing))
}

/// Encodes absolute file paths into a Windows `CF_HDROP` `DROPFILES` byte buffer:
/// 20-byte header (`pFiles = 20`, `pt = (0, 0)`, `fNC = 0`, `fWide = 1`) followed by
/// UTF-16LE NUL-terminated paths and a final terminating UTF-16 NUL.
pub fn build_dropfiles_payload(paths: &[PathBuf]) -> Result<Vec<u8>, String> {
    if paths.is_empty() {
        return Err("Cannot build DROPFILES payload with zero files.".into());
    }
    let mut wide: Vec<u16> = Vec::new();
    for p in paths {
        let s = p.to_string_lossy();
        if s.contains('\0') {
            return Err("File path contains an embedded NUL character.".into());
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            wide.extend(p.as_os_str().encode_wide());
        }
        #[cfg(not(windows))]
        {
            wide.extend(s.encode_utf16());
        }
        wide.push(0);
    }
    wide.push(0); // double-null terminator

    let header_size = 20usize;
    let payload_bytes = wide
        .len()
        .checked_mul(2)
        .ok_or_else(|| "DROPFILES payload size overflow.".to_string())?;
    let mut buf = Vec::with_capacity(header_size + payload_bytes);
    buf.extend_from_slice(&(header_size as u32).to_le_bytes()); // pFiles
    buf.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    buf.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    buf.extend_from_slice(&0u32.to_le_bytes()); // fNC = FALSE
    buf.extend_from_slice(&1u32.to_le_bytes()); // fWide = TRUE (UTF-16LE)
    for unit in wide {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    Ok(buf)
}

/// 4-byte `CFSTR_PREFERREDDROPEFFECT` value requesting `DROPEFFECT_COPY` (1)
/// so drop targets copy instead of moving or deleting original files.
pub fn build_preferred_drop_effect_copy() -> [u8; 4] {
    1u32.to_le_bytes()
}

/// Label drawn in the native drag preview badge.
pub fn drag_badge_label(paths: &[PathBuf]) -> String {
    if paths.len() == 1 {
        let p = &paths[0];
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| p.to_string_lossy().to_string());
        if name.chars().count() > 28 {
            let cut: String = name.chars().take(27).collect();
            format!("{cut}…")
        } else {
            name
        }
    } else {
        format!("{} files", paths.len())
    }
}

/// Opens native Windows file dialog allowing multi-file selection.
/// Supports Ctrl+Click, Shift+Click, and multiple folders if supported by the OS.
#[tauri::command]
pub async fn fileshelf_pick_files(app: AppHandle) -> Result<Vec<String>, String> {
    let chosen = crate::platform::pick_files(&app, None, "Select files to park on Desk");
    Ok(chosen.unwrap_or_default())
}

/// Opens a parked file in its default registered Windows application.
#[tauri::command]
pub async fn fileshelf_open_file(path: String) -> Result<(), String> {
    let p = PathBuf::from(&path);
    if !p.exists() {
        return Err(format!("File does not exist: {path}"));
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("cmd")
            .args(&["/c", "start", "", &p.to_string_lossy()])
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .spawn()
            .map_err(|e| format!("Failed to open file: {e}"))?;
    }

    #[cfg(not(target_os = "windows"))]
    {
        std::process::Command::new("xdg-open")
            .arg(&p)
            .spawn()
            .map_err(|e| format!("Failed to open file: {e}"))?;
    }

    Ok(())
}

/// Reveals the file in Windows File Explorer with the file highlighted (/select).
#[tauri::command]
pub async fn fileshelf_reveal_file(path: String) -> Result<(), String> {
    let p = PathBuf::from(&path);

    #[cfg(target_os = "windows")]
    {
        if p.exists() {
            let path_str = p.to_string_lossy().to_string();
            // explorer.exe /select,"C:\path\to\file"
            let _ = std::process::Command::new("explorer")
                .arg(format!("/select,{path_str}"))
                .spawn()
                .map_err(|e| format!("Failed to reveal file: {e}"))?;
        } else if let Some(parent) = p.parent() {
            if parent.exists() {
                let _ = std::process::Command::new("explorer")
                    .arg(parent.to_string_lossy().to_string())
                    .spawn()
                    .map_err(|e| format!("Failed to open folder: {e}"))?;
            } else {
                return Err(format!("File and parent folder do not exist: {path}"));
            }
        } else {
            return Err(format!("File does not exist: {path}"));
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let target = if p.is_file() {
            p.parent().unwrap_or(&p)
        } else {
            &p
        };
        std::process::Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map_err(|e| format!("Failed to reveal file: {e}"))?;
    }

    Ok(())
}

/// Queries filesystem metadata for a list of file paths.
#[tauri::command]
pub async fn fileshelf_get_file_info(paths: Vec<String>) -> Result<Vec<FileShelfItemInfo>, String> {
    let mut results = Vec::with_capacity(paths.len());

    for path_str in paths {
        let normalized = normalize_drag_path(&path_str).unwrap_or(path_str);
        let p = Path::new(&normalized);
        let exists = p.exists();
        let size = if exists {
            std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };

        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| normalized.clone());

        let extension = p
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();

        results.push(FileShelfItemInfo {
            path: normalized,
            name,
            size,
            exists,
            extension,
        });
    }

    Ok(results)
}

/// Initiates a native OS OLE drag-and-drop operation carrying `CF_HDROP`
/// (`DROPFILES`, UTF-16LE) and `Preferred DropEffect = DROPEFFECT_COPY`.
#[tauri::command]
pub async fn fileshelf_start_drag(app: AppHandle, paths: Vec<String>) -> Result<DragOutResult, String> {
    let (valid, missing) = validate_drag_paths(&paths)?;

    #[cfg(windows)]
    {
        ole_drag::start_drag_async(app, valid, missing).await
    }
    #[cfg(not(windows))]
    {
        let _ = (app, valid, missing);
        Err("Native OLE file drag-and-drop is only supported on Windows.".into())
    }
}

// ── Windows Native OLE Drag-and-Drop ─────────────────────────────────────────

#[cfg(windows)]
mod ole_drag {
    use super::*;
    use std::mem::ManuallyDrop;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Mutex, OnceLock};
    use windows::core::{implement, Error, HRESULT};
    use windows::Win32::Foundation::{
        COLORREF, DATA_S_SAMEFORMATETC, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP,
        DRAGDROP_S_USEDEFAULTCURSORS, DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED,
        E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, GlobalFree, HGLOBAL,
        OLE_E_ADVISENOTSUPPORTED, POINT, RECT, SIZE, S_FALSE, S_OK,
    };
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePen, CreateSolidBrush, DeleteDC,
        DeleteObject, DrawTextW, RoundRect, SelectObject, SetBkMode, SetTextColor, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
        DT_SINGLELINE, DT_VCENTER, FW_SEMIBOLD, HBITMAP, HGDIOBJ, PS_SOLID, TRANSPARENT,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC,
        IEnumFORMATETC_Impl, IEnumSTATDATA, CLSCTX_INPROC_SERVER, DATADIR_GET, DVASPECT_CONTENT,
        FORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
    };
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows::Win32::System::Ole::{
        DoDragDrop, IDropSource, IDropSource_Impl, OleInitialize, OleUninitialize,
        ReleaseStgMedium, CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE,
    };
    use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, ReleaseCapture, VK_LBUTTON};
    use windows::Win32::UI::Shell::{
        CLSID_DragDropHelper, IDragSourceHelper, CFSTR_PREFERREDDROPEFFECT, SHDRAGIMAGE,
    };

    static DRAGGING: AtomicBool = AtomicBool::new(false);

    pub fn is_dragging_out() -> bool {
        DRAGGING.load(Ordering::Acquire)
    }

    struct DragFlagGuard;
    impl DragFlagGuard {
        fn try_acquire() -> Option<Self> {
            if DRAGGING
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                Some(Self)
            } else {
                None
            }
        }
    }
    impl Drop for DragFlagGuard {
        fn drop(&mut self) {
            DRAGGING.store(false, Ordering::Release);
        }
    }

    struct OleGuard(bool);
    impl OleGuard {
        fn init() -> Result<Self, Error> {
            unsafe { OleInitialize(None)? };
            Ok(Self(true))
        }
    }
    impl Drop for OleGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { OleUninitialize() };
            }
        }
    }

    struct GlobalLockGuard(HGLOBAL);
    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = GlobalUnlock(self.0);
            }
        }
    }

    fn preferred_drop_effect_format() -> u16 {
        static FMT: OnceLock<u16> = OnceLock::new();
        *FMT.get_or_init(|| unsafe { RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) as u16 })
    }

    fn standard_formatetc(cf: u16) -> FORMATETC {
        FORMATETC {
            cfFormat: cf,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        }
    }

    fn bytes_to_stgmedium(bytes: &[u8]) -> windows::core::Result<STGMEDIUM> {
        unsafe {
            let hglobal = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                let _ = GlobalFree(Some(hglobal));
                return Err(Error::from_hresult(E_OUTOFMEMORY));
            }
            if !bytes.is_empty() {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
            }
            let _ = GlobalUnlock(hglobal);
            Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: hglobal },
                pUnkForRelease: ManuallyDrop::new(None),
            })
        }
    }

    fn read_hglobal_bytes(hglobal: HGLOBAL) -> Option<Vec<u8>> {
        unsafe {
            let size = GlobalSize(hglobal);
            if size == 0 {
                return Some(Vec::new());
            }
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                return None;
            }
            let _unlock = GlobalLockGuard(hglobal);
            let slice = std::slice::from_raw_parts(ptr as *const u8, size);
            Some(slice.to_vec())
        }
    }

    fn formats_match(stored: &FORMATETC, requested: &FORMATETC) -> bool {
        stored.cfFormat == requested.cfFormat
            && stored.dwAspect == requested.dwAspect
            && (stored.tymed & requested.tymed) != 0
            && (requested.lindex == -1 || requested.lindex == stored.lindex)
    }

    #[derive(Clone)]
    struct FormatEntry {
        format: FORMATETC,
        bytes: Vec<u8>,
    }

    #[implement(IEnumFORMATETC)]
    struct FormatEnumerator {
        formats: Vec<FORMATETC>,
        index: AtomicUsize,
    }

    impl IEnumFORMATETC_Impl for FormatEnumerator_Impl {
        fn Next(&self, celt: u32, rgelt: *mut FORMATETC, pceltfetched: *mut u32) -> HRESULT {
            if rgelt.is_null() {
                return E_POINTER;
            }
            if celt > 1 && pceltfetched.is_null() {
                return E_INVALIDARG;
            }
            let mut idx = self.index.load(Ordering::Relaxed);
            let mut fetched = 0u32;
            while fetched < celt && idx < self.formats.len() {
                unsafe {
                    let mut fmt = self.formats[idx];
                    fmt.ptd = std::ptr::null_mut();
                    rgelt.add(fetched as usize).write(fmt);
                }
                idx += 1;
                fetched += 1;
            }
            self.index.store(idx, Ordering::Relaxed);
            if !pceltfetched.is_null() {
                unsafe { pceltfetched.write(fetched) };
            }
            if fetched == celt { S_OK } else { S_FALSE }
        }

        fn Skip(&self, celt: u32) -> windows::core::Result<()> {
            let idx = self.index.load(Ordering::Relaxed);
            let next = idx.saturating_add(celt as usize);
            if next <= self.formats.len() {
                self.index.store(next, Ordering::Relaxed);
                Ok(())
            } else {
                self.index.store(self.formats.len(), Ordering::Relaxed);
                Err(Error::from_hresult(S_FALSE))
            }
        }

        fn Reset(&self) -> windows::core::Result<()> {
            self.index.store(0, Ordering::Relaxed);
            Ok(())
        }

        fn Clone(&self) -> windows::core::Result<IEnumFORMATETC> {
            Ok(FormatEnumerator {
                formats: self.formats.clone(),
                index: AtomicUsize::new(self.index.load(Ordering::Relaxed)),
            }
            .into())
        }
    }

    #[implement(IDataObject)]
    pub(super) struct FileDataObject {
        entries: Mutex<Vec<FormatEntry>>,
    }

    impl FileDataObject {
        pub(super) fn new(paths: &[PathBuf]) -> Result<Self, String> {
            let dropfiles = build_dropfiles_payload(paths)?;
            let mut entries = vec![FormatEntry {
                format: standard_formatetc(CF_HDROP.0),
                bytes: dropfiles,
            }];
            let pref_fmt = preferred_drop_effect_format();
            if pref_fmt != 0 {
                entries.push(FormatEntry {
                    format: standard_formatetc(pref_fmt),
                    bytes: build_preferred_drop_effect_copy().to_vec(),
                });
            }
            Ok(Self {
                entries: Mutex::new(entries),
            })
        }
    }

    impl IDataObject_Impl for FileDataObject_Impl {
        fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
            if pformatetcin.is_null() {
                return Err(Error::from_hresult(E_INVALIDARG));
            }
            let req = unsafe { *pformatetcin };
            if req.dwAspect != DVASPECT_CONTENT.0 {
                return Err(Error::from_hresult(DV_E_DVASPECT));
            }
            if req.lindex != -1 {
                return Err(Error::from_hresult(DV_E_LINDEX));
            }
            if (req.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
                return Err(Error::from_hresult(DV_E_TYMED));
            }
            let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = guard.iter().find(|e| formats_match(&e.format, &req)) else {
                return Err(Error::from_hresult(DV_E_FORMATETC));
            };
            bytes_to_stgmedium(&entry.bytes)
        }

        fn GetDataHere(
            &self,
            _pformatetc: *const FORMATETC,
            _pmedium: *mut STGMEDIUM,
        ) -> windows::core::Result<()> {
            Err(Error::from_hresult(E_NOTIMPL))
        }

        fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
            if pformatetc.is_null() {
                return E_INVALIDARG;
            }
            let req = unsafe { *pformatetc };
            if req.dwAspect != DVASPECT_CONTENT.0 {
                return DV_E_DVASPECT;
            }
            if req.lindex != -1 {
                return DV_E_LINDEX;
            }
            if (req.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
                return DV_E_TYMED;
            }
            let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if guard.iter().any(|e| formats_match(&e.format, &req)) {
                S_OK
            } else {
                DV_E_FORMATETC
            }
        }

        fn GetCanonicalFormatEtc(
            &self,
            pformatetcin: *const FORMATETC,
            pformatetcout: *mut FORMATETC,
        ) -> HRESULT {
            if pformatetcout.is_null() {
                return E_POINTER;
            }
            unsafe {
                if !pformatetcin.is_null() {
                    let mut out = *pformatetcin;
                    out.ptd = std::ptr::null_mut();
                    pformatetcout.write(out);
                }
            }
            DATA_S_SAMEFORMATETC
        }

        fn SetData(
            &self,
            pformatetc: *const FORMATETC,
            pmedium: *const STGMEDIUM,
            frelease: windows::core::BOOL,
        ) -> windows::core::Result<()> {
            if pformatetc.is_null() || pmedium.is_null() {
                return Err(Error::from_hresult(E_INVALIDARG));
            }
            let fmt = unsafe { *pformatetc };
            let med = unsafe { &*pmedium };
            let res = if med.tymed == TYMED_HGLOBAL.0 as u32 {
                let hglobal = unsafe { med.u.hGlobal };
                if let Some(bytes) = read_hglobal_bytes(hglobal) {
                    // Never allow a caller to overwrite CF_HDROP or Preferred DropEffect.
                    let pref_fmt = preferred_drop_effect_format();
                    if fmt.cfFormat != CF_HDROP.0 && fmt.cfFormat != pref_fmt {
                        let mut stored_fmt = fmt;
                        stored_fmt.ptd = std::ptr::null_mut();
                        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(existing) = guard
                            .iter_mut()
                            .find(|e| e.format.cfFormat == stored_fmt.cfFormat)
                        {
                            existing.format = stored_fmt;
                            existing.bytes = bytes;
                        } else {
                            guard.push(FormatEntry {
                                format: stored_fmt,
                                bytes,
                            });
                        }
                    }
                    Ok(())
                } else {
                    Err(Error::from_hresult(E_OUTOFMEMORY))
                }
            } else {
                Err(Error::from_hresult(DV_E_TYMED))
            };
            if frelease.as_bool() {
                unsafe { ReleaseStgMedium(pmedium as *mut STGMEDIUM) };
            }
            res
        }

        fn EnumFormatEtc(&self, dwdirection: u32) -> windows::core::Result<IEnumFORMATETC> {
            if dwdirection != DATADIR_GET.0 as u32 {
                return Err(Error::from_hresult(E_NOTIMPL));
            }
            let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let formats = guard.iter().map(|e| e.format).collect();
            Ok(FormatEnumerator {
                formats,
                index: AtomicUsize::new(0),
            }
            .into())
        }

        fn DAdvise(
            &self,
            _pformatetc: *const FORMATETC,
            _advf: u32,
            _padvsink: windows::core::Ref<'_, IAdviseSink>,
        ) -> windows::core::Result<u32> {
            Err(Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
        }

        fn DUnadvise(&self, _dwconnection: u32) -> windows::core::Result<()> {
            Err(Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
        }

        fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
            Err(Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
        }
    }

    #[implement(IDropSource)]
    struct FileDropSource;

    impl IDropSource_Impl for FileDropSource_Impl {
        fn QueryContinueDrag(
            &self,
            fescapepressed: windows::core::BOOL,
            grfkeystate: MODIFIERKEYS_FLAGS,
        ) -> HRESULT {
            if fescapepressed.as_bool() {
                return DRAGDROP_S_CANCEL;
            }
            if (grfkeystate.0 & MK_LBUTTON.0) == 0 {
                return DRAGDROP_S_DROP;
            }
            S_OK
        }

        fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }

    /// Creates a compact dark rounded-pill drag ghost image showing the filename
    /// or `"N files"` count. Returns `(HBITMAP, width, height)` if successful.
    fn create_drag_badge_bitmap(label: &str) -> Option<(HBITMAP, i32, i32)> {
        let width = 220i32;
        let height = 34i32;
        unsafe {
            let hdc = CreateCompatibleDC(None);
            if hdc.is_invalid() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let Ok(hbmp) = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                let _ = DeleteDC(hdc);
                return None;
            };
            if bits.is_null() {
                let _ = DeleteObject(HGDIOBJ(hbmp.0));
                let _ = DeleteDC(hdc);
                return None;
            }

            let pixels = std::slice::from_raw_parts_mut(bits as *mut u8, (width * height * 4) as usize);
            // Fill with magenta color key (0x00FF00FF in COLORREF -> B=255, G=0, R=255).
            for px in pixels.chunks_exact_mut(4) {
                px[0] = 0xFF;
                px[1] = 0x00;
                px[2] = 0xFF;
                px[3] = 0xFF;
            }

            let old_bmp = SelectObject(hdc, HGDIOBJ(hbmp.0));
            let brush = CreateSolidBrush(COLORREF(0x0024_1E1A)); // dark slate BGR
            let pen = CreatePen(PS_SOLID, 1, COLORREF(0x004A_92FB)); // Coucou amber #fb923c in BGR
            let old_brush = SelectObject(hdc, HGDIOBJ(brush.0));
            let old_pen = SelectObject(hdc, HGDIOBJ(pen.0));
            let _ = RoundRect(hdc, 0, 0, width, height, 14, 14);
            SelectObject(hdc, old_pen);
            SelectObject(hdc, old_brush);
            let _ = DeleteObject(HGDIOBJ(pen.0));
            let _ = DeleteObject(HGDIOBJ(brush.0));

            let font = CreateFontW(
                -13,
                0,
                0,
                0,
                FW_SEMIBOLD.0 as i32,
                0,
                0,
                0,
                windows::Win32::Graphics::Gdi::DEFAULT_CHARSET,
                Default::default(),
                Default::default(),
                Default::default(),
                0,
                windows::core::w!("Segoe UI"),
            );
            let old_font = if !font.is_invalid() {
                SelectObject(hdc, HGDIOBJ(font.0))
            } else {
                HGDIOBJ(std::ptr::null_mut())
            };
            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(hdc, COLORREF(0x00FF_FFFF));
            let mut wide: Vec<u16> = label.encode_utf16().collect();
            let mut rect = RECT {
                left: 12,
                top: 0,
                right: width - 12,
                bottom: height,
            };
            let _ = DrawTextW(
                hdc,
                &mut wide,
                &mut rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            if !font.is_invalid() {
                SelectObject(hdc, old_font);
                let _ = DeleteObject(HGDIOBJ(font.0));
            }

            SelectObject(hdc, old_bmp);
            let _ = DeleteDC(hdc);
            Some((hbmp, width, height))
        }
    }

    fn attach_drag_preview(data_obj: &IDataObject, paths: &[PathBuf]) {
        let label = drag_badge_label(paths);
        let Some((hbmp, width, height)) = create_drag_badge_bitmap(&label) else {
            return;
        };
        unsafe {
            let helper: Result<IDragSourceHelper, _> =
                CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER);
            let Ok(helper) = helper else {
                let _ = DeleteObject(HGDIOBJ(hbmp.0));
                return;
            };
            let img = SHDRAGIMAGE {
                sizeDragImage: SIZE {
                    cx: width,
                    cy: height,
                },
                ptOffset: POINT { x: 16, y: height / 2 },
                hbmpDragImage: hbmp,
                crColorKey: COLORREF(0x00FF_00FF),
            };
            // On success, IDragSourceHelper takes ownership of `hbmpDragImage`.
            if helper.InitializeFromBitmap(&img, data_obj).is_err() {
                let _ = DeleteObject(HGDIOBJ(hbmp.0));
            }
        }
    }

    fn run_drag_blocking(paths: Vec<PathBuf>, missing: Vec<String>) -> DragOutResult {
        let count = paths.len();
        let _guard = match DragFlagGuard::try_acquire() {
            Some(g) => g,
            None => {
                return DragOutResult {
                    status: "error".into(),
                    effect: 0,
                    count: 0,
                    missing,
                    message: Some("Another drag operation is already in progress.".into()),
                };
            }
        };

        // Release any stale capture held by this thread before starting OLE drag.
        unsafe {
            let _ = ReleaseCapture();
        }
        // Bail cleanly if the user already released the button before IPC reached the UI thread.
        if unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) >= 0 } {
            return DragOutResult {
                status: "cancelled".into(),
                effect: 0,
                count,
                missing,
                message: None,
            };
        }

        let _ole = match OleGuard::init() {
            Ok(g) => g,
            Err(err) => {
                return DragOutResult {
                    status: "error".into(),
                    effect: 0,
                    count,
                    missing,
                    message: Some(format!("OleInitialize failed: {err}")),
                };
            }
        };

        let obj_impl = match FileDataObject::new(&paths) {
            Ok(o) => o,
            Err(msg) => {
                return DragOutResult {
                    status: "error".into(),
                    effect: 0,
                    count,
                    missing,
                    message: Some(msg),
                };
            }
        };
        let data_obj: IDataObject = obj_impl.into();
        let drop_source: IDropSource = FileDropSource.into();
        attach_drag_preview(&data_obj, &paths);

        let mut effect = DROPEFFECT_NONE;
        let hr = unsafe { DoDragDrop(&data_obj, &drop_source, DROPEFFECT_COPY, &mut effect) };

        if hr == DRAGDROP_S_DROP {
            if (effect.0 & DROPEFFECT_COPY.0) != 0 {
                crate::log::line(format!("[fileshelf] OLE drag copied {count} file(s)"));
                DragOutResult {
                    status: "copied".into(),
                    effect: effect.0,
                    count,
                    missing,
                    message: None,
                }
            } else {
                crate::log::line(format!("[fileshelf] OLE drag ended with no target (effect={})", effect.0));
                DragOutResult {
                    status: "no_target".into(),
                    effect: effect.0,
                    count,
                    missing,
                    message: None,
                }
            }
        } else if hr == DRAGDROP_S_CANCEL {
            crate::log::line(format!("[fileshelf] OLE drag cancelled ({count} file(s))"));
            DragOutResult {
                status: "cancelled".into(),
                effect: 0,
                count,
                missing,
                message: None,
            }
        } else {
            crate::log::line(format!("[fileshelf] OLE DoDragDrop failed: 0x{:08x}", hr.0 as u32));
            DragOutResult {
                status: "error".into(),
                effect: effect.0,
                count,
                missing,
                message: Some(format!("Native drag failed (0x{:08x})", hr.0 as u32)),
            }
        }
    }

    pub async fn start_drag_async(
        app: AppHandle,
        paths: Vec<PathBuf>,
        missing: Vec<String>,
    ) -> Result<DragOutResult, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.run_on_main_thread(move || {
            let result = run_drag_blocking(paths, missing);
            let _ = tx.send(result);
        })
        .map_err(|e| format!("Failed to schedule native drag on UI thread: {e}"))?;
        rx.await
            .map_err(|_| "Native drag task terminated unexpectedly.".into())
    }

    #[cfg(test)]
    mod win_tests {
        use super::*;
        use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

        #[test]
        fn data_object_exposes_cf_hdrop_and_preferred_copy_decodable_by_shell32() {
            let _ole = OleGuard::init().expect("OleInitialize");
            let paths = vec![
                PathBuf::from(r"C:\Temp\Report (Final) & Notes.pdf"),
                PathBuf::from(r"D:\Projects\தமிழ் 日本語 file.docx"),
            ];
            let obj: IDataObject = FileDataObject::new(&paths).expect("data object").into();

            // EnumFormatEtc returns CF_HDROP and Preferred DropEffect.
            let enumerator = unsafe { obj.EnumFormatEtc(DATADIR_GET.0 as u32) }.expect("enum");
            let mut fmts = [FORMATETC::default(); 4];
            let mut fetched = 0u32;
            let hr = unsafe { enumerator.Next(&mut fmts, Some(&mut fetched)) };
            assert_eq!(hr, S_FALSE);
            assert_eq!(fetched, 2);
            assert_eq!(fmts[0].cfFormat, CF_HDROP.0);
            assert_eq!(fmts[1].cfFormat, preferred_drop_effect_format());

            // QueryGetData & GetData for CF_HDROP decoded via Shell32's DragQueryFileW.
            let hdrop_fmt = standard_formatetc(CF_HDROP.0);
            assert_eq!(unsafe { obj.QueryGetData(&hdrop_fmt) }, S_OK);
            let mut med = unsafe { obj.GetData(&hdrop_fmt) }.expect("GetData CF_HDROP");
            assert_eq!(med.tymed, TYMED_HGLOBAL.0 as u32);
            let hdrop = HDROP(unsafe { med.u.hGlobal.0 });
            let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
            assert_eq!(count, 2);
            let mut decoded = Vec::new();
            for i in 0..count {
                let len = unsafe { DragQueryFileW(hdrop, i, None) } as usize;
                let mut buf = vec![0u16; len + 1];
                unsafe { DragQueryFileW(hdrop, i, Some(&mut buf)) };
                decoded.push(String::from_utf16_lossy(&buf[..len]));
            }
            unsafe { ReleaseStgMedium(&mut med) };
            assert_eq!(decoded[0], r"C:\Temp\Report (Final) & Notes.pdf");
            assert_eq!(decoded[1], r"D:\Projects\தமிழ் 日本語 file.docx");

            // Preferred DropEffect must equal DROPEFFECT_COPY (1).
            let pref_fmt = standard_formatetc(preferred_drop_effect_format());
            let mut pref_med = unsafe { obj.GetData(&pref_fmt) }.expect("GetData Preferred DropEffect");
            let bytes = read_hglobal_bytes(unsafe { pref_med.u.hGlobal }).expect("pref bytes");
            unsafe { ReleaseStgMedium(&mut pref_med) };
            assert_eq!(&bytes[..4], &DROPEFFECT_COPY.0.to_le_bytes());

            // SetData must refuse overwriting CF_HDROP or Preferred DropEffect.
            let rogue = bytes_to_stgmedium(&2u32.to_le_bytes()).expect("rogue med");
            unsafe { obj.SetData(&pref_fmt, &rogue, true) }.expect("SetData ignored");
            let mut check = unsafe { obj.GetData(&pref_fmt) }.expect("GetData check");
            let check_bytes = read_hglobal_bytes(unsafe { check.u.hGlobal }).expect("check bytes");
            unsafe { ReleaseStgMedium(&mut check) };
            assert_eq!(&check_bytes[..4], &DROPEFFECT_COPY.0.to_le_bytes());
        }

        #[test]
        fn drop_source_handles_escape_drop_and_continue() {
            let src: IDropSource = FileDropSource.into();
            assert_eq!(
                unsafe { src.QueryContinueDrag(true, MK_LBUTTON) },
                DRAGDROP_S_CANCEL
            );
            assert_eq!(
                unsafe { src.QueryContinueDrag(false, MODIFIERKEYS_FLAGS(0)) },
                DRAGDROP_S_DROP
            );
            assert_eq!(
                unsafe { src.QueryContinueDrag(false, MK_LBUTTON) },
                S_OK
            );
            assert_eq!(
                unsafe { src.GiveFeedback(DROPEFFECT_COPY) },
                DRAGDROP_S_USEDEFAULTCURSORS
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_strips_extended_prefixes_and_rejects_empty() {
        assert_eq!(normalize_drag_path("  "), None);
        assert_eq!(
            normalize_drag_path(r"\\?\C:\Users\Test\file.pdf").as_deref(),
            Some(r"C:\Users\Test\file.pdf")
        );
        assert_eq!(
            normalize_drag_path(r"\\?\UNC\server\share\a.zip").as_deref(),
            Some(r"\\server\share\a.zip")
        );
    }

    #[test]
    fn validate_dedups_and_separates_missing_files() {
        let dir = std::env::temp_dir().join(format!("coucou-shelf-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("Invoice #1 (தமிழ்).pdf");
        std::fs::write(&existing, b"pdf-bytes").unwrap();
        let missing = dir.join("gone.docx");

        let inputs = vec![
            existing.to_string_lossy().into_owned(),
            existing.to_string_lossy().to_uppercase(), // duplicate on Windows
            missing.to_string_lossy().into_owned(),
            "relative-only.txt".into(),
        ];
        let (valid, miss) = validate_drag_paths(&inputs).expect("valid");
        assert_eq!(valid.len(), 1);
        assert_eq!(valid[0], existing);
        assert!(miss.iter().any(|p| p.ends_with("gone.docx")));
        assert!(miss.iter().any(|p| p == "relative-only.txt"));

        assert!(validate_drag_paths(&[]).is_err());
        assert!(validate_drag_paths(&[missing.to_string_lossy().into_owned()]).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropfiles_payload_layout_matches_win32_spec() {
        let paths = vec![
            PathBuf::from(r"C:\Folder With Spaces\a & b.pdf"),
            PathBuf::from(r"D:\日本語\file.zip"),
        ];
        let buf = build_dropfiles_payload(&paths).expect("payload");
        assert_eq!(u32::from_le_bytes(buf[0..4].try_into().unwrap()), 20);
        assert_eq!(i32::from_le_bytes(buf[4..8].try_into().unwrap()), 0);
        assert_eq!(i32::from_le_bytes(buf[8..12].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(buf[12..16].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(buf[16..20].try_into().unwrap()), 1);

        let u16s: Vec<u16> = buf[20..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(&u16s[u16s.len() - 2..], &[0, 0]);
        let parts: Vec<String> = u16s[..u16s.len() - 2]
            .split(|&c| c == 0)
            .map(String::from_utf16_lossy)
            .collect();
        assert_eq!(
            parts,
            vec![
                r"C:\Folder With Spaces\a & b.pdf".to_string(),
                r"D:\日本語\file.zip".to_string(),
            ]
        );
        assert_eq!(build_preferred_drop_effect_copy(), [1, 0, 0, 0]);
        assert_eq!(drag_badge_label(&paths), "2 files");
        assert_eq!(drag_badge_label(&paths[..1]), "a & b.pdf");
    }
}
