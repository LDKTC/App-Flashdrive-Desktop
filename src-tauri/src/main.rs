#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{atomic::AtomicBool, Mutex},
};
use tauri::{Emitter, Manager, PhysicalPosition, PhysicalSize, State, WebviewWindow};

const APP_EXT: &[&str] = &["exe", "lnk", "bat", "cmd", "url", "appimage", "app"];
const IMG_EXT: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "bmp"];
const AUDIO_EXT: &[&str] = &["mp3", "m4a", "aac", "wav", "ogg", "oga", "flac", "opus"];
const VIDEO_EXT: &[&str] = &["mp4", "m4v", "webm", "mov", "mkv", "ogv"];
const DOC_EXT: &[&str] = &["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "rtf", "odt", "ods", "odp", "csv", "json", "html", "htm"];
const ARCHIVE_EXT: &[&str] = &["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "iso"];
const SKIP_DIR: &[&str] = &["node_modules", "$recycle.bin", "system volume information"];
// ponytail: name heuristic to hide installer/helper exes; tune the list if real apps get hidden
const NOT_APP: &[&str] = &["unins", "setup", "update", "crash", "helper", "install"];

struct Drive {
    root: PathBuf,
    settings_file: PathBuf,
    root_canon: PathBuf, // for the "inside the drive" check
    normal: Mutex<Option<(PhysicalPosition<i32>, PhysicalSize<u32>, bool)>>, // position, inner size, maximized before folding
    has_media: AtomicBool, // queue non-empty: the native minimize button folds to the mini player instead
    last_drop: Mutex<Vec<PathBuf>>, // sources of the most recent drag-drop paste, in case the user wants them deleted
}

#[derive(Serialize)]
struct AppItem {
    name: String,
    path: String,
}

#[derive(Serialize)]
struct Media {
    name: String,
    path: String,
    rel: String,   // path relative to the drive root: stays valid when the drive letter changes
    dir: String,   // folder = album
    album: String,
    arc: bool, // inside a zip: served by the arc:// protocol, not asset:// (same convention as Entry)
}

fn ext_of(p: &Path) -> String {
    p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// The page may only touch paths inside the drive (resolves `..` and links first).
/// A path inside a zip ("D:\a.zip\pics\x.jpg") counts as its zip file.
fn inside(d: &Drive, p: &Path) -> bool {
    let zip = split_archive(p).map(|(z, _)| z);
    fs::canonicalize(zip.as_deref().unwrap_or(p)).map(|c| c.starts_with(&d.root_canon)).unwrap_or(false)
}

fn category(p: &Path) -> &'static str {
    let e = ext_of(p);
    let e = e.as_str();
    [(IMG_EXT, "image"), (AUDIO_EXT, "audio"), (VIDEO_EXT, "video"), (APP_EXT, "app"), (DOC_EXT, "document"), (ARCHIVE_EXT, "archive")]
        .iter()
        .find(|(exts, _)| exts.contains(&e))
        .map_or("other", |(_, c)| c)
}

fn rel_of(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

/// Files under `dir` with an extension in `exts`, `depth` folders deep, at most `limit`.
/// A folder with a matching extension (macOS .app bundle) counts as one item.
fn scan(dir: &Path, exts: &[&str], depth: u32, limit: usize, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        if out.len() >= limit {
            return;
        }
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_lowercase();
        let matched = exts.contains(&ext_of(&p).as_str());
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        // dot names are hidden: also skips macOS "._photo.jpg" AppleDouble junk (4 KB, not an image)
        if name.starts_with('.') {
            continue;
        }
        if is_dir && !matched {
            if depth > 0 && !SKIP_DIR.contains(&name.as_str()) {
                scan(&p, exts, depth - 1, limit, out);
            }
        } else if matched && !(exts == APP_EXT && NOT_APP.iter().any(|w| name.contains(w))) {
            out.push(p);
        }
    }
}

/// One `Media` row; `base` is what "no parent folder" falls back to (the drive root for a real
/// file, the zip file itself for an entry inside one), `base_label` is its album name in that case.
fn media_item(root: &Path, base: &Path, base_label: &str, p: PathBuf, arc: bool) -> Media {
    let dir = p.parent().unwrap_or(base).to_path_buf();
    let album = match dir.file_name() {
        Some(n) if dir != base => n.to_string_lossy().into_owned(),
        _ => base_label.to_string(),
    };
    Media {
        name: p.file_name().unwrap_or_default().to_string_lossy().into_owned(),
        rel: rel_of(root, &p),
        path: p.display().to_string(),
        dir: dir.display().to_string(),
        album,
        arc,
    }
}

/// `.zip` files found under `dir`, `depth` folders deep (same walk shape as `scan`).
fn find_zips(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_lowercase();
        if name.starts_with('.') {
            continue;
        }
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            if depth > 0 && !SKIP_DIR.contains(&name.as_str()) {
                find_zips(&p, depth - 1, out);
            }
        } else if ext_of(&p) == "zip" {
            out.push(p);
        }
    }
}

// Game/software installers on a real drive are routinely multi-GB zips; opening every zip found
// during a whole-drive scan would make the gallery/music/video screens hang (or, for an unusual
// archive the `zip` crate chokes on, fail outright). Skip anything bigger than a media pack would
// plausibly be, and never let one bad zip take down the whole scan.
const ZIP_SCAN_MAX_BYTES: u64 = 300 * 1024 * 1024; // ponytail: 300MB; raise if legit media zips get skipped

/// Matching files inside `z`, or none if it's too big to plausibly be a media pack, errors, or the
/// `zip` crate panics on it (some real-world archives trip it up — this must never take the whole
/// gallery/music/video scan down with it).
fn zip_media_files(z: &Path) -> Vec<(String, u64)> {
    if fs::metadata(z).map(|m| m.len()).unwrap_or(u64::MAX) > ZIP_SCAN_MAX_BYTES {
        return vec![];
    }
    std::panic::catch_unwind(|| zip_files(z)).ok().and_then(Result::ok).unwrap_or_default()
}

/// Real files matching `exts`, plus matching files inside any `.zip` found in the same tree (so a
/// zip of photos/music/clips shows up in the gallery/music/video screens too, not just Files).
fn media(root: &Path, exts: &[&str], depth: u32) -> Vec<Media> {
    let mut found = vec![];
    // tiles show cached 256px thumbnails (thumb:// below), the viewer the original
    scan(root, exts, depth, 5000, &mut found);
    let mut items: Vec<Media> = found.into_iter().map(|p| media_item(root, root, &root.display().to_string(), p, false)).collect();

    let mut zips = vec![];
    find_zips(root, depth, &mut zips);
    for z in zips {
        if items.len() >= 5000 {
            break;
        }
        let zip_label = z.file_name().unwrap_or_default().to_string_lossy().into_owned();
        for (name, _) in zip_media_files(&z) {
            if items.len() >= 5000 {
                break;
            }
            if !exts.contains(&ext_of(Path::new(&name)).as_str()) {
                continue;
            }
            items.push(media_item(root, &z, &zip_label, under(&z, &name), true));
        }
    }
    items
}

#[tauri::command]
fn info(d: State<Drive>) -> String {
    d.root.display().to_string()
}

#[tauri::command]
async fn apps(d: State<'_, Drive>) -> Result<Vec<AppItem>, String> {
    let me = std::env::current_exe().ok().and_then(|p| fs::canonicalize(p).ok());
    let mut found = vec![];
    scan(&d.root, APP_EXT, 2, 300, &mut found);
    Ok(found
        .into_iter()
        .filter(|p| fs::canonicalize(p).ok() != me)
        .map(|p| AppItem {
            name: p.file_stem().unwrap_or_default().to_string_lossy().into_owned(),
            path: p.display().to_string(),
        })
        .collect())
}

fn media_cmd(d: &Drive, exts: &[&str]) -> Vec<Media> {
    media(&d.root, exts, 6)
}

#[tauri::command]
async fn images(d: State<'_, Drive>) -> Result<Vec<Media>, String> {
    Ok(media_cmd(&d, IMG_EXT))
}

#[tauri::command]
async fn music(d: State<'_, Drive>) -> Result<Vec<Media>, String> {
    Ok(media_cmd(&d, AUDIO_EXT))
}

#[tauri::command]
async fn videos(d: State<'_, Drive>) -> Result<Vec<Media>, String> {
    Ok(media_cmd(&d, VIDEO_EXT))
}

/// Launch an app, open a file with the computer's default program, or a folder in the file manager.
/// A file inside a zip is first copied out to the temp folder.
#[tauri::command]
async fn open(path: String, d: State<'_, Drive>) -> Result<(), String> {
    let p = PathBuf::from(&path);
    if !inside(&d, &p) {
        return Err("not allowed".into());
    }
    let p = match split_archive(&p) {
        Some((z, inner)) if !inner.is_empty() => {
            let tmp = std::env::temp_dir().join("FlashdriveHome");
            tauri::async_runtime::spawn_blocking(move || extract_entry(&z, &inner, &tmp)).await.map_err(|e| e.to_string())??
        }
        _ => p,
    };
    let cwd = if p.is_dir() { p.clone() } else { p.parent().unwrap_or(&d.root).to_path_buf() };
    #[cfg(windows)]
    {
        // run .exe directly so portable apps start in their own folder; explorer handles the rest
        // (and elevated exes, which fail a direct spawn)
        if ext_of(&p) == "exe" && Command::new(&p).current_dir(&cwd).spawn().is_ok() {
            return Ok(());
        }
        Command::new("explorer").arg(&p).current_dir(&cwd).spawn().map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    {
        let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        Command::new(opener).arg(&p).current_dir(&cwd).spawn().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Real file icons (PNG data URLs) for app paths; None where unavailable.
#[tauri::command]
async fn icons(paths: Vec<String>, d: State<'_, Drive>) -> Result<Vec<Option<String>>, String> {
    let ok: Vec<bool> = paths.iter().map(|p| inside(&d, Path::new(p))).collect();
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(windows)]
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        paths.iter().zip(ok).map(|(p, ok)| if ok { icon_png(p, 96) } else { None }).collect()
    })
    .await
    .map_err(|e| e.to_string())
}

#[cfg(windows)]
fn icon_png(path: &str, size: i32) -> Option<String> {
    use base64::Engine;
    // same icon Explorer shows, at the requested size
    let png = shell_png(path, size, windows::Win32::UI::Shell::SIIGBF_ICONONLY, true)?;
    Some(format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png)))
}

/// Explorer's picture for `path` (its icon, or a photo's thumbnail) as PNG bytes.
/// Thumbnails come from Windows' own thumbnail cache / the JPEG's embedded preview when it can.
#[cfg(windows)]
fn shell_png(path: &str, size: i32, flags: windows::Win32::UI::Shell::SIIGBF, keep_alpha: bool) -> Option<Vec<u8>> {
    use windows::{
        core::HSTRING,
        Win32::{Foundation::SIZE, Graphics::Gdi::*, UI::Shell::*},
    };
    unsafe {
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(path), None).ok()?;
        let hbmp = factory.GetImage(SIZE { cx: size, cy: size }, flags).ok()?;
        let mut bm = BITMAP::default();
        GetObjectW(hbmp.into(), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as _));
        let (w, h) = (bm.bmWidth, bm.bmHeight);
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down rows
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut px = vec![0u8; (w * h * 4) as usize];
        let dc = GetDC(None);
        let rows = GetDIBits(dc, hbmp, 0, h as u32, Some(px.as_mut_ptr() as _), &mut bmi, DIB_RGB_COLORS);
        ReleaseDC(None, dc);
        let _ = DeleteObject(hbmp.into());
        if rows == 0 || w <= 0 || h <= 0 {
            return None;
        }
        // BGRA premultiplied -> RGBA straight alpha
        for c in px.chunks_exact_mut(4) {
            let a = c[3] as u32;
            let un = |v: u8| if a == 0 { v } else { (v as u32 * 255 / a).min(255) as u8 };
            let (b, g, r) = (un(c[0]), un(c[1]), un(c[2]));
            c[0] = r;
            c[1] = g;
            c[2] = b;
        }
        // photos: drop alpha (thumbnails often come with alpha all 0 = invisible) and the PNG gets smaller
        let (data, color) = if keep_alpha {
            (px, png::ColorType::Rgba)
        } else {
            (px.chunks_exact(4).flat_map(|c| [c[0], c[1], c[2]]).collect(), png::ColorType::Rgb)
        };
        let mut out = vec![];
        {
            let mut enc = png::Encoder::new(&mut out, w as u32, h as u32);
            enc.set_color(color);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().ok()?.write_image_data(&data).ok()?;
        }
        Some(out)
    }
}

#[cfg(not(windows))]
fn icon_png(_path: &str, _size: i32) -> Option<String> {
    None // page falls back to a letter icon
}

// ---------- photo thumbnails: small, cached on this computer ----------
// Gallery tiles used to load the full photo off the flash drive (several MB each) just to show
// it at ~170px. Now thumb://<path> answers with a 256px PNG, made once and kept on the computer,
// so opening the gallery again barely touches the drive.

const THUMB_PX: i32 = 256;

/// Thumbnail cache folder on the computer (not the flash drive: that's the slow part).
fn thumb_cache() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("FlashdriveHome").join("thumbs")
}

/// Cache file name: the photo's path inside the drive + size + modified time, so it survives a
/// drive-letter change (E: -> F:) and is remade when the photo changes.
fn thumb_key(root: &Path, p: &Path, size: u64, modified: Option<u64>) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    rel_of(root, p).to_lowercase().hash(&mut h);
    size.hash(&mut h);
    modified.hash(&mut h);
    format!("{:016x}.png", h.finish())
}

/// Write then rename: a request for the same photo never reads a half-written cache file.
fn thumb_cache_write(cache: &Path, key: &Path, bytes: &[u8]) {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = key.with_extension(format!("{}.{}.tmp", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    if fs::create_dir_all(cache).is_ok() && fs::write(&tmp, bytes).is_ok() && fs::rename(&tmp, key).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// Cached thumbnail, or `make` one and cache it. None = couldn't (the page shows the original).
fn thumb_bytes(root: &Path, p: &Path, cache: &Path, make: impl FnOnce(&Path) -> Option<Vec<u8>>) -> Option<Vec<u8>> {
    let md = fs::metadata(p).ok()?;
    let modified = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs());
    let f = cache.join(thumb_key(root, p, md.len(), modified));
    if let Ok(b) = fs::read(&f) {
        return Some(b);
    }
    let b = make(p)?;
    thumb_cache_write(cache, &f, &b);
    Some(b)
}

/// Same, for a photo inside a zip: Explorer's shell API can't read a synthetic "D:\a.zip\x.jpg"
/// path, so the entry is extracted to a real scratch file just for the `make` call and discarded
/// right after -- only the resulting small thumbnail is kept. Keyed by the zip's own size+mtime and
/// the entry's size (zip entries don't carry a reliably comparable per-file mtime of their own).
fn zip_thumb_bytes(root: &Path, z: &Path, inner: &str, pseudo: &Path, cache: &Path, make: impl FnOnce(&Path) -> Option<Vec<u8>>) -> Option<Vec<u8>> {
    let size = zip_files(z).ok()?.into_iter().find(|(n, _)| n == inner)?.1;
    let modified = fs::metadata(z).ok()?.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs());
    let key = cache.join(thumb_key(root, pseudo, size, modified));
    if let Ok(b) = fs::read(&key) {
        return Some(b);
    }
    let real = extract_entry(z, inner, &std::env::temp_dir().join("FlashdriveHome-thumbsrc")).ok()?;
    let png = make(&real);
    let _ = fs::remove_file(&real);
    let png = png?;
    thumb_cache_write(cache, &key, &png);
    Some(png)
}

#[cfg(windows)]
fn make_thumb(p: &Path) -> Option<Vec<u8>> {
    use windows::Win32::UI::Shell::{SIIGBF, SIIGBF_BIGGERSIZEOK, SIIGBF_THUMBNAILONLY};
    shell_png(&p.display().to_string(), THUMB_PX, SIIGBF(SIIGBF_THUMBNAILONLY.0 | SIIGBF_BIGGERSIZEOK.0), false)
}

#[cfg(not(windows))]
fn make_thumb(_p: &Path) -> Option<Vec<u8>> {
    None // ponytail: Windows only; the page falls back to the original photo
}

fn thumb_response(d: &Drive, url_path: &str, cache: &Path, make: impl FnOnce(&Path) -> Option<Vec<u8>>) -> tauri::http::Response<Vec<u8>> {
    let p = PathBuf::from(pct_decode(url_path.trim_start_matches('/')));
    let b = tauri::http::Response::builder();
    if !inside(d, &p) || !IMG_EXT.contains(&ext_of(&p).as_str()) {
        return b.status(404).body(vec![]).unwrap();
    }
    let png = match split_archive(&p) {
        Some((z, inner)) if !inner.is_empty() => zip_thumb_bytes(&d.root, &z, &inner, &p, cache, make),
        _ => thumb_bytes(&d.root, &p, cache, make),
    };
    match png {
        Some(png) => b.header("Content-Type", "image/png").header("Cache-Control", "max-age=86400").body(png),
        None => b.status(404).body(vec![]),
    }
    .unwrap()
}

/// Thumbnails are made by a few worker threads: dozens of tiles at once would make the flash
/// drive seek back and forth and get slower, not faster.
struct ThumbPool(std::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>);

fn thumb_pool(workers: usize) -> ThumbPool {
    let (tx, rx) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>();
    let rx = std::sync::Arc::new(Mutex::new(rx));
    for _ in 0..workers {
        let rx = rx.clone();
        std::thread::spawn(move || {
            #[cfg(windows)]
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
            }
            loop {
                let job = rx.lock().unwrap().recv();
                match job {
                    Ok(job) => job(),
                    Err(_) => return,
                }
            }
        });
    }
    ThumbPool(tx)
}

/// Screen area in physical pixels: x, y, width, height.
type Area = (i32, i32, i32, i32);

/// Top-left of a `w`x`h` overlay anchored at `pos` inside `wa`, `gap` from the edges.
/// pos: "tl" "tr" "bl" "br" (corners) or "l" "r" (middle of the left/right edge).
fn anchor_xy(wa: Area, w: i32, h: i32, gap: i32, pos: &str) -> (i32, i32) {
    let (ax, ay, aw, ah) = wa;
    let x = if pos.ends_with('l') { ax + gap } else { ax + aw - w - gap };
    let y = match pos.chars().next() {
        Some('t') => ay + gap,
        Some('b') => ay + ah - h - gap,
        _ => ay + (ah - h) / 2,
    };
    (x, y)
}

/// x for an overlay tucked into its side edge (`hide`, leaving a `peek`-px strip) or shown.
fn peek_x(wa: Area, w: i32, gap: i32, peek: i32, pos: &str, hide: bool) -> i32 {
    let (ax, _, aw, _) = wa;
    match (pos.ends_with('l'), hide) {
        (true, true) => ax - w + peek,
        (true, false) => ax + gap,
        (false, true) => ax + aw - peek,
        (false, false) => ax + aw - w - gap,
    }
}

fn work_area(window: &WebviewWindow) -> Result<Option<(f64, Area)>, tauri::Error> {
    Ok(window.current_monitor()?.map(|m| {
        let wa = m.work_area(); // screen minus taskbar
        (m.scale_factor(), (wa.position.x, wa.position.y, wa.size.width as i32, wa.size.height as i32))
    }))
}

/// Tracks whether the queue has anything playing, so the native minimize button (intercepted on
/// Windows, see `install_minimize_hook`) knows whether to fold to the mini player instead.
#[tauri::command]
fn set_has_media(has: bool, d: State<Drive>) {
    d.has_media.store(has, std::sync::atomic::Ordering::Relaxed);
}

/// Fold the window into an always-on-top mini player anchored at `pos`, or restore it.
/// Same window and page, so playback keeps going. `w`/`h` = overlay size in CSS pixels.
#[tauri::command]
fn set_mini(mini: bool, w: f64, h: f64, pos: String, window: WebviewWindow, d: State<Drive>) -> Result<(), tauri::Error> {
    let mut normal = d.normal.lock().unwrap();
    if mini {
        if normal.is_none() {
            *normal = Some((window.outer_position()?, window.inner_size()?, window.is_maximized()?));
        }
        window.unmaximize()?;
        window.set_decorations(false)?;
        window.set_always_on_top(true)?;
        if let Some((s, wa)) = work_area(&window)? {
            let (w, h) = ((w.clamp(200.0, 800.0) * s) as i32, (h.clamp(80.0, 700.0) * s) as i32);
            window.set_size(PhysicalSize::new(w as u32, h as u32))?;
            let (x, y) = anchor_xy(wa, w, h, (12.0 * s) as i32, &pos);
            window.set_position(PhysicalPosition::new(x, y))?;
        }
        window.set_resizable(false)?; // after set_size: GTK ignores resizes of a non-resizable window
    } else if let Some((pos, size, maximized)) = normal.take() {
        window.set_resizable(true)?;
        window.set_always_on_top(false)?;
        window.set_decorations(true)?;
        if size.width > 0 && size.height > 0 {
            window.set_size(size)?;
        } else {
            window.set_size(tauri::LogicalSize::new(1280.0, 800.0))?; // size unknown (some X11 setups)
        }
        window.set_position(pos)?;
        if maximized {
            window.maximize()?;
        }
    }
    Ok(())
}

/// Slide the folded overlay into its side edge (hide) or back out, keeping its current height
/// on screen (so a vertical drag is kept).
#[tauri::command]
fn mini_peek(hide: bool, pos: String, window: WebviewWindow) -> Result<(), tauri::Error> {
    if let Some((s, wa)) = work_area(&window)? {
        let w = window.inner_size()?.width as i32;
        let y = window.outer_position()?.y;
        let x = peek_x(wa, w, (12.0 * s) as i32, (32.0 * s) as i32, &pos, hide); // 32px: wide enough for the tucked strip's small controls
        window.set_position(PhysicalPosition::new(x, y))?;
    }
    Ok(())
}

// ---------- file browser ----------

#[derive(Serialize)]
struct Entry {
    name: String,
    path: String,
    rel: String,
    dir: bool,
    size: u64, // files only; folder sizes come from dir_stats
    modified: Option<u64>, // unix seconds
    kind: &'static str, // "folder" or a category
    arc: bool, // inside a zip: served by the arc:// protocol, not asset://
}

#[derive(Serialize)]
struct Listing {
    path: String,
    crumbs: Vec<(String, String)>, // (name, path) from the drive root down to this folder
    entries: Vec<Entry>,
}

fn list(root: &Path, dir: &Path) -> std::io::Result<Listing> {
    let mut entries = vec![];
    for e in fs::read_dir(dir)?.flatten() {
        let Ok(md) = e.metadata() else { continue };
        let p = e.path();
        entries.push(Entry {
            name: e.file_name().to_string_lossy().into_owned(),
            rel: rel_of(root, &p),
            dir: md.is_dir(),
            size: if md.is_dir() { 0 } else { md.len() },
            modified: md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()),
            kind: if md.is_dir() { "folder" } else { category(&p) },
            path: p.display().to_string(),
            arc: false,
        });
    }
    Ok(Listing { path: dir.display().to_string(), crumbs: crumbs(root, dir), entries })
}

/// (name, path) from the drive root down to `dir`.
fn crumbs(root: &Path, dir: &Path) -> Vec<(String, String)> {
    let mut c: Vec<_> = dir
        .ancestors()
        .take_while(|a| a.starts_with(root))
        .map(|a| {
            let name = if a == root { root.display().to_string() } else { a.file_name().unwrap_or_default().to_string_lossy().into_owned() };
            (name, a.display().to_string())
        })
        .collect();
    c.reverse();
    c
}

#[tauri::command]
async fn list_dir(path: String, d: State<'_, Drive>) -> Result<Listing, String> {
    let p = PathBuf::from(&path);
    if !inside(&d, &p) {
        return Err("not allowed".into());
    }
    let root = d.root.clone();
    tauri::async_runtime::spawn_blocking(move || match split_archive(&p) {
        Some((z, inner)) => Ok(list_archive(&root, &z, &inner, &zip_files(&z)?)),
        None => list(&root, &p).map_err(|e| e.to_string()),
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---------- zip files, browsed like folders: "D:\a.zip\pics\x.jpg" ----------

/// (zip file, entry path inside it with '/') for a path in or at a zip; the zip itself gives "".
fn split_archive(p: &Path) -> Option<(PathBuf, String)> {
    let z = p.ancestors().find(|a| ext_of(a) == "zip" && a.is_file())?;
    let inner: Vec<_> = p.strip_prefix(z).ok()?.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    Some((z.to_path_buf(), inner.join("/")))
}

/// `z` + "a/b/c" as a normal path ("D:\x.zip\a\b\c").
fn under(z: &Path, inner: &str) -> PathBuf {
    inner.split('/').filter(|s| !s.is_empty()).fold(z.to_path_buf(), |p, s| p.join(s))
}

fn open_zip(z: &Path) -> Result<zip::ZipArchive<fs::File>, String> {
    zip::ZipArchive::new(fs::File::open(z).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

/// Entry name with '/' separators (zips made on Windows sometimes use '\').
fn zip_name(n: &str) -> String {
    n.replace('\\', "/").trim_start_matches('/').to_string()
}

/// (entry path, size) of every file in the zip; folders are implied by the paths.
/// Names with "." / ".." parts are left out of the listing (they'd point outside the zip).
// ponytail: re-reads the zip's directory each call; cache per zip if huge archives feel slow
fn zip_files(z: &Path) -> Result<Vec<(String, u64)>, String> {
    let mut a = open_zip(z)?;
    Ok((0..a.len())
        .filter_map(|i| a.by_index_raw(i).ok().filter(|f| !f.is_dir()).map(|f| (zip_name(f.name()), f.size())))
        .filter(|(n, _)| !n.split('/').any(|s| s == ".." || s == "."))
        .collect())
}

fn list_archive(root: &Path, z: &Path, inner: &str, files: &[(String, u64)]) -> Listing {
    let pre = if inner.is_empty() { String::new() } else { format!("{inner}/") };
    let base = under(z, inner);
    let mut seen = std::collections::HashSet::new();
    let mut entries = vec![];
    for (name, size) in files {
        let Some(rest) = name.strip_prefix(&pre) else { continue };
        let (n, dir) = match rest.split_once('/') {
            Some((d, _)) => (d, true),
            None => (rest, false),
        };
        if n.is_empty() || !seen.insert((n, dir)) {
            continue;
        }
        let p = base.join(n);
        entries.push(Entry {
            name: n.to_string(),
            rel: rel_of(root, &p),
            dir,
            size: if dir { 0 } else { *size },
            modified: None,
            kind: if dir { "folder" } else { category(&p) },
            path: p.display().to_string(),
            arc: true,
        });
    }
    Listing { path: base.display().to_string(), crumbs: crumbs(root, &base), entries }
}

/// Same numbers as `stats`, for a folder inside a zip (sizes are uncompressed).
fn archive_stats(z: &Path, inner: &str, files: &[(String, u64)]) -> Stats {
    let pre = if inner.is_empty() { String::new() } else { format!("{inner}/") };
    let base = under(z, inner);
    let mut st = Stats::default();
    let mut dirs = std::collections::HashSet::new();
    for (name, size) in files {
        let Some(rest) = name.strip_prefix(&pre) else { continue };
        let p = under(&base, rest);
        st.bytes += size;
        st.files += 1;
        rest.match_indices('/').for_each(|(i, _)| {
            dirs.insert(&rest[..i]);
        });
        if let Some((top, _)) = rest.split_once('/') {
            *st.children.entry(base.join(top).display().to_string()).or_default() += size;
        }
        let b = st.by_type.entry(category(&p)).or_default();
        b.bytes += size;
        b.count += 1;
        st.largest.push((p.file_name().unwrap_or_default().to_string_lossy().into_owned(), p.display().to_string(), *size));
    }
    st.dirs = dirs.len() as u64;
    st.largest.sort_by(|a, b| b.2.cmp(&a.2));
    st.largest.truncate(10);
    st
}

/// Run `f` on the reader + uncompressed size of the file `inner` inside zip `z`.
fn with_entry<T>(z: &Path, inner: &str, f: impl FnOnce(&mut dyn std::io::Read, u64) -> Result<T, String>) -> Result<T, String> {
    let mut a = open_zip(z)?;
    let i = (0..a.len()).find(|&i| a.by_index_raw(i).map(|e| zip_name(e.name()) == inner).unwrap_or(false)).ok_or("not found in the zip")?;
    let mut e = a.by_index(i).map_err(|e| e.to_string())?;
    let size = e.size();
    f(&mut e, size)
}

// ponytail: whole entry in memory, no Range requests (video seeking may not work); stream if big clips matter
const MAX_IN_APP: u64 = 512 << 20;

/// Bytes of one file inside a zip, for showing it in the app.
fn read_entry(z: &Path, inner: &str) -> Result<Vec<u8>, String> {
    with_entry(z, inner, |r, size| {
        if size > MAX_IN_APP {
            return Err("too big to show in the app".into());
        }
        let mut buf = Vec::with_capacity(size as usize);
        std::io::Read::read_to_end(r, &mut buf).map_err(|e| e.to_string())?;
        Ok(buf)
    })
}

/// Copy one file out of a zip into `dir` (keeping its folders; ".." parts dropped), for opening
/// with the computer's default program.
fn extract_entry(z: &Path, inner: &str, dir: &Path) -> Result<PathBuf, String> {
    let safe = inner.split('/').filter(|s| !s.is_empty() && *s != "." && *s != "..").collect::<Vec<_>>().join("/");
    let out = under(&dir.join(z.file_stem().unwrap_or_default()), &safe);
    with_entry(z, inner, |r, _| {
        fs::create_dir_all(out.parent().unwrap_or(dir)).map_err(|e| e.to_string())?;
        std::io::copy(r, &mut fs::File::create(&out).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        Ok(out.clone())
    })
}

const MAX_TEXT: usize = 8 << 20;

/// First 8 MB of a text file (on the drive or inside a zip) as raw bytes; the page picks the encoding.
fn text_bytes(p: &Path) -> Result<Vec<u8>, String> {
    let mut b = match split_archive(p) {
        Some((z, inner)) if !inner.is_empty() => read_entry(&z, &inner)?,
        _ => {
            let mut b = vec![];
            std::io::Read::read_to_end(&mut std::io::Read::take(fs::File::open(p).map_err(|e| e.to_string())?, MAX_TEXT as u64), &mut b).map_err(|e| e.to_string())?;
            b
        }
    };
    b.truncate(MAX_TEXT);
    Ok(b)
}

#[tauri::command]
async fn read_text(path: String, d: State<'_, Drive>) -> Result<tauri::ipc::Response, String> {
    let p = PathBuf::from(&path);
    if !inside(&d, &p) || p.is_dir() {
        return Err("not allowed".into());
    }
    tauri::async_runtime::spawn_blocking(move || text_bytes(&p).map(tauri::ipc::Response::new)).await.map_err(|e| e.to_string())?
}

fn mime(p: &Path) -> &'static str {
    match ext_of(p).as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "ogv" => "video/ogg",
        _ => "application/octet-stream", // text is decoded by the page itself (UTF-8 or Thai Windows-874)
    }
}

/// %XX-decode a URL path (the page builds it with encodeURIComponent).
fn pct_decode(s: &str) -> String {
    let hex = |c: u8| (c as char).to_digit(16).map(|v| v as u8);
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if let (b'%', Some(Some(h)), Some(Some(l))) = (b[i], b.get(i + 1).map(|&c| hex(c)), b.get(i + 2).map(|&c| hex(c))) {
            out.push(h * 16 + l);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// arc://localhost/<path inside a zip>: that file's bytes, so <img>/<audio>/<video>/fetch can use it.
fn arc_response(d: &Drive, url_path: &str) -> tauri::http::Response<Vec<u8>> {
    let p = PathBuf::from(pct_decode(url_path.trim_start_matches('/')));
    let r = if !inside(d, &p) { Err("not allowed".to_string()) } else { split_archive(&p).ok_or("not in a zip".to_string()).and_then(|(z, inner)| read_entry(&z, &inner)) };
    let b = tauri::http::Response::builder().header("Access-Control-Allow-Origin", "*");
    match r {
        Ok(bytes) => b.header("Content-Type", mime(&p)).body(bytes),
        Err(e) => b.status(404).body(e.into_bytes()),
    }
    .unwrap()
}

#[derive(Serialize, Default)]
struct Bucket {
    bytes: u64,
    count: u64,
}

#[derive(Serialize, Default)]
struct Stats {
    bytes: u64,
    files: u64,
    dirs: u64,
    by_type: BTreeMap<&'static str, Bucket>,
    largest: Vec<(String, String, u64)>, // (name, path, size), biggest first
    children: HashMap<String, u64>,      // size of each direct subfolder, by path
    disk: Option<(u64, u64)>,            // (total, free) bytes of the drive
}

/// Walk everything under `dir` once: totals, sizes per type and per direct subfolder, largest files.
/// Links are not followed, so loops are impossible.
fn stats(dir: &Path) -> Stats {
    let mut st = Stats::default();
    let mut stack = vec![(dir.to_path_buf(), None::<String>)];
    while let Some((d, top)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(md) = e.metadata() else { continue }; // DirEntry::metadata does not follow links
            let p = e.path();
            if md.is_dir() {
                st.dirs += 1;
                let key = top.clone().unwrap_or_else(|| p.display().to_string());
                st.children.entry(key.clone()).or_default();
                stack.push((p, Some(key)));
            } else if md.is_file() {
                let size = md.len();
                st.bytes += size;
                st.files += 1;
                if let Some(k) = &top {
                    *st.children.entry(k.clone()).or_default() += size;
                }
                let b = st.by_type.entry(category(&p)).or_default();
                b.bytes += size;
                b.count += 1;
                if st.largest.len() < 10 || size > st.largest.last().map_or(0, |l| l.2) {
                    st.largest.push((e.file_name().to_string_lossy().into_owned(), p.display().to_string(), size));
                    st.largest.sort_by(|a, b| b.2.cmp(&a.2));
                    st.largest.truncate(10);
                }
            }
        }
    }
    st
}

#[cfg(windows)]
fn disk_space(p: &Path) -> Option<(u64, u64)> {
    use windows::{core::HSTRING, Win32::Storage::FileSystem::GetDiskFreeSpaceExW};
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(p.as_os_str()), Some(&mut avail), Some(&mut total), Some(&mut free)) }.ok()?;
    Some((total, avail))
}

#[cfg(unix)]
fn disk_space(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let block = st.f_frsize as u64;
    Some((st.f_blocks as u64 * block, st.f_bavail as u64 * block))
}

#[cfg(not(any(windows, unix)))]
fn disk_space(_p: &Path) -> Option<(u64, u64)> {
    None
}

#[tauri::command]
async fn dir_stats(path: String, d: State<'_, Drive>) -> Result<Stats, String> {
    let p = PathBuf::from(&path);
    if !inside(&d, &p) {
        return Err("not allowed".into());
    }
    let root = d.root.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut st = match split_archive(&p) {
            Some((z, inner)) => zip_files(&z).map(|f| archive_stats(&z, &inner, &f)).unwrap_or_default(),
            None => stats(&p),
        };
        st.disk = disk_space(&root);
        st
    })
    .await
    .map_err(|e| e.to_string())
}

#[derive(Serialize)]
struct Moved {
    from: String,
    path: String,
    rel: String,
}

#[derive(Serialize, Default)]
struct MoveResult {
    moved: Vec<Moved>,
    failed: Vec<String>, // "name: reason"
}

/// `name` in `dir`, or "name (2).ext", "name (3).ext"... if taken: a move never overwrites.
fn free_path(dir: &Path, name: &std::ffi::OsStr) -> PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let n = Path::new(name);
    let stem = n.file_stem().unwrap_or(name).to_string_lossy();
    let ext = n.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..).map(|i| dir.join(format!("{stem} ({i}){ext}"))).find(|p| !p.exists()).unwrap()
}

/// Move files into folder `dest`, both inside the drive. Each file succeeds or fails on its own.
fn move_into(root: &Path, paths: &[String], dest: &Path) -> MoveResult {
    let mut r = MoveResult::default();
    for f in paths {
        let src = PathBuf::from(f);
        let name = src.file_name().unwrap_or_default().to_owned();
        if src.parent() == Some(dest) {
            continue; // already there
        }
        let to = free_path(dest, &name);
        // ponytail: rename only (same drive); add copy+delete if moving across drives is ever needed
        match fs::rename(&src, &to) {
            Ok(()) => r.moved.push(Moved { from: f.clone(), rel: rel_of(root, &to), path: to.display().to_string() }),
            Err(e) => r.failed.push(format!("{}: {e}", name.to_string_lossy())),
        }
    }
    r
}

#[tauri::command]
async fn move_files(paths: Vec<String>, dest: String, d: State<'_, Drive>) -> Result<MoveResult, String> {
    let dest = PathBuf::from(&dest);
    if !dest.is_dir() || !inside(&d, &dest) || paths.iter().any(|p| !Path::new(p).is_file() || !inside(&d, Path::new(p))) {
        return Err("not allowed".into());
    }
    let root = d.root.clone();
    tauri::async_runtime::spawn_blocking(move || move_into(&root, &paths, &dest)).await.map_err(|e| e.to_string())
}

#[derive(Serialize, Default)]
struct PasteResult {
    copied: Vec<String>,
    skipped: Vec<String>, // name only: directories, or a file that failed to copy
}

/// "name.ext", or "name (1).ext", "name (2).ext", ... for the first one not already in `dir`.
fn unique_name(dir: &Path, name: &std::ffi::OsStr) -> PathBuf {
    let stem = Path::new(name).file_stem().unwrap_or(name).to_string_lossy().into_owned();
    let ext = Path::new(name).extension().map(|e| e.to_string_lossy().into_owned());
    let mut out = dir.join(name);
    let mut n = 1;
    while out.exists() {
        out = dir.join(match &ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        });
        n += 1;
    }
    out
}

/// Copies files dropped from outside the app into `dest` (a real folder inside the drive), skipping
/// anything that isn't a plain file. Returns the result plus the sources that were actually copied,
/// so the caller can remember them for an optional "delete the originals" follow-up.
fn paste_files_sync(dest: &Path, paths: &[String]) -> (PasteResult, Vec<PathBuf>) {
    let mut result = PasteResult::default();
    let mut sources = vec![];
    for p in paths {
        let src = PathBuf::from(p);
        let Some(name) = src.file_name() else { continue };
        if !src.is_file() {
            result.skipped.push(name.to_string_lossy().into_owned());
            continue;
        }
        let out = unique_name(dest, name);
        match fs::copy(&src, &out) {
            Ok(_) => {
                result.copied.push(out.file_name().unwrap().to_string_lossy().into_owned());
                sources.push(src);
            }
            Err(_) => result.skipped.push(name.to_string_lossy().into_owned()),
        }
    }
    (result, sources)
}

/// `paths` are whatever the OS drag-drop handed the page, so they may be anywhere on disk; only
/// `dest` is sandbox-checked — reading an arbitrary source the user just dragged isn't a new risk,
/// but writing is still confined to the drive. `dest.is_dir()` is naturally false for a path inside
/// a zip (it isn't a real directory), so pasting into a zip is rejected for free.
#[tauri::command]
fn paste_files(paths: Vec<String>, dest: String, d: State<Drive>) -> Result<PasteResult, String> {
    let dest_path = PathBuf::from(&dest);
    if !inside(&d, &dest_path) || !dest_path.is_dir() {
        return Err("โฟลเดอร์ปลายทางไม่ถูกต้อง".into());
    }
    let (result, sources) = paste_files_sync(&dest_path, &paths);
    *d.last_drop.lock().unwrap() = sources;
    Ok(result)
}

/// Deletes exactly the source files from the most recent successful `paste_files` call (never an
/// arbitrary caller-supplied path), then forgets them. Returns how many were actually deleted.
#[tauri::command]
fn delete_pasted_sources(d: State<Drive>) -> usize {
    let mut last = d.last_drop.lock().unwrap();
    let n = last.iter().filter(|p| fs::remove_file(p).is_ok()).count();
    last.clear();
    n
}

#[tauri::command]
fn get_settings(d: State<Drive>) -> String {
    fs::read_to_string(&d.settings_file).unwrap_or_else(|_| "{}".into())
}

#[tauri::command]
fn set_settings(json: String, d: State<Drive>) -> Result<(), String> {
    if json.len() > 1_000_000 || serde_json::from_str::<serde_json::Value>(&json).is_err() {
        return Err("invalid settings".into());
    }
    fs::write(&d.settings_file, json).map_err(|e| e.to_string())
}

/// --root=<dir> override; release: the drive the exe runs from (Windows) or the home folder
/// (Linux/macOS, where the app is installed system-wide and "/" would be the whole computer);
/// debug: current folder.
fn root_dir() -> PathBuf {
    if let Some(r) = std::env::args().find_map(|a| a.strip_prefix("--root=").map(PathBuf::from)) {
        return std::path::absolute(&r).unwrap_or(r);
    }
    if cfg!(debug_assertions) {
        return std::env::current_dir().unwrap();
    }
    #[cfg(not(windows))]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home);
    }
    let exe = std::env::current_exe().unwrap();
    exe.ancestors().last().unwrap_or(&exe).to_path_buf()
}

/// Intercepts the native title-bar minimize button: when the player has something loaded,
/// swallow WM_SYSCOMMAND/SC_MINIMIZE and ask the page to fold into the mini player instead of
/// actually minimizing. `window` is leaked once (lives as long as the process; this is the only
/// top-level window and it never gets recreated) so the subclass callback has something to call
/// `.state()`/`.emit()` on.
#[cfg(windows)]
fn install_minimize_hook(window: WebviewWindow) {
    use windows::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::{Shell::SetWindowSubclass, WindowsAndMessaging::{SC_MINIMIZE, WM_SYSCOMMAND}},
    };

    unsafe extern "system" fn proc(hwnd: HWND, umsg: u32, wparam: WPARAM, lparam: LPARAM, _id: usize, data: usize) -> LRESULT {
        if umsg == WM_SYSCOMMAND && wparam.0 & 0xfff0 == SC_MINIMIZE as usize {
            let window = unsafe { &*(data as *const WebviewWindow) };
            if window.state::<Drive>().has_media.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = window.emit("fold-requested", ());
                return LRESULT(0); // handled: don't minimize
            }
        }
        unsafe { windows::Win32::UI::Shell::DefSubclassProc(hwnd, umsg, wparam, lparam) }
    }

    let Ok(hwnd) = window.hwnd() else { return };
    let data = Box::into_raw(Box::new(window)) as usize;
    let _ = unsafe { SetWindowSubclass(hwnd, Some(proc), 1, data) };
}

#[cfg(not(windows))]
fn install_minimize_hook(_window: WebviewWindow) {} // ponytail: Windows only; other platforms just minimize normally

fn main() {
    let root = root_dir();
    // settings travel with the flash drive: next to the exe on Windows (it sits on the drive);
    // elsewhere the exe is installed read-only for everyone, so in the root it shows instead
    let next_to_exe = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join(".flashdrivehome.json")));
    let settings_file = next_to_exe.filter(|_| cfg!(windows)).unwrap_or_else(|| root.join(".flashdrivehome.json"));
    let scope_root = root.clone();
    tauri::Builder::default()
        .manage(Drive {
            root_canon: fs::canonicalize(&root).unwrap_or_else(|_| root.clone()),
            root,
            settings_file,
            normal: Mutex::new(None),
            has_media: AtomicBool::new(false),
            last_drop: Mutex::new(Vec::new()),
        })
        .register_asynchronous_uri_scheme_protocol("arc", |ctx, req, responder| {
            let app = ctx.app_handle().clone();
            let path = req.uri().path().to_string();
            std::thread::spawn(move || responder.respond(arc_response(&app.state::<Drive>(), &path)));
        })
        .manage(thumb_pool(4))
        .register_asynchronous_uri_scheme_protocol("thumb", |ctx, req, responder| {
            let app = ctx.app_handle().clone();
            let path = req.uri().path().to_string();
            let job = Box::new(move || responder.respond(thumb_response(&app.state::<Drive>(), &path, &thumb_cache(), make_thumb)));
            let _ = ctx.app_handle().state::<ThumbPool>().0.send(job);
        })
        .setup(move |app| {
            app.asset_protocol_scope().allow_directory(&scope_root, true)?;
            if let Some(w) = app.webview_windows().values().next() {
                install_minimize_hook(w.clone());
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            info, apps, images, music, videos, open, icons, set_mini, mini_peek, set_has_media, list_dir, dir_stats, move_files, paste_files,
            delete_pasted_sources, read_text, get_settings, set_settings
        ])
        .run(tauri::generate_context!())
        .expect("error while running app");
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn disk_space_reads_the_filesystem() {
        let (total, avail) = disk_space(Path::new("/")).expect("statvfs on /");
        assert!(total > 0 && avail <= total);
    }

    use super::*;

    #[test]
    fn scans_apps_images_music() {
        let d = std::env::temp_dir().join(format!("fd-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        for f in [
            "Game.exe", "Tools/Paint/Paint.exe", "Tools/Paint/unins000.exe", "Deep/a/b/Too.exe",
            "Pics/a.JPG", "Pics/trip/b.png", "Music/Rock/song.MP3", "Music/x.flac", "Clips/trip.MP4", "notes.txt",
            "node_modules/x.exe", ".hidden/y.png", "Pics/._a.JPG", "._Game.exe",
        ] {
            let p = d.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "").unwrap();
        }
        fs::create_dir_all(d.join("Calc.app")).unwrap();
        let rel = |exts, depth| {
            let mut v = vec![];
            scan(&d, exts, depth, 100, &mut v);
            v.iter().map(|p| p.strip_prefix(&d).unwrap().to_string_lossy().replace('\\', "/")).collect::<Vec<_>>()
        };
        assert_eq!(rel(APP_EXT, 2), ["Calc.app", "Game.exe", "Tools/Paint/Paint.exe"]);
        assert_eq!(rel(IMG_EXT, 6), ["Pics/a.JPG", "Pics/trip/b.png"]);
        assert_eq!(rel(AUDIO_EXT, 6), ["Music/Rock/song.MP3", "Music/x.flac"]);
        assert_eq!(rel(VIDEO_EXT, 6), ["Clips/trip.MP4"]);

        let m = media(&d, AUDIO_EXT, 6);
        assert_eq!((m[0].album.as_str(), m[0].rel.as_str()), ("Rock", "Music/Rock/song.MP3"));
        assert_eq!(m[1].album, "Music");

        let mut one = vec![];
        scan(&d, IMG_EXT, 6, 1, &mut one);
        assert_eq!(one.len(), 1);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn folder_stats_and_listing() {
        let d = std::env::temp_dir().join(format!("fd-stats-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let put = |f: &str, n: usize| {
            let p = d.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, vec![0u8; n]).unwrap();
        };
        put("a.mp3", 300);
        put("Pics/x.png", 1000);
        put("Pics/old/y.jpg", 50);
        put("Docs/r.pdf", 20);
        put("Docs/z.unknown", 5);
        fs::create_dir_all(d.join("Empty")).unwrap();

        let st = stats(&d);
        assert_eq!((st.bytes, st.files, st.dirs), (1375, 5, 4));
        assert_eq!(st.children[&d.join("Pics").display().to_string()], 1050);
        assert_eq!(st.children[&d.join("Docs").display().to_string()], 25);
        assert_eq!(st.children[&d.join("Empty").display().to_string()], 0);
        assert_eq!((st.by_type["image"].bytes, st.by_type["image"].count), (1050, 2));
        assert_eq!((st.by_type["document"].bytes, st.by_type["other"].bytes, st.by_type["audio"].bytes), (20, 5, 300));
        assert_eq!(st.largest.iter().map(|l| l.0.as_str()).collect::<Vec<_>>(), ["x.png", "a.mp3", "y.jpg", "r.pdf", "z.unknown"]);

        let l = list(&d, &d.join("Pics/old")).unwrap();
        assert_eq!(l.crumbs.iter().map(|c| c.0.as_str()).collect::<Vec<_>>()[1..], ["Pics", "old"]);
        assert_eq!((l.entries.len(), l.entries[0].kind, l.entries[0].size, l.entries[0].rel.as_str()), (1, "image", 50, "Pics/old/y.jpg"));

        // inside(): only paths under the drive root
        let drive = Drive { root: d.clone(), root_canon: fs::canonicalize(&d).unwrap(), settings_file: d.join("s"), normal: Mutex::new(None), has_media: AtomicBool::new(false), last_drop: Mutex::new(Vec::new()) };
        assert!(inside(&drive, &d.join("Pics/x.png")));
        assert!(inside(&drive, &d));
        assert!(!inside(&drive, &d.join("Pics/../..")));
        assert!(!inside(&drive, &std::env::temp_dir()));
        assert!(!inside(&drive, &d.join("missing.txt")));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn move_never_overwrites() {
        let d = std::env::temp_dir().join(format!("fd-move-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("A")).unwrap();
        fs::create_dir_all(d.join("B")).unwrap();
        for (f, s) in [("A/x.jpg", "new"), ("A/y.png", "y"), ("B/x.jpg", "old"), ("B/x (2).jpg", "old2")] {
            fs::write(d.join(f), s).unwrap();
        }
        let s = |f: &str| d.join(f).display().to_string();
        let r = move_into(&d, &[s("A/x.jpg"), s("A/y.png"), s("A/gone.jpg"), s("B/x.jpg")], &d.join("B"));
        assert_eq!(r.moved.iter().map(|m| m.rel.as_str()).collect::<Vec<_>>(), ["B/x (3).jpg", "B/y.png"]);
        assert_eq!(r.failed.len(), 1); // gone.jpg; B/x.jpg was already there and is left alone
        assert_eq!(fs::read_to_string(d.join("B/x.jpg")).unwrap(), "old");
        assert_eq!(fs::read_to_string(d.join("B/x (3).jpg")).unwrap(), "new");
        assert!(!d.join("A/x.jpg").exists());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn zip_as_folder() {
        use std::io::Write;
        let d = std::env::temp_dir().join(format!("fd-zip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let z = d.join("pack.zip");
        let mut w = zip::ZipWriter::new(fs::File::create(&z).unwrap());
        for (name, body) in [("top.txt", "hi"), ("pics/a.png", "png!"), ("pics/old/b.jpg", "jpg"), ("win\\c.mp3", "mp3"), ("../evil.txt", "x")] {
            w.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            w.write_all(body.as_bytes()).unwrap();
        }
        w.finish().unwrap();

        assert_eq!(split_archive(&z), Some((z.clone(), String::new())));
        assert_eq!(split_archive(&z.join("pics").join("a.png")), Some((z.clone(), "pics/a.png".into())));
        assert_eq!(split_archive(&d.join("top.txt")), None);
        let drive = Drive { root: d.clone(), root_canon: fs::canonicalize(&d).unwrap(), settings_file: d.join("s"), normal: Mutex::new(None), has_media: AtomicBool::new(false), last_drop: Mutex::new(Vec::new()) };
        assert!(inside(&drive, &z.join("pics").join("a.png")));

        let files = zip_files(&z).unwrap();
        let l = list_archive(&d, &z, "", &files);
        let mut names: Vec<_> = l.entries.iter().map(|e| (e.name.as_str(), e.dir, e.kind)).collect();
        names.sort();
        assert_eq!(names, [("pics", true, "folder"), ("top.txt", false, "document"), ("win", true, "folder")]); // no "..": evil.txt hidden
        assert_eq!(l.crumbs.iter().map(|c| c.0.as_str()).collect::<Vec<_>>()[1..], ["pack.zip"]);
        let l = list_archive(&d, &z, "pics", &files);
        assert_eq!(l.entries.len(), 2);
        assert!(l.entries.iter().all(|e| e.arc));
        assert_eq!(l.crumbs.last().unwrap().0, "pics");

        let st = archive_stats(&z, "", &files);
        assert_eq!((st.files, st.bytes, st.dirs), (4, 2 + 4 + 3 + 3, 3)); // pics, pics/old, win
        assert_eq!(st.children[&z.join("pics").display().to_string()], 7);
        assert_eq!(st.largest[0].0, "a.png");

        assert_eq!(read_entry(&z, "pics/old/b.jpg").unwrap(), b"jpg");
        assert_eq!(read_entry(&z, "win/c.mp3").unwrap(), b"mp3"); // '\' name found by its '/' form
        assert!(read_entry(&z, "missing.txt").is_err());
        let out = extract_entry(&z, "../evil.txt", &d.join("tmp")).unwrap();
        assert!(out.starts_with(d.join("tmp").join("pack")), "zip-slip: {out:?}");
        assert_eq!(fs::read_to_string(out).unwrap(), "x");

        let enc = |s: &str| s.bytes().map(|b| format!("%{b:02X}")).collect::<String>();
        let r = arc_response(&drive, &format!("/{}", enc(&z.join("pics").join("a.png").display().to_string())));
        assert_eq!((r.status().as_u16(), r.headers()["Content-Type"].to_str().unwrap(), r.body().as_slice()), (200, "image/png", &b"png!"[..]));
        assert_eq!(arc_response(&drive, &format!("/{}", enc(&std::env::temp_dir().join("x.zip").join("a").display().to_string()))).status().as_u16(), 404);
        assert_eq!(pct_decode("D%3A%5C%E0%B8%81%zz.txt"), "D:\\ก%zz.txt");
        assert_eq!(text_bytes(&z.join("top.txt")).unwrap(), b"hi");
        fs::write(d.join("plain.txt"), "plain").unwrap();
        assert_eq!(text_bytes(&d.join("plain.txt")).unwrap(), b"plain");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn media_includes_matching_files_inside_zips() {
        use std::io::Write;
        let d = std::env::temp_dir().join(format!("fd-media-zip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("Music")).unwrap();
        fs::write(d.join("Music").join("real.mp3"), "real").unwrap();
        let z = d.join("Music").join("pack.zip"); // two joins: matches the native-separator path find_zips() would walk to
        let mut w = zip::ZipWriter::new(fs::File::create(&z).unwrap());
        for (name, body) in [("song.mp3", "one"), ("Live/song2.mp3", "two"), ("cover.jpg", "not audio")] {
            w.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            w.write_all(body.as_bytes()).unwrap();
        }
        w.finish().unwrap();

        let m = media(&d, AUDIO_EXT, 6);
        let mut by_name: Vec<_> = m.iter().map(|x| (x.name.as_str(), x.arc, x.album.as_str())).collect();
        by_name.sort();
        assert_eq!(
            by_name,
            [("real.mp3", false, "Music"), ("song.mp3", true, "pack.zip"), ("song2.mp3", true, "Live")]
        );
        let zipped = m.iter().find(|x| x.name == "song.mp3").unwrap();
        assert_eq!(zipped.path, z.join("song.mp3").display().to_string());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn oversized_zip_is_skipped_without_opening_it() {
        // a real game/installer zip on the drive can be multi-GB; scanning it for media would hang
        // the gallery/music/video screens. A sparse file past the cap proves it's never even opened
        // (a real attempt to parse this non-zip content would otherwise take forever or error out).
        let d = std::env::temp_dir().join(format!("fd-zip-big-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let z = d.join("huge.zip");
        fs::File::create(&z).unwrap().set_len(ZIP_SCAN_MAX_BYTES + 1).unwrap();
        assert!(zip_media_files(&z).is_empty());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn paste_renames_collisions_and_skips_dirs() {
        let root = std::env::temp_dir().join(format!("fd-paste-src-{}", std::process::id()));
        let dest = std::env::temp_dir().join(format!("fd-paste-dst-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&dest);
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(root.join("a.txt"), "one").unwrap();
        fs::create_dir_all(root.join("a_folder")).unwrap(); // dropped folders are skipped
        fs::write(dest.join("a.txt"), "already here").unwrap(); // forces the collision rename

        let paths = vec![root.join("a.txt").display().to_string(), root.join("a_folder").display().to_string()];
        let (result, sources) = paste_files_sync(&dest, &paths);
        assert_eq!(result.copied, ["a (1).txt"]);
        assert_eq!(result.skipped, ["a_folder"]);
        assert_eq!(sources, [root.join("a.txt")]);
        assert_eq!(fs::read_to_string(dest.join("a (1).txt")).unwrap(), "one");
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "already here"); // untouched

        let deleted = sources.iter().filter(|p| fs::remove_file(p).is_ok()).count();
        assert_eq!(deleted, 1);
        assert!(!root.join("a.txt").exists());
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&dest).unwrap();
    }

    #[test]
    fn thumbs_are_cached_by_drive_path() {
        let base = std::env::temp_dir().join(format!("fd-thumb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (e, f, cache) = (base.join("E"), base.join("F"), base.join("cache"));
        let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        for r in [&e, &f] {
            fs::create_dir_all(r.join("Pics")).unwrap();
            fs::write(r.join("Pics/a.jpg"), "photo").unwrap();
            fs::File::options().write(true).open(r.join("Pics/a.jpg")).unwrap().set_modified(t).unwrap();
        }
        let calls = std::cell::Cell::new(0);
        let make = |_: &Path| {
            calls.set(calls.get() + 1);
            Some(b"png".to_vec())
        };
        assert_eq!(thumb_bytes(&e, &e.join("Pics/a.jpg"), &cache, make).unwrap(), b"png");
        assert_eq!(thumb_bytes(&e, &e.join("Pics/a.jpg"), &cache, make).unwrap(), b"png");
        assert_eq!(calls.get(), 1, "second open comes from the cache");
        // same drive under another letter: still cached
        assert_eq!(thumb_bytes(&f, &f.join("Pics/a.jpg"), &cache, make).unwrap(), b"png");
        assert_eq!(calls.get(), 1);
        // photo changed: made again
        fs::write(e.join("Pics/a.jpg"), "edited photo").unwrap();
        thumb_bytes(&e, &e.join("Pics/a.jpg"), &cache, make).unwrap();
        assert_eq!(calls.get(), 2);
        assert!(fs::read_dir(&cache).unwrap().flatten().all(|x| x.path().extension().unwrap() == "png"), "no leftover tmp files");
        // can't make one -> None (page falls back to the original); missing file -> None
        assert!(thumb_bytes(&e, &e.join("Pics/missing.jpg"), &cache, make).is_none());

        let drive = Drive { root: e.clone(), root_canon: fs::canonicalize(&e).unwrap(), settings_file: e.join("s"), normal: Mutex::new(None), has_media: AtomicBool::new(false), last_drop: Mutex::new(Vec::new()) };
        let enc = |p: &Path| p.display().to_string().bytes().map(|b| format!("%{b:02X}")).collect::<String>();
        let r = thumb_response(&drive, &format!("/{}", enc(&e.join("Pics/a.jpg"))), &cache, |_| None);
        assert_eq!((r.status().as_u16(), r.headers()["Content-Type"].to_str().unwrap()), (200, "image/png"));
        assert_eq!(thumb_response(&drive, &format!("/{}", enc(&f.join("Pics/a.jpg"))), &cache, |_| Some(vec![1])).status().as_u16(), 404, "outside the drive");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn zip_thumb_bytes_extracts_once_then_caches() {
        use std::io::Write;
        let d = std::env::temp_dir().join(format!("fd-zipthumb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let z = d.join("pics.zip");
        let mut w = zip::ZipWriter::new(fs::File::create(&z).unwrap());
        w.start_file("photo.jpg", zip::write::SimpleFileOptions::default()).unwrap();
        w.write_all(b"jpegbytes").unwrap();
        w.finish().unwrap();
        let pseudo = z.join("photo.jpg");
        let cache = d.join("cache");

        let calls = std::cell::Cell::new(0);
        let seen = std::cell::RefCell::new((Vec::new(), PathBuf::new()));
        let make = |p: &Path| {
            calls.set(calls.get() + 1);
            *seen.borrow_mut() = (fs::read(p).unwrap(), p.to_path_buf()); // proves the Shell-API call got a real, readable file
            Some(b"thumbpng".to_vec())
        };

        assert_eq!(zip_thumb_bytes(&d, &z, "photo.jpg", &pseudo, &cache, make).unwrap(), b"thumbpng");
        assert_eq!(seen.borrow().0, b"jpegbytes");
        assert!(!seen.borrow().1.exists(), "the scratch extract is cleaned up right after use");
        assert_eq!(zip_thumb_bytes(&d, &z, "photo.jpg", &pseudo, &cache, make).unwrap(), b"thumbpng");
        assert_eq!(calls.get(), 1, "second call comes from the cache, no re-extract");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn overlay_positions() {
        let wa = (0, 0, 1920, 1040); // 1080p minus a 40px taskbar
        assert_eq!(anchor_xy(wa, 400, 112, 12, "br"), (1508, 916));
        assert_eq!(anchor_xy(wa, 400, 112, 12, "tl"), (12, 12));
        assert_eq!(anchor_xy(wa, 400, 112, 12, "tr"), (1508, 12));
        assert_eq!(anchor_xy(wa, 400, 112, 12, "bl"), (12, 916));
        assert_eq!(anchor_xy(wa, 400, 112, 12, "r"), (1508, 464));
        assert_eq!(anchor_xy(wa, 400, 112, 12, "l"), (12, 464));
        // second monitor to the left, taskbar on top
        assert_eq!(anchor_xy((-1280, 30, 1280, 994), 400, 112, 12, "br"), (-412, 900));
        // tucked: only the 14px strip stays on screen
        assert_eq!(peek_x(wa, 400, 12, 14, "br", true), 1906);
        assert_eq!(peek_x(wa, 400, 12, 14, "r", false), 1508);
        assert_eq!(peek_x(wa, 400, 12, 14, "tl", true), -386);
        assert_eq!(peek_x(wa, 400, 12, 14, "l", false), 12);
    }
}
