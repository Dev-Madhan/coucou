// Coucou Clipboard — Windows-native event-driven clipboard monitoring, content
// classification, persistent history and IPC commands for the frontend.
//
// Architecture:
//   • A background thread creates a hidden message-only window and calls
//     AddClipboardFormatListener so Windows delivers WM_CLIPBOARDUPDATE (0x031D)
//     whenever any application writes to the clipboard.
//   • On each update, we check GetClipboardSequenceNumber() and our own-write
//     sequence ring to skip spurious duplicates and self-restores, open the
//     clipboard with bounded retry backoff, evaluate privacy exclusion formats
//     correctly (reading CanIncludeInClipboardHistory's DWORD value rather than
//     treating presence as exclusion), snapshot raw bytes quickly, and close the
//     clipboard immediately.
//   • Image decoding, canonical SHA-256 hashing, lossless PNG encoding and
//     thumbnail generation run off the Win32 listener thread on a dedicated
//     single-worker queue so rapid updates stay ordered and never stall UI or
//     hold the clipboard lock.
//   • History is persisted atomically to %LOCALAPPDATA%\Coucou\Clipboard\history.json.
//   • Images are saved as PNG files in ..\Clipboard\images\<sha256>.png (with
//     legacy .bmp files still decoded and restorable) and 96px thumbnails in
//     ..\Clipboard\thumbs\<sha256>.png.
//   • The frontend is notified via a "clipboard-changed" Tauri event after every
//     capture so it can re-render immediately without polling.

pub mod image_io;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

const MAX_HISTORY: usize = 100;
const OWN_SEQ_RING: usize = 16;

// ── Data model ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardItem {
    pub id: String,
    /// "text" | "image" | "link"
    pub kind: String,
    /// Plain text, full URL, or absolute local PNG/BMP path for images
    pub content: String,
    /// One-line preview (truncated text, domain for links, "Image WxH" for images)
    pub preview: String,
    pub image_path: Option<String>,
    pub image_width: Option<u32>,
    pub image_height: Option<u32>,
    pub word_count: Option<u32>,
    pub char_count: Option<u32>,
    pub pinned: bool,
    pub created_at: u64, // Unix ms
    pub last_copied_at: u64,
    /// SHA-256 hex of content (text) or canonical decoded RGBA (image)
    pub hash: String,
    pub source_app: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardHistory {
    pub items: Vec<ClipboardItem>,
}

/// Raw snapshot captured while the clipboard lock is held (closed immediately after).
#[cfg(any(windows, test))]
#[derive(Debug)]
enum RawClipboardImage {
    Png(Vec<u8>),
    Dib(Vec<u8>),
}

// ── Store ────────────────────────────────────────────────────────────────────

pub struct ClipboardStore {
    pub history: Mutex<ClipboardHistory>,
    pub monitoring: AtomicBool,
    pub last_seq: AtomicU32,
    pub self_copying: AtomicBool,
    pub own_seqs: Mutex<Vec<u32>>,
    save_lock: Mutex<()>,
    pub dir: PathBuf,
}

impl ClipboardStore {
    pub fn new(dir: PathBuf) -> Self {
        ClipboardStore {
            history: Mutex::new(ClipboardHistory::default()),
            monitoring: AtomicBool::new(true),
            last_seq: AtomicU32::new(0),
            self_copying: AtomicBool::new(false),
            own_seqs: Mutex::new(Vec::new()),
            save_lock: Mutex::new(()),
            dir,
        }
    }

    pub fn history_path(&self) -> PathBuf {
        self.dir.join("history.json")
    }

    pub fn images_dir(&self) -> PathBuf {
        self.dir.join("images")
    }

    pub fn thumbs_dir(&self) -> PathBuf {
        self.dir.join("thumbs")
    }

    pub fn note_own_seq(&self, seq: u32) {
        if seq == 0 {
            return;
        }
        let mut guard = self.own_seqs.lock().unwrap();
        if !guard.contains(&seq) {
            if guard.len() >= OWN_SEQ_RING {
                guard.remove(0);
            }
            guard.push(seq);
        }
        self.last_seq.store(seq, Ordering::Release);
    }

    pub fn is_own_seq(&self, seq: u32) -> bool {
        self.self_copying.load(Ordering::Acquire) || self.own_seqs.lock().unwrap().contains(&seq)
    }

    /// Load persisted history from disk; silently ignore missing or corrupt files.
    pub fn load(&self) {
        let path = self.history_path();
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(h) = serde_json::from_slice::<ClipboardHistory>(&bytes) {
                let count = h.items.len();
                *self.history.lock().unwrap() = h;
                crate::log::line(format!("[clipboard] loaded {count} items from disk"));
            }
        }
    }

    /// Serialize and write history atomically (temp file + rename) under `save_lock`
    /// so concurrent saves can never interleave or overwrite newer snapshots with older ones.
    pub fn save_sync(&self) {
        let _guard = self.save_lock.lock().unwrap();
        let json = {
            let guard = self.history.lock().unwrap();
            match serde_json::to_vec_pretty(&*guard) {
                Ok(v) => v,
                Err(_) => return,
            }
        };
        let _ = std::fs::create_dir_all(&self.dir);
        let path = self.history_path();
        let tmp = self.dir.join("history.json.tmp");
        if std::fs::write(&tmp, &json).is_ok() {
            if std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

    /// Persist history to disk on a background thread (serialized via `save_lock`).
    pub fn save(self: &Arc<Self>) {
        let me = Arc::clone(self);
        std::thread::spawn(move || me.save_sync());
    }

    /// Insert `item` at the front of history, deduplicating by hash and cleaning up
    /// unreferenced image/thumbnail files when unpinned items are evicted.
    pub fn push_item(&self, item: ClipboardItem) -> bool {
        let mut evicted_paths = Vec::new();
        let inserted = {
            let mut guard = self.history.lock().unwrap();
            if let Some(pos) = guard.items.iter().position(|i| i.hash == item.hash) {
                let mut existing = guard.items.remove(pos);
                existing.last_copied_at = now_ms();
                if existing.image_path.is_none() && item.image_path.is_some() {
                    existing.image_path = item.image_path.clone();
                    existing.content = item.content.clone();
                    existing.image_width = item.image_width;
                    existing.image_height = item.image_height;
                }
                guard.items.insert(0, existing);
                false
            } else {
                guard.items.insert(0, item);
                while guard.items.len() > MAX_HISTORY {
                    if let Some(pos) = guard.items.iter().rposition(|i| !i.pinned) {
                        let old = guard.items.remove(pos);
                        if let Some(p) = old.image_path {
                            evicted_paths.push(p);
                        }
                    } else {
                        break;
                    }
                }
                true
            }
        };

        if !evicted_paths.is_empty() {
            let guard = self.history.lock().unwrap();
            for p in evicted_paths {
                self.remove_image_if_unreferenced(&guard.items, &p);
            }
        }
        inserted
    }

    fn remove_image_if_unreferenced(&self, remaining: &[ClipboardItem], path_str: &str) {
        if remaining
            .iter()
            .any(|i| i.image_path.as_deref() == Some(path_str))
        {
            return;
        }
        let path = Path::new(path_str);
        let _ = std::fs::remove_file(path);
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            let thumb = self.thumbs_dir().join(format!("{stem}.png"));
            let _ = std::fs::remove_file(thumb);
        }
    }

    /// Saves canonical PNG + thumbnail PNG atomically for a decoded image snapshot.
    /// Returns `(path_string, width, height, hash)`.
    #[cfg(any(windows, test))]
    fn store_image_snapshot(&self, raw: RawClipboardImage) -> Option<(String, u32, u32, String, &'static str, usize)> {
        let (fmt_label, decoded, png_bytes) = match raw {
            RawClipboardImage::Png(bytes) => {
                let img = image_io::decode_png(&bytes)?;
                ("PNG", img, bytes)
            }
            RawClipboardImage::Dib(bytes) => {
                let img = image_io::decode_dib(&bytes)?;
                let encoded = image_io::encode_png(&img)?;
                ("DIB→PNG", img, encoded)
            }
        };

        let hash = image_io::image_content_hash(&decoded);
        let images_dir = self.images_dir();
        let thumbs_dir = self.thumbs_dir();
        let _ = std::fs::create_dir_all(&images_dir);
        let _ = std::fs::create_dir_all(&thumbs_dir);

        let path = images_dir.join(format!("{hash}.png"));
        if !path.exists() {
            atomic_write(&path, &png_bytes)?;
        }
        let thumb_path = thumbs_dir.join(format!("{hash}.png"));
        if !thumb_path.exists() {
            if let Some(thumb_bytes) = image_io::make_thumbnail_png(&decoded, image_io::THUMB_MAX_DIM) {
                let _ = atomic_write(&thumb_path, &thumb_bytes);
            }
        }
        Some((
            path.to_string_lossy().into_owned(),
            decoded.width,
            decoded.height,
            hash,
            fmt_label,
            png_bytes.len(),
        ))
    }

    /// Reads an image item for preview, automatically decoding legacy BMP files
    /// (including broken `BI_BITFIELDS` offsets saved by older builds) into PNG.
    pub fn read_image_data(&self, id: &str) -> Option<ImageDataResult> {
        let item = {
            let guard = self.history.lock().unwrap();
            guard.items.iter().find(|i| i.id == id).cloned()
        }?;
        let path_str = item.image_path?;
        let path = Path::new(&path_str);
        let raw_bytes = std::fs::read(path).ok()?;
        let (mime, format) = image_io::detect_mime_and_format(&raw_bytes, &path_str);

        let (serve_bytes, serve_mime, serve_format, w, h) = if format == "BMP" {
            if let Some(img) = image_io::decode_bmp(&raw_bytes) {
                if let Some(png) = image_io::encode_png(&img) {
                    (png, "image/png", "PNG", img.width, img.height)
                } else {
                    (raw_bytes, mime, format, img.width, img.height)
                }
            } else {
                (
                    raw_bytes,
                    mime,
                    format,
                    item.image_width.unwrap_or(0),
                    item.image_height.unwrap_or(0),
                )
            }
        } else {
            let (dw, dh) = match (item.image_width, item.image_height) {
                (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
                _ => image_io::decode_image_bytes(&raw_bytes)
                    .map(|img| (img.width, img.height))
                    .unwrap_or((0, 0)),
            };
            (raw_bytes, mime, format, dw, dh)
        };

        let size_bytes = serve_bytes.len() as u64;
        let b64 = crate::claude::base64_for(&serve_bytes);
        Some(ImageDataResult {
            data_url: format!("data:{serve_mime};base64,{b64}"),
            width: w,
            height: h,
            size_bytes,
            format: serve_format.into(),
        })
    }

    /// Reads (or lazily creates and caches) a compact PNG thumbnail data URL.
    pub fn read_image_thumbnail(&self, id: &str) -> Option<String> {
        let item = {
            let guard = self.history.lock().unwrap();
            guard.items.iter().find(|i| i.id == id).cloned()
        }?;
        let path_str = item.image_path?;
        let path = Path::new(&path_str);
        let stem = path.file_stem()?.to_str()?;
        let thumb_path = self.thumbs_dir().join(format!("{stem}.png"));

        if let Ok(bytes) = std::fs::read(&thumb_path) {
            if image_io::is_png(&bytes) {
                let b64 = crate::claude::base64_for(&bytes);
                return Some(format!("data:image/png;base64,{b64}"));
            }
        }

        let raw_bytes = std::fs::read(path).ok()?;
        let img = image_io::decode_image_bytes(&raw_bytes)?;
        let thumb_bytes = image_io::make_thumbnail_png(&img, image_io::THUMB_MAX_DIM)?;
        let _ = std::fs::create_dir_all(self.thumbs_dir());
        let _ = atomic_write(&thumb_path, &thumb_bytes);
        let b64 = crate::claude::base64_for(&thumb_bytes);
        Some(format!("data:image/png;base64,{b64}"))
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Option<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).ok()?;
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(path);
        std::fs::rename(&tmp, path).ok()?;
    }
    Some(())
}

// ── Module-level singleton ───────────────────────────────────────────────────

static STORE: OnceLock<Arc<ClipboardStore>> = OnceLock::new();
static LOADED: std::sync::Once = std::sync::Once::new();

fn store() -> &'static Arc<ClipboardStore> {
    let s = STORE.get_or_init(|| {
        let dir = crate::settings::local_dir().join("Clipboard");
        let _ = std::fs::create_dir_all(dir.join("images"));
        let _ = std::fs::create_dir_all(dir.join("thumbs"));
        Arc::new(ClipboardStore::new(dir))
    });
    LOADED.call_once(|| s.load());
    s
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn new_id() -> String {
    static CTR: AtomicU32 = AtomicU32::new(0);
    format!("{:x}-{:x}", now_ms(), CTR.fetch_add(1, Ordering::Relaxed))
}

fn classify_text(text: &str) -> (&'static str, String) {
    let trimmed = text.trim();
    if (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
        && !trimmed.contains('\n')
        && !trimmed.contains(' ')
    {
        let preview = trimmed
            .split("://")
            .nth(1)
            .unwrap_or(trimmed)
            .split('/')
            .next()
            .unwrap_or(trimmed)
            .to_string();
        ("link", preview)
    } else {
        let preview: String = trimmed.chars().take(80).collect();
        let preview = if trimmed.chars().count() > 80 {
            format!("{preview}…")
        } else {
            preview
        };
        ("text", preview)
    }
}

fn word_count(s: &str) -> u32 {
    s.split_whitespace().count() as u32
}

// ── Windows clipboard access ─────────────────────────────────────────────────

#[cfg(windows)]
mod win {
    use super::*;
    use std::sync::mpsc;
    use windows::core::w;
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS, HBITMAP, HBRUSH,
    };
    use windows::Win32::System::DataExchange::{
        AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
        GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        PostQuitMessage, RegisterClassExW, CS_HREDRAW, CS_VREDRAW, MSG, WM_CLIPBOARDUPDATE,
        WM_DESTROY, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
    };

    const CF_BITMAP: u32 = 2;
    const CF_DIB: u32 = 8;
    const CF_UNICODETEXT: u32 = 13;
    const CF_DIBV5: u32 = 17;

    fn png_format() -> Option<u32> {
        static FMT: OnceLock<u32> = OnceLock::new();
        let id = *FMT.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("PNG")) });
        (id != 0).then_some(id)
    }

    fn png_mime_format() -> Option<u32> {
        static FMT: OnceLock<u32> = OnceLock::new();
        let id = *FMT.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("image/png")) });
        (id != 0).then_some(id)
    }

    fn exclude_monitor_format() -> Option<u32> {
        static FMT: OnceLock<u32> = OnceLock::new();
        let id = *FMT.get_or_init(|| unsafe {
            RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"))
        });
        (id != 0).then_some(id)
    }

    fn viewer_ignore_format() -> Option<u32> {
        static FMT: OnceLock<u32> = OnceLock::new();
        let id = *FMT.get_or_init(|| unsafe {
            RegisterClipboardFormatW(w!("Clipboard Viewer Ignore"))
        });
        (id != 0).then_some(id)
    }

    fn can_include_history_format() -> Option<u32> {
        static FMT: OnceLock<u32> = OnceLock::new();
        let id = *FMT.get_or_init(|| unsafe {
            RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory"))
        });
        (id != 0).then_some(id)
    }

    struct GlobalLockGuard(HGLOBAL);
    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = GlobalUnlock(self.0);
            }
        }
    }

    struct SelfCopyGuard<'a>(&'a ClipboardStore);
    impl Drop for SelfCopyGuard<'_> {
        fn drop(&mut self) {
            self.0.self_copying.store(false, Ordering::Release);
        }
    }

    /// Reads raw bytes from an already-open clipboard format, enforcing `max_bytes`
    /// and always releasing the global lock via RAII.
    fn read_format_bytes(format: u32, max_bytes: usize) -> Option<Vec<u8>> {
        unsafe {
            let h = GetClipboardData(format).ok()?;
            let hglobal = HGLOBAL(h.0 as *mut _);
            let size = GlobalSize(hglobal);
            if size == 0 || size > max_bytes {
                return None;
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

    /// Checks whether any supported real image representation is on the clipboard.
    /// Does NOT treat `CF_HDROP`, HTML, or plain-text image URLs as images.
    pub fn has_image() -> bool {
        unsafe {
            png_format().is_some_and(|f| IsClipboardFormatAvailable(f).is_ok())
                || png_mime_format().is_some_and(|f| IsClipboardFormatAvailable(f).is_ok())
                || IsClipboardFormatAvailable(CF_DIBV5).is_ok()
                || IsClipboardFormatAvailable(CF_DIB).is_ok()
                || IsClipboardFormatAvailable(CF_BITMAP).is_ok()
        }
    }

    pub fn has_text() -> bool {
        unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok() }
    }

    /// Evaluates Windows privacy exclusion formats on an **already-open** clipboard.
    fn secret_on_clipboard() -> bool {
        let exclude_monitor =
            exclude_monitor_format().is_some_and(|f| unsafe { IsClipboardFormatAvailable(f).is_ok() });
        let viewer_ignore =
            viewer_ignore_format().is_some_and(|f| unsafe { IsClipboardFormatAvailable(f).is_ok() });
        let can_include_history = can_include_history_format().and_then(|f| {
            let available = unsafe { IsClipboardFormatAvailable(f).is_ok() };
            if !available {
                return None;
            }
            let val = read_format_bytes(f, 64).and_then(|bytes| {
                if bytes.len() >= 4 {
                    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                } else {
                    None
                }
            });
            Some(val)
        });
        image_io::should_exclude_clipboard(exclude_monitor, viewer_ignore, can_include_history)
    }

    /// Open the clipboard with bounded retry backoff (Excel, browsers, Snipping Tool etc.
    /// briefly hold the clipboard lock while committing multi-format payloads).
    pub fn open_clipboard_retry(hwnd: Option<HWND>, max_tries: u32) -> bool {
        for attempt in 0..max_tries {
            if unsafe { OpenClipboard(hwnd).is_ok() } {
                return true;
            }
            if attempt + 1 < max_tries {
                let delay = (15u64 * (1 << attempt.min(3))).min(120);
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
        }
        false
    }

    /// Read CF_UNICODETEXT from an already-open clipboard.
    pub fn read_text() -> Option<String> {
        let bytes = read_format_bytes(CF_UNICODETEXT, 8 * 1024 * 1024)?;
        let wchars = bytes.len() / 2;
        let mut units = Vec::with_capacity(wchars);
        for pair in bytes.chunks_exact(2) {
            let u = u16::from_le_bytes([pair[0], pair[1]]);
            if u == 0 {
                break;
            }
            units.push(u);
        }
        Some(String::from_utf16_lossy(&units))
    }

    /// Extracts pixels from a clipboard `CF_BITMAP` (`HBITMAP`) via `GetDIBits` without
    /// deleting the clipboard-owned handle.
    fn read_hbitmap_as_dib() -> Option<Vec<u8>> {
        unsafe {
            let h = GetClipboardData(CF_BITMAP).ok()?;
            let hbmp = HBITMAP(h.0 as *mut _);
            let mut bm = BITMAP::default();
            let got = GetObjectW(
                hbmp.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut BITMAP as *mut _),
            );
            if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
                return None;
            }
            let width = bm.bmWidth as u32;
            let height = bm.bmHeight as u32;
            let pixel_bytes = image_io::validate_dimensions(width, height)?;

            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: pixel_bytes as u32,
                ..Default::default()
            };

            let hdc = GetDC(None);
            if hdc.is_invalid() {
                return None;
            }
            let mut dib = vec![0u8; 40 + pixel_bytes];
            dib[0..4].copy_from_slice(&40u32.to_le_bytes());
            dib[4..8].copy_from_slice(&(width as i32).to_le_bytes());
            dib[8..12].copy_from_slice(&(-(height as i32)).to_le_bytes());
            dib[12..14].copy_from_slice(&1u16.to_le_bytes());
            dib[14..16].copy_from_slice(&32u16.to_le_bytes());
            dib[16..20].copy_from_slice(&0u32.to_le_bytes());
            dib[20..24].copy_from_slice(&(pixel_bytes as u32).to_le_bytes());

            let lines = GetDIBits(
                hdc,
                hbmp,
                0,
                height,
                Some(dib[40..].as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            let _ = ReleaseDC(None, hdc);
            if lines == 0 {
                return None;
            }
            Some(dib)
        }
    }

    /// Snapshots the best available image representation from an already-open clipboard.
    /// Priority: `"PNG"` → `"image/png"` → `CF_DIBV5` → `CF_DIB` → `CF_BITMAP`.
    fn snapshot_clipboard_image() -> Option<RawClipboardImage> {
        if let Some(fmt) = png_format() {
            if unsafe { IsClipboardFormatAvailable(fmt).is_ok() } {
                if let Some(bytes) = read_format_bytes(fmt, image_io::MAX_CLIPBOARD_BYTES) {
                    if image_io::is_png(&bytes) {
                        return Some(RawClipboardImage::Png(bytes));
                    }
                }
            }
        }
        if let Some(fmt) = png_mime_format() {
            if unsafe { IsClipboardFormatAvailable(fmt).is_ok() } {
                if let Some(bytes) = read_format_bytes(fmt, image_io::MAX_CLIPBOARD_BYTES) {
                    if image_io::is_png(&bytes) {
                        return Some(RawClipboardImage::Png(bytes));
                    }
                }
            }
        }
        if unsafe { IsClipboardFormatAvailable(CF_DIBV5).is_ok() } {
            if let Some(bytes) = read_format_bytes(CF_DIBV5, image_io::MAX_CLIPBOARD_BYTES) {
                return Some(RawClipboardImage::Dib(bytes));
            }
        }
        if unsafe { IsClipboardFormatAvailable(CF_DIB).is_ok() } {
            if let Some(bytes) = read_format_bytes(CF_DIB, image_io::MAX_CLIPBOARD_BYTES) {
                return Some(RawClipboardImage::Dib(bytes));
            }
        }
        if unsafe { IsClipboardFormatAvailable(CF_BITMAP).is_ok() } {
            if let Some(bytes) = read_hbitmap_as_dib() {
                return Some(RawClipboardImage::Dib(bytes));
            }
        }
        None
    }

    /// Places `bytes` on an already-open clipboard under `format`, freeing the `HGLOBAL`
    /// if `GlobalLock` or `SetClipboardData` fails.
    fn set_clipboard_bytes(format: u32, bytes: &[u8]) -> bool {
        unsafe {
            let Ok(hglobal) = GlobalAlloc(GMEM_MOVEABLE, bytes.len()) else {
                return false;
            };
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                let _ = GlobalFree(Some(hglobal));
                return false;
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
            let _ = GlobalUnlock(hglobal);
            if SetClipboardData(format, Some(HANDLE(hglobal.0))).is_ok() {
                true // Windows now owns hglobal
            } else {
                let _ = GlobalFree(Some(hglobal));
                false
            }
        }
    }

    /// Restores a stored PNG or legacy BMP image onto the Windows clipboard in `"PNG"`,
    /// `CF_DIBV5` and `CF_DIB` formats while recording the resulting sequence number to
    /// prevent recursive re-capture.
    pub fn copy_image_to_clipboard(path: &str, s: &ClipboardStore) -> bool {
        let Ok(file_bytes) = std::fs::read(path) else {
            return false;
        };
        let Some(img) = image_io::decode_image_bytes(&file_bytes) else {
            return false;
        };
        let png_bytes = if image_io::is_png(&file_bytes) {
            Some(file_bytes)
        } else {
            image_io::encode_png(&img)
        };
        let dib_v5 = image_io::encode_dib_v5(&img);
        let dib_v1 = image_io::encode_dib_v1(&img);
        if png_bytes.is_none() && dib_v5.is_none() && dib_v1.is_none() {
            return false;
        }

        s.self_copying.store(true, Ordering::Release);
        let _guard = SelfCopyGuard(s);

        unsafe {
            if !open_clipboard_retry(None, 8) {
                return false;
            }
            if EmptyClipboard().is_err() {
                let _ = CloseClipboard();
                return false;
            }
            let mut wrote_any = false;
            if let (Some(fmt), Some(bytes)) = (png_format(), png_bytes.as_deref()) {
                wrote_any |= set_clipboard_bytes(fmt, bytes);
            }
            if let Some(bytes) = dib_v5.as_deref() {
                wrote_any |= set_clipboard_bytes(CF_DIBV5, bytes);
            }
            if let Some(bytes) = dib_v1.as_deref() {
                wrote_any |= set_clipboard_bytes(CF_DIB, bytes);
            }
            s.note_own_seq(GetClipboardSequenceNumber());
            let _ = CloseClipboard();
            s.note_own_seq(GetClipboardSequenceNumber());
            wrote_any
        }
    }

    enum CaptureJob {
        Image { raw: RawClipboardImage },
    }

    static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();
    static IMG_TX: OnceLock<mpsc::Sender<CaptureJob>> = OnceLock::new();

    fn start_image_worker(app: AppHandle) {
        let (tx, rx) = mpsc::channel::<CaptureJob>();
        let _ = IMG_TX.set(tx);
        if let Err(err) = std::thread::Builder::new()
            .name("coucou-clipboard-img".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    match job {
                        CaptureJob::Image { raw } => {
                            let s = store();
                            if !s.monitoring.load(Ordering::Acquire) {
                                continue;
                            }
                            let Some((path, w, h, hash, fmt_label, bytes_len)) =
                                s.store_image_snapshot(raw)
                            else {
                                crate::log::line("[clipboard] skipped invalid or unreadable image");
                                continue;
                            };
                            let now = now_ms();
                            let item = ClipboardItem {
                                id: new_id(),
                                kind: "image".into(),
                                content: path.clone(),
                                preview: format!("Image {w}×{h}"),
                                image_path: Some(path),
                                image_width: Some(w),
                                image_height: Some(h),
                                word_count: None,
                                char_count: None,
                                pinned: false,
                                created_at: now,
                                last_copied_at: now,
                                hash,
                                source_app: None,
                            };
                            let inserted = s.push_item(item);
                            let _ = app.emit("clipboard-changed", ());
                            s.save();
                            crate::log::line(format!(
                                "[clipboard] captured image {w}x{h} ({fmt_label}, {bytes_len} B, new={inserted})"
                            ));
                        }
                    }
                }
            })
        {
            crate::log::line(format!("[clipboard] failed to start image worker: {err}"));
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            m if m == WM_CLIPBOARDUPDATE => {
                if let Some(app) = APP_HANDLE.get() {
                    handle_update(app.clone(), Some(hwnd), 0);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub fn start_listener(app: AppHandle) {
        let _ = APP_HANDLE.set(app.clone());
        start_image_worker(app);
        if let Err(err) = std::thread::Builder::new()
            .name("coucou-clipboard".into())
            .spawn(listener_thread)
        {
            crate::log::line(format!("[clipboard] failed to start listener thread: {err}"));
        }
    }

    fn listener_thread() {
        unsafe {
            let class_name = w!("CoucouClipboardListener");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wnd_proc),
                lpszClassName: class_name,
                hbrBackground: HBRUSH(std::ptr::null_mut()),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);

            let hwnd = CreateWindowExW(
                Default::default(),
                class_name,
                w!(""),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            );
            let Ok(hwnd) = hwnd else {
                crate::log::line("[clipboard] failed to create listener window");
                return;
            };

            if AddClipboardFormatListener(hwnd).is_err() {
                crate::log::line("[clipboard] AddClipboardFormatListener failed");
                let _ = DestroyWindow(hwnd);
                return;
            }
            crate::log::line("[clipboard] listener started");

            let mut msg = MSG::default();
            loop {
                let r = GetMessageW(&mut msg, None, 0, 0);
                if r.0 == 0 || r.0 == -1 {
                    break;
                }
                DispatchMessageW(&msg);
            }
            let _ = RemoveClipboardFormatListener(hwnd);
            let _ = DestroyWindow(hwnd);
            crate::log::line("[clipboard] listener stopped");
        }
    }

    fn schedule_retry(app: AppHandle, target_seq: u32, retry_round: u32) {
        if retry_round >= 3 {
            return;
        }
        let delay_ms = 80u64 * (retry_round as u64 + 1);
        let _ = std::thread::Builder::new()
            .name("coucou-clipboard-retry".into())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                let cur_seq = unsafe { GetClipboardSequenceNumber() };
                if cur_seq != target_seq {
                    return; // newer clipboard update superseded this retry
                }
                handle_update(app, None, retry_round + 1);
            });
    }

    enum Captured {
        Image(RawClipboardImage),
        Text(String),
        Excluded,
        None,
    }

    fn handle_update(app: AppHandle, hwnd: Option<HWND>, retry_round: u32) {
        let s = store();
        let clips_watching = crate::clips::watching();
        let history_watching = s.monitoring.load(Ordering::Acquire);
        if !history_watching && !clips_watching {
            return;
        }

        let seq = unsafe { GetClipboardSequenceNumber() };
        if s.is_own_seq(seq) {
            return;
        }
        if retry_round == 0 && seq == s.last_seq.load(Ordering::Acquire) {
            return;
        }

        if !open_clipboard_retry(hwnd, 6) {
            schedule_retry(app, seq, retry_round);
            return;
        }

        // Snapshot everything needed while holding the clipboard lock, then close immediately.
        let captured = if secret_on_clipboard() {
            Captured::Excluded
        } else if has_image() {
            if !history_watching {
                Captured::None
            } else if let Some(raw) = snapshot_clipboard_image() {
                Captured::Image(raw)
            } else {
                Captured::None
            }
        } else if has_text() {
            match read_text() {
                Some(t) if !t.trim().is_empty() => Captured::Text(t),
                _ => Captured::None,
            }
        } else {
            Captured::None
        };

        let _ = unsafe { CloseClipboard() };
        s.last_seq.store(seq, Ordering::Release);

        match captured {
            Captured::Excluded | Captured::None => {}
            Captured::Image(raw) => {
                if let Some(tx) = IMG_TX.get() {
                    let _ = tx.send(CaptureJob::Image { raw });
                }
            }
            Captured::Text(text) => {
                if crate::flow::paste::is_own(&text) {
                    return;
                }
                if clips_watching {
                    crate::clips::record_text(&text);
                }
                if !history_watching {
                    return;
                }
                let hash = image_io::sha256_hex(text.as_bytes());
                let (kind, preview) = classify_text(&text);
                let wc = word_count(&text);
                let cc = text.chars().count() as u32;
                let now = now_ms();
                let item = ClipboardItem {
                    id: new_id(),
                    kind: kind.into(),
                    content: text,
                    preview,
                    image_path: None,
                    image_width: None,
                    image_height: None,
                    word_count: Some(wc),
                    char_count: Some(cc),
                    pinned: false,
                    created_at: now,
                    last_copied_at: now,
                    hash,
                    source_app: None,
                };
                s.push_item(item);
                let _ = app.emit("clipboard-changed", ());
                s.save();
            }
        }
    }
}

// ── Public entry points ───────────────────────────────────────────────────────

/// Called from lib.rs at startup. Initialises the store and starts the monitor.
pub fn start(app: &AppHandle) {
    let _ = store();

    #[cfg(windows)]
    win::start_listener(app.clone());
}

// ── Tauri commands ────────────────────────────────────────────────────────────

#[tauri::command]
pub fn clipboard_get_history() -> ClipboardHistory {
    store().history.lock().unwrap().clone()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyResult {
    pub ok: bool,
}

#[tauri::command]
pub fn clipboard_copy_item(id: String) -> CopyResult {
    let s = store();
    let item = {
        let guard = s.history.lock().unwrap();
        guard.items.iter().find(|i| i.id == id).cloned()
    };
    let Some(item) = item else {
        return CopyResult { ok: false };
    };

    let ok = match item.kind.as_str() {
        "image" => {
            #[cfg(windows)]
            {
                let path = item.image_path.as_deref().unwrap_or(&item.content);
                win::copy_image_to_clipboard(path, s)
            }
            #[cfg(not(windows))]
            {
                false
            }
        }
        _ => {
            s.self_copying.store(true, Ordering::Release);
            let res = match arboard::Clipboard::new() {
                Ok(mut cb) => cb.set_text(&item.content).is_ok(),
                Err(_) => false,
            };
            #[cfg(windows)]
            {
                let seq = unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() };
                s.note_own_seq(seq);
            }
            s.self_copying.store(false, Ordering::Release);
            res
        }
    };
    CopyResult { ok }
}

#[tauri::command]
pub fn clipboard_pin_item(id: String, pinned: bool) -> bool {
    let s = store();
    let mut guard = s.history.lock().unwrap();
    if let Some(item) = guard.items.iter_mut().find(|i| i.id == id) {
        item.pinned = pinned;
        drop(guard);
        s.save();
        return true;
    }
    false
}

#[tauri::command]
pub fn clipboard_delete_item(id: String) -> bool {
    let s = store();
    let mut guard = s.history.lock().unwrap();
    if let Some(pos) = guard.items.iter().position(|i| i.id == id) {
        let item = guard.items.remove(pos);
        if let Some(path) = item.image_path {
            s.remove_image_if_unreferenced(&guard.items, &path);
        }
        drop(guard);
        s.save();
        return true;
    }
    false
}

#[tauri::command]
pub fn clipboard_clear_history() {
    let s = store();
    let mut guard = s.history.lock().unwrap();
    let mut kept = Vec::new();
    let mut removed_paths = Vec::new();
    for item in guard.items.drain(..) {
        if item.pinned {
            kept.push(item);
        } else if let Some(p) = item.image_path {
            removed_paths.push(p);
        }
    }
    guard.items = kept;
    for p in removed_paths {
        s.remove_image_if_unreferenced(&guard.items, &p);
    }
    drop(guard);
    s.save();
}

#[tauri::command]
pub fn clipboard_set_monitoring(enabled: bool) {
    store().monitoring.store(enabled, Ordering::Release);
}

#[tauri::command]
pub fn clipboard_is_monitoring() -> bool {
    store().monitoring.load(Ordering::Acquire)
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ImageDataResult {
    pub data_url: String,
    pub width: u32,
    pub height: u32,
    pub size_bytes: u64,
    pub format: String,
}

#[tauri::command]
pub fn clipboard_get_image_data(id: String) -> Option<ImageDataResult> {
    store().read_image_data(&id)
}

#[tauri::command]
pub fn clipboard_get_image_thumbnail(id: String) -> Option<String> {
    store().read_image_thumbnail(&id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image_io::{
        decode_bmp, decode_dib, decode_image_bytes, decode_png, detect_mime_and_format,
        encode_dib_v1, encode_dib_v5, encode_png, image_content_hash, make_thumbnail_png,
        sha256_hex, should_exclude_clipboard, validate_dimensions, RgbaImage,
    };

    fn tmp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "coucou-clip-test-{label}-{}-{}",
            std::process::id(),
            new_id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn privacy_format_semantics_allow_can_include_1_and_block_0() {
        assert!(!should_exclude_clipboard(false, false, None));
        assert!(!should_exclude_clipboard(false, false, Some(Some(1))));
        assert!(should_exclude_clipboard(false, false, Some(Some(0))));
        assert!(should_exclude_clipboard(false, false, Some(None)));
        assert!(should_exclude_clipboard(true, false, Some(Some(1))));
        assert!(should_exclude_clipboard(false, true, None));
    }

    #[test]
    fn png_round_trip_preserves_alpha_and_dimensions() {
        let img = RgbaImage {
            width: 2,
            height: 2,
            rgba: vec![
                255, 0, 0, 255,   // opaque red
                0, 255, 0, 128,   // semi-transparent green
                0, 0, 255, 0,     // fully transparent blue
                255, 255, 255, 255, // opaque white
            ],
        };
        let encoded = encode_png(&img).expect("encode png");
        let decoded = decode_png(&encoded).expect("decode png");
        assert_eq!(decoded, img);
        assert_eq!(detect_mime_and_format(&encoded, "x.bin"), ("image/png", "PNG"));
    }

    #[test]
    fn dib_32bit_bi_rgb_all_zero_alpha_promoted_to_opaque_and_nonzero_preserved() {
        let mut opaque_dib = vec![0u8; 40 + 2 * 2 * 4];
        opaque_dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        opaque_dib[4..8].copy_from_slice(&2i32.to_le_bytes());
        opaque_dib[8..12].copy_from_slice(&2i32.to_le_bytes()); // bottom-up
        opaque_dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        opaque_dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        // bottom row (y=1): blue, green; top row (y=0): red, yellow; alpha=0
        opaque_dib[40..44].copy_from_slice(&[255, 0, 0, 0]);
        opaque_dib[44..48].copy_from_slice(&[0, 255, 0, 0]);
        opaque_dib[48..52].copy_from_slice(&[0, 0, 255, 0]);
        opaque_dib[52..56].copy_from_slice(&[0, 255, 255, 0]);
        let dec = decode_dib(&opaque_dib).expect("decode opaque dib");
        assert_eq!(&dec.rgba[0..4], &[255, 0, 0, 255]); // top-left red
        assert_eq!(&dec.rgba[4..8], &[255, 255, 0, 255]); // top-right yellow
        assert_eq!(&dec.rgba[8..12], &[0, 0, 255, 255]); // bottom-left blue
        assert_eq!(&dec.rgba[12..16], &[0, 255, 0, 255]); // bottom-right green

        let mut alpha_dib = opaque_dib.clone();
        alpha_dib[51] = 128; // real alpha on top-left pixel
        let dec_alpha = decode_dib(&alpha_dib).expect("decode alpha dib");
        assert_eq!(dec_alpha.rgba[3], 128);
        assert_eq!(dec_alpha.rgba[7], 0);
    }

    #[test]
    fn dib_and_legacy_bmp_bitfields_offset_bug_decoded_cleanly() {
        // Reproduces exact shape of legacy broken files (hdr=40, comp=3, off=54 instead of 66).
        let mut dib = vec![0u8; 40 + 12 + 4];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&(-1i32).to_le_bytes()); // top-down
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        dib[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        dib[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        dib[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        dib[52..56].copy_from_slice(&[0x33, 0x22, 0x11, 0x00]); // R=0x11 G=0x22 B=0x33

        let from_dib = decode_dib(&dib).expect("decode bitfields dib");
        assert_eq!(from_dib.rgba, vec![0x11, 0x22, 0x33, 255]);

        let mut legacy_bmp = Vec::with_capacity(14 + dib.len());
        legacy_bmp.extend_from_slice(b"BM");
        legacy_bmp.extend_from_slice(&((14 + dib.len()) as u32).to_le_bytes());
        legacy_bmp.extend_from_slice(&[0; 4]);
        legacy_bmp.extend_from_slice(&54u32.to_le_bytes()); // intentionally buggy bfOffBits!
        legacy_bmp.extend_from_slice(&dib);
        let from_bmp = decode_bmp(&legacy_bmp).expect("recover legacy bmp");
        assert_eq!(from_bmp.rgba, vec![0x11, 0x22, 0x33, 255]);
    }

    #[test]
    fn dib_24bit_odd_width_stride_and_16bit_rgb565_and_8bit_palette() {
        // 3x1 24-bit BGR -> 9 bytes padded to 12 bytes
        let mut dib24 = vec![0u8; 40 + 12];
        dib24[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib24[4..8].copy_from_slice(&3i32.to_le_bytes());
        dib24[8..12].copy_from_slice(&1i32.to_le_bytes());
        dib24[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib24[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib24[40..49].copy_from_slice(&[0, 0, 255, 0, 255, 0, 255, 0, 0]);
        let d24 = decode_dib(&dib24).expect("decode 24bpp");
        assert_eq!(
            d24.rgba,
            vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255]
        );

        // 1x1 16-bit RGB565
        let mut dib16 = vec![0u8; 40 + 12 + 4];
        dib16[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib16[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib16[8..12].copy_from_slice(&1i32.to_le_bytes());
        dib16[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib16[14..16].copy_from_slice(&16u16.to_le_bytes());
        dib16[16..20].copy_from_slice(&3u32.to_le_bytes());
        dib16[40..44].copy_from_slice(&0xF800u32.to_le_bytes());
        dib16[44..48].copy_from_slice(&0x07E0u32.to_le_bytes());
        dib16[48..52].copy_from_slice(&0x001Fu32.to_le_bytes());
        dib16[52..54].copy_from_slice(&0xF800u16.to_le_bytes()); // pure red
        let d16 = decode_dib(&dib16).expect("decode rgb565");
        assert_eq!(d16.rgba, vec![255, 0, 0, 255]);

        // 1x1 8-bit indexed palette
        let mut dib8 = vec![0u8; 40 + 8 + 4];
        dib8[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib8[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib8[8..12].copy_from_slice(&1i32.to_le_bytes());
        dib8[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib8[14..16].copy_from_slice(&8u16.to_le_bytes());
        dib8[32..36].copy_from_slice(&2u32.to_le_bytes()); // colors_used = 2
        dib8[44..48].copy_from_slice(&[10, 20, 30, 0]); // index 1 -> R=30,G=20,B=10
        dib8[48] = 1;
        let d8 = decode_dib(&dib8).expect("decode 8bpp");
        assert_eq!(d8.rgba, vec![30, 20, 10, 255]);
    }

    #[test]
    fn dib_v5_and_v1_round_trip_and_canonical_dedup_hash() {
        let img = RgbaImage {
            width: 3,
            height: 2,
            rgba: vec![
                255, 0, 0, 255,   0, 255, 0, 200,   0, 0, 255, 128,
                10, 20, 30, 255,  40, 50, 60, 0,    70, 80, 90, 255,
            ],
        };
        let v5 = encode_dib_v5(&img).expect("encode v5");
        let dec_v5 = decode_dib(&v5).expect("decode v5");
        assert_eq!(dec_v5, img);

        let png = encode_png(&img).expect("encode png");
        let dec_png = decode_image_bytes(&png).expect("decode png");
        assert_eq!(image_content_hash(&dec_v5), image_content_hash(&dec_png));

        let opaque = RgbaImage {
            width: 2,
            height: 1,
            rgba: vec![12, 34, 56, 255, 78, 90, 12, 255],
        };
        let v1 = encode_dib_v1(&opaque).expect("encode v1");
        assert_eq!(decode_dib(&v1).expect("decode v1"), opaque);
    }

    #[test]
    fn malformed_and_oversized_images_rejected_safely() {
        assert!(validate_dimensions(0, 10).is_none());
        assert!(validate_dimensions(10, 0).is_none());
        assert!(validate_dimensions(20_000, 10).is_none());
        assert!(validate_dimensions(10_000, 10_000).is_none());
        assert!(decode_png(b"\x89PNG\r\n\x1a\nbad").is_none());
        assert!(decode_dib(&[0u8; 8]).is_none());
        assert!(decode_bmp(b"BMshort").is_none());
        let mut huge_dib = vec![0u8; 40];
        huge_dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        huge_dib[4..8].copy_from_slice(&30_000i32.to_le_bytes());
        huge_dib[8..12].copy_from_slice(&30_000i32.to_le_bytes());
        huge_dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        huge_dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        assert!(decode_dib(&huge_dib).is_none());
    }

    #[test]
    fn thumbnail_downscales_proportionally_and_preserves_alpha() {
        let mut rgba = vec![0u8; 200 * 100 * 4];
        for px in rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&[20, 120, 240, 128]);
        }
        let img = RgbaImage { width: 200, height: 100, rgba };
        let thumb_png = make_thumbnail_png(&img, 96).expect("thumb");
        let thumb = decode_png(&thumb_png).expect("decode thumb");
        assert_eq!((thumb.width, thumb.height), (96, 48));
        assert_eq!(&thumb.rgba[0..4], &[20, 120, 240, 128]);
    }

    #[test]
    fn store_persists_dedups_evicts_and_serves_image_and_thumbnail() {
        let dir = tmp_dir("store");
        let s = ClipboardStore::new(dir.clone());
        let img = RgbaImage {
            width: 4,
            height: 2,
            rgba: vec![200u8; 4 * 2 * 4],
        };
        let png = encode_png(&img).expect("png");
        let (path, w, h, hash, fmt, _) = s
            .store_image_snapshot(RawClipboardImage::Png(png))
            .expect("store image");
        assert_eq!((w, h, fmt), (4, 2, "PNG"));
        assert!(Path::new(&path).exists());
        assert!(s.thumbs_dir().join(format!("{hash}.png")).exists());

        let item = ClipboardItem {
            id: "img-1".into(),
            kind: "image".into(),
            content: path.clone(),
            preview: format!("Image {w}×{h}"),
            image_path: Some(path.clone()),
            image_width: Some(w),
            image_height: Some(h),
            word_count: None,
            char_count: None,
            pinned: false,
            created_at: 100,
            last_copied_at: 100,
            hash: hash.clone(),
            source_app: None,
        };
        assert!(s.push_item(item.clone()));
        assert!(!s.push_item(item)); // duplicate moves to top instead of duplicating
        assert_eq!(s.history.lock().unwrap().items.len(), 1);

        let served = s.read_image_data("img-1").expect("read_image_data");
        assert!(served.data_url.starts_with("data:image/png;base64,"));
        assert_eq!((served.width, served.height, served.format.as_str()), (4, 2, "PNG"));
        let thumb_url = s.read_image_thumbnail("img-1").expect("thumb url");
        assert!(thumb_url.starts_with("data:image/png;base64,"));

        // Persistence round-trip
        s.save_sync();
        let reloaded = ClipboardStore::new(dir.clone());
        reloaded.load();
        assert_eq!(reloaded.history.lock().unwrap().items.len(), 1);
        assert_eq!(reloaded.history.lock().unwrap().items[0].hash, hash);

        // Eviction cleans up unreferenced image & thumbnail files
        for i in 0..MAX_HISTORY {
            reloaded.push_item(ClipboardItem {
                id: format!("t-{i}"),
                kind: "text".into(),
                content: format!("text {i}"),
                preview: format!("text {i}"),
                image_path: None,
                image_width: None,
                image_height: None,
                word_count: Some(2),
                char_count: Some(6),
                pinned: false,
                created_at: i as u64,
                last_copied_at: i as u64,
                hash: sha256_hex(format!("text {i}").as_bytes()),
                source_app: None,
            });
        }
        assert_eq!(reloaded.history.lock().unwrap().items.len(), MAX_HISTORY);
        assert!(!Path::new(&path).exists());
        assert!(!reloaded.thumbs_dir().join(format!("{hash}.png")).exists());

        // Own sequence tracking prevents recursive self-capture
        reloaded.note_own_seq(42);
        assert!(reloaded.is_own_seq(42));
        assert!(!reloaded.is_own_seq(43));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
