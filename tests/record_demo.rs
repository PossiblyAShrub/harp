//! Generates `assets/demo.gif` for the README by driving a real `kitty`
//! terminal on `Xvfb` using the E2E Kitty test bench (`tests/kitty/mod.rs`).
//!
//! Run via `./tests/record-demo.ysh` or:
//! `cargo test --release --test record_demo -- --ignored --nocapture --test-threads=1`

mod kitty;

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};

use kitty::{KittyOptions, RealKittyHarness, has_recording_tools};

fn write_executable(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create script parent dir");
    }
    fs::write(path, content).expect("write executable script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
}

fn resolve_real_nvim() -> Option<String> {
    if let Ok(out) = Command::new("sh")
        .args(["-c", "asdf which nvim 2>/dev/null"])
        .output()
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() && Path::new(&s).exists() {
            return Some(s);
        }
    }
    if let Ok(out) = Command::new("sh")
        .args(["-c", "command -v nvim 2>/dev/null"])
        .output()
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() && !s.contains(".asdf/shims") && Path::new(&s).exists() {
            return Some(s);
        }
    }
    None
}

fn setup_demo_workspace(home: &Path) -> PathBuf {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = std::env::temp_dir().join("workspace");
    let _ = fs::remove_dir_all(&workspace_root);
    let work = workspace_root.join("harp");
    fs::create_dir_all(work.join("src")).unwrap();
    fs::create_dir_all(work.join("projections")).unwrap();
    fs::create_dir_all(home.join("bin")).unwrap();
    fs::create_dir_all(home.join(".config/nvim")).unwrap();

    // Clean, colorful zsh prompt with OSC 2 window title.
    fs::write(
        home.join(".zshrc"),
        r#"setopt PROMPT_SUBST
precmd() { print -Pn "\e]2;zsh\a" }
PROMPT='%B%F{cyan}~/harp%f %F{green}❯%f%b '
"#,
    )
    .unwrap();

    // Copy real source files from this repository so Neovim displays authentic code.
    let _ = fs::copy(repo_root.join("Cargo.toml"), work.join("Cargo.toml"));
    let _ = fs::copy(
        repo_root.join("src/selection.rs"),
        work.join("src/selection.rs"),
    );

    // Minimal fast Neovim configuration matching our ANSI 16 palette.
    fs::write(
        home.join(".config/nvim/init.lua"),
        r#"vim.opt.number = true
vim.opt.wrap = false
vim.opt.signcolumn = "no"
vim.opt.termguicolors = false
vim.opt.shortmess:append("I")
vim.opt.laststatus = 2
vim.opt.scrolloff = 3
vim.opt.title = true
vim.opt.titlestring = "nvim"
vim.cmd("syntax on")
"#,
    )
    .unwrap();

    // Wrapper `nvim` binary in `$HOME/bin` so `.harp` can cleanly declare `Neovim = nvim`.
    if let Some(real_nvim) = resolve_real_nvim() {
        write_executable(
            &home.join("bin/nvim"),
            &format!(
                "#!/bin/sh\nprintf '\\033]2;nvim\\007'\nexec '{}' --clean -u \"$HOME/.config/nvim/init.lua\" +18 src/selection.rs \"$@\"\n",
                real_nvim
            ),
        );
    } else {
        write_executable(
            &home.join("bin/nvim"),
            r#"#!/usr/bin/env python3
import sys, time
sys.stdout.write("\x1b]2;nvim\x07\x1b[?1049h\x1b[2J\x1b[H")
with open("src/selection.rs") as f:
    for idx, line in enumerate(f.readlines()[:28], 1):
        sys.stdout.write(f"\x1b[38;5;242m{idx:3d} \x1b[0m{line.rstrip()}\r\n")
sys.stdout.flush()
while True:
    time.sleep(1)
"#,
        );
    }

    // `.harp` workspace launcher configuration.
    fs::write(
        work.join(".harp"),
        "# Workspace projections\nNeovim = nvim\nCargo Test = ./projections/test.ysh\nlazygit = lazygit\nZSH = zsh\n",
    )
    .unwrap();

    // Fast, realistic `projections/test.ysh` projection with interactive `[r]` rerun.
    write_executable(
        &work.join("projections/test.ysh"),
        r#"#!/usr/bin/env python3
import sys, tty, termios, time

sys.stdout.write("\x1b]2;Cargo Test\x07")
sys.stdout.flush()

TESTS = [
    "clipboard::osc5522_chunked_write",
    "drag::tear_tab_into_vertical_split",
    "keybinds::chord_enters_group",
    "selection::smart_line_bounds",
    "selection::mouse_capture_passthrough",
    "switcher::rename_and_resume_scope",
]

def run_suite():
    sys.stdout.write("\x1b[2J\x1b[H")
    sys.stdout.write("\x1b[1;32m   Compiling\x1b[0m harp v0.1.0 (~/harp)\r\n")
    sys.stdout.flush()
    time.sleep(0.12)
    sys.stdout.write("\x1b[1;32m    Finished\x1b[0m `test` profile [unoptimized] in 0.21s\r\n")
    sys.stdout.write("\x1b[1;32m     Running\x1b[0m unittests src/main.rs\r\n\r\n")
    sys.stdout.write(f"running {len(TESTS)} tests\r\n")
    sys.stdout.flush()
    for name in TESTS:
        time.sleep(0.03)
        sys.stdout.write(f"test {name} ... \x1b[32mok\x1b[0m\r\n")
        sys.stdout.flush()
    sys.stdout.write(f"\r\ntest result: \x1b[32mok\x1b[0m. {len(TESTS)} passed; 0 failed; finished in 0.18s\r\n\r\n")
    sys.stdout.write("\x1b[90m[r] rerun tests | [e] exit\x1b[0m\r\n")
    sys.stdout.flush()

fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
tty.setraw(fd)
try:
    run_suite()
    while True:
        ch = sys.stdin.read(1)
        if not ch or ch == "e":
            break
        if ch == "r":
            run_suite()
finally:
    termios.tcsetattr(fd, termios.TCSADRAIN, old)
"#,
    );

    // Fast `cargo` shim in `$HOME/bin` so running a pasted test filter in zsh is instant.
    write_executable(
        &home.join("bin/cargo"),
        r#"#!/usr/bin/env python3
import sys, time
args = sys.argv[1:]
filt = args[1] if len(args) > 1 else "all"
print(f"\x1b[1;32m    Finished\x1b[0m `test` profile [unoptimized] in 0.08s")
print(f"\x1b[1;32m     Running\x1b[0m unittests src/main.rs\n")
time.sleep(0.10)
print("running 1 test")
print(f"test {filt} ... \x1b[32mok\x1b[0m\n")
print("test result: \x1b[32mok\x1b[0m. 1 passed; 0 failed; 0 ignored; finished in 0.02s")
"#,
    );

    work
}

#[test]
#[ignore = "generates assets/demo.gif using Xvfb + kitty + ffmpeg (run ./tests/record-demo.ysh)"]
fn record_readme_demo() {
    assert!(
        has_recording_tools(),
        "record_readme_demo requires Xvfb, kitty, kitten, xdotool, xclip, python3, and ffmpeg"
    );

    let opts = KittyOptions {
        screen_spec: "1920x1200x24".to_string(),
        shell: "/usr/bin/zsh".to_string(),
        kitty_overrides: vec![
            "font_family=Hack Nerd Font Mono".to_string(),
            "font_size=13.5".to_string(),
            "cursor_blink_interval=0".to_string(),
            "background=#1a1b26".to_string(),
            "foreground=#c0caf5".to_string(),
            "selection_background=#283457".to_string(),
            "selection_foreground=#c0caf5".to_string(),
            "color0=#15161e".to_string(),
            "color1=#f7768e".to_string(),
            "color2=#9ece6a".to_string(),
            "color3=#e0af68".to_string(),
            "color4=#7aa2f7".to_string(),
            "color5=#bb9af7".to_string(),
            "color6=#7dcfff".to_string(),
            "color7=#a9b1d6".to_string(),
            "color8=#636da6".to_string(),
            "color9=#f7768e".to_string(),
            "color10=#9ece6a".to_string(),
            "color11=#e0af68".to_string(),
            "color12=#7aa2f7".to_string(),
            "color13=#bb9af7".to_string(),
            "color14=#7dcfff".to_string(),
            "color15=#eef2ff".to_string(),
        ],
        setup_dir: Some(Box::new(setup_demo_workspace)),
    };

    let h = RealKittyHarness::spawn_with_options(112, 30, opts);
    h.wait_for(|s| s.contains("~/harp"), Duration::from_secs(6));
    // Park mouse pointer calmly inside the left pane before capture begins.
    h.move_mouse_smooth((22, 8), Duration::from_millis(50));
    thread::sleep(Duration::from_millis(200));

    let recorder = h.start_recording(25);
    thread::sleep(Duration::from_millis(750));

    // 1. Rename current scope via which-key chord (`s` -> `r` -> `harp-dev`).
    h.key("s");
    h.wait_for(|s| s.contains("scope"), Duration::from_secs(3));
    thread::sleep(Duration::from_millis(450));
    h.key("r");
    h.wait_for(|s| s.contains("Rename Scope"), Duration::from_secs(3));
    thread::sleep(Duration::from_millis(300));
    for _ in 0..10 {
        h.key("BackSpace");
    }
    h.type_human("harp-dev", Duration::from_millis(45));
    thread::sleep(Duration::from_millis(250));
    h.key("Return");
    h.wait_for(
        |s| s.contains("harp-dev") && !s.contains("Rename Scope"),
        Duration::from_secs(3),
    );
    thread::sleep(Duration::from_millis(550));

    // 2. Launch Neovim in a right split via the `.harp` projection picker (`p` -> `n` -> `Right`).
    h.key("p");
    h.wait_for(|s| s.contains("projection"), Duration::from_secs(3));
    thread::sleep(Duration::from_millis(450));
    h.key("n");
    thread::sleep(Duration::from_millis(250));
    h.key("Right");
    h.wait_for(|s| s.contains("New Scope (Right)"), Duration::from_secs(3));
    thread::sleep(Duration::from_millis(550));
    h.key("Return");
    h.wait_for(|s| s.contains("nvim"), Duration::from_secs(6));
    thread::sleep(Duration::from_millis(700));

    // 3. Add a second tab (`Cargo Test`) via `t` -> `p` (`New Tab` picker).
    h.key("t");
    h.wait_for(|s| s.contains("tab"), Duration::from_secs(3));
    thread::sleep(Duration::from_millis(400));
    h.key("p");
    h.wait_for(|s| s.contains("New Tab"), Duration::from_secs(3));
    thread::sleep(Duration::from_millis(350));
    h.key("Down");
    thread::sleep(Duration::from_millis(450));
    h.key("Return");
    h.wait_for(
        |s| s.contains("selection::smart_line_bounds") && s.contains("[r] rerun tests"),
        Duration::from_secs(6),
    );
    thread::sleep(Duration::from_millis(700));

    // 4. Drag the `Cargo Test` tab down to tear it off into a bottom-right vertical split!
    let (tab_col, tab_row) = h
        .find_text("Cargo Test")
        .expect("locate Cargo Test tab on top border");
    assert_eq!(tab_row, 0, "expected Cargo Test tab on top border row 0");
    h.mouse_drag_smooth(
        (tab_col + 4, 0),
        (84, 22),
        Duration::from_millis(450),
        Duration::from_millis(550),
        Duration::from_millis(750),
    );
    thread::sleep(Duration::from_millis(700));

    // 5. Mouse-select `selection::smart_line_bounds` in `Cargo Test`, copy (`y`),
    //    and paste (`v`) into the left `zsh` pane to run that single test!
    let target_token = "selection::smart_line_bounds";
    let (tok_col, tok_row) = h
        .find_text(target_token)
        .expect("locate selection::smart_line_bounds in Cargo Test pane");
    let end_col = tok_col + (target_token.chars().count() as u16) - 1;
    h.mouse_drag_smooth(
        (tok_col, tok_row),
        (end_col, tok_row),
        Duration::from_millis(380),
        Duration::from_millis(480),
        Duration::from_millis(250),
    );
    assert!(
        h.has_selection_highlight(),
        "expected smart mouse selection highlight in Cargo Test pane"
    );
    thread::sleep(Duration::from_millis(550));
    h.key("y");
    h.wait_clipboard(target_token, Duration::from_secs(5));
    thread::sleep(Duration::from_millis(300));

    // Click left `zsh` pane, enter Interacting mode, type `cargo test `, paste (`v`), run!
    h.mouse_click_smooth((18, 6), Duration::from_millis(380));
    thread::sleep(Duration::from_millis(150));
    h.key("Return");
    h.wait_for(|s| s.contains("INTERACTING"), Duration::from_secs(3));
    thread::sleep(Duration::from_millis(200));
    h.type_human("cargo test ", Duration::from_millis(42));
    thread::sleep(Duration::from_millis(150));
    h.key("ctrl+space");
    h.wait_for(|s| s.contains("MANAGING"), Duration::from_secs(3));
    thread::sleep(Duration::from_millis(200));
    h.key("v");
    h.wait_for(
        |s| s.contains("cargo test selection::smart_line_bounds"),
        Duration::from_secs(4),
    );
    thread::sleep(Duration::from_millis(350));
    h.key("Return");
    h.wait_for(|s| s.contains("INTERACTING"), Duration::from_secs(3));
    h.key("Return");
    h.wait_for(|s| s.contains("1 passed; 0 failed"), Duration::from_secs(4));
    thread::sleep(Duration::from_millis(750));

    // 6. Open Scope Switcher (`s` -> `s`), create a second scope, and switch right back
    //    to `#1 harp-dev (3 panes)` to showcase persistent multi-scope sessions.
    h.key("ctrl+space");
    h.wait_for(|s| s.contains("MANAGING"), Duration::from_secs(3));
    thread::sleep(Duration::from_millis(250));
    h.key("s");
    thread::sleep(Duration::from_millis(350));
    h.key("s");
    h.wait_for(
        |s| s.contains("Switch Scope") && s.contains("harp-dev (3 panes)"),
        Duration::from_secs(3),
    );
    thread::sleep(Duration::from_millis(650));
    h.key("Down");
    thread::sleep(Duration::from_millis(400));
    h.key("Return");
    h.wait_for(
        |s| !s.contains("Switch Scope") && !s.contains("harp-dev"),
        Duration::from_secs(5),
    );
    thread::sleep(Duration::from_millis(550));

    h.key("s");
    thread::sleep(Duration::from_millis(250));
    h.key("s");
    h.wait_for(
        |s| s.contains("Switch Scope") && s.contains("#2 harp"),
        Duration::from_secs(3),
    );
    thread::sleep(Duration::from_millis(350));
    h.key("Up");
    thread::sleep(Duration::from_millis(600));
    h.key("Return");
    h.wait_for(
        |s| s.contains("harp-dev") && s.contains("1 passed; 0 failed"),
        Duration::from_secs(5),
    );
    thread::sleep(Duration::from_millis(1500));

    let out_gif = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/demo.gif");
    recorder.finish_gif(&out_gif);
    drop(h);
    let _ = fs::remove_dir_all(std::env::temp_dir().join("workspace"));
    let size_kb = fs::metadata(&out_gif).expect("demo.gif metadata").len() / 1024;
    eprintln!("Recorded {} ({} KB)", out_gif.display(), size_kb);
}
