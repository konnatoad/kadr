use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::thread;

use lru::LruCache;

use egui::{Color32, ColorImage, TextureHandle, Vec2, vec2};

use crate::config::AppConfig;
use crate::fs::combine::{CombineResult, combine_folders, count_images};
use crate::fs::scanner::{ScanOptions, scan_candidates};
use crate::fs::sorter::sort_entries;
use crate::keybinds::KeyAction;
use crate::media::formats::{MediaEntry, MediaType};
use crate::media::loader::{
    LoadedImage, apply_flip_horizontal, apply_flip_vertical, apply_rotation, load_jpeg_from_bytes,
    save_image, try_exif_thumbnail_from_bytes,
};
use crate::slideshow::engine::{SlideshowEngine, TickResult};
use crate::slideshow::lua_script::LuaSlideshowScript;
use crate::slideshow::lua_script::SlideContext;
use crate::ui::combine_dialog::{CombineAction, CombineDialog};
use crate::ui::crash_report::CrashReportDialog;
use crate::ui::folders_dialog::{FoldersAction, FoldersDialog};
use crate::ui::lua_editor::{LuaEditor, LuaEditorAction};
use crate::ui::settings_dialog::{SettingsAction, SettingsDialog};
use crate::ui::thumbnail_strip::{ThumbEntry, ThumbnailStrip};
use crate::ui::toolbar::show_toolbar;
use crate::ui::video_controls::{ControlsAction, show_video_controls};
use crate::ui::viewer::{TransitionData, ViewerState, show_viewer};
use crate::ui::widgets::theme;
use crate::video::VideoContext;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const THUMB_CACHE_LIMIT: usize = 200;

// Vertical gutter above/below the floating thumbnail-strip card — kept as
// constants so the panel's `.exact_size(..)` and the overlay text's
// `thumb_offset` calculation (which needs to sit above the card) can't drift
// out of sync with each other.
const THUMB_PANEL_MARGIN_TOP: f32 = 8.0;
const THUMB_PANEL_MARGIN_BOTTOM: f32 = 10.0;

#[derive(Clone, Copy)]
enum PickKind {
    File,
    CombineSources,
    CombineDest,
    AddFolders,
}

pub struct KadrApp {
    // file dialog running off the UI thread, so the window keeps answering
    // the compositor's ping while it's open
    pending_pick: Option<(PickKind, Receiver<Vec<PathBuf>>)>,
    config: AppConfig,
    entries: Vec<MediaEntry>,
    current_index: usize,
    current_texture: Option<TextureHandle>,
    thumb_textures: LruCache<usize, TextureHandle>,
    viewer_state: ViewerState,
    slideshow: SlideshowEngine,
    lua_script: Option<LuaSlideshowScript>,
    fullscreen: bool,
    combine_dialog: CombineDialog,
    combine_result_rx: Arc<Mutex<Option<Result<CombineResult, String>>>>,
    folders_dialog: FoldersDialog,
    folder_load: Arc<Mutex<Option<FolderLoadResult>>>,
    folder_load_progress: Arc<AtomicUsize>,
    folder_load_total: Arc<AtomicUsize>,
    folder_load_cancel: Arc<AtomicBool>,
    folder_loading: bool,
    crash_report: CrashReportDialog,
    noted_state: [bool; 5],
    /// Held from handing an image to the GPU until the next frame, so a file
    /// that crashes the upload is blamed for it. With the frame it was set in.
    showing: Vec<(u64, crate::crash::Breadcrumb)>,
    settings_dialog: SettingsDialog,
    lua_editor: LuaEditor,
    loading: Arc<Mutex<Option<LoadResult>>>,
    /// EXIF thumbnail slot — filled fast (first 256 KB of file) before full decode finishes.
    thumb_loading: Arc<Mutex<Option<LoadResult>>>,
    /// Background slot for the *next* image — filled as soon as the current one loads.
    preload_loading: Arc<Mutex<Option<LoadResult>>>,
    /// Ready-to-use preloaded texture (promoted from preload_loading).
    preload_texture: Option<TextureHandle>,
    /// Which index is sitting in the preload slot (in-flight or ready).
    preload_index: Option<usize>,
    /// Result slot for background rotate/flip — Ok(index) on success.
    transform_result: Arc<Mutex<Option<Result<usize, String>>>>,
    /// Stored so background threads can call `request_repaint()`.
    egui_ctx: egui::Context,
    /// (message, shown-since, is_error) — the third field picks the toast
    /// color (error red vs. success green) in the status overlay.
    status_msg: Option<(String, std::time::Instant, bool)>,
    video_ctx: Option<VideoContext>,
    video_texture: Option<TextureHandle>,
    video_volume: f64,
    thumb_pending: std::collections::HashSet<usize>,
    thumb_results: Arc<Mutex<Vec<(usize, ColorImage)>>>,
    /// The outgoing image, kept alive during a crossfade.
    prev_texture: Option<TextureHandle>,
    /// Pixel dimensions of `prev_texture`.
    prev_image_size: Vec2,
    /// Zoom the outgoing image had at the moment the transition started.
    prev_zoom: f32,
    /// Pan offset the outgoing image had at the moment the transition started.
    prev_offset: Vec2,
    /// Lua-driven Ken Burns pan the outgoing image had at the moment the
    /// transition started (fraction of viewport size, same units as `lua_pan`).
    prev_lua_pan: Vec2,
    /// Lua-driven opacity the outgoing image had at the moment the
    /// transition started, so a Lua fade-out doesn't pop back to opaque
    /// the instant the built-in crossfade takes over.
    prev_opacity: f32,
    /// Crossfade progress: 0.0 = fully prev, 1.0 = fully current.
    transition_t: f32,
    // Physical monitor rect to snap the window to on the first frame.
    // Using SetWindowPos (physical px) is more reliable than with_position()
    // which can be overridden by Windows' "remember window locations" feature.
    #[cfg(windows)]
    monitor_snap: Option<(i32, i32, u32, u32)>,
}

struct LoadResult {
    index: usize,
    image: Option<ColorImage>,
    error: Option<String>,
}

struct FolderLoadResult {
    entries: Vec<MediaEntry>,
    folders: Vec<PathBuf>,
    start_file: Option<PathBuf>,
    cancelled: bool,
    /// Files left out because they crashed kadr before.
    skipped: usize,
}

impl KadrApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        open_path: Option<PathBuf>,
        config: AppConfig,
    ) -> Self {
        crate::crash::reassert();
        crate::crash::snapshot_modules();
        apply_theme(&cc.egui_ctx);

        let mut app = Self {
            config: config.clone(),
            entries: Vec::new(),
            current_index: 0,
            current_texture: None,
            thumb_textures: LruCache::new(NonZeroUsize::new(THUMB_CACHE_LIMIT).unwrap()),
            viewer_state: ViewerState::default(),
            slideshow: SlideshowEngine::new(&config.slideshow),
            lua_script: LuaSlideshowScript::from_str(&config.slideshow.lua_script).ok(),
            fullscreen: false,
            pending_pick: None,
            combine_dialog: CombineDialog::default(),
            combine_result_rx: Arc::new(Mutex::new(None)),
            folders_dialog: FoldersDialog::default(),
            folder_load: Arc::new(Mutex::new(None)),
            folder_load_progress: Arc::new(AtomicUsize::new(0)),
            folder_load_total: Arc::new(AtomicUsize::new(0)),
            folder_load_cancel: Arc::new(AtomicBool::new(false)),
            folder_loading: false,
            crash_report: CrashReportDialog::new(crate::crash::take_pending_report()),
            noted_state: [false; 5],
            showing: Vec::new(),
            settings_dialog: SettingsDialog {
                show_thumbnails: config.show_thumbnails,
                scan_subfolders: config.scan_subfolders,
                filter_images: config.filter_images,
                filter_videos: config.filter_videos,
                sort_mode: config.viewer.sort_mode.clone(),
                remember_last_folder: config.remember_last_folder,
                loop_videos: config.loop_videos,
                preferred_monitor: config.preferred_monitor,
                bg_color: config.viewer.background_color,
                thumb_size: config.thumbnail_size,
                slideshow_interval: config.slideshow.interval_secs,
                slideshow_transition: config.slideshow.transition_secs,
                slideshow_loop: config.slideshow.loop_mode,
                slideshow_random: config.slideshow.random_order,
                lua_code: config.slideshow.lua_script.clone(),
                ..Default::default()
            },
            lua_editor: LuaEditor::default(),
            loading: Arc::new(Mutex::new(None)),
            thumb_loading: Arc::new(Mutex::new(None)),
            preload_loading: Arc::new(Mutex::new(None)),
            preload_texture: None,
            preload_index: None,
            transform_result: Arc::new(Mutex::new(None)),
            egui_ctx: cc.egui_ctx.clone(),
            status_msg: None,
            video_ctx: None,
            video_texture: None,
            video_volume: 1.0,
            thumb_pending: std::collections::HashSet::new(),
            thumb_results: Arc::new(Mutex::new(Vec::new())),
            prev_texture: None,
            prev_image_size: Vec2::ZERO,
            prev_zoom: 1.0,
            prev_offset: Vec2::ZERO,
            prev_lua_pan: Vec2::ZERO,
            prev_opacity: 1.0,
            transition_t: 1.0,
            #[cfg(windows)]
            monitor_snap: if config.preferred_monitor > 0 {
                crate::monitor::enumerate()
                    .get(config.preferred_monitor - 1)
                    .map(|m| (m.x, m.y, m.width, m.height))
            } else {
                None
            },
        };

        let restore = if config.remember_last_folder {
            config.last_paths.clone()
        } else {
            Vec::new()
        };
        let initial_paths = match open_path {
            Some(p) => vec![p],
            None => restore,
        };
        if !initial_paths.is_empty() {
            app.open_paths(initial_paths);
        }

        app
    }

    fn open_paths(&mut self, paths: Vec<PathBuf>) {
        if self.folder_loading {
            crate::crash::note("open ignored: a folder is still loading");
            return;
        }
        crate::crash::note(format!(
            "open {} path(s), first: {}",
            paths.len(),
            paths
                .first()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        ));

        self.folder_load_progress.store(0, Ordering::Relaxed);
        self.folder_load_total.store(0, Ordering::Relaxed);
        self.folder_load_cancel.store(false, Ordering::Relaxed);
        *self.folder_load.lock().unwrap() = None;
        self.folder_loading = true;

        let opts = ScanOptions {
            include_images: self.config.filter_images,
            include_videos: self.config.filter_videos,
            recursive: self.config.scan_subfolders,
        };
        let sort_mode = self.config.viewer.sort_mode.clone();
        let progress = Arc::clone(&self.folder_load_progress);
        let total = Arc::clone(&self.folder_load_total);
        let cancel = Arc::clone(&self.folder_load_cancel);
        let result_slot = Arc::clone(&self.folder_load);
        let ctx = self.egui_ctx.clone();

        thread::spawn(move || {
            crate::crash::guard_thread_stack();
            let _crumb =
                crate::crash::Breadcrumb::new(format!("opening {} folder(s)", paths.len()));

            let mut start_file: Option<PathBuf> = None;
            let mut folders: Vec<PathBuf> = Vec::new();
            for p in &paths {
                if p.is_file() {
                    start_file.get_or_insert_with(|| p.clone());
                    folders.push(p.parent().unwrap_or(p).to_path_buf());
                } else {
                    folders.push(p.clone());
                }
            }

            let mut candidates: Vec<PathBuf> = Vec::new();
            for folder in &folders {
                if cancel.load(Ordering::Relaxed) {
                    *result_slot.lock().unwrap() = Some(FolderLoadResult {
                        entries: Vec::new(),
                        folders: Vec::new(),
                        start_file: None,
                        cancelled: true,
                        skipped: 0,
                    });
                    ctx.request_repaint();
                    return;
                }
                candidates.extend(scan_candidates(folder, &opts));
            }
            total.store(candidates.len(), Ordering::Relaxed);
            ctx.request_repaint();

            let mut entries: Vec<MediaEntry> = Vec::with_capacity(candidates.len());
            for path in candidates {
                if cancel.load(Ordering::Relaxed) {
                    *result_slot.lock().unwrap() = Some(FolderLoadResult {
                        entries: Vec::new(),
                        folders: Vec::new(),
                        start_file: None,
                        cancelled: true,
                        skipped: 0,
                    });
                    ctx.request_repaint();
                    return;
                }
                if let Some(entry) = MediaEntry::from_path(path) {
                    entries.push(entry);
                }
                progress.fetch_add(1, Ordering::Relaxed);
            }

            entries.sort_by(|a, b| a.path.cmp(&b.path));
            entries.dedup_by(|a, b| a.path == b.path);
            let found = entries.len();
            entries.retain(|e| !crate::blocklist::is_blocked(&e.path));
            let skipped = found - entries.len();
            sort_entries(&mut entries, &sort_mode);

            *result_slot.lock().unwrap() = Some(FolderLoadResult {
                entries,
                folders,
                start_file,
                cancelled: false,
                skipped,
            });
            ctx.request_repaint();
        });
    }

    fn navigate(&mut self, delta: i64) {
        if self.entries.is_empty() {
            return;
        }
        let len = self.entries.len() as i64;
        if len == 0 {
            return;
        }

        let new_idx = ((self.current_index as i64 + delta).rem_euclid(len)) as usize;
        self.go_to(new_idx);
    }

    fn go_to(&mut self, index: usize) {
        if index >= self.entries.len() {
            return;
        }
        self.current_index = index;
        self.current_texture = None;
        self.viewer_state.reset();
        self.video_ctx = None;
        self.video_texture = None;
        // Cancel any in-progress crossfade — manual navigation is always instant.
        self.prev_texture = None;
        self.transition_t = 1.0;
        // Discard any preload state — it's for the wrong index now.
        self.preload_texture = None;
        self.preload_index = None;
        *self.preload_loading.lock().unwrap() = None;
        // Any in-flight EXIF thumbnail is also stale — discard it.
        *self.thumb_loading.lock().unwrap() = None;
        self.load_current_image();
    }

    /// Kick off a background load of `index` into the preload slot.
    fn start_preload(&mut self, index: usize) {
        if index >= self.entries.len() {
            return;
        }
        if self.entries[index].media_type == MediaType::Video {
            return;
        }
        // a suspect is only decoded when it's actually opened
        if crate::blocklist::is_suspect(&self.entries[index].path) {
            return;
        }

        let path = self.entries[index].path.clone();
        let slot = Arc::clone(&self.preload_loading);
        let expected = index;

        *slot.lock().unwrap() = None;
        self.preload_index = Some(index);
        self.preload_texture = None;

        thread::spawn(move || {
            crate::crash::guard_thread_stack();
            let _crumb = crate::crash::Breadcrumb::file("preloading", &path);
            if let Ok(img) = LoadedImage::load(&path) {
                let result = LoadResult {
                    index: expected,
                    image: Some((*img.to_egui_image()).clone()),
                    error: None,
                };

                slot.lock().unwrap().replace(result);
            }
        });
    }

    fn load_current_image(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        let entry = &self.entries[self.current_index];
        crate::crash::note(format!("show {}", entry.path.display()));
        if entry.media_type == MediaType::Video {
            let path = entry.path.clone();
            let _crumb = crate::crash::Breadcrumb::file("opening video", &path);
            match VideoContext::new(&path, self.egui_ctx.clone(), self.config.loop_videos) {
                Ok(ctx) => {
                    ctx.set_volume(self.video_volume);
                    self.video_ctx = Some(ctx);
                }
                Err(e) => self.set_error_status(format!("Video error: {e}")),
            }
            return;
        }

        // Discard any thumbnail still in-flight from the previous image.
        *self.thumb_loading.lock().unwrap() = None;

        let path = entry.path.clone();
        let index = self.current_index;
        let result_slot = Arc::clone(&self.loading);
        let thumb_slot = Arc::clone(&self.thumb_loading);
        let ctx = self.egui_ctx.clone();

        let is_jpeg = matches!(
            path.extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .as_deref(),
            Some("jpg") | Some("jpeg") | Some("jfif")
        );

        thread::spawn(move || {
            crate::crash::guard_thread_stack();
            // If the process dies hard inside a decoder (an allocation abort on
            // a corrupt header, a stack overflow) neither the panic hook nor the
            // exception filter runs — this note on disk is what survives.
            let _crumb = crate::crash::Breadcrumb::file("opening", &path);

            if is_jpeg {
                // ── Single-pass JPEG load ─────────────────────────────────
                // Open the file once and read it in two steps so the EXIF
                // thumbnail can be emitted before the full 65+ MB is in RAM.
                use std::io::Read;

                let mut f = match std::fs::File::open(&path) {
                    Ok(f) => f,
                    Err(e) => {
                        *result_slot.lock().unwrap() = Some(LoadResult {
                            index,
                            image: None,
                            error: Some(e.to_string()),
                        });
                        ctx.request_repaint();
                        return;
                    }
                };

                // Phase 1 — read the first 256 KB and emit the EXIF thumbnail.
                let mut header = Vec::with_capacity(256 * 1024);
                let _ = f.by_ref().take(256 * 1024).read_to_end(&mut header);

                if let Some(thumb) = try_exif_thumbnail_from_bytes(&header) {
                    *thumb_slot.lock().unwrap() = Some(LoadResult {
                        index,
                        image: Some(thumb),
                        error: None,
                    });
                    ctx.request_repaint();
                }

                // Phase 2 — read the rest, combine, decode from memory.
                // No second file open: the OS page-cache already has the
                // first 256 KB warm, so this is one sequential read total.
                let mut tail = Vec::new();
                let _ = f.read_to_end(&mut tail);
                header.append(&mut tail);
                let full_data = header;

                let result = match load_jpeg_from_bytes(&full_data) {
                    Ok(img) => LoadResult {
                        index,
                        image: Some((*img.to_egui_image()).clone()),
                        error: None,
                    },
                    Err(e) => LoadResult {
                        index,
                        image: None,
                        error: Some(e.to_string()),
                    },
                };
                *result_slot.lock().unwrap() = Some(result);
                ctx.request_repaint();
            } else {
                // ── Non-JPEG (PNG, RAW, …) — existing path ────────────────
                let result = match LoadedImage::load(&path) {
                    Ok(img) => LoadResult {
                        index,
                        image: Some((*img.to_egui_image()).clone()),
                        error: None,
                    },
                    Err(e) => LoadResult {
                        index,
                        image: None,
                        error: Some(e.to_string()),
                    },
                };
                *result_slot.lock().unwrap() = Some(result);
                ctx.request_repaint();
            }
        });
    }

    fn load_thumb(&mut self, index: usize) {
        if self.thumb_textures.contains(&index)
            || self.thumb_pending.contains(&index)
            || index >= self.entries.len()
        {
            return;
        }
        let entry = &self.entries[index];
        if entry.media_type == MediaType::Video || crate::blocklist::is_suspect(&entry.path) {
            return;
        }
        let path = entry.path.clone();
        let results = Arc::clone(&self.thumb_results);
        let egui_ctx = self.egui_ctx.clone();
        self.thumb_pending.insert(index);
        rayon::spawn(move || {
            let _crumb = crate::crash::Breadcrumb::file("thumbnail", &path);
            let is_jpeg = matches!(
                path.extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_ascii_lowercase())
                    .as_deref(),
                Some("jpg") | Some("jpeg") | Some("jfif")
            );

            let color_img = if is_jpeg {
                // Fast-path: read first 256KB and use the EXIF thumbnail if present.
                // Camera JPEGs almost always embed one; reads ~256KB instead of 20-60MB.
                use std::io::Read;
                if let Ok(mut f) = std::fs::File::open(&path) {
                    let mut header = Vec::with_capacity(256 * 1024);
                    let _ = f.by_ref().take(256 * 1024).read_to_end(&mut header);
                    if let Some(thumb) = try_exif_thumbnail_from_bytes(&header) {
                        Some(make_thumbnail(&thumb, 80))
                    } else {
                        LoadedImage::load(&path)
                            .ok()
                            .map(|img| make_thumbnail(img.to_egui_image(), 80))
                    }
                } else {
                    None
                }
            } else {
                LoadedImage::load(&path)
                    .ok()
                    .map(|img| make_thumbnail(img.to_egui_image(), 80))
            };

            if let Some(thumb) = color_img {
                results.lock().unwrap().push((index, thumb));
                egui_ctx.request_repaint();
            }
        });
    }

    fn apply_sort(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        let current_path = self.entries[self.current_index].path.clone();
        sort_entries(&mut self.entries, &self.config.viewer.sort_mode);
        self.thumb_textures.clear();
        self.current_index = self
            .entries
            .iter()
            .position(|e| e.path == current_path)
            .unwrap_or(0);
    }

    fn mark_showing(&mut self, index: usize, ctx: &egui::Context) {
        if let Some(entry) = self.entries.get(index) {
            let crumb = crate::crash::Breadcrumb::file("displaying", &entry.path);
            self.showing.push((ctx.cumulative_frame_nr(), crumb));
            // the next frame clears it, so make sure there is one
            ctx.request_repaint();
        }
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), std::time::Instant::now(), false));
    }

    fn set_error_status(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), std::time::Instant::now(), true));
    }

    /// Total height of the floating thumbnail-strip panel, including its
    /// top/bottom gutter — used both to size the panel itself and to place
    /// overlay text above it without the two drifting out of sync.
    fn thumb_panel_height(&self) -> f32 {
        self.config.thumbnail_size + 10.0 + THUMB_PANEL_MARGIN_TOP + THUMB_PANEL_MARGIN_BOTTOM
    }

    fn bg_color32(&self) -> Color32 {
        let [r, g, b] = self.config.viewer.background_color;
        Color32::from_rgb((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8)
    }

    fn handle_keyboard(&mut self, ctx: &egui::Context) {
        // When on a video, arrow keys + space control playback instead of image navigation.
        let is_video = !self.entries.is_empty()
            && self.entries[self.current_index].media_type == MediaType::Video;

        if is_video {
            let mut space = false;
            let mut left = false;
            let mut right = false;
            let mut up = false;
            let mut down = false;
            let mut pgdn = false;
            let mut pgup = false;
            let mut do_fullscreen = false;
            let mut do_escape_fullscreen = false;
            let mut do_quit = false;

            ctx.input(|i| {
                space = i.key_pressed(egui::Key::Space);
                left = i.key_pressed(egui::Key::ArrowLeft);
                right = i.key_pressed(egui::Key::ArrowRight);
                up = i.key_pressed(egui::Key::ArrowUp);
                down = i.key_pressed(egui::Key::ArrowDown);
                pgdn = i.key_pressed(egui::Key::PageDown);
                pgup = i.key_pressed(egui::Key::PageUp);
                do_fullscreen = i.key_pressed(egui::Key::F11);
                do_escape_fullscreen = i.key_pressed(egui::Key::Escape);
                do_quit = i.modifiers.ctrl && i.key_pressed(egui::Key::Q);
            });

            if space && let Some(vc) = &self.video_ctx {
                vc.play_pause();
            }
            if left && let Some(vc) = &self.video_ctx {
                vc.seek_relative(-5.0);
            }
            if right && let Some(vc) = &self.video_ctx {
                vc.seek_relative(5.0);
            }
            if up {
                self.video_volume = (self.video_volume + 0.05).min(1.0);
                if let Some(vc) = &self.video_ctx {
                    vc.set_volume(self.video_volume);
                }
            }
            if down {
                self.video_volume = (self.video_volume - 0.05).max(0.0);
                if let Some(vc) = &self.video_ctx {
                    vc.set_volume(self.video_volume);
                }
            }
            if pgdn {
                self.navigate(1);
            }
            if pgup {
                self.navigate(-1);
            }
            if do_fullscreen {
                self.fullscreen = !self.fullscreen;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
            }
            if do_escape_fullscreen {
                self.fullscreen = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            }
            if do_quit {
                let _ = self.config.save();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        }

        let image_size = self
            .current_texture
            .as_ref()
            .map(|t| Vec2::new(t.size()[0] as f32, t.size()[1] as f32))
            .unwrap_or(Vec2::splat(1.0));
        // fit_mode always fits to viewport, so overflowing is only possible in manual zoom
        let overflowing = !self.viewer_state.fit_mode
            && self
                .viewer_state
                .is_overflowing(image_size, ctx.viewport_rect().size());

        let bindings = self.config.keybinds.clone();

        let mut nav_next = false;
        let mut nav_prev = false;
        let mut do_toggle_zoom = false;
        let mut do_zoom_in = false;
        let mut do_zoom_out = false;
        let mut do_zoom_reset = false;
        let mut do_pan_up = false;
        let mut do_pan_down = false;
        let mut do_pan_left = false;
        let mut do_pan_right = false;
        let mut do_fullscreen = false;
        let mut do_escape_fullscreen = false;
        let mut do_toggle_thumbs = false;
        let mut do_rotate_cw = false;
        let mut do_rotate_ccw = false;
        let mut do_flip_h = false;
        let mut do_flip_v = false;
        let mut do_open_folder = false;
        let mut do_open_file = false;
        let mut do_combine = false;
        let mut do_slideshow = false;
        let mut do_settings = false;
        let mut do_quit = false;

        ctx.input(|input| {
            nav_next = bindings.is_action(&KeyAction::NextImage, input);
            nav_prev = bindings.is_action(&KeyAction::PrevImage, input);
            do_toggle_zoom = bindings.is_action(&KeyAction::ToggleZoom, input);
            do_zoom_in = bindings.is_action(&KeyAction::ZoomIn, input);
            do_zoom_out = bindings.is_action(&KeyAction::ZoomOut, input);
            do_zoom_reset = bindings.is_action(&KeyAction::ZoomReset, input);
            do_pan_up = bindings.is_action(&KeyAction::PanUp, input);
            do_pan_down = bindings.is_action(&KeyAction::PanDown, input);
            do_pan_left = bindings.is_action(&KeyAction::PanLeft, input);
            do_pan_right = bindings.is_action(&KeyAction::PanRight, input);
            do_fullscreen = bindings.is_action(&KeyAction::Fullscreen, input);
            do_toggle_thumbs = bindings.is_action(&KeyAction::ToggleThumbnails, input);
            do_escape_fullscreen = input.key_pressed(egui::Key::Escape);
            do_rotate_cw = bindings.is_action(&KeyAction::RotateCW, input);
            do_rotate_ccw = bindings.is_action(&KeyAction::RotateCCW, input);
            do_flip_h = bindings.is_action(&KeyAction::FlipHorizontal, input);
            do_flip_v = bindings.is_action(&KeyAction::FlipVertical, input);
            do_open_folder = bindings.is_action(&KeyAction::OpenFolder, input);
            do_open_file = bindings.is_action(&KeyAction::OpenFile, input);
            do_combine = bindings.is_action(&KeyAction::CombineFolders, input);
            do_slideshow = bindings.is_action(&KeyAction::ToggleSlideshow, input);
            do_settings = bindings.is_action(&KeyAction::OpenSettings, input);
            do_quit = bindings.is_action(&KeyAction::Quit, input);
        });

        if overflowing {
            if do_pan_up {
                self.viewer_state.pan(Vec2::new(0.0, 40.0));
            }
            if do_pan_down {
                self.viewer_state.pan(Vec2::new(0.0, -40.0));
            }
            if do_pan_left {
                self.viewer_state.pan(Vec2::new(40.0, 0.0));
            }
            if do_pan_right {
                self.viewer_state.pan(Vec2::new(-40.0, 0.0));
            }
        } else {
            if nav_next {
                self.navigate(1);
            }
            if nav_prev {
                self.navigate(-1);
            }
        }

        if do_toggle_zoom {
            let viewport = ctx.viewport_rect().size();
            self.viewer_state.toggle_zoom(image_size, viewport);
        }
        if do_zoom_in {
            self.viewer_state.zoom_by(1.15, None, Vec2::splat(1.0));
        }
        if do_zoom_out {
            self.viewer_state
                .zoom_by(1.0 / 1.15, None, Vec2::splat(1.0));
        }
        if do_zoom_reset {
            self.viewer_state.reset();
        }
        if do_fullscreen {
            self.fullscreen = !self.fullscreen;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
        }
        if do_escape_fullscreen {
            self.fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if do_toggle_thumbs {
            self.config.show_thumbnails = !self.config.show_thumbnails;
        }
        if do_rotate_cw {
            self.transform_current(90);
        }
        if do_rotate_ccw {
            self.transform_current(-90);
        }
        if do_flip_h {
            self.flip_current(true);
        }
        if do_flip_v {
            self.flip_current(false);
        }
        if do_open_folder {
            self.pick_folder();
        }
        if do_open_file {
            self.pick_file();
        }
        if do_combine {
            self.combine_dialog.open = true;
        }
        if do_slideshow {
            self.slideshow.toggle();
        }
        if do_settings {
            self.settings_dialog.open = true;
        }
        if do_quit {
            let _ = self.config.save();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn transform_current(&mut self, degrees: i32) {
        if self.entries.is_empty() {
            return;
        }
        let path = self.entries[self.current_index].path.clone();
        crate::crash::note(format!("rotate {}", path.display()));
        let index = self.current_index;
        let result_slot = Arc::clone(&self.transform_result);
        let ctx = self.egui_ctx.clone();
        thread::spawn(move || {
            crate::crash::guard_thread_stack();
            let _crumb = crate::crash::Breadcrumb::file("rotating", &path);
            let res = LoadedImage::load(&path)
                .and_then(|img| save_image(&apply_rotation(img.image, degrees), &path))
                .map(|_| index)
                .map_err(|e| e.to_string());
            *result_slot.lock().unwrap() = Some(res);
            ctx.request_repaint();
        });
    }

    fn flip_current(&mut self, horizontal: bool) {
        if self.entries.is_empty() {
            return;
        }
        let path = self.entries[self.current_index].path.clone();
        crate::crash::note(format!("flip {}", path.display()));
        let index = self.current_index;
        let result_slot = Arc::clone(&self.transform_result);
        let ctx = self.egui_ctx.clone();
        thread::spawn(move || {
            crate::crash::guard_thread_stack();
            let _crumb = crate::crash::Breadcrumb::file("flipping", &path);
            let res = LoadedImage::load(&path)
                .and_then(|img| {
                    let flipped = if horizontal {
                        apply_flip_horizontal(img.image)
                    } else {
                        apply_flip_vertical(img.image)
                    };
                    save_image(&flipped, &path)
                })
                .map(|_| index)
                .map_err(|e| e.to_string());
            *result_slot.lock().unwrap() = Some(res);
            ctx.request_repaint();
        });
    }

    fn pick_folder(&mut self) {
        self.folders_dialog.open = true;
        self.folders_dialog.paths.clear();
    }

    fn add_folder(&mut self) {
        self.folders_dialog.open = true;
        self.folders_dialog.paths = self.config.last_paths.clone();
    }

    fn pick_file(&mut self) {
        self.start_pick(PickKind::File);
    }

    fn start_pick(&mut self, kind: PickKind) {
        if self.pending_pick.is_some() {
            return;
        }
        crate::crash::note("file dialog opened");
        let (tx, rx) = channel();
        let run = move || {
            crate::crash::com_check("before file dialog");
            let picked = match kind {
                PickKind::File => rfd::FileDialog::new()
                    .add_filter(
                        "Images",
                        &[
                            "jpg", "jpeg", "png", "gif", "webp", "bmp", "tiff", "tif", "avif",
                            "heic", "cr2", "cr3", "nef", "arw", "dng", "orf", "rw2", "raf",
                        ],
                    )
                    .add_filter("Videos", &["mp4", "mkv", "avi", "mov", "wmv", "webm"])
                    .add_filter("All media", &["*"])
                    .pick_file()
                    .map(|p| vec![p]),
                PickKind::CombineDest => rfd::FileDialog::new().pick_folder().map(|p| vec![p]),
                PickKind::CombineSources | PickKind::AddFolders => {
                    rfd::FileDialog::new().pick_folders()
                }
            };
            crate::crash::com_check("after file dialog");
            let _ = tx.send(picked.unwrap_or_default());
        };
        // shortcut: Windows keeps the blocking dialog on the UI thread (COM
        // apartment), move it off too once that's tested there
        if cfg!(target_os = "linux") {
            thread::spawn(run);
        } else {
            run();
        }
        self.pending_pick = Some((kind, rx));
    }

    fn note_state_changes(&mut self) {
        let now = [
            self.fullscreen,
            self.slideshow.active,
            self.settings_dialog.open,
            self.combine_dialog.open,
            self.folders_dialog.open,
        ];
        let names = [
            "fullscreen",
            "slideshow",
            "settings dialog",
            "combine dialog",
            "folders dialog",
        ];
        for ((name, new), old) in names.iter().zip(now).zip(self.noted_state) {
            if new != old {
                crate::crash::note(format!("{name} {}", if new { "on" } else { "off" }));
            }
        }
        self.noted_state = now;
    }

    fn poll_pick(&mut self, ctx: &egui::Context) {
        let Some((kind, rx)) = &self.pending_pick else {
            return;
        };
        let Ok(paths) = rx.try_recv() else {
            // a dead sender means the dialog thread died, drop it
            if matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected)) {
                self.pending_pick = None;
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        };
        let kind = *kind;
        self.pending_pick = None;
        if paths.is_empty() {
            return;
        }
        match kind {
            PickKind::File => self.open_paths(paths),
            PickKind::CombineSources => self.combine_dialog.source_paths.extend(paths),
            PickKind::CombineDest => self.combine_dialog.dest_parent = paths.into_iter().next(),
            PickKind::AddFolders => self.folders_dialog.paths.extend(paths),
        }
    }
}

impl eframe::App for KadrApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        crate::crash::com_check("frame start");
        let ctx = ui.ctx().clone();
        // whatever an earlier frame uploaded made it to the screen
        let frame = ctx.cumulative_frame_nr();
        self.showing.retain(|(set_in, _)| *set_in >= frame);
        if crate::crash::ui_test_tick() {
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
        self.note_state_changes();
        self.poll_pick(&ctx);

        // Force window onto the preferred monitor using physical-pixel SetWindowPos.
        // This runs once on the first frame, after Windows has had its chance to
        // apply its own "remember window locations" repositioning.
        #[cfg(windows)]
        if let Some((mx, my, mw, mh)) = self.monitor_snap.take() {
            unsafe {
                use std::os::windows::ffi::OsStrExt;
                use winapi::shared::windef::RECT;
                use winapi::um::winuser::{
                    FindWindowW, GetWindowRect, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
                    SetWindowPos,
                };
                let title: Vec<u16> = std::ffi::OsStr::new("kadr")
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();
                let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
                if !hwnd.is_null() {
                    let mut r = RECT {
                        left: 0,
                        top: 0,
                        right: 0,
                        bottom: 0,
                    };
                    GetWindowRect(hwnd, &mut r);
                    let ww = r.right - r.left;
                    let wh = r.bottom - r.top;
                    let x = mx + ((mw as i32 - ww) / 2).max(0);
                    let y = my + ((mh as i32 - wh) / 2).max(0);
                    SetWindowPos(
                        hwnd,
                        std::ptr::null_mut(),
                        x,
                        y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
        }

        // Poll EXIF thumbnail — show low-res preview instantly while full decode runs.
        // Only applied when no full image is present yet; index check discards stale results.
        let thumb_result = self.thumb_loading.lock().unwrap().take();
        if let Some(result) = thumb_result
            && result.index == self.current_index
            && self.current_texture.is_none()
            && let Some(color_img) = result.image
        {
            let tex = ctx.load_texture("current_image", color_img, egui::TextureOptions::LINEAR);
            self.current_texture = Some(tex);
        }

        // Poll async image load — guard dropped before mutable calls
        let load_result = self.loading.lock().unwrap().take();
        if let Some(result) = load_result
            && result.index == self.current_index
        {
            if let Some(color_img) = result.image {
                let tex =
                    ctx.load_texture("current_image", color_img, egui::TextureOptions::LINEAR);
                self.current_texture = Some(tex);
                self.mark_showing(self.current_index, &ctx);
                // Immediately start preloading the next image (always,
                // not just during slideshows — makes manual navigation instant too).
                if !self.entries.is_empty() {
                    let len = self.entries.len();
                    let next = (self.current_index + 1) % len;
                    self.start_preload(next);
                }
            } else if let Some(err) = result.error {
                self.set_error_status(format!("Error: {err}"));
            }
        }

        // Promote completed preload into a ready texture.
        let preload_result = self.preload_loading.lock().unwrap().take();
        if let Some(result) = preload_result
            && Some(result.index) == self.preload_index
            && let Some(color_img) = result.image
        {
            let tex = ctx.load_texture("preload_image", color_img, egui::TextureOptions::LINEAR);
            self.preload_texture = Some(tex);
            self.mark_showing(result.index, &ctx);
        }

        // Poll background rotate/flip result
        let transform_result = self.transform_result.lock().unwrap().take();
        if let Some(res) = transform_result {
            match res {
                Ok(index) => {
                    self.thumb_textures.pop(&index);
                    self.current_texture = None;
                    self.load_current_image();
                    if !self.entries.is_empty() {
                        let next = (self.current_index + 1) % self.entries.len();
                        self.start_preload(next);
                    }
                    self.set_status("Saved.");
                }
                Err(e) => self.set_error_status(format!("Save failed: {e}")),
            }
        }

        // ── Collect async thumbnail results ──────────────────────────────────
        let thumb_done: Vec<(usize, ColorImage)> = {
            let mut lock = self.thumb_results.lock().unwrap();
            std::mem::take(&mut *lock)
        };
        for (idx, img) in thumb_done {
            self.thumb_pending.remove(&idx);
            let tex = ctx.load_texture(format!("thumb_{idx}"), img, egui::TextureOptions::LINEAR);
            self.thumb_textures.put(idx, tex);
        }

        // ── Slideshow tick ───────────────────────────────────────────────────
        match self.slideshow.tick() {
            TickResult::Nothing => {}

            TickResult::BeginTransition => {
                // Capture outgoing zoom/pan before reset so the prev image
                // continues its Ken Burns motion during the crossfade.
                self.prev_zoom = self.viewer_state.zoom;
                self.prev_offset = self.viewer_state.offset;
                self.prev_lua_pan = self.viewer_state.lua_pan;
                self.prev_opacity = self.viewer_state.lua_opacity;

                // Capture the outgoing image before advancing the index.
                self.prev_texture = self.current_texture.take();
                self.prev_image_size = self
                    .prev_texture
                    .as_ref()
                    .map(|t| Vec2::new(t.size()[0] as f32, t.size()[1] as f32))
                    .unwrap_or(Vec2::ZERO);
                self.transition_t = 0.0;

                // Advance to the next image.
                if !self.entries.is_empty() {
                    let len = self.entries.len() as i64;
                    let next = ((self.current_index as i64 + 1).rem_euclid(len)) as usize;
                    self.current_index = next;
                    self.viewer_state.reset();
                    self.video_ctx = None;
                    self.video_texture = None;

                    if self.preload_index == Some(next) && self.preload_texture.is_some() {
                        if let Some(tex) = self.preload_texture.take() {
                            // Preload finished — use it immediately, no wait.
                            self.current_texture = Some(tex);
                        } else {
                            // Preload still in flight — swap its slot to the main
                            // slot so the arriving result is picked up normally.
                            *self.loading.lock().unwrap() =
                                self.preload_loading.lock().unwrap().take();
                        }
                        self.preload_index = None;
                    } else {
                        self.load_current_image();
                    }

                    // on_advance: let Lua set initial zoom/pan for the incoming image.
                    let vp = ctx.viewport_rect().size();
                    let fit_scale = self.current_texture.as_ref().map_or(1.0, |tex| {
                        let sz = Vec2::new(tex.size()[0] as f32, tex.size()[1] as f32);
                        (vp.x / sz.x).min(vp.y / sz.y).min(1.0) as f64
                    });
                    let advance_cmd = self.lua_script.as_ref().and_then(|lua| {
                        lua.on_advance(&SlideContext {
                            current_index: self.current_index,
                            total: self.entries.len(),
                            // `elapsed_secs` runs continuously across the crossfade-in
                            // *and* the hold (see engine.rs), so the denominator Lua
                            // divides by must be that same total lifetime, not just the
                            // hold duration — otherwise `t` hits 1.0 one `transition_secs`
                            // early and any Lua animation freezes for the remainder.
                            interval_secs: self.slideshow.interval_secs()
                                + self.slideshow.transition_secs as f64,
                            elapsed_secs: 0.0,
                            fit_scale,
                        })
                        .ok()
                    });
                    if let Some(cmd) = advance_cmd {
                        if let Some(v) = cmd.zoom_target
                            && let Some(tex) = &self.current_texture
                        {
                            let sz = Vec2::new(tex.size()[0] as f32, tex.size()[1] as f32);
                            self.viewer_state.apply_lua_zoom(v, sz, vp);
                        }
                        apply_lua_cmd(&mut self.viewer_state, &cmd);
                    }
                }
                ctx.request_repaint();
            }

            TickResult::TransitionProgress(t) => {
                // Hold at 0 visually if the new image hasn't finished loading yet.
                self.transition_t = if self.current_texture.is_some() {
                    t
                } else {
                    0.0
                };
                ctx.request_repaint_after(std::time::Duration::from_millis(16));
            }

            TickResult::TransitionDone => {
                self.prev_texture = None;
                self.transition_t = 1.0;
                ctx.request_repaint();
            }
        }

        // on_interval: ~60 Hz Lua callbacks for zoom / pan animation.
        if self.slideshow.active && !self.entries.is_empty() {
            let vp = ctx.viewport_rect().size();
            let fit_scale = self.current_texture.as_ref().map_or(1.0, |tex| {
                let sz = Vec2::new(tex.size()[0] as f32, tex.size()[1] as f32);
                (vp.x / sz.x).min(vp.y / sz.y).min(1.0) as f64
            });
            let interval_cmd = self.lua_script.as_ref().and_then(|lua| {
                lua.on_interval(&SlideContext {
                    current_index: self.current_index,
                    total: self.entries.len(),
                    // See the comment on the matching field in on_advance above:
                    // elapsed_secs spans crossfade + hold, so this must too.
                    interval_secs: self.slideshow.interval_secs()
                        + self.slideshow.transition_secs as f64,
                    elapsed_secs: self.slideshow.elapsed_secs(),
                    fit_scale,
                })
                .ok()
            });
            if let Some(cmd) = interval_cmd {
                if let Some(v) = cmd.zoom_target
                    && let Some(tex) = &self.current_texture
                {
                    let sz = Vec2::new(tex.size()[0] as f32, tex.size()[1] as f32);
                    self.viewer_state.apply_lua_zoom(v, sz, vp);
                }
                apply_lua_cmd(&mut self.viewer_state, &cmd);
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }

        // Keyboard
        if !self.settings_dialog.open
            && !self.combine_dialog.open
            && !self.folder_loading
            && !self.crash_report.is_open()
        {
            self.handle_keyboard(&ctx);
            self.note_state_changes();
        }

        self.crash_report.show(&ctx);

        // Drag-and-drop
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            self.open_paths(dropped);
        }

        if self.folder_loading {
            let finished = self
                .folder_load
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Some(result) = finished {
                self.folder_loading = false;
                crate::crash::note(if result.cancelled {
                    String::from("folder load cancelled")
                } else {
                    format!("folder load done: {} files", result.entries.len())
                });
                if !result.cancelled {
                    self.entries = result.entries;
                    self.current_index = result
                        .start_file
                        .and_then(|f| self.entries.iter().position(|e| e.path == f))
                        .unwrap_or(0);
                    self.thumb_textures.clear();
                    self.thumb_pending.clear();
                    self.thumb_results.lock().unwrap().clear();
                    self.current_texture = None;
                    self.viewer_state.reset();
                    self.video_ctx = None;
                    self.video_texture = None;
                    self.config.last_paths = result.folders;
                    self.load_current_image();
                    if result.skipped > 0 {
                        self.set_error_status(format!(
                            "Skipped {} file(s) that crashed kadr (see Settings)",
                            result.skipped
                        ));
                    }
                }
            } else {
                let done = self.folder_load_progress.load(Ordering::Relaxed);
                let total = self.folder_load_total.load(Ordering::Relaxed);
                if crate::ui::loading_overlay::show(&ctx, done, total) {
                    self.folder_load_cancel.store(true, Ordering::Relaxed);
                }
                ctx.request_repaint_after(std::time::Duration::from_millis(60));
            }
        }

        let bg = self.bg_color32();

        if self.fullscreen {
            ui.painter()
                .rect_filled(ui.available_rect_before_wrap(), 0.0, bg);

            // In fullscreen, video uses the same rendering path as the normal panel —
            // return early here so it falls through to the CentralPanel below.
            let is_video = !self.entries.is_empty()
                && self.entries[self.current_index].media_type == MediaType::Video;
            if !is_video {
                let (tex, size) = if let Some(t) = self.current_texture.clone() {
                    let s = Vec2::new(t.size()[0] as f32, t.size()[1] as f32);
                    (t, s)
                } else if let Some(t) = self.prev_texture.clone() {
                    (t, self.prev_image_size)
                } else {
                    return;
                };
                if self.current_texture.is_some() {
                    let prev_clone = self.prev_texture.clone();
                    let transition = prev_clone.as_ref().map(|p| TransitionData {
                        prev_texture: p,
                        prev_size: self.prev_image_size,
                        prev_zoom: self.prev_zoom,
                        prev_offset: self.prev_offset,
                        prev_lua_pan: self.prev_lua_pan,
                        prev_opacity: self.prev_opacity,
                        t: self.transition_t,
                    });
                    show_viewer(ui, &tex, &mut self.viewer_state, size, bg, transition);
                } else {
                    // New image hasn't finished loading yet — keep the outgoing
                    // image frozen at the zoom/pan it had when the transition
                    // began, instead of drawing it through viewer_state (already
                    // reset for the incoming image), which would snap it back to
                    // fit-zoom for a few frames.
                    let mut frozen = ViewerState::frozen(
                        self.prev_zoom,
                        self.prev_offset,
                        self.prev_lua_pan,
                        self.prev_opacity,
                    );
                    show_viewer(ui, &tex, &mut frozen, size, bg, None);
                }
                return;
            } // end !is_video
        }

        if !self.fullscreen {
            egui::Panel::top("toolbar")
                .frame(
                    egui::Frame::default()
                        .fill(theme::BG)
                        .inner_margin(egui::Margin {
                            left: 14,
                            right: 14,
                            top: 10,
                            bottom: 8,
                        }),
                )
                .show(ui, |ui| {
                    let sort_mode = self.config.viewer.sort_mode.clone();
                    let toolbar_resp = show_toolbar(
                        ui,
                        &sort_mode,
                        self.config.filter_images,
                        self.config.filter_videos,
                        self.config.scan_subfolders,
                        self.slideshow.active,
                        self.entries.len(),
                        if self.entries.is_empty() {
                            None
                        } else {
                            Some(self.current_index)
                        },
                    );

                    if toolbar_resp.open_folder {
                        self.pick_folder();
                    }
                    if toolbar_resp.add_folder {
                        self.add_folder();
                    }
                    if toolbar_resp.open_file {
                        self.pick_file();
                    }
                    if toolbar_resp.combine {
                        self.combine_dialog.open = true;
                    }
                    if toolbar_resp.settings {
                        self.settings_dialog.open = true;
                    }
                    if toolbar_resp.slideshow {
                        self.slideshow.toggle();
                    }

                    if toolbar_resp.toggle_images {
                        self.config.filter_images = !self.config.filter_images;
                        if !self.config.last_paths.is_empty() {
                            self.open_paths(self.config.last_paths.clone());
                        }
                    }
                    if toolbar_resp.toggle_videos {
                        self.config.filter_videos = !self.config.filter_videos;
                        if !self.config.last_paths.is_empty() {
                            self.open_paths(self.config.last_paths.clone());
                        }
                    }
                    if toolbar_resp.toggle_subfolders {
                        self.config.scan_subfolders = !self.config.scan_subfolders;
                        if !self.config.last_paths.is_empty() {
                            self.open_paths(self.config.last_paths.clone());
                        }
                    }
                    if let Some(mode) = toolbar_resp.sort_changed {
                        self.config.viewer.sort_mode = mode;
                        self.apply_sort();
                    }
                });
        }

        if !self.fullscreen && self.config.show_thumbnails && !self.entries.is_empty() {
            let thumb_height = self.config.thumbnail_size + 10.0;
            let thumb_size = self.config.thumbnail_size;
            let current_index = self.current_index;

            egui::Panel::bottom("thumbnails")
                .exact_size(self.thumb_panel_height())
                .resizable(false)
                .frame(
                    egui::Frame::default()
                        .fill(theme::BG)
                        .inner_margin(egui::Margin {
                            left: 14,
                            right: 14,
                            top: THUMB_PANEL_MARGIN_TOP as i8,
                            bottom: THUMB_PANEL_MARGIN_BOTTOM as i8,
                        }),
                )
                .show(ui, |ui| {
                    let strip = ThumbnailStrip {
                        thumb_size,
                        height: thumb_height,
                    };

                    let start = current_index.saturating_sub(10);
                    let end = (current_index + 10).min(self.entries.len());
                    for i in start..end {
                        self.load_thumb(i);
                    }

                    let clicked_idx = {
                        let thumb_entries: Vec<ThumbEntry<'_>> = (start..end)
                            .map(|i| ThumbEntry {
                                texture: self.thumb_textures.peek(&i),
                                label: &self.entries[i].file_name,
                                is_video: self.entries[i].media_type == MediaType::Video,
                            })
                            .collect();
                        let relative_current = current_index - start;
                        strip
                            .show(ui, &thumb_entries, relative_current)
                            .clicked_index
                            .map(|i| i + start)
                    };

                    if let Some(idx) = clicked_idx {
                        self.go_to(idx);
                    }
                });
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::default()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin {
                        left: 14,
                        right: 14,
                        top: 0,
                        bottom: 8,
                    }),
            )
            .show(ui, |ui| {
                if self.entries.is_empty() {
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            egui::RichText::new(
                                "Open a folder or file to get started\n\nDrag & drop also works",
                            )
                            .color(theme::TEXT_DIM)
                            .size(18.0),
                        );
                    });
                    return;
                }

                let is_video = self.entries[self.current_index].media_type == MediaType::Video;
                if is_video {
                    // Poll for new decoded frame
                    if let Some(frame) = self.video_ctx.as_mut().and_then(|vc| vc.poll_frame()) {
                        if let Some(tex) = self.video_texture.as_mut() {
                            tex.set(frame, egui::TextureOptions::LINEAR);
                        } else {
                            self.video_texture = Some(ctx.load_texture(
                                "video_frame",
                                frame,
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                    }

                    let avail = ui.available_rect_before_wrap();

                    if let Some(tex) = &self.video_texture {
                        let tw = tex.size()[0] as f32;
                        let th = tex.size()[1] as f32;
                        if tw > 0.0 && th > 0.0 {
                            // Letterbox: scale to fit, preserve aspect ratio
                            let scale = (avail.width() / tw).min(avail.height() / th);
                            let dw = tw * scale;
                            let dh = th * scale;
                            let center = avail.center();
                            let img_rect = egui::Rect::from_center_size(center, vec2(dw, dh));
                            let uv = egui::Rect::from_min_max(
                                egui::pos2(0.0, 0.0),
                                egui::pos2(1.0, 1.0),
                            );
                            ui.painter().image(tex.id(), img_rect, uv, Color32::WHITE);
                        }
                    } else {
                        // Waiting for first frame
                        ui.centered_and_justified(|ui| {
                            ui.spinner();
                        });
                    }

                    // Controls overlay
                    let (pos, dur, paused, vol) = if let Some(vc) = &self.video_ctx {
                        (
                            vc.get_position(),
                            vc.get_duration(),
                            vc.is_paused(),
                            vc.get_volume(),
                        )
                    } else {
                        (0.0, 0.0, true, self.video_volume)
                    };

                    match show_video_controls(ui, avail, paused, pos, dur, vol) {
                        ControlsAction::PlayPause => {
                            if let Some(vc) = &self.video_ctx {
                                vc.play_pause();
                            }
                        }
                        ControlsAction::SeekTo(s) => {
                            if let Some(vc) = &self.video_ctx {
                                vc.seek_absolute(s);
                            }
                        }
                        ControlsAction::SetVolume(v) => {
                            self.video_volume = v;
                            if let Some(vc) = &self.video_ctx {
                                vc.set_volume(v);
                            }
                        }
                        ControlsAction::None => {}
                    }

                    return;
                }

                // Determine what to display: current (possibly fading in), prev (held while
                // current loads), or a spinner if nothing is available yet.
                let (tex, size) = if let Some(t) = self.current_texture.clone() {
                    let s = Vec2::new(t.size()[0] as f32, t.size()[1] as f32);
                    (Some(t), s)
                } else if let Some(t) = self.prev_texture.clone() {
                    // New image still loading — keep showing prev at full opacity.
                    (Some(t), self.prev_image_size)
                } else {
                    (None, Vec2::ZERO)
                };

                if let Some(tex) = tex {
                    if self.current_texture.is_some() {
                        // Only render crossfade when both images are present.
                        let prev_clone = self.prev_texture.clone();
                        let transition = prev_clone.as_ref().map(|p| TransitionData {
                            prev_texture: p,
                            prev_size: self.prev_image_size,
                            prev_zoom: self.prev_zoom,
                            prev_offset: self.prev_offset,
                            prev_lua_pan: self.prev_lua_pan,
                            prev_opacity: self.prev_opacity,
                            t: self.transition_t,
                        });
                        show_viewer(ui, &tex, &mut self.viewer_state, size, bg, transition);
                    } else {
                        // New image hasn't finished loading yet — keep the outgoing
                        // image frozen at the zoom/pan it had when the transition
                        // began, instead of drawing it through viewer_state (already
                        // reset for the incoming image), which would snap it back to
                        // fit-zoom for a few frames.
                        let mut frozen = ViewerState::frozen(
                            self.prev_zoom,
                            self.prev_offset,
                            self.prev_lua_pan,
                            self.prev_opacity,
                        );
                        show_viewer(ui, &tex, &mut frozen, size, bg, None);
                    }
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.spinner();
                    });
                }

                // Filename overlay — pill background for readability
                let file_name = self.entries[self.current_index].file_name.clone();
                let screen = ctx.viewport_rect();
                let thumb_offset = if self.config.show_thumbnails {
                    self.thumb_panel_height() + 14.0
                } else {
                    24.0
                };
                {
                    let painter = ctx.layer_painter(egui::LayerId::new(
                        egui::Order::Foreground,
                        egui::Id::unique("overlay"),
                    ));
                    let font_id = egui::FontId::proportional(13.0);
                    // Approximate pill width (avg ~7px per char at 13pt)
                    let approx_w = (file_name.chars().count() as f32 * 7.2).max(60.0);
                    let text_h = 16.0_f32;
                    // 14px matches the CentralPanel's left inner_margin (the
                    // viewer canvas gutter) + a little inner padding, so the
                    // pill lines up with the canvas edge rather than the gutter.
                    let x0 = 24.0_f32;
                    let y_bottom = screen.bottom() - thumb_offset - 8.0;
                    let pill_rect = egui::Rect::from_min_size(
                        egui::pos2(x0, y_bottom - text_h - 2.0),
                        egui::vec2(approx_w + 16.0, text_h + 6.0),
                    );
                    painter.rect_filled(
                        pill_rect,
                        egui::CornerRadius::same(8),
                        theme::overlay_bg(),
                    );
                    painter.text(
                        egui::pos2(x0 + 8.0, y_bottom),
                        egui::Align2::LEFT_BOTTOM,
                        &file_name,
                        font_id,
                        theme::TEXT,
                    );
                }

                // Status overlay — check elapsed before borrowing mutably
                let should_clear = match &self.status_msg {
                    Some((msg, since, is_error)) if since.elapsed().as_secs_f32() < 2.0 => {
                        let color = if *is_error {
                            theme::ERROR_TEXT
                        } else {
                            theme::SUCCESS
                        };
                        ctx.layer_painter(egui::LayerId::new(
                            egui::Order::Foreground,
                            egui::Id::unique("status_overlay"),
                        ))
                        .text(
                            egui::pos2(24.0, screen.bottom() - thumb_offset - 20.0),
                            egui::Align2::LEFT_BOTTOM,
                            msg.as_str(),
                            egui::FontId::proportional(13.0),
                            color,
                        );
                        ctx.request_repaint();
                        false
                    }
                    Some(_) => true,
                    None => false,
                };
                if should_clear {
                    self.status_msg = None;
                }
            });

        // Dialogs
        // Poll combine background thread result
        if self.combine_dialog.running {
            if let Ok(mut slot) = self.combine_result_rx.lock()
                && let Some(res) = slot.take()
            {
                self.combine_dialog.running = false;
                self.combine_dialog.result_msg = Some(match res {
                    Ok(r) => format!(
                        "Done: {} copied, {} renamed, {} errors",
                        r.copied,
                        r.renamed,
                        r.errors.len()
                    ),
                    Err(e) => format!("Error: {e}"),
                });
            }
            ctx.request_repaint();
        }

        let combine_action = self.combine_dialog.show(&ctx);
        match combine_action {
            CombineAction::PickSources => {
                self.start_pick(PickKind::CombineSources);
            }
            CombineAction::PickDest => {
                self.start_pick(PickKind::CombineDest);
            }
            CombineAction::Run { sources, dest } => {
                crate::crash::note(format!("combine {} folder(s)", sources.len()));
                let total = count_images(&sources);
                self.combine_dialog.total = total;
                self.combine_dialog.progress = Arc::new(AtomicUsize::new(0));
                self.combine_dialog.running = true;
                self.combine_dialog.result_msg = None;

                let progress = Arc::clone(&self.combine_dialog.progress);
                let result_tx = Arc::clone(&self.combine_result_rx);
                let ctx_clone = ctx.clone();
                thread::spawn(move || {
                    crate::crash::guard_thread_stack();
                    let res = combine_folders(&sources, &dest, progress).map_err(|e| e.to_string());
                    if let Ok(mut slot) = result_tx.lock() {
                        *slot = Some(res);
                    }
                    ctx_clone.request_repaint();
                });
            }
            CombineAction::Close => {
                self.combine_dialog.open = false;
                self.combine_dialog.result_msg = None;
            }
            CombineAction::None => {}
        }

        match self.folders_dialog.show(&ctx) {
            FoldersAction::AddFolders => {
                self.start_pick(PickKind::AddFolders);
            }
            FoldersAction::Open(paths) => {
                self.folders_dialog.open = false;
                self.open_paths(paths);
            }
            FoldersAction::Cancel => {
                self.folders_dialog.open = false;
            }
            FoldersAction::None => {}
        }

        // Open Lua editor if settings requested it
        open_lua_editor_from_settings(&mut self.settings_dialog, &mut self.lua_editor);

        // Lua editor window
        match self.lua_editor.show(&ctx) {
            LuaEditorAction::Saved(code) => {
                self.settings_dialog.lua_code = code.clone();
                self.config.slideshow.lua_script = code.clone();
                match crate::slideshow::lua_script::LuaSlideshowScript::from_str(&code) {
                    Ok(script) => {
                        self.lua_script = Some(script);
                        self.settings_dialog.lua_error = None;
                    }
                    Err(e) if !code.trim().is_empty() => {
                        self.settings_dialog.lua_error = Some(e.to_string());
                        self.lua_script = None;
                        // Keep editor open so the user can fix the error
                        self.lua_editor.error =
                            Some(self.settings_dialog.lua_error.clone().unwrap_or_default());
                        self.lua_editor.open = true;
                    }
                    _ => {
                        self.lua_script = None;
                        self.settings_dialog.lua_error = None;
                    }
                }
            }
            LuaEditorAction::Closed | LuaEditorAction::None => {}
        }

        let settings_action = self.settings_dialog.show(&ctx, &mut self.config.keybinds);
        match settings_action {
            SettingsAction::Save | SettingsAction::Close => {
                crate::crash::note("settings applied");
                // Detect scan-related changes before overwriting config
                let needs_rescan = self.settings_dialog.scan_subfolders
                    != self.config.scan_subfolders
                    || self.settings_dialog.filter_images != self.config.filter_images
                    || self.settings_dialog.filter_videos != self.config.filter_videos
                    || self.settings_dialog.sort_mode != self.config.viewer.sort_mode;

                self.config.show_thumbnails = self.settings_dialog.show_thumbnails;
                self.config.scan_subfolders = self.settings_dialog.scan_subfolders;
                self.config.filter_images = self.settings_dialog.filter_images;
                self.config.filter_videos = self.settings_dialog.filter_videos;
                self.config.viewer.sort_mode = self.settings_dialog.sort_mode.clone();
                self.config.remember_last_folder = self.settings_dialog.remember_last_folder;
                self.config.loop_videos = self.settings_dialog.loop_videos;
                if let Some(vc) = &self.video_ctx {
                    vc.set_loop(self.config.loop_videos);
                }
                self.config.preferred_monitor = self.settings_dialog.preferred_monitor;
                self.config.viewer.background_color = self.settings_dialog.bg_color;
                self.config.thumbnail_size = self.settings_dialog.thumb_size;
                self.config.slideshow.interval_secs = self.settings_dialog.slideshow_interval;
                self.config.slideshow.transition_secs = self.settings_dialog.slideshow_transition;
                self.config.slideshow.loop_mode = self.settings_dialog.slideshow_loop;
                self.config.slideshow.random_order = self.settings_dialog.slideshow_random;
                self.config.slideshow.lua_script = self.settings_dialog.lua_code.clone();
                self.slideshow
                    .update_interval(self.settings_dialog.slideshow_interval);
                self.slideshow.transition_secs = self.settings_dialog.slideshow_transition;

                if needs_rescan && !self.config.last_paths.is_empty() {
                    self.open_paths(self.config.last_paths.clone());
                }

                // Recompile Lua script, show error in dialog if invalid
                match LuaSlideshowScript::from_str(&self.settings_dialog.lua_code) {
                    Ok(script) => {
                        self.lua_script = Some(script);
                        self.settings_dialog.lua_error = None;
                    }
                    Err(e) if !self.settings_dialog.lua_code.trim().is_empty() => {
                        self.settings_dialog.lua_error = Some(e.to_string());
                        self.lua_script = None;
                    }
                    _ => {
                        self.lua_script = None;
                        self.settings_dialog.lua_error = None;
                    }
                }

                if matches!(settings_action, SettingsAction::Save) {
                    if let Err(e) = self.config.save() {
                        self.set_error_status(format!("Save failed: {e}"));
                    } else {
                        self.set_status("Settings saved.");
                    }
                }
                self.settings_dialog.open = false;
            }
            SettingsAction::None => {}
        }
        // an unblocked file should show up again
        if std::mem::take(&mut self.settings_dialog.unblocked) && !self.config.last_paths.is_empty()
        {
            self.open_paths(self.config.last_paths.clone());
        }
        crate::crash::com_check("frame end");
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        crate::crash::mark_normal_exit();
        let _ = self.config.save();
    }
}

// Small helper — not part of App impl
fn open_lua_editor_from_settings(
    settings: &mut crate::ui::settings_dialog::SettingsDialog,
    editor: &mut LuaEditor,
) {
    if settings.open_lua_editor {
        settings.open_lua_editor = false;
        editor.open_with(&settings.lua_code);
    }
}

fn apply_lua_cmd(
    state: &mut crate::ui::viewer::ViewerState,
    cmd: &crate::slideshow::lua_script::SlideCommand,
) {
    if let Some(v) = cmd.pan_x {
        state.lua_pan.x = v;
    }
    if let Some(v) = cmd.pan_y {
        state.lua_pan.y = v;
    }
    if let Some(v) = cmd.opacity {
        state.lua_opacity = v;
    }
}

fn apply_theme(ctx: &egui::Context) {
    let bg = theme::BG;
    let surface = theme::SURFACE;
    let surface2 = theme::SURFACE2;
    let surface3 = theme::SURFACE3;
    let surface4 = theme::SURFACE4;
    let accent = theme::ACCENT;
    let text = theme::TEXT;
    let dim = theme::TEXT_DIM;
    let radius = egui::CornerRadius::same(theme::RADIUS_SM as u8);
    let none = egui::Stroke::NONE;

    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = bg;
    visuals.window_fill = surface2;
    visuals.faint_bg_color = bg;
    visuals.extreme_bg_color = bg;
    visuals.override_text_color = Some(text);
    visuals.window_corner_radius = egui::CornerRadius::same(theme::RADIUS as u8);
    visuals.popup_shadow = egui::Shadow::NONE;
    visuals.window_shadow = egui::Shadow::NONE;
    visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);

    visuals.selection.bg_fill = theme::accent_fill(60);
    visuals.selection.stroke = egui::Stroke::new(1.0, accent);

    visuals.hyperlink_color = accent;

    visuals.widgets.noninteractive.bg_fill = surface;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, theme::BORDER);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, dim);
    visuals.widgets.noninteractive.corner_radius = radius;
    visuals.widgets.noninteractive.expansion = 0.0;

    visuals.widgets.inactive.bg_fill = surface2;
    visuals.widgets.inactive.bg_stroke = none;
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, text);
    visuals.widgets.inactive.corner_radius = radius;
    visuals.widgets.inactive.expansion = 0.0;

    visuals.widgets.hovered.bg_fill = surface4;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, theme::BORDER);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, text);
    visuals.widgets.hovered.corner_radius = radius;
    visuals.widgets.hovered.expansion = 1.0;

    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, accent);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, text);
    visuals.widgets.active.corner_radius = radius;
    visuals.widgets.active.expansion = 0.0;

    visuals.widgets.open.bg_fill = surface3;
    visuals.widgets.open.bg_stroke = egui::Stroke::new(1.0, accent);
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0, text);
    visuals.widgets.open.corner_radius = radius;
    visuals.widgets.open.expansion = 0.0;

    ctx.set_visuals(visuals);

    let mut style = (*ctx.global_style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 5.0);
    style.spacing.button_padding = egui::vec2(11.0, 6.0);
    style.spacing.indent = 16.0;
    style.spacing.interact_size = egui::vec2(36.0, 27.0);
    style.text_styles.insert(
        egui::TextStyle::Body,
        egui::FontId::new(13.5, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        egui::FontId::new(13.5, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Small,
        egui::FontId::new(11.5, egui::FontFamily::Proportional),
    );
    ctx.set_global_style(style);
}

fn make_thumbnail(img: &ColorImage, max_size: usize) -> ColorImage {
    let [w, h] = img.size;
    let scale = (max_size as f32 / w.max(h) as f32).min(1.0);
    let nw = ((w as f32 * scale) as usize).max(1);
    let nh = ((h as f32 * scale) as usize).max(1);

    let mut pixels = Vec::with_capacity(nw * nh);
    for y in 0..nh {
        for x in 0..nw {
            let sx = (x * w / nw).min(w - 1);
            let sy = (y * h / nh).min(h - 1);
            pixels.push(img.pixels[sy * w + sx]);
        }
    }
    ColorImage {
        size: [nw, nh],
        pixels,
        source_size: egui::Vec2::new(w as f32, h as f32),
    }
}
