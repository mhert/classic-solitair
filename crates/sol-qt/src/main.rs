//! `sol-qt` — the Linux frontend: Qt6/QML chrome around a wgpu-rendered
//! playfield, integrated via Qt Bridge for Rust. All chrome (menus, dialogs, status
//! bar) is QML calling the presenter's API through one bridge object;
//! this binary contains zero game logic.
//!
//! # Playfield embedding (decided)
//!
//! Two candidate approaches were probed for putting wgpu output under
//! QML chrome:
//!
//! (a) **A native child window** created from the window's
//! `raw-window-handle`. Works on X11 (`QWindow::winId` is public API and
//! wgpu accepts an xcb window id), but is not robust on Wayland: Qt's
//! public native interfaces stop at the application level
//! (`QNativeInterface::QWaylandApplication` — display/seat only); the
//! per-window `wl_surface *` that a wgpu Wayland surface needs is only
//! reachable through the private `QtWaylandClient` headers
//! (`qwaylandwindow_p.h`), which have no compatibility guarantees and
//! are not shipped by every distribution. On top of that, a child
//! `QWindow` becomes a `wl_subsurface` whose buffers both Qt and wgpu
//! would attach to (a protocol-error hazard Qt has no "foreign renderer"
//! escape hatch for), and any child window occludes in-scene QML popups
//! and overlays stacked over the playfield region (the classic airspace
//! problem).
//!
//! (b) **Offscreen wgpu, frames handed to QML as images.** The
//! playfield renders on a headless wgpu device into a persistent canvas
//! texture (the same device/readback path the renderer's golden-image
//! tests exercise on lavapipe, llvmpipe, and real hardware) and is read
//! back as RGBA bytes. Each frame is encoded as an uncompressed BMP
//! `data:` URI (`data_uri::bmp_data_uri`), published as the playfield
//! object's `frameSource` property, and shown by an ordinary QML `Image`
//! with smoothing off. No windowing-system code at all, so Wayland and
//! X11 (and a pure-software GL stack) behave identically; QML popups,
//! overlays, and dialogs compose over the playfield like over any other
//! item.
//!
//! The `data:` URI hop exists because Qt Bridge for Rust exposes no
//! painted item, `QImage`, or image provider — only properties, slots,
//! and signals. BMP rather than PNG keeps the per-frame encode to a
//! header plus a byte swizzle.
//!
//! **Decision: (b).** The cost is a per-frame GPU→CPU→GPU copy of the
//! playfield plus the URI encode/decode (a few MB at typical sizes); the
//! win is that the platform-specific failure surface is zero. True zero-copy sharing (dma-buf / external-memory
//! import into the scene graph) was rejected for the same reason (a)
//! was: it trades a bounded, portable cost for driver- and
//! compositor-specific fragility.

mod app;
mod bridge;
mod data_uri;
mod offscreen;
mod worker;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::OnceLock;

use anyhow::{Context, anyhow};
use qtbridge::QApp;
use sol_engine::Seed;

const HELP: &str = "\
classic-solitair (Qt frontend)

USAGE: sol-qt [--theme <dir-or-zip>] [--seed <0-32767>]

  --theme <path>   theme package to load (default: the \"default\" theme)
  --seed <0-32767> deal this exact game instead of a random one
  --smoke          open every dialog once and exit (self-test)

Menus and dialogs cover everything else; the current game's seed is
always visible (and copyable) in the status bar.
";

/// Parsed command-line arguments.
#[derive(Debug, Default, PartialEq, Eq)]
struct Cli {
    theme: Option<PathBuf>,
    seed: Option<Seed>,
    smoke: bool,
    help: bool,
}

impl Cli {
    fn parse(args: impl Iterator<Item = String>) -> anyhow::Result<Self> {
        let mut parsed = Self::default();
        let mut args = args.peekable();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--help" | "-h" => parsed.help = true,
                "--smoke" => parsed.smoke = true,
                "--theme" => {
                    let value = args.next().ok_or_else(|| anyhow!("--theme needs a path"))?;
                    parsed.theme = Some(PathBuf::from(value));
                }
                "--seed" => {
                    let value = args
                        .next()
                        .ok_or_else(|| anyhow!("--seed needs a number"))?;
                    let seed = value
                        .parse::<Seed>()
                        .with_context(|| format!("--seed {value} is not a game number"))?;
                    parsed.seed = Some(seed);
                }
                other => return Err(anyhow!("unknown argument {other} (try --help)")),
            }
        }
        Ok(parsed)
    }
}

/// The parsed CLI, for the playfield's construction hook (QML instantiates the
/// playfield, so constructor arguments cannot carry these).
static CLI: OnceLock<Cli> = OnceLock::new();

/// The process's parsed CLI arguments.
pub(crate) fn cli() -> &'static Cli {
    CLI.get_or_init(Cli::default)
}

/// Where `include_bytes_qml!` puts `qml/Main.qml`.
const MAIN_QML: &str = "qrc:/sol_qt/qml/Main.qml";

/// Puts all five QML files into the Qt resource system. Main.qml finds
/// the dialogs as same-directory types, and the playfield through the
/// `ClassicSolitair` module `QApp::register` creates.
// The macro's expansion builds each file's resource blob as a stack
// array; this function holds nothing but that expansion.
#[allow(clippy::large_stack_arrays)]
fn register_qml_resources() {
    qtbridge::include_bytes_qml!("qml", "sol_qt");
}

fn main() -> anyhow::Result<ExitCode> {
    let cli = Cli::parse(std::env::args().skip(1))?;
    if cli.help {
        print!("{HELP}");
        return Ok(ExitCode::SUCCESS);
    }
    let _ = CLI.set(cli);

    let mut app = QApp::new();
    register_qml_resources();
    let code = app
        .register::<bridge::qobject::Playfield>()
        .load_qml_from_file(MAIN_QML)
        .run();
    Ok(u8::try_from(code).map_or(ExitCode::FAILURE, ExitCode::from))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn args(list: &[&str]) -> anyhow::Result<Cli> {
        Cli::parse(list.iter().map(ToString::to_string))
    }

    #[test]
    fn cli_parses_theme_seed_and_help() {
        assert_eq!(args(&[]).unwrap(), Cli::default());
        let parsed = args(&["--theme", "/tmp/t", "--seed", "42"]).unwrap();
        assert_eq!(parsed.theme, Some(PathBuf::from("/tmp/t")));
        assert_eq!(parsed.seed, Some(Seed::new(42).unwrap()));
        assert!(args(&["--help"]).unwrap().help);
        assert!(args(&["-h"]).unwrap().help);
        assert!(args(&["--smoke"]).unwrap().smoke);
    }

    #[test]
    fn cli_rejects_garbage() {
        assert!(args(&["--seed"]).is_err(), "missing value");
        assert!(args(&["--seed", "x"]).is_err(), "not a number");
        assert!(args(&["--seed", "32768"]).is_err(), "beyond the last game");
        assert!(args(&["--theme"]).is_err(), "missing value");
        assert!(args(&["--frobnicate"]).is_err(), "unknown flag");
    }

    /// Builds the real `sol-qt` binary and runs it headlessly under Qt's
    /// `offscreen` platform with `args`, `data_dir` as its XDG data dir
    /// (so callers can seed and inspect what the run reads and writes),
    /// and any `env` extras.
    fn run_smoke(
        args: &[&str],
        env: &[(&str, &str)],
        data_dir: &std::path::Path,
    ) -> std::process::Output {
        // `cargo test` only compiles and runs this test's own harness
        // binary — that harness is a separate build artifact from
        // `target/debug/sol-qt`, the plain bin launched below, so a green
        // `cargo test -p sol-qt` does not by itself prove the bin was
        // rebuilt. Without an explicit build here, an edit to the QML, this
        // crate, or a dependency like `sol-session` could leave a stale
        // `sol-qt` binary in place and these tests would keep passing
        // against old code — do not "simplify" this call away. Driving a
        // real `cargo build` uses cargo's own dependency graph instead of
        // an mtime heuristic, so cross-crate staleness is covered too, and
        // it is safe to call from within a test: the build lock is free
        // once test binaries are running, and on CI (which always builds
        // before testing) this is a no-op.
        let build = std::process::Command::new(env!("CARGO"))
            .args(["build", "-p", "sol-qt", "--bin", "sol-qt"])
            .output()
            .expect("running cargo build -p sol-qt --bin sol-qt");
        assert!(
            build.status.success(),
            "cargo build -p sol-qt --bin sol-qt failed ({:?})\nstderr:\n{}",
            build.status,
            String::from_utf8_lossy(&build.stderr)
        );

        // target/debug/deps/sol_qt-<hash> → target/debug/sol-qt
        let mut binary = std::env::current_exe().expect("test binary path");
        binary.pop();
        if binary.ends_with("deps") {
            binary.pop();
        }
        binary.push("sol-qt");
        assert!(
            binary.is_file(),
            "expected the sol-qt binary at {}",
            binary.display()
        );

        let mut command = std::process::Command::new(&binary);
        command
            .args(args)
            // Offscreen platform: no display server needed (CI-safe),
            // and an isolated XDG data dir so the self-test can never
            // touch a real autosave slot.
            .env("QT_QPA_PLATFORM", "offscreen")
            .env("XDG_DATA_HOME", data_dir)
            // Qt sends its messages to the systemd journal instead of
            // stderr whenever it is built against libsystemd and the
            // process was started from a journal-backed session — which
            // is the ordinary case on a Linux desktop, and would leave
            // every scan below reading an empty stream. This pins the
            // destination so QML diagnostics are actually observable.
            .env("QT_FORCE_STDERR_LOGGING", "1");
        for (key, value) in env {
            command.env(key, value);
        }
        // Output goes to files rather than pipes so the polling wait below
        // can never deadlock on a full pipe buffer.
        let stdout_path = data_dir.join("smoke-stdout.log");
        let stderr_path = data_dir.join("smoke-stderr.log");
        command
            .stdout(std::fs::File::create(&stdout_path).expect("creating stdout log"))
            .stderr(std::fs::File::create(&stderr_path).expect("creating stderr log"));
        let mut child = command.spawn().expect("running sol-qt");

        // A QML error inside the smoke sequence's own timer handlers
        // aborts that handler before it reaches `Qt.exit`, which would
        // leave the app running forever; a hard deadline turns that into
        // a failure that shows the error instead of a hung test.
        let deadline = std::time::Instant::now() + SMOKE_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait().expect("polling sol-qt") {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "sol-qt did not exit within {SMOKE_TIMEOUT:?}\nstderr:\n{}",
                    std::fs::read_to_string(&stderr_path).unwrap_or_default()
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        std::process::Output {
            status,
            stdout: std::fs::read(&stdout_path).expect("reading stdout log"),
            stderr: std::fs::read(&stderr_path).expect("reading stderr log"),
        }
    }

    /// How long one smoke run may take before it counts as hung. The
    /// scripted sequence itself finishes in under two seconds; the rest
    /// is headroom for a cold software-rendered GPU stack on CI.
    const SMOKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

    /// Fails with the full stderr when the run shows a QML diagnostic
    /// (always "<name>.qml:<line>"), a Rust-side "sol-qt:" failure, or a
    /// QML self-check failure.
    fn assert_clean_run(output: &std::process::Output) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "smoke run failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        let qml_diagnostic = stderr.lines().find(|line| line.contains(".qml:"));
        assert_eq!(
            qml_diagnostic, None,
            "QML errors during smoke run:\n{stderr}"
        );
        // Rust-side failures (startup, render, autosave) log "sol-qt:".
        let rust_failure = stderr.lines().find(|line| line.contains("sol-qt:"));
        assert_eq!(
            rust_failure, None,
            "frontend errors during smoke run:\n{stderr}"
        );
        // The QML self-checks Main.qml runs in `--smoke` mode all report
        // under one prefix (see its `smokeFail`); console.error prints a
        // bare message, so neither scan above would catch them.
        let smoke_failure = stderr
            .lines()
            .find(|line| line.contains("smoke check failed"));
        assert_eq!(
            smoke_failure, None,
            "QML self-check failures during smoke run:\n{stderr}"
        );
    }

    /// End-to-end QML smoke test: boots the real binary under Qt's
    /// `offscreen` platform in `--smoke` mode, which instantiates the
    /// full chrome — window, menus, and all four dialogs (they load
    /// lazily, so only this exercises them) — while the wgpu → `data:`
    /// URI render loop runs, then exits. Any QML error (bad property,
    /// missing type, broken binding) surfaces as a `<file>.qml:<line>`
    /// diagnostic on stderr and fails the test.
    #[test]
    fn smoke_boots_chrome_and_dialogs_headless() {
        /// The card back the run boots on: not index 0, so that "the
        /// dialog left the choice alone" is distinguishable from "the
        /// dialog reset the choice".
        const SEEDED_BACK: usize = 1;

        let data_dir = tempfile::tempdir().expect("temp data dir");

        // Boot the run on a card back that is not the first one, through
        // the same settings document the frontend reads at startup:
        // nothing can show that opening the Options dialog leaves the
        // player's card back alone while that back is index 0, which is
        // exactly what a picker resetting its own selection would land on.
        let state_dir = data_dir.path().join("classic-solitair");
        std::fs::create_dir_all(&state_dir).expect("creating the state directory");
        let seeded = sol_session::Settings {
            back_index: SEEDED_BACK,
            ..sol_session::Settings::default()
        };
        std::fs::write(
            state_dir.join("settings.json"),
            seeded.to_bytes().expect("serializing the seeded settings"),
        )
        .expect("writing the seeded settings");

        let output = run_smoke(&["--smoke", "--seed", "1"], &[], data_dir.path());
        assert_clean_run(&output);

        // The exit contract (wired through Main.qml's smokeQuit timer
        // calling autosaveOnExit) must have written settings.json under
        // the isolated data dir, and it must parse as a settings document.
        let settings_path = data_dir
            .path()
            .join("classic-solitair")
            .join("settings.json");
        assert!(
            settings_path.is_file(),
            "expected settings written to {}",
            settings_path.display()
        );
        let bytes = std::fs::read(&settings_path).expect("reading settings.json");
        let settings = sol_session::Settings::from_bytes(&bytes).expect("parsing settings.json");

        // The seeded card back has to come back out unchanged. The smoke
        // run opens the Options dialog and cancels it, so this covers the
        // whole round trip: the dialog neither rewrote the selection on
        // the way in, nor captured a rewritten one as the point Cancel
        // returns to.
        assert_eq!(
            settings.back_index, SEEDED_BACK,
            "the card back the session booted on did not survive opening Options"
        );

        // The smoke run's resize timers (200 ms, then 400 ms) each restart
        // the QML settle timer (500 ms), landing a settled geometry well
        // before the 700 + 700 ms dialog/quit sequence exits — and the
        // quit timer records the window's live geometry itself right
        // before the exit persist, so the document carries a geometry
        // even if the settle timer never fired.
        let window = settings
            .window
            .expect("a geometry should have settled and persisted during the smoke run");
        assert!(
            window.width >= 400 && window.height >= 300,
            "persisted geometry below the clamp floor: {window:?}"
        );
    }

    /// The same run at a device pixel ratio of 2: the playfield frame
    /// must still map 1:1 onto device pixels (Main.qml's smoke checks
    /// compare the frame size against the view's physical size).
    #[test]
    fn smoke_boots_at_double_scale() {
        let data_dir = tempfile::tempdir().expect("temp data dir");
        let output = run_smoke(
            &["--smoke", "--seed", "1"],
            &[("QT_SCALE_FACTOR", "2")],
            data_dir.path(),
        );
        assert_clean_run(&output);
    }

    /// A theme that cannot load leaves the core unstarted: the window
    /// still comes up, reports the failure, and exits cleanly — with no
    /// QML errors from bindings reading an empty playfield.
    #[test]
    fn smoke_survives_startup_failure() {
        let data_dir = tempfile::tempdir().expect("temp data dir");
        let output = run_smoke(
            &["--smoke", "--theme", "/nonexistent-theme"],
            &[],
            data_dir.path(),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("sol-qt: startup failed"),
            "stderr:\n{stderr}"
        );
        assert!(
            !stderr.lines().any(|line| line.contains(".qml:")),
            "QML errors:\n{stderr}"
        );
        assert!(
            !stderr.contains("smoke check failed"),
            "smoke self-check failed:\n{stderr}"
        );
        assert!(output.status.success(), "stderr:\n{stderr}");
    }
}
