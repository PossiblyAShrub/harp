#![allow(dead_code)]

//! Reusable `kitty` + `Xvfb` + `xdotool` + `xclip` end-to-end test and demo
//! recording bench for Harp.

use std::{
    cell::Cell,
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU16, Ordering},
    thread,
    time::{Duration, Instant},
};

pub fn has_real_kitty_tools() -> bool {
    ["Xvfb", "kitty", "kitten", "xdotool", "xclip", "python3"]
        .into_iter()
        .all(|bin| {
            Command::new("sh")
                .args(["-c", &format!("command -v {bin} >/dev/null 2>&1")])
                .status()
                .is_ok_and(|s| s.success())
        })
}

pub fn has_recording_tools() -> bool {
    has_real_kitty_tools()
        && Command::new("sh")
            .args(["-c", "command -v ffmpeg >/dev/null 2>&1"])
            .status()
            .is_ok_and(|s| s.success())
}

pub fn make_temp_dir(prefix: &str) -> PathBuf {
    let mut bytes = [0u8; 6];
    getrandom::fill(&mut bytes).expect("rng");
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{hex}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    // Prevent zsh's interactive first-run wizard (`zsh-newuser-install`) in fresh $HOME.
    fs::write(dir.join(".zshrc"), "PROMPT='$ '\n").expect("write .zshrc");
    dir
}

pub fn pick_free_display() -> u16 {
    static NEXT_DISP: AtomicU16 = AtomicU16::new(110);
    let base = (std::process::id() % 200) as u16;
    for _ in 0..400 {
        let candidate = NEXT_DISP.fetch_add(1, Ordering::Relaxed) + base;
        let lock = format!("/tmp/.X{candidate}-lock");
        let sock = format!("/tmp/.X11-unix/X{candidate}");
        if !Path::new(&lock).exists() && !Path::new(&sock).exists() {
            return candidate;
        }
    }
    panic!("could not find a free X11 display number");
}

pub fn pick_free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local addr")
        .port()
}

pub type SetupDirFn = Box<dyn FnOnce(&Path) -> PathBuf>;

pub struct KittyOptions {
    pub screen_spec: String,
    pub shell: String,
    pub kitty_overrides: Vec<String>,
    /// Optional hook to populate the temporary `$HOME` before starting the Harp
    /// server and Kitty client, returning the working directory to launch in.
    pub setup_dir: Option<SetupDirFn>,
}

impl Default for KittyOptions {
    fn default() -> Self {
        Self {
            screen_spec: "1600x1000x24".to_string(),
            shell: "/bin/sh".to_string(),
            kitty_overrides: Vec::new(),
            setup_dir: None,
        }
    }
}

pub struct RealKittyHarness {
    dir: PathBuf,
    cwd: PathBuf,
    addr: String,
    display: String,
    kitty_sock: String,
    window_id: String,
    cols: u16,
    rows: u16,
    cell_w: u16,
    cell_h: u16,
    win_x: u16,
    win_y: u16,
    px_w: u16,
    px_h: u16,
    mouse_pos: Cell<(u16, u16)>,
    kitty: Child,
    server: Child,
    xvfb: Child,
    clip_owner: Option<Child>,
}

impl RealKittyHarness {
    pub fn spawn(cols: u16, rows: u16) -> Self {
        Self::spawn_with_options(cols, rows, KittyOptions::default())
    }

    pub fn spawn_with_options(cols: u16, rows: u16, mut opts: KittyOptions) -> Self {
        let dir = make_temp_dir("harp-kitty-e2e");
        let cwd = match opts.setup_dir.take() {
            Some(setup) => setup(&dir),
            None => dir.clone(),
        };

        let _ = fs::create_dir_all("/tmp/.X11-unix");
        let disp_num = pick_free_display();
        let display = format!(":{disp_num}");

        let mut xvfb = Command::new("Xvfb")
            .args([
                &display,
                "-screen",
                "0",
                &opts.screen_spec,
                "-nolisten",
                "tcp",
                "-ac",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn Xvfb");

        let xvfb_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(Some(status)) = xvfb.try_wait() {
                let mut err = String::new();
                if let Some(mut se) = xvfb.stderr.take() {
                    let _ = se.read_to_string(&mut err);
                }
                panic!("Xvfb exited early ({status}): {err}");
            }
            let ready = Command::new("xdotool")
                .arg("getmouselocation")
                .env("DISPLAY", &display)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ready {
                break;
            }
            assert!(
                Instant::now() < xvfb_deadline,
                "timed out waiting for Xvfb on {display}"
            );
            thread::sleep(Duration::from_millis(20));
        }

        // Initialize a standard X11 pointer cursor if `xsetroot` is installed.
        let _ = Command::new("xsetroot")
            .args(["-cursor_name", "left_ptr"])
            .env("DISPLAY", &display)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        // Spawn an isolated harp server for this session.
        let harp_bin = env!("CARGO_BIN_EXE_harp");
        let addr = format!("127.0.0.1:{}", pick_free_port());
        let inherited_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
        let custom_bin = dir.join("bin");
        let effective_path = if custom_bin.is_dir() {
            format!("{}:{inherited_path}", custom_bin.display())
        } else {
            inherited_path
        };

        let server = Command::new(harp_bin)
            .args(["--serve", "--bind", &addr])
            .env("HOME", &dir)
            .env("XDG_RUNTIME_DIR", &dir)
            .env("PATH", &effective_path)
            .env("SHELL", &opts.shell)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn harp server");

        for _ in 0..100 {
            if std::net::TcpStream::connect(&addr).is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        let sock_path = dir.join("kitty.sock");
        let kitty_sock = format!("unix:{}", sock_path.display());

        let mut kitty_cmd = Command::new("kitty");
        kitty_cmd.args([
            "--config",
            "NONE",
            "-o",
            "linux_display_server=x11",
            "-o",
            "allow_remote_control=yes",
            "-o",
            "window_padding_width=0",
            "-o",
            "window_margin_width=0",
            "-o",
            "remember_window_size=no",
            "-o",
            &format!("initial_window_width={cols}c"),
            "-o",
            &format!("initial_window_height={rows}c"),
        ]);
        for ov in &opts.kitty_overrides {
            kitty_cmd.args(["-o", ov]);
        }
        kitty_cmd.args([
            "--listen-on",
            &kitty_sock,
            "-e",
            harp_bin,
            "--connect",
            &addr,
        ]);

        let kitty = kitty_cmd
            .env("DISPLAY", &display)
            .env("LIBGL_ALWAYS_SOFTWARE", "1")
            .env("HOME", &dir)
            .env("XDG_RUNTIME_DIR", &dir)
            .env("PATH", &effective_path)
            .env("SHELL", &opts.shell)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn kitty");

        let deadline = Instant::now() + Duration::from_secs(10);
        while !sock_path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for kitty remote control socket"
            );
            thread::sleep(Duration::from_millis(25));
        }

        let mut window_id = String::new();
        let wid_deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < wid_deadline {
            let wid_out = Command::new("xdotool")
                .args(["search", "--class", "kitty"])
                .env("DISPLAY", &display)
                .output()
                .expect("xdotool search kitty");
            if let Some(id) = String::from_utf8_lossy(&wid_out.stdout)
                .lines()
                .map(str::trim)
                .find(|s| !s.is_empty())
            {
                window_id = id.to_string();
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            !window_id.is_empty(),
            "timed out waiting for kitty X11 window"
        );

        let _ = Command::new("xdotool")
            .args(["windowmove", &window_id, "0", "0"])
            .env("DISPLAY", &display)
            .status();

        // No `--sync`: bare Xvfb has no EWMH window manager to update `_NET_ACTIVE_WINDOW`.
        let _ = Command::new("xdotool")
            .args(["windowfocus", &window_id])
            .env("DISPLAY", &display)
            .status();

        let geom_out = Command::new("xdotool")
            .args(["getwindowgeometry", "--shell", &window_id])
            .env("DISPLAY", &display)
            .output()
            .expect("xdotool getwindowgeometry");
        let geom_str = String::from_utf8_lossy(&geom_out.stdout);
        let mut win_x: u16 = 0;
        let mut win_y: u16 = 0;
        let mut px_w: u16 = 0;
        let mut px_h: u16 = 0;
        for line in geom_str.lines() {
            if let Some(v) = line.strip_prefix("X=") {
                win_x = v.parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("Y=") {
                win_y = v.parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("WIDTH=") {
                px_w = v.parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("HEIGHT=") {
                px_h = v.parse().unwrap_or(0);
            }
        }
        let cell_w = (px_w / cols).max(1);
        let cell_h = (px_h / rows).max(1);
        let init_mouse = (px_w / 2, px_h / 2);

        let harness = Self {
            dir,
            cwd,
            addr,
            display,
            kitty_sock,
            window_id,
            cols,
            rows,
            cell_w,
            cell_h,
            win_x,
            win_y,
            px_w,
            px_h,
            mouse_pos: Cell::new(init_mouse),
            kitty,
            server,
            xvfb,
            clip_owner: None,
        };

        harness.wait_for(|s| s.contains("MANAGING"), Duration::from_secs(10));
        harness
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn display(&self) -> &str {
        &self.display
    }

    pub fn window_geometry(&self) -> (u16, u16, u16, u16) {
        (self.win_x, self.win_y, self.px_w, self.px_h)
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    pub fn cell_center_px(&self, col: u16, row: u16) -> (u16, u16) {
        assert!(
            col < self.cols && row < self.rows,
            "cell ({col}, {row}) out of bounds for {}x{}",
            self.cols,
            self.rows
        );
        (
            col * self.cell_w + self.cell_w / 2,
            row * self.cell_h + self.cell_h / 2,
        )
    }

    pub fn screen_text(&self) -> String {
        let out = Command::new("kitten")
            .args(["@", "--to", &self.kitty_sock, "get-text"])
            .env("DISPLAY", &self.display)
            .output()
            .expect("kitten @ get-text");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    pub fn screen_ansi(&self) -> String {
        let out = Command::new("kitten")
            .args(["@", "--to", &self.kitty_sock, "get-text", "--ansi"])
            .env("DISPLAY", &self.display)
            .output()
            .expect("kitten @ get-text --ansi");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    pub fn wait_for(&self, pred: impl Fn(&str) -> bool, timeout: Duration) -> String {
        let start = Instant::now();
        loop {
            let text = self.screen_text();
            if pred(&text) {
                return text;
            }
            if start.elapsed() >= timeout {
                panic!(
                    "timed out after {timeout:?} waiting for Kitty screen condition.\n--- KITTY SCREEN ---\n{text}\n--- END ---"
                );
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    /// Finds the 0-based `(col, row)` cell coordinates of `needle` on Kitty's
    /// currently rendered screen.
    pub fn find_text(&self, needle: &str) -> Option<(u16, u16)> {
        let screen = self.screen_text();
        for (row, line) in screen.lines().enumerate() {
            if let Some(byte_idx) = line.find(needle) {
                let col = line[..byte_idx].chars().count() as u16;
                return Some((col, row as u16));
            }
        }
        None
    }

    pub fn xdotool(&self, args: &[&str]) {
        let status = Command::new("xdotool")
            .args(args)
            .env("DISPLAY", &self.display)
            .status()
            .expect("run xdotool");
        assert!(status.success(), "xdotool {args:?} failed");
    }

    pub fn key(&self, keysym: &str) {
        self.xdotool(&["key", "--window", &self.window_id, keysym]);
        thread::sleep(Duration::from_millis(30));
    }

    pub fn send_text(&self, text: &str) {
        let mut child = Command::new("kitten")
            .args(["@", "--to", &self.kitty_sock, "send-text", "--stdin"])
            .env("DISPLAY", &self.display)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("kitten @ send-text --stdin");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .expect("write send-text stdin");
        let status = child.wait().expect("wait send-text");
        assert!(status.success());
    }

    pub fn type_human(&self, text: &str, per_char: Duration) {
        for ch in text.chars() {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            self.send_text(s);
            thread::sleep(per_char);
        }
    }

    pub fn has_selection_highlight(&self) -> bool {
        let ansi = self.screen_ansi();
        // Kitty formats 256-color SGR backgrounds with colons (`48:5:27`) or semicolons (`48;5;27`).
        ansi.contains("48:5:27") || ansi.contains("48;5;27")
    }

    /// Moves the X11 pointer smoothly along a cubic ease-in-out curve to `(x1, y1)`.
    pub fn move_pointer_smooth_px(&self, (x1, y1): (u16, u16), duration: Duration) {
        let (x0, y0) = self.mouse_pos.get();
        let steps = ((duration.as_millis() / 16) as u32).max(1);
        let step_sleep = duration / steps;
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let eased = if t < 0.5 {
                4.0 * t * t * t
            } else {
                1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
            };
            let x = (f64::from(x0) + (f64::from(x1) - f64::from(x0)) * eased).round() as i32;
            let y = (f64::from(y0) + (f64::from(y1) - f64::from(y0)) * eased).round() as i32;
            self.xdotool(&[
                "mousemove",
                "--window",
                &self.window_id,
                &x.max(0).to_string(),
                &y.max(0).to_string(),
            ]);
            thread::sleep(step_sleep);
        }
        self.mouse_pos.set((x1, y1));
    }

    pub fn move_mouse_smooth(&self, cell: (u16, u16), duration: Duration) {
        self.move_pointer_smooth_px(self.cell_center_px(cell.0, cell.1), duration);
    }

    pub fn mouse_click_smooth(&self, cell: (u16, u16), move_dur: Duration) {
        self.move_mouse_smooth(cell, move_dur);
        thread::sleep(Duration::from_millis(40));
        self.xdotool(&["click", "1"]);
        thread::sleep(Duration::from_millis(50));
    }

    pub fn mouse_drag_smooth(
        &self,
        from: (u16, u16),
        to: (u16, u16),
        move_dur: Duration,
        drag_dur: Duration,
        hold_before_release: Duration,
    ) {
        self.move_mouse_smooth(from, move_dur);
        thread::sleep(Duration::from_millis(60));
        self.xdotool(&["mousedown", "1"]);
        thread::sleep(Duration::from_millis(60));
        self.move_mouse_smooth(to, drag_dur);
        if !hold_before_release.is_zero() {
            thread::sleep(hold_before_release);
        }
        self.xdotool(&["mouseup", "1"]);
        thread::sleep(Duration::from_millis(60));
    }

    /// Emulates a real mouse press -> smooth drag -> release between two
    /// terminal cells using X11 pointer motion events.
    pub fn mouse_drag(&self, (c0, r0): (u16, u16), (c1, r1): (u16, u16)) {
        let (x0, y0) = self.cell_center_px(c0, r0);
        let (x1, y1) = self.cell_center_px(c1, r1);
        let steps = 5i32;

        self.xdotool(&[
            "mousemove",
            "--window",
            &self.window_id,
            &x0.to_string(),
            &y0.to_string(),
        ]);
        thread::sleep(Duration::from_millis(20));
        self.xdotool(&["mousedown", "1"]);
        thread::sleep(Duration::from_millis(25));

        for step in 1..=steps {
            let x = i32::from(x0) + (i32::from(x1) - i32::from(x0)) * step / steps;
            let y = i32::from(y0) + (i32::from(y1) - i32::from(y0)) * step / steps;
            self.xdotool(&[
                "mousemove",
                "--window",
                &self.window_id,
                &x.to_string(),
                &y.to_string(),
            ]);
            thread::sleep(Duration::from_millis(15));
        }

        self.xdotool(&["mouseup", "1"]);
        self.mouse_pos.set((x1, y1));
        thread::sleep(Duration::from_millis(40));
    }

    pub fn mouse_click(&self, (col, row): (u16, u16)) {
        let (x, y) = self.cell_center_px(col, row);
        self.xdotool(&[
            "mousemove",
            "--window",
            &self.window_id,
            &x.to_string(),
            &y.to_string(),
        ]);
        thread::sleep(Duration::from_millis(20));
        self.xdotool(&["click", "1"]);
        self.mouse_pos.set((x, y));
        thread::sleep(Duration::from_millis(40));
    }

    pub fn mouse_double_click(&self, (col, row): (u16, u16)) {
        let (x, y) = self.cell_center_px(col, row);
        self.xdotool(&[
            "mousemove",
            "--window",
            &self.window_id,
            &x.to_string(),
            &y.to_string(),
        ]);
        thread::sleep(Duration::from_millis(20));
        self.xdotool(&["click", "--repeat", "2", "--delay", "60", "1"]);
        self.mouse_pos.set((x, y));
        thread::sleep(Duration::from_millis(50));
    }

    pub fn mouse_triple_click(&self, (col, row): (u16, u16)) {
        let (x, y) = self.cell_center_px(col, row);
        self.xdotool(&[
            "mousemove",
            "--window",
            &self.window_id,
            &x.to_string(),
            &y.to_string(),
        ]);
        thread::sleep(Duration::from_millis(20));
        self.xdotool(&["click", "--repeat", "3", "--delay", "60", "1"]);
        self.mouse_pos.set((x, y));
        thread::sleep(Duration::from_millis(50));
    }

    pub fn set_clipboard(&mut self, value: &str) {
        if let Some(mut prev) = self.clip_owner.take() {
            let _ = prev.kill();
            let _ = prev.wait();
        }
        // `xclip` forks into the background to serve X11 selection requests
        // once stdin closes.
        let mut child = Command::new("xclip")
            .args(["-selection", "clipboard"])
            .env("DISPLAY", &self.display)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn xclip");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(value.as_bytes())
            .expect("write to xclip");
        let _ = child.wait();
        thread::sleep(Duration::from_millis(40));
    }

    pub fn get_clipboard(&self) -> String {
        let out = Command::new("xclip")
            .args(["-o", "-selection", "clipboard"])
            .env("DISPLAY", &self.display)
            .output()
            .expect("read xclip");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    pub fn wait_clipboard(&self, expected: &str, timeout: Duration) {
        let start = Instant::now();
        loop {
            let got = self.get_clipboard();
            if got == expected {
                return;
            }
            if start.elapsed() >= timeout {
                panic!(
                    "clipboard mismatch after {timeout:?}: expected {expected:?}, got {got:?}\n--- SCREEN ---\n{}\n--- END ---",
                    self.screen_text()
                );
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    /// Starts lossless X11 capture of the Kitty window via `ffmpeg -f x11grab`.
    pub fn start_recording(&self, fps: u16) -> KittyRecorder {
        let raw_mkv = self.dir.join("capture.mkv");
        let (win_x, win_y, px_w, px_h) = self.window_geometry();
        let w_even = (px_w / 2) * 2;
        let h_even = (px_h / 2) * 2;

        let ffmpeg = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "x11grab",
                "-draw_mouse",
                "1",
                "-framerate",
                &fps.to_string(),
                "-video_size",
                &format!("{w_even}x{h_even}"),
                "-i",
                &format!("{}+{win_x},{win_y}", self.display),
                "-c:v",
                "ffvhuff",
                raw_mkv.to_str().expect("utf8 capture path"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ffmpeg x11grab");

        // Give ffmpeg a moment to attach to the X11 server and begin grabbing frames.
        thread::sleep(Duration::from_millis(250));

        KittyRecorder {
            ffmpeg: Some(ffmpeg),
            raw_mkv,
            fps,
        }
    }
}

impl Drop for RealKittyHarness {
    fn drop(&mut self) {
        if let Some(mut c) = self.clip_owner.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = self.kitty.kill();
        let _ = self.kitty.wait();
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = self.xvfb.kill();
        let _ = self.xvfb.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub struct KittyRecorder {
    ffmpeg: Option<Child>,
    raw_mkv: PathBuf,
    fps: u16,
}

impl KittyRecorder {
    /// Stops X11 capture cleanly (`SIGINT`) and encodes a high-quality palette-optimized GIF.
    pub fn finish_gif(mut self, output_gif: &Path) {
        if let Some(mut child) = self.ffmpeg.take() {
            unsafe {
                libc::kill(child.id() as libc::pid_t, libc::SIGINT);
            }
            let status = child.wait().expect("wait for ffmpeg x11grab");
            if !status.success() {
                let mut err = String::new();
                if let Some(mut se) = child.stderr.take() {
                    let _ = se.read_to_string(&mut err);
                }
                // ffmpeg exits 255 on SIGINT in some versions even when trailer is written;
                // verify file exists and is non-empty.
                let ok_file = fs::metadata(&self.raw_mkv).is_ok_and(|m| m.len() > 1024);
                assert!(
                    ok_file,
                    "ffmpeg capture failed ({status}) and produced no valid video: {err}"
                );
            }
        }

        if let Some(parent) = output_gif.parent() {
            fs::create_dir_all(parent).expect("create output gif parent dir");
        }

        let filter = format!(
            "fps={},split[s0][s1];[s0]palettegen=max_colors=256:stats_mode=full[p];[s1][p]paletteuse=dither=bayer:bayer_scale=5:diff_mode=rectangle",
            self.fps
        );
        let out = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-i",
                self.raw_mkv.to_str().unwrap(),
                "-vf",
                &filter,
                "-loop",
                "0",
                output_gif.to_str().unwrap(),
            ])
            .output()
            .expect("run ffmpeg gif encode");
        assert!(
            out.status.success(),
            "ffmpeg gif encoding failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

impl Drop for KittyRecorder {
    fn drop(&mut self) {
        if let Some(mut child) = self.ffmpeg.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
