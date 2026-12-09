//! End-to-end tests driving a real `kitty` terminal emulator over an isolated
//! `Xvfb` X11 display with `xdotool` mouse movements/drags/clicks and `xclip`
//! system clipboard verification, plus a raw-PTY fallback test for terminals
//! without Kitty `OSC 5522` support.

mod kitty;

use std::{
    fs,
    io::{Read, Write},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use kitty::{RealKittyHarness, has_real_kitty_tools, make_temp_dir, pick_free_port};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use tui_term::vt100;

#[test]
fn real_kitty_selection_across_modes_and_mouse_capturing_apps() {
    if !has_real_kitty_tools() {
        eprintln!("skipping real_kitty test: Xvfb/kitty/xdotool/xclip not found");
        return;
    }

    let mut h = RealKittyHarness::spawn(100, 30);

    // Write a small TUI script that enters the alternate screen AND enables SGR
    // button-motion mouse capture (`?1002h` + `?1006h`), reporting any mouse
    // events it receives and exiting cleanly on `q`.
    let mouse_app = h.dir().join("mouse_app.py");
    fs::write(
        &mouse_app,
        r#"import os, sys, tty, termios, select

fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
tty.setraw(fd)
try:
    sys.stdout.write("\x1b[?1049h\x1b[2J\x1b[H\x1b[?1002h\x1b[?1006h")
    sys.stdout.write("CAPTURED_PANE_TARGET_WORD\r\n")
    sys.stdout.write("WAITING_FOR_INPUT\r\n")
    sys.stdout.flush()
    buf = b""
    mouse_hits = 0
    while True:
        r, _, _ = select.select([fd], [], [], 0.2)
        if not r:
            continue
        chunk = os.read(fd, 256)
        if not chunk:
            break
        if b"q" in chunk:
            break
        buf += chunk
        if b"\x1b[<" in buf:
            mouse_hits += 1
            sys.stdout.write(f"\x1b[3;1HMOUSE_FORWARDED_OK_{mouse_hits}\r\n")
            sys.stdout.flush()
            buf = b""
finally:
    sys.stdout.write("\x1b[?1002l\x1b[?1006l\x1b[?1049l")
    sys.stdout.flush()
    termios.tcsetattr(fd, termios.TCSADRAIN, old)
"#,
    )
    .unwrap();

    // 1. Enter Interacting mode in left pane and print a selectable line.
    h.key("Return");
    h.wait_for(|s| s.contains("INTERACTING"), Duration::from_secs(5));
    h.send_text("printf 'PLAIN_LEFT_%s\\n' 'SELECTABLE'\r");
    h.wait_for(
        |s| s.contains("PLAIN_LEFT_SELECTABLE"),
        Duration::from_secs(5),
    );

    // 2. Switch to Managing mode (`Ctrl+Space`), split right (`Ctrl+Right`),
    //    enter Interacting mode, and launch the mouse-capturing app in right pane.
    h.key("ctrl+space");
    h.wait_for(|s| s.contains("MANAGING"), Duration::from_secs(5));
    h.key("ctrl+Right");
    thread::sleep(Duration::from_millis(250));
    h.key("Return");
    h.wait_for(|s| s.contains("INTERACTING"), Duration::from_secs(5));
    h.send_text(&format!("python3 {}\r", mouse_app.display()));
    h.wait_for(
        |s| s.contains("CAPTURED_PANE_TARGET_WORD"),
        Duration::from_secs(5),
    );

    // 3. In INTERACTING mode, dragging on the mouse-capturing right pane MUST
    //    forward mouse events to the app rather than starting a selection.
    h.set_clipboard("SENTINEL_UNCHANGED");
    let (cap_col, cap_row) = h
        .find_text("CAPTURED_PANE_TARGET_WORD")
        .expect("find CAPTURED_PANE_TARGET_WORD");
    h.mouse_drag((cap_col, cap_row), (cap_col + 12, cap_row));
    h.wait_for(
        |s| s.contains("MOUSE_FORWARDED_OK_"),
        Duration::from_secs(5),
    );
    assert!(
        !h.has_selection_highlight(),
        "Interacting mode must not highlight when app captures mouse"
    );

    // 4. Switch to MANAGING mode: dragging on the SAME mouse-capturing right
    //    pane MUST now select text without forwarding mouse events, and `y`
    //    copies it via Kitty's OSC 5522 clipboard protocol!
    h.key("ctrl+space");
    h.wait_for(|s| s.contains("MANAGING"), Duration::from_secs(5));
    let (cap_col, cap_row) = h
        .find_text("CAPTURED_PANE_TARGET_WORD")
        .expect("find CAPTURED_PANE_TARGET_WORD in managing mode");
    // Select "CAPTURED_PANE" (13 chars: cap_col ..= cap_col + 12).
    h.mouse_drag((cap_col, cap_row), (cap_col + 12, cap_row));
    assert!(
        h.has_selection_highlight(),
        "Managing mode drag must render selection highlight; ansi:\n{}",
        h.screen_ansi()
    );
    h.key("y");
    h.wait_clipboard("CAPTURED_PANE", Duration::from_secs(5));
    thread::sleep(Duration::from_millis(60));
    assert!(
        !h.has_selection_highlight(),
        "Copying must clear the selection highlight by default"
    );

    // 5. Select again on the mouse-capturing right pane in MANAGING mode, then
    //    switch to INTERACTING mode (`Return`): because the right pane's app
    //    takes over mouse inputs in Interacting mode, the selection must clear!
    h.mouse_drag((cap_col, cap_row), (cap_col + 12, cap_row));
    assert!(h.has_selection_highlight());
    h.key("Return");
    h.wait_for(|s| s.contains("INTERACTING"), Duration::from_secs(5));
    assert!(
        !h.has_selection_highlight(),
        "Selection must clear when returning to Interacting mode on a mouse-capturing pane"
    );

    // 6. Still in INTERACTING mode, drag-select in the LEFT pane (which is NOT
    //    capturing mouse events), verify it stays highlighted when switching to
    //    MANAGING mode, and clears once copied with `y`.
    let (left_col, left_row) = h
        .find_text("PLAIN_LEFT_SELECTABLE")
        .expect("find PLAIN_LEFT_SELECTABLE");
    // Select "PLAIN_LEFT" (10 chars: left_col ..= left_col + 9).
    h.mouse_drag((left_col, left_row), (left_col + 9, left_row));
    assert!(h.has_selection_highlight());
    h.key("ctrl+space");
    h.wait_for(|s| s.contains("MANAGING"), Duration::from_secs(5));
    assert!(
        h.has_selection_highlight(),
        "Uncopied selection on a non-capturing pane persists into Managing mode"
    );
    h.key("y");
    h.wait_clipboard("PLAIN_LEFT", Duration::from_secs(5));
    thread::sleep(Duration::from_millis(60));
    assert!(!h.has_selection_highlight());

    // 7. Focus the right pane (`Right`), enter INTERACTING, quit `mouse_app.py`
    //    (`q`), verify dragging in INTERACTING mode works once mouse capture is
    //    off, AND verify launching `mouse_app.py` again immediately clears an
    //    active selection when the app takes over mouse inputs!
    h.key("Right");
    thread::sleep(Duration::from_millis(100));
    h.key("Return");
    h.wait_for(|s| s.contains("INTERACTING"), Duration::from_secs(5));
    h.send_text("q");
    thread::sleep(Duration::from_millis(200));
    h.send_text("printf 'POST_EXIT_%s\\n' 'SELECT_OK'\r");
    h.wait_for(
        |s| s.contains("POST_EXIT_SELECT_OK"),
        Duration::from_secs(5),
    );

    let (post_col, post_row) = h
        .find_text("POST_EXIT_SELECT_OK")
        .expect("find POST_EXIT_SELECT_OK");
    // Select "POST_EXIT" (9 chars: post_col ..= post_col + 8).
    h.mouse_drag((post_col, post_row), (post_col + 8, post_row));
    assert!(h.has_selection_highlight());

    // Launch `mouse_app.py` while selection is still active: as soon as the app
    // enables mouse capture, Harp must clear the selection automatically.
    h.send_text(&format!("python3 {}\r", mouse_app.display()));
    h.wait_for(
        |s| s.contains("CAPTURED_PANE_TARGET_WORD"),
        Duration::from_secs(5),
    );
    assert!(
        !h.has_selection_highlight(),
        "Selection must clear when an app enables mouse capture"
    );
}

#[test]
fn real_kitty_double_click_word_and_keyboard_copy_mode() {
    if !has_real_kitty_tools() {
        eprintln!("skipping real_kitty test: Xvfb/kitty/xdotool/xclip not found");
        return;
    }

    let mut h = RealKittyHarness::spawn(90, 26);
    h.key("Return");
    h.wait_for(|s| s.contains("INTERACTING"), Duration::from_secs(5));

    h.send_text("printf 'first_word %s final_word\\n' 'middle_target_word'\r");
    h.wait_for(
        |s| s.contains("first_word middle_target_word final_word"),
        Duration::from_secs(5),
    );

    // Locate the rendered output line (`first_word middle_target_word final_word`)
    // rather than the echoed `$ printf ...` command line above it.
    let (line_col, row) = h
        .find_text("first_word middle_target_word")
        .expect("find output line");
    let mid_col = line_col + "first_word ".len() as u16 + 4;
    h.mouse_double_click((mid_col, row));
    h.key("ctrl+space");
    h.wait_for(|s| s.contains("MANAGING"), Duration::from_secs(5));
    h.key("y");
    h.wait_clipboard("middle_target_word", Duration::from_secs(5));

    // Clear mouse selection with Esc, then enter Keyboard Copy Mode (`c`),
    // seed/navigate to `first_word` on that row, select it with Space + `e`,
    // and copy with Enter!
    h.set_clipboard("CLEARED");
    h.key("Escape");
    thread::sleep(Duration::from_millis(60));
    assert!(
        !h.has_selection_highlight(),
        "Esc in Managing mode should clear active mouse selection"
    );

    h.key("c");
    h.wait_for(|s| s.contains("COPY"), Duration::from_secs(5));

    // Move up onto the line containing `first_word middle_target_word final_word`:
    // press `0` (start of line), then `k` until cursor lands on `first_word` row,
    // or jump `g` and step down to the output row!
    h.key("g");
    // Step down until we reach the output row (`row` inside pane content is `row - 1`).
    let content_row = row.saturating_sub(1);
    for _ in 0..content_row {
        h.key("j");
    }
    h.key("0");
    h.key("space");
    h.key("e");
    h.key("Return");

    h.wait_for(|s| s.contains("MANAGING"), Duration::from_secs(5));
    h.wait_clipboard("first_word", Duration::from_secs(5));
}

#[test]
fn real_kitty_passes_through_child_osc52_and_kitten_clipboard() {
    if !has_real_kitty_tools() {
        eprintln!("skipping real_kitty test: Xvfb/kitty/xdotool/xclip not found");
        return;
    }

    let mut h = RealKittyHarness::spawn(90, 26);
    h.key("Return");
    h.wait_for(|s| s.contains("INTERACTING"), Duration::from_secs(5));

    // 1. User's exact SSH script pattern: `printf '\033]52;c;%s\a' "$(base64 -w0)"`
    h.set_clipboard("BEFORE_OSC52");
    h.send_text(
        "printf 'ssh-script-osc52-works' | base64 -w0 | xargs -I{} printf '\\033]52;c;%s\\a' '{}'\r",
    );
    h.wait_clipboard("ssh-script-osc52-works", Duration::from_secs(5));

    // 2. Multi-kilobyte OSC 52 payload (> old 64-byte OSC buffer limit).
    let large_payload = "harp-large-osc52-".repeat(300);
    let large_file = h.dir().join("large.txt");
    fs::write(&large_file, &large_payload).unwrap();
    h.send_text(&format!(
        "printf '\\033]52;c;%s\\a' \"$(base64 -w0 < {})\"\r",
        large_file.display()
    ));
    h.wait_clipboard(&large_payload, Duration::from_secs(5));

    // 3. Kitty's native `kitten clipboard <file>` (uses multi-packet OSC 5522 + waits for DONE).
    let kfile = h.dir().join("kitten_clip.txt");
    fs::write(&kfile, "kitten-osc5522-passthrough-ok").unwrap();
    h.send_text(&format!(
        "kitten clipboard {} && printf 'KITTEN_5522_%s\\n' 'EXIT_0'\r",
        kfile.display()
    ));
    h.wait_for(|s| s.contains("KITTEN_5522_EXIT_0"), Duration::from_secs(5));
    h.wait_clipboard("kitten-osc5522-passthrough-ok", Duration::from_secs(5));
}

#[test]
fn real_kitty_vertical_split_multiline_and_triple_click() {
    if !has_real_kitty_tools() {
        eprintln!("skipping real_kitty test: Xvfb/kitty/xdotool/xclip not found");
        return;
    }

    let h = RealKittyHarness::spawn(90, 30);

    // Split vertically (`Ctrl+Down`) while in Managing mode, then print lines
    // in the bottom pane (where Managing mode's multi-row which-key bar shifts
    // vertical split geometry compared to Interacting mode).
    h.key("ctrl+Down");
    thread::sleep(Duration::from_millis(250));
    h.key("Return");
    h.wait_for(|s| s.contains("INTERACTING"), Duration::from_secs(5));

    h.send_text("printf '    indented_%s\\n\\n    second_%s\\n' 'line_one' 'line_two'\r");
    h.wait_for(
        |s| s.contains("indented_line_one") && s.contains("second_line_two"),
        Duration::from_secs(5),
    );

    // 1. Switch to MANAGING mode (multi-row status bar visible!) and drag-select
    //    across BOTH indented lines + the blank middle line, dragging well past
    //    the end of the text. Verify ONLY the text itself is highlighted (neither
    //    the blank middle line nor trailing spaces after `indented_line_one`).
    h.key("ctrl+space");
    h.wait_for(|s| s.contains("MANAGING"), Duration::from_secs(5));

    let (l1_col, l1_row) = h
        .find_text("indented_line_one")
        .expect("find indented_line_one");
    let (_l2_col, l2_row) = h
        .find_text("second_line_two")
        .expect("find second_line_two");
    let pane_left_content_col = l1_col.saturating_sub(4);

    h.mouse_drag((pane_left_content_col, l1_row), (75, l2_row));
    let ansi_lines: Vec<String> = h.screen_ansi().lines().map(str::to_string).collect();
    let line1_ansi = &ansi_lines[usize::from(l1_row)];
    let blank_mid_ansi = &ansi_lines[usize::from(l1_row + 1)];
    assert!(
        line1_ansi.contains("48:5:27") || line1_ansi.contains("48;5;27"),
        "text row should highlight underlying text: {line1_ansi:?}"
    );
    // Reset (`49m` or `0m`) must appear immediately after `indented_line_one` before trailing spaces.
    let after_word = line1_ansi
        .split("indented_line_one")
        .nth(1)
        .expect("after indented_line_one");
    assert!(
        after_word.starts_with("\x1b["),
        "highlight must end right after `indented_line_one`, not span trailing spaces: {after_word:?}"
    );
    assert!(
        !blank_mid_ansi.contains("48:5:27") && !blank_mid_ansi.contains("48;5;27"),
        "blank line between paragraphs must not be highlighted: {blank_mid_ansi:?}"
    );

    h.key("y");
    h.wait_clipboard(
        "    indented_line_one\n\n    second_line_two",
        Duration::from_secs(5),
    );
    thread::sleep(Duration::from_millis(60));
    assert!(
        !h.has_selection_highlight(),
        "copying must clear the highlight"
    );

    // 2. Single-clicking the top pane in Interacting mode clears the highlight
    //    and focuses the top pane WITHOUT creating a phantom 1-cell selection.
    h.key("Return");
    h.wait_for(|s| s.contains("INTERACTING"), Duration::from_secs(5));
    h.mouse_click((5, 2));
    assert!(
        !h.has_selection_highlight(),
        "plain single click must clear selection without leaving a 1-cell highlight"
    );
    // Verify top pane received focus by typing into it!
    h.send_text("printf 'TOP_FOCUS_%s\\n' 'CONFIRMED'\r");
    h.wait_for(
        |s| s.contains("TOP_FOCUS_CONFIRMED"),
        Duration::from_secs(5),
    );

    // 3. Triple-clicking `indented_line_one` selects the entire line.
    let (l1_col, l1_row) = h
        .find_text("indented_line_one")
        .expect("find indented_line_one after focus switch");
    h.mouse_triple_click((l1_col + 2, l1_row));
    h.key("ctrl+space");
    h.wait_for(|s| s.contains("MANAGING"), Duration::from_secs(5));
    h.key("y");
    h.wait_clipboard("    indented_line_one", Duration::from_secs(5));
}

#[test]
fn pty_fallback_uses_osc52_when_terminal_lacks_kitty_5522() {
    let dir = make_temp_dir("harp-osc52-fallback");
    let harp_bin = env!("CARGO_BIN_EXE_harp");
    let addr = format!("127.0.0.1:{}", pick_free_port());

    let mut server = Command::new(harp_bin)
        .args(["--serve", "--bind", &addr])
        .env("HOME", &dir)
        .env("XDG_RUNTIME_DIR", &dir)
        .env("SHELL", "/bin/sh")
        .current_dir(&dir)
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

    let cols = 80u16;
    let rows = 24u16;
    let pty = native_pty_system()
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("openpty");

    let mut cmd = CommandBuilder::new(harp_bin);
    cmd.args(["--connect", &addr]);
    cmd.env("HOME", &dir);
    cmd.env("XDG_RUNTIME_DIR", &dir);
    cmd.env("TERM", "xterm-256color");
    cmd.env("SHELL", "/bin/sh");
    cmd.cwd(&dir);

    let mut child = pty.slave.spawn_command(cmd).expect("spawn harp in pty");
    drop(pty.slave);

    let mut reader = pty.master.try_clone_reader().expect("pty reader");
    let writer = pty.master.take_writer().expect("pty writer");
    let shared_writer = Arc::new(Mutex::new(writer));
    let parser = Arc::new(Mutex::new(vt100::Parser::new(rows, cols, 0)));
    let raw_out = Arc::new(Mutex::new(Vec::<u8>::new()));

    let parser_bg = Arc::clone(&parser);
    let raw_bg = Arc::clone(&raw_out);
    let writer_bg = Arc::clone(&shared_writer);
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            // Answer startup DA1 (`\x1b[c`) as a plain VT100 WITHOUT Kitty 5522.
            if chunk.windows(3).any(|w| w == b"\x1b[c")
                && let Ok(mut w) = writer_bg.lock()
            {
                let _ = w.write_all(b"\x1b[?1;2c");
                let _ = w.flush();
            }
            raw_bg.lock().unwrap().extend_from_slice(chunk);
            parser_bg.lock().unwrap().process(chunk);
        }
    });

    let wait_screen = |pred: &dyn Fn(&str) -> bool| {
        let start = Instant::now();
        loop {
            let text = parser.lock().unwrap().screen().contents();
            if pred(&text) {
                return text;
            }
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "timed out waiting in fallback PTY test; screen:\n{text}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    };

    wait_screen(&|s| s.contains("MANAGING"));

    let send = |bytes: &[u8]| {
        let mut w = shared_writer.lock().unwrap();
        w.write_all(bytes).unwrap();
        w.flush().unwrap();
    };

    // Enter Interacting mode and print a known token.
    send(b"\r");
    wait_screen(&|s| s.contains("INTERACTING"));
    send(b"printf 'FALLBACK_%s\\n' 'OSC52_TOKEN'\r");
    let screen = wait_screen(&|s| s.contains("FALLBACK_OSC52_TOKEN"));

    // Find 1-based SGR coordinates of `FALLBACK_OSC52` on the rendered screen.
    let (col0, row0) = screen
        .lines()
        .enumerate()
        .find_map(|(r, line)| {
            line.find("FALLBACK_OSC52")
                .map(|idx| (line[..idx].chars().count() as u16, r as u16))
        })
        .expect("locate FALLBACK_OSC52_TOKEN on screen");

    raw_out.lock().unwrap().clear();

    // Drag from (col0, row0) to (col0 + 13, row0) ("FALLBACK_OSC52", 14 chars) using SGR mouse.
    let x0 = col0 + 1;
    let x1 = col0 + 14;
    let y = row0 + 1;
    send(format!("\x1b[<0;{x0};{y}M\x1b[<32;{x1};{y}M\x1b[<0;{x1};{y}m").as_bytes());
    thread::sleep(Duration::from_millis(80));

    // Switch to Managing mode (`Ctrl+Space` = 0x00) and press `y`.
    send(b"\x00");
    wait_screen(&|s| s.contains("MANAGING"));
    send(b"y");

    let expected_osc52 = format!("\x1b]52;c;{}\x07", BASE64.encode(b"FALLBACK_OSC52"));
    let start = Instant::now();
    loop {
        let bytes = raw_out.lock().unwrap().clone();
        if bytes
            .windows(expected_osc52.len())
            .any(|w| w == expected_osc52.as_bytes())
        {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "expected OSC 52 fallback sequence {expected_osc52:?} in output"
        );
        thread::sleep(Duration::from_millis(20));
    }

    let _ = child.kill();
    let _ = child.wait();
    let _ = server.kill();
    let _ = server.wait();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn real_kitty_cbt_backward_tab_renders_tui_updates() {
    if !has_real_kitty_tools() {
        eprintln!("skipping real_kitty test: Xvfb/kitty/xdotool/xclip not found");
        return;
    }

    let h = RealKittyHarness::spawn(100, 30);

    // Write a small TUI script that reproduces the CSI Z (CBT) + synchronized
    // update cursor-positioning pattern used by modern TUI apps (e.g. `agy`).
    let tui_app = h.dir().join("cbt_tui.py");
    fs::write(
        &tui_app,
        r#"import sys, time

# 1. Print "user@example.com" at cols 14..30, move down 6 rows to col 33,
#    then CSI Z (CBT 1) back to col 32 and print " (Google AI Pro)".
sys.stdout.write("\x1b[2J\x1b[H")
sys.stdout.write("\x1b[1;15Huser@example.com")
sys.stdout.write("\r\n" * 6)
sys.stdout.write("\x1b[34G")
sys.stdout.write("\x1b[?2026h\x1b[6A\x1b[Z (Google AI Pro)\x1b[?2026l")

# 2. Prompt line (>60 chars) interrupted mid-typing by a status bar update + `\x1b[2A\x1b[3Z`.
prompt = "> This is a long test prompt that is definitely more than sixty characters long!"
sys.stdout.write("\x1b[10;1H" + prompt[:41])
sys.stdout.write("\x1b[?2026h\r\n\r\n\t\t\t\t\t\t\t auto\x1b[2A\x1b[3Z\x1b[?2026l")
# 7 tabs + " auto" = col 61 -> 3 backward tabs: 61 -> 56 -> 48 -> 40; advance 1 to col 41.
sys.stdout.write("\x1b[1C" + prompt[41:])
sys.stdout.write("\x1b[12;1HCBT_RENDER_DONE\r\n")
sys.stdout.flush()
time.sleep(5)
"#,
    )
    .unwrap();

    h.key("Return");
    h.wait_for(|s| s.contains("INTERACTING"), Duration::from_secs(5));

    h.send_text(&format!("python3 {}\r", tui_app.display()));
    let screen = h.wait_for(|s| s.contains("CBT_RENDER_DONE"), Duration::from_secs(5));

    assert!(
        screen.contains("user@example.com   (Google AI Pro)"),
        "expected CSI Z to align header without extra spaces; screen:\n{screen}"
    );
    assert!(
        screen.contains(
            "> This is a long test prompt that is definitely more than sixty characters long!"
        ),
        "expected CSI 3Z to preserve prompt without missing characters; screen:\n{screen}"
    );
}
