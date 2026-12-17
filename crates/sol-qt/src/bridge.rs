//! The Qt Bridge object: `Playfield`, a non-visual QML object the chrome
//! instantiates. It owns the whole application core ([`App`]) and is the
//! chrome's only door to it — every menu entry, dialog, and pointer
//! event lands in a slot here, and every displayed string leaves through
//! a property.
//!
//! The playfield picture leaves the same way: each rendered frame is
//! encoded as an uncompressed BMP `data:` URI and published as
//! `frameSource`, which `Main.qml` shows through an ordinary `Image`
//! (Qt Bridge exposes no painted item or `QImage`; see the embedding note
//! in `main.rs`). No `unsafe` anywhere — the crate inherits the
//! workspace's `unsafe_code = "forbid"`.
//!
//! Qt Bridge emits a property's notify signal only for QML-side writes,
//! so every Rust-side change goes through one of the `set_*` helpers
//! below, which compare, assign, then notify — keeping QML bindings
//! quiet between real changes.

use sol_engine::{DrawMode, ScoringMode};
use sol_theme::CardScaling;

use sol_frontend::app::App as Core;
use sol_frontend::options::EditedOptions;
use sol_frontend::previews;

use crate::app::{self, App, BackPreviews};
use crate::data_uri::{bmp_data_uri, png_data_uri};
use crate::worker::WorkerEvent;

/// The `(theme, scaling, sheet scale)` a rebuilt [`PreviewCache`] was
/// built for. [`qobject::Playfield::refresh_back_previews`] compares this
/// against the theme, scaling and DPR live right now; a match means the
/// cache already describes exactly this artwork, so the rebuild — a
/// worker round trip — is skipped entirely.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PreviewKey {
    theme_id: String,
    scaling: CardScaling,
    sheet_scale: u32,
}

/// The Options dialog's rebuilt card-back preview grid.
struct PreviewCache {
    /// The artwork this cache describes; see [`PreviewKey`].
    key: PreviewKey,
    /// `uris[back][frame]`: pre-built `data:image/png;base64,...` URIs,
    /// the theme's own back declaration order — empty for a back with no
    /// frames.
    uris: Vec<Vec<String>>,
    /// The frame each back was showing the moment this cache was last
    /// built or last found to have moved on — the baseline
    /// [`qobject::Playfield::tick`]'s next comparison diffs against, so
    /// only a genuine change bumps `backFrameEpoch`.
    shown: Vec<u32>,
}

/// Turns one [`BackPreviews`] rebuild into the cache
/// [`qobject::Playfield::back_frame_uri`] reads from: every PNG blob
/// becomes its own `data:` URI, and the frame each back is showing right
/// now is captured as [`PreviewCache::shown`]'s starting baseline.
fn build_preview_cache(key: PreviewKey, previews: &BackPreviews, app: &App) -> PreviewCache {
    let uris = previews
        .frames
        .iter()
        .map(|frames| frames.iter().map(|png| png_data_uri(png)).collect())
        .collect();
    let presenter = app.core().presenter();
    let shown = (0..presenter.back_count())
        .map(|back| presenter.back_frame(back))
        .collect();
    PreviewCache { key, uris, shown }
}

/// Whether the running windowing system exposes a meaningful top-level
/// window position — the condition under which a captured `x`/`y` is
/// worth persisting at all.
///
/// A Wayland client can neither read nor set its own position, so the
/// coordinates Qt reports there describe nothing restorable and the
/// settings document keeps no `x`/`y` for such a run. Qt Bridge exposes
/// no `QGuiApplication::platformName()`, so the session type is inferred
/// from `WAYLAND_DISPLAY` instead. The trade-off: an X11 run inside a
/// Wayland session (`-platform xcb`, or an X11-only build) sees that
/// variable too and therefore also persists no position — it forgets a
/// usable position rather than restoring a meaningless one.
fn platform_reports_window_position() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_none()
}

/// Saturating `f64` → `i32` for window coordinates: non-finite → 0,
/// everything else clamped into range before the cast.
// False positive: the clamp above the cast makes truncation impossible
// (the fractional part is deliberately floored by the callers).
#[allow(clippy::cast_possible_truncation)]
fn saturating_i32(value: f64) -> i32 {
    if value.is_finite() {
        value.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
    } else {
        0
    }
}

/// The QML registration: `import ClassicSolitair` / `Playfield { }`, the
/// names the chrome has always used (Qt Bridge's default module name
/// would be the Cargo package name).
impl qtbridge::QmlElement for qobject::Playfield {
    const URI: &str = "ClassicSolitair";
    const ELEMENT_NAME: &str = "Playfield";
    const MAJOR_VERSION: u8 = 1;
    const MINOR_VERSION: u8 = 0;
    const IS_SINGLETON: bool = false;
}

#[qtbridge::qobject(Base = QParserStatus, ConvertToCamelCase, NoQmlElement)]
pub mod qobject {
    use qtbridge::{QParserStatus, QmlObject as _};

    use super::{
        App, CardScaling, Core, DrawMode, EditedOptions, PreviewCache, PreviewKey, ScoringMode,
        WorkerEvent, app, bmp_data_uri, build_preview_cache, platform_reports_window_position,
        previews, saturating_i32,
    };

    /// The QML-facing playfield object.
    // Each bool is the backing member of one independent QML property
    // (Qt Bridge member properties need a field each), not a state machine.
    #[allow(clippy::struct_excessive_bools)]
    pub struct Playfield {
        seed_text: String,
        score_text: String,
        time_text: String,
        status_message: String,
        can_undo: bool,
        can_redo: bool,
        won: bool,
        /// The latest rendered frame as a `data:` URI; empty until the
        /// first frame arrives (or forever, after a failed startup).
        frame_source: String,
        /// The application core; `None` when startup failed (the error is
        /// shown via `status_message` and the playfield stays blank).
        app: Option<App>,
        /// Mirrors `app.is_some()` for QML: a failed startup keeps its
        /// "Startup failed" status up instead of letting it fade.
        core_running: bool,
        /// Logical → physical pixel factor of the hosting window.
        dpr: f64,
        /// The Options dialog's rebuilt card-back preview grid; `None` before
        /// the first rebuild, after a failed one, or once the theme or
        /// scaling it describes is no longer active. `tick` only does its
        /// per-frame comparison when this is `Some` — a closed dialog costs
        /// one `is_none` check.
        back_previews: Option<PreviewCache>,
        /// Bumped whenever the set of frames the cached backs are showing
        /// changes; QML thumbnail delegates re-read `backFrameUri` on this
        /// changing rather than on every render tick.
        back_frame_epoch: i32,
        /// One grid cell's logical width, from the last successful preview
        /// rebuild — themes size their own cards, so this is never a
        /// QML-side constant.
        back_cell_width: i32,
        /// One grid cell's logical height; see `back_cell_width`.
        back_cell_height: i32,
    }

    impl Default for Playfield {
        fn default() -> Self {
            Self {
                seed_text: String::new(),
                score_text: String::new(),
                time_text: String::new(),
                status_message: String::new(),
                can_undo: false,
                can_redo: false,
                won: false,
                frame_source: String::new(),
                app: None,
                core_running: false,
                dpr: 1.0,
                back_previews: None,
                back_frame_epoch: 0,
                back_cell_width: 0,
                back_cell_height: 0,
            }
        }
    }

    impl QParserStatus for Playfield {
        fn class_begin(&mut self) {}

        /// Boots the application core with the CLI's theme/seed overrides
        /// and the persisted settings, wiring the render worker's events
        /// back onto this Qt thread. Runs once QML has finished building
        /// the object, which is when its thread handle becomes available.
        fn component_complete(&mut self) {
            let cli = crate::cli();
            let (settings, paths) = app::startup_state();
            let handle = self.get_thread_handle();
            // Runs on the render worker's thread. Frames are encoded right
            // here, so the GUI thread only ever swaps in a finished string.
            // Delivery to a playfield QML has already destroyed (window
            // closing) is discarded by the handle, never run.
            let deliver = move |event: WorkerEvent| match event {
                WorkerEvent::Frame(frame) => {
                    // A frame too large to encode is dropped: the previous
                    // one stays on screen until the next representable one.
                    if let Some(uri) = bmp_data_uri(&frame) {
                        handle.invoke_mut(move |playfield| playfield.show_frame(uri));
                    }
                }
                WorkerEvent::Error(reason) => {
                    handle.invoke_mut(move |playfield| playfield.render_failed(&reason));
                }
            };
            match App::start(cli.theme.clone(), cli.seed, settings, paths, deliver) {
                Ok(app) => {
                    self.app = Some(app);
                    self.core_running = true;
                    self.core_running_changed();
                }
                Err(error) => {
                    eprintln!("sol-qt: startup failed: {error:#}");
                    self.show_status(&format!("Startup failed: {error}"));
                }
            }
        }
    }

    impl Playfield {
        qproperty!("seedText", Member = seed_text, Notify = seed_text_changed);
        qproperty!(
            "scoreText",
            Member = score_text,
            Notify = score_text_changed
        );
        qproperty!("timeText", Member = time_text, Notify = time_text_changed);
        qproperty!(
            "statusMessage",
            Member = status_message,
            Notify = status_message_changed
        );
        qproperty!("canUndo", Member = can_undo, Notify = can_undo_changed);
        qproperty!("canRedo", Member = can_redo, Notify = can_redo_changed);
        qproperty!("won", Member = won, Notify = won_changed);
        qproperty!(
            "coreRunning",
            Member = core_running,
            Notify = core_running_changed
        );
        // Member-based like the rest: Qt Bridge 0.4's getter lookup does
        // not find methods in this module-form `#[qobject]`. QML never
        // writes it; the next frame would overwrite any write anyway.
        qproperty!(
            "frameSource",
            Member = frame_source,
            Notify = frame_source_changed
        );
        qproperty!(
            "backFrameEpoch",
            Member = back_frame_epoch,
            Notify = back_frame_epoch_changed
        );
        qproperty!(
            "backCellWidth",
            Member = back_cell_width,
            Notify = back_cell_width_changed
        );
        qproperty!(
            "backCellHeight",
            Member = back_cell_height,
            Notify = back_cell_height_changed
        );

        #[qsignal]
        fn seed_text_changed(&mut self);
        #[qsignal]
        fn score_text_changed(&mut self);
        #[qsignal]
        fn time_text_changed(&mut self);
        #[qsignal]
        fn status_message_changed(&mut self);
        #[qsignal]
        fn can_undo_changed(&mut self);
        #[qsignal]
        fn can_redo_changed(&mut self);
        #[qsignal]
        fn won_changed(&mut self);
        #[qsignal]
        fn core_running_changed(&mut self);
        #[qsignal]
        fn frame_source_changed(&mut self);
        #[qsignal]
        fn back_frame_epoch_changed(&mut self);
        #[qsignal]
        fn back_cell_width_changed(&mut self);
        #[qsignal]
        fn back_cell_height_changed(&mut self);

        // --- Rust-side property writes: compare, assign, notify. ---

        fn set_seed_text(&mut self, value: String) {
            if self.seed_text != value {
                self.seed_text = value;
                self.seed_text_changed();
            }
        }

        fn set_score_text(&mut self, value: String) {
            if self.score_text != value {
                self.score_text = value;
                self.score_text_changed();
            }
        }

        fn set_time_text(&mut self, value: String) {
            if self.time_text != value {
                self.time_text = value;
                self.time_text_changed();
            }
        }

        fn set_can_undo(&mut self, value: bool) {
            if self.can_undo != value {
                self.can_undo = value;
                self.can_undo_changed();
            }
        }

        fn set_can_redo(&mut self, value: bool) {
            if self.can_redo != value {
                self.can_redo = value;
                self.can_redo_changed();
            }
        }

        fn set_won(&mut self, value: bool) {
            if self.won != value {
                self.won = value;
                self.won_changed();
            }
        }

        fn set_back_frame_epoch(&mut self, value: i32) {
            if self.back_frame_epoch != value {
                self.back_frame_epoch = value;
                self.back_frame_epoch_changed();
            }
        }

        fn set_back_cell_width(&mut self, value: i32) {
            if self.back_cell_width != value {
                self.back_cell_width = value;
                self.back_cell_width_changed();
            }
        }

        fn set_back_cell_height(&mut self, value: i32) {
            if self.back_cell_height != value {
                self.back_cell_height = value;
                self.back_cell_height_changed();
            }
        }

        /// Shows a transient status-bar message.
        fn show_status(&mut self, message: &str) {
            if self.status_message != message {
                message.clone_into(&mut self.status_message);
                self.status_message_changed();
            }
        }

        /// Physical-pixel point for a logical event position.
        fn physical(&self, x: f64, y: f64) -> (i32, i32) {
            (
                saturating_i32((x * self.dpr).floor()),
                saturating_i32((y * self.dpr).floor()),
            )
        }

        /// Refreshes every chrome-facing property from the presenter.
        fn refresh_status(&mut self) {
            let Some(app) = &self.app else {
                return;
            };
            let presenter = app.core().presenter();
            let seed = sol_frontend::status::seed_digits(presenter);
            let score = sol_frontend::status::score_text(presenter);
            let time = sol_frontend::status::time_text(presenter);
            // Already false under Vegas scoring — the engine owns that rule.
            let can_undo = presenter.can_undo();
            let can_redo = presenter.can_redo();
            self.set_seed_text(seed);
            self.set_score_text(score);
            self.set_time_text(time);
            self.set_can_undo(can_undo);
            self.set_can_redo(can_redo);
        }

        /// Publishes one encoded frame (posted from the render worker).
        fn show_frame(&mut self, uri: String) {
            self.frame_source = uri;
            self.frame_source_changed();
        }

        /// Surfaces a render failure (posted from the render worker).
        fn render_failed(&mut self, reason: &str) {
            eprintln!("sol-qt: render failed: {reason}");
            self.show_status(&format!("Render failed: {reason}"));
        }

        /// Advances the game clock/animations and the won-dialog/status
        /// bookkeeping, surfacing any one-time status the core returns (e.g.
        /// the render worker going away) through the status bar. Rendering
        /// happens on the worker; the picture updates when a frame arrives
        /// (`show_frame`), not from here.
        #[qslot]
        fn tick(&mut self) {
            let status = match self.app.as_mut() {
                None => return,
                Some(app) => app.tick(),
            };
            if let Some(message) = status {
                self.show_status(&message);
            }
            let won_settled = self
                .app
                .as_mut()
                .map(App::core_mut)
                .is_some_and(Core::won_just_settled);
            if won_settled {
                self.set_won(true);
            }
            self.refresh_status();
            self.tick_back_previews();
        }

        /// Adopts the view's logical size and the window's DPR.
        #[qslot]
        fn view_resized(&mut self, width: f64, height: f64, dpr: f64) {
            self.dpr = if dpr.is_finite() && dpr > 0.0 {
                dpr
            } else {
                1.0
            };
            let (phys_w, phys_h) = self.physical(width, height);
            if let Some(app) = self.app.as_mut() {
                app.resize(phys_w.max(0).unsigned_abs(), phys_h.max(0).unsigned_abs());
            }
        }

        /// Pointer press (logical coordinates).
        #[qslot]
        fn press(&mut self, x: f64, y: f64) {
            let (x, y) = self.physical(x, y);
            if let Some(app) = self.app.as_mut() {
                app.core_mut().pointer_down(x, y);
            }
        }

        /// Pointer move (logical coordinates).
        #[qslot]
        fn move_to(&mut self, x: f64, y: f64) {
            let (x, y) = self.physical(x, y);
            if let Some(app) = self.app.as_mut() {
                app.core_mut().pointer_move(x, y);
            }
        }

        /// Pointer release (logical coordinates).
        #[qslot]
        fn release(&mut self, x: f64, y: f64) {
            let (x, y) = self.physical(x, y);
            if let Some(app) = self.app.as_mut() {
                app.core_mut().pointer_up(x, y);
            }
        }

        /// Any key lands running animations, like the original.
        #[qslot]
        fn any_key(&mut self) {
            if let Some(app) = self.app.as_mut() {
                app.core_mut().any_key();
            }
        }

        /// Menu "Deal": a new random game.
        #[qslot]
        fn deal(&mut self) {
            if let Some(app) = self.app.as_mut() {
                app.core_mut().deal_random();
            }
            self.set_won(false);
        }

        /// "Select Game…": deals the seed in `digits`; `false` when
        /// `digits` is not a run of digits.
        // Qt Bridge slot arguments arrive as owned values (`&str` is not a
        // slot parameter type), so the by-value `String` is the boundary's
        // shape, not a choice.
        #[allow(clippy::needless_pass_by_value)]
        #[qslot]
        fn select_game(&mut self, digits: String) -> bool {
            let dealt = self
                .app
                .as_mut()
                .is_some_and(|app| app.core_mut().select_game(&digits));
            if dealt {
                self.set_won(false);
            }
            dealt
        }

        /// Menu Undo (rejections land in `statusMessage`).
        #[qslot]
        fn undo(&mut self) {
            let rejection = self.app.as_mut().map(App::core_mut).and_then(Core::undo);
            if let Some(message) = rejection {
                self.show_status(&message);
            }
        }

        /// Menu Redo (rejections land in `statusMessage`).
        #[qslot]
        fn redo(&mut self) {
            let rejection = self.app.as_mut().map(App::core_mut).and_then(Core::redo);
            if let Some(message) = rejection {
                self.show_status(&message);
            }
        }

        /// Menu Save: writes the autosave slot.
        #[qslot]
        fn save(&mut self) {
            let status = self.app.as_mut().map(App::core_mut).map(Core::save);
            if let Some(message) = status {
                self.show_status(&message);
            }
        }

        /// Menu Load: restores the autosave slot.
        #[qslot]
        fn load(&mut self) {
            let status = self.app.as_mut().map(App::core_mut).map(Core::load);
            if let Some(message) = status {
                self.show_status(&message);
            }
            self.set_won(false);
        }

        /// Window closing: silent autosave, followed by a settings persist.
        #[qslot]
        fn autosave_on_exit(&mut self) {
            if let Some(app) = self.app.as_mut() {
                app::report(app.core().autosave_on_exit());
                app::report(app.core().persist_settings());
            }
        }

        /// The persisted logical window width; 0 when none was saved
        /// (QML keeps its own default then).
        #[qslot]
        fn initial_window_width(&self) -> i32 {
            self.with_window(
                |geometry| i32::try_from(geometry.width).unwrap_or(i32::MAX),
                0,
            )
        }

        /// The persisted logical window height; 0 when none was saved
        /// (QML keeps its own default then).
        #[qslot]
        fn initial_window_height(&self) -> i32 {
            self.with_window(
                |geometry| i32::try_from(geometry.height).unwrap_or(i32::MAX),
                0,
            )
        }

        /// Whether both `x` and `y` were persisted.
        #[qslot]
        fn has_initial_window_position(&self) -> bool {
            self.with_window(
                |geometry| geometry.x.is_some() && geometry.y.is_some(),
                false,
            )
        }

        /// The persisted window `x`; 0 without a position (QML gates on
        /// `hasInitialWindowPosition`).
        #[qslot]
        fn initial_window_x(&self) -> i32 {
            self.with_window(|geometry| geometry.x.unwrap_or(0), 0)
        }

        /// The persisted window `y`; 0 without a position (QML gates on
        /// `hasInitialWindowPosition`).
        #[qslot]
        fn initial_window_y(&self) -> i32 {
            self.with_window(|geometry| geometry.y.unwrap_or(0), 0)
        }

        /// Whether the persisted window was maximized.
        #[qslot]
        fn initial_window_maximized(&self) -> bool {
            self.with_window(|geometry| geometry.maximized, false)
        }

        /// Records the reported geometry without writing anything: the
        /// close path captures the window's true final placement this way,
        /// and the exit persist writes it once.
        ///
        /// A non-positive or unrepresentable size floors to 1, keeping the
        /// stored geometry positive — the same fallible-conversion shape the
        /// win32 frontend uses so a bad report can never panic, though its
        /// own floor is 0. The position is dropped where the platform
        /// exposes none (see [`platform_reports_window_position`]), which
        /// leaves the settings document without `x`/`y` there.
        #[qslot]
        fn record_window_geometry(
            &mut self,
            width: i32,
            height: i32,
            x: i32,
            y: i32,
            maximized: bool,
        ) {
            let width = u32::try_from(width).unwrap_or(1).max(1);
            let height = u32::try_from(height).unwrap_or(1).max(1);
            let position = platform_reports_window_position().then_some((x, y));
            if let Some(app) = self.app.as_mut() {
                app.core_mut()
                    .record_window_geometry(width, height, position, maximized);
            }
        }

        /// QML's debounced settle: records the reported geometry (see
        /// [`Self::record_window_geometry`]) and persists the settings
        /// document.
        #[qslot]
        fn window_geometry_settled(
            &mut self,
            width: i32,
            height: i32,
            x: i32,
            y: i32,
            maximized: bool,
        ) {
            self.record_window_geometry(width, height, x, y, maximized);
            if let Some(app) = self.app.as_ref() {
                app::report(app.core().persist_settings());
            }
        }

        /// The discovered theme ids, picker order.
        #[qslot]
        fn theme_ids(&self) -> Vec<String> {
            self.app
                .as_ref()
                .map(|app| app.core().theme_ids())
                .unwrap_or_default()
        }

        /// The active theme id.
        #[qslot]
        fn theme_id(&self) -> String {
            self.app
                .as_ref()
                .map(|app| String::from(app.core().theme_id()))
                .unwrap_or_default()
        }

        /// The active theme's back names, declaration order.
        #[qslot]
        fn back_names(&self) -> Vec<String> {
            self.app
                .as_ref()
                .map(|app| app.core().back_names())
                .unwrap_or_default()
        }

        /// The selected back index.
        #[qslot]
        fn back_index(&self) -> i32 {
            self.app
                .as_ref()
                .and_then(|app| i32::try_from(app.core().back_index()).ok())
                .unwrap_or(0)
        }

        /// Options dialog opened: capture the Cancel restore point.
        #[qslot]
        fn begin_preview(&mut self) {
            if let Some(app) = self.app.as_mut() {
                app.core_mut().begin_preview();
            }
        }

        /// Options dialog live theme preview; empty on success, error
        /// text otherwise.
        // Qt Bridge slot arguments arrive as owned values (`&str` is not a
        // slot parameter type), so the by-value `String` is the boundary's
        // shape, not a choice.
        #[allow(clippy::needless_pass_by_value)]
        #[qslot]
        fn preview_theme(&mut self, id: String) -> String {
            let error = self.app.as_mut().and_then(|app| app.select_theme_live(&id));
            if error.is_none() {
                // The board's artwork just changed: any cached preview grid
                // now describes a theme that is no longer active.
                self.back_previews = None;
            }
            error.unwrap_or_default()
        }

        /// Options dialog live back preview.
        #[qslot]
        fn preview_back(&mut self, index: i32) {
            let index = usize::try_from(index).unwrap_or(0);
            let error = self
                .app
                .as_mut()
                .and_then(|app| app.core_mut().set_back(index));
            if let Some(message) = error {
                self.show_status(&message);
            }
        }

        /// Rebuilds the Options dialog's card-back preview grid when the
        /// active theme, its card scaling, or the sheet's render scale (see
        /// [`previews::sheet_scale`]) differ from what is cached; a matching
        /// key returns immediately, so reopening the dialog on unchanged
        /// artwork costs nothing. Empty result on success (including the
        /// no-op case); otherwise the failure text a status bar can show,
        /// and any existing cache is dropped, since it would describe
        /// artwork that failed to render rather than what is actually
        /// active.
        #[qslot]
        fn refresh_back_previews(&mut self) -> String {
            let dpr = self.dpr;
            let Some(app) = self.app.as_ref() else {
                return String::new();
            };
            let key = PreviewKey {
                theme_id: String::from(app.core().theme_id()),
                scaling: app.core().scaling(),
                sheet_scale: previews::sheet_scale(dpr),
            };
            if self
                .back_previews
                .as_ref()
                .is_some_and(|cache| cache.key == key)
            {
                return String::new();
            }

            let outcome = app.back_previews(dpr).map(|previews| {
                let cache = build_preview_cache(key.clone(), &previews, app);
                (previews.cell, cache)
            });
            match outcome {
                Ok((cell, cache)) => {
                    // Through the notifying setters: a raw field write would
                    // leave `backGrid.cellWidth`/`cellHeight` and the
                    // delegate `Image`'s size frozen at whatever they
                    // evaluated to before the first successful rebuild.
                    self.set_back_cell_width(cell.w);
                    self.set_back_cell_height(cell.h);
                    self.back_previews = Some(cache);
                    String::new()
                }
                Err(error) => {
                    self.back_previews = None;
                    error
                }
            }
        }

        /// The `data:` URI of the frame card back `back` is showing right
        /// now; empty when no preview grid is cached, or `back` is out of
        /// range — the picker falls back to showing the back's name in
        /// that case.
        ///
        /// Reads [`sol_presenter::Presenter::back_frame`] directly rather
        /// than a cached snapshot, so a thumbnail always names the same
        /// frame the board's own back sprites are drawn with at this exact
        /// instant — the same clock law, read live.
        #[qslot]
        fn back_frame_uri(&self, back: i32) -> String {
            let Ok(back) = usize::try_from(back) else {
                return String::new();
            };
            let (Some(app), Some(cache)) = (self.app.as_ref(), self.back_previews.as_ref()) else {
                return String::new();
            };
            let frame = usize::try_from(app.core().presenter().back_frame(back)).unwrap_or(0);
            cache
                .uris
                .get(back)
                .and_then(|frames| frames.get(frame))
                .cloned()
                .unwrap_or_default()
        }

        /// Recomputes which frame each cached back is showing and bumps
        /// `backFrameEpoch` when that set changed since the last check; a
        /// closed dialog (no cache) costs exactly the one `is_none` this
        /// falls through to below. QML's thumbnail delegates re-read
        /// [`Self::back_frame_uri`] when the epoch changes, so the cost
        /// tracks how often the shown frames actually move — a handful of
        /// times a second, set by each back's own declared timing — rather
        /// than this method's own per-tick call rate.
        fn tick_back_previews(&mut self) {
            let (Some(app), Some(cache)) = (self.app.as_ref(), self.back_previews.as_mut()) else {
                return;
            };
            let presenter = app.core().presenter();
            let current: Vec<u32> = (0..presenter.back_count())
                .map(|back| presenter.back_frame(back))
                .collect();
            if current == cache.shown {
                return;
            }
            cache.shown = current;
            let epoch = self.back_frame_epoch.wrapping_add(1);
            self.set_back_frame_epoch(epoch);
        }

        /// Whether the active theme has PNG art, and therefore whether the
        /// card-scaling picker means anything for it.
        #[qslot]
        fn scaling_is_available(&self) -> bool {
            self.app
                .as_ref()
                .is_some_and(|app| app.core().theme_is_png())
        }

        /// The active theme's card scaling as a picker index: 0 original,
        /// 1 xBRZ.
        #[qslot]
        fn scaling_index(&self) -> i32 {
            match self.app.as_ref().map(|app| app.core().scaling()) {
                Some(CardScaling::Xbrz) => 1,
                Some(CardScaling::Original) | None => 0,
            }
        }

        /// Options dialog live card-scaling preview; empty on success,
        /// error text otherwise.
        #[qslot]
        fn preview_scaling(&mut self, index: i32) -> String {
            let scaling = if index == 1 {
                CardScaling::Xbrz
            } else {
                CardScaling::Original
            };
            let error = self
                .app
                .as_mut()
                .and_then(|app| app.select_scaling_live(scaling));
            if error.is_none() {
                // The board's artwork just changed: any cached preview grid
                // now describes a scaling choice that is no longer active.
                self.back_previews = None;
            }
            error.unwrap_or_default()
        }

        /// Options dialog OK: commit every edited option.
        // QML hands over the dialog's six controls in one call; a struct
        // cannot cross the QML slot boundary, so the bools stay — and slot
        // arguments arrive owned, so `scoring` is a by-value `String`.
        #[allow(clippy::fn_params_excessive_bools, clippy::needless_pass_by_value)]
        #[qslot]
        fn commit_options(
            &mut self,
            draw_three: bool,
            scoring: String,
            timed: bool,
            outline_dragging: bool,
            keep_vegas_score: bool,
            sounds: bool,
        ) {
            let scoring = match scoring.as_str() {
                "vegas" => ScoringMode::Vegas,
                "none" => ScoringMode::None,
                _ => ScoringMode::Standard,
            };
            if let Some(app) = self.app.as_mut() {
                app::report(app.core_mut().commit_options(EditedOptions {
                    draw_three,
                    scoring,
                    timed,
                    outline_dragging,
                    keep_vegas_score,
                    sounds,
                }));
            }
            self.refresh_status();
        }

        /// Options dialog Cancel: restore the previewed-away state.
        #[qslot]
        fn cancel_preview(&mut self) {
            if let Some(app) = self.app.as_mut() {
                app.cancel_preview();
            }
            // A cancel can revert the theme or scaling live (see
            // `App::cancel_preview`) without going through `preview_theme` /
            // `preview_scaling`, so the cache is dropped here too — it can no
            // longer be trusted to describe what is now active.
            self.back_previews = None;
        }

        /// Current draw mode, for the dialog.
        #[qslot]
        fn option_draw_three(&self) -> bool {
            self.with_options(|options| options.draw_mode == DrawMode::Three, true)
        }

        /// Scoring mode as `"standard"` / `"vegas"` / `"none"`.
        #[qslot]
        fn option_scoring(&self) -> String {
            String::from(self.with_options(
                |options| match options.scoring {
                    ScoringMode::Standard => "standard",
                    ScoringMode::Vegas => "vegas",
                    ScoringMode::None => "none",
                },
                "standard",
            ))
        }

        /// Whether the game is timed.
        #[qslot]
        fn option_timed(&self) -> bool {
            self.with_options(|options| options.timed, true)
        }

        /// Whether dragging shows an outline.
        #[qslot]
        fn option_outline(&self) -> bool {
            self.with_options(|options| options.outline_dragging, false)
        }

        /// Whether the Vegas bankroll persists across deals.
        #[qslot]
        fn option_keep_vegas(&self) -> bool {
            self.with_options(|options| options.keep_vegas_score, false)
        }

        /// Whether sounds are enabled (persisted; this frontend does not
        /// play them).
        #[qslot]
        fn option_sounds(&self) -> bool {
            self.with_options(|options| options.sounds, true)
        }

        /// Whether `--smoke` self-test mode is active.
        // A QML slot is necessarily an instance method, even when the
        // answer is process-global.
        #[allow(clippy::unused_self)]
        #[qslot]
        fn smoke_mode(&self) -> bool {
            crate::cli().smoke
        }

        /// Reads one value out of the current options, with a fallback for
        /// the failed-startup state.
        fn with_options<T>(&self, read: impl FnOnce(&sol_session::Options) -> T, fallback: T) -> T {
            self.app
                .as_ref()
                .map_or(fallback, |app| read(app.core().presenter().options()))
        }

        /// Reads one value out of the recorded window geometry, with a
        /// fallback for the failed-startup state or no geometry recorded
        /// yet.
        fn with_window<T>(
            &self,
            read: impl FnOnce(&sol_session::WindowGeometry) -> T,
            fallback: T,
        ) -> T {
            self.app
                .as_ref()
                .map(App::core)
                .and_then(Core::window_geometry)
                .map_or(fallback, read)
        }
    }
}
