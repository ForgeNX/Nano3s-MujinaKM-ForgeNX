//! Button controller for Avalon Nano3s.
//! event2 is exclusively grabbed for display/mode control; presses are
//! silent (no beeper). event0 (system reset) is not touched.

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::raw::{c_int, c_ulong};
use std::thread;
use std::time::{Duration, Instant};

const BUTTON_DEV: &str = "/dev/input/event2";
const PAGE_FILE: &str = "/tmp/fb_page";
const EV_KEY: u16 = 0x01;
const EVIOCGRAB: c_ulong = 0x4004_4590;

#[repr(C)]
struct PollFd { fd: c_int, events: i16, revents: i16 }

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn poll(fds: *mut PollFd, nfds: usize, timeout: c_int) -> c_int;
}

// REMOVED (2026-08-06): cgminer()/CGMINER_API/next_mode()/
// DOUBLE_CLICK_WINDOW -- the double-click "cycle workmode via cgminer
// API" feature. Confirmed dead on the real device (nothing listens on
// port 4028, no cgminer/mm_miner process at all -- this project's own
// rtos_core.elf/mujina-minerd stack replaced it months ago), and every
// single click was paying its ~450ms disambiguation tax regardless.
// See main()'s own comment for the full story -- this was the real
// cause of the ">1s delay, sometimes need multiple presses" complaint.

// Page cycle for the custom rtos_core/mujina stack (fb_draw's
// "live-nano3s" mode) -- replaces the old stock-cgminer "stats" ->
// "temps" cycle, since "temps" depended on cgminer's PVT_T[] stats
// reply, which doesn't exist once mm_miner/cgminer are gone. "pizza"
// and "ip" are stack-independent (static image, ifconfig) and stay.
const UI_THEME_TMP: &str = "/tmp/ui_theme";
const UI_THEME_CONF: &str = "/data/userconfig/theme.conf";

fn read_ui_theme() -> String {
    if let Ok(t) = fs::read_to_string(UI_THEME_TMP) {
        let t = t.trim().to_owned();
        if !t.is_empty() { return t; }
    }
    if let Ok(raw) = fs::read_to_string(UI_THEME_CONF) {
        for line in raw.lines() {
            if let Some((_, v)) = line.split_once('=') {
                let v = v.trim();
                if !v.is_empty() { return v.to_owned(); }
            }
        }
    }
    "cyberpunk".to_owned()
}

const CUSTOM_IMAGE_FILE: &str = "/data/userconfig/display/custom.mjimg";

fn custom_image_present() -> bool {
    std::fs::metadata(CUSTOM_IMAGE_FILE).map(|m| m.len() > 0).unwrap_or(false)
}

fn toggle_page() {
    let current = fs::read_to_string(PAGE_FILE).unwrap_or_else(|_| "mujina-logo".to_owned());
    let theme = read_ui_theme();
    let next = match current.trim() {
        "mujina-logo" => "nano3s",
        "nano3s" => "nano3s-tuner",
        "nano3s-tuner" => "ip",
        "ip" => if theme == "parasite" { "parasite-logo" } else { "plasma" },
        "parasite-logo" => "plasma",
        // Retired pages (.12 Karpuz animation, older IX Tech logo) show
        // mujina-logo, so the next press goes on as if from there.
        "karpuz" | "ixlogo" => "nano3s",
        // Custom image page, only in the cycle when an image is stored.
        "plasma" => {
            if custom_image_present() {
                "custom"
            } else {
                "mujina-logo"
            }
        }
        "custom" => "mujina-logo",
        // Night mode's blank screen: a press wakes it to the summary (the
        // lights stay off until night mode is turned off).
        "off" => "nano3s",
        _ => "mujina-logo",
    };
    if let Err(e) = fs::write(PAGE_FILE, format!("{next}\n")) {
        eprintln!("fb_button: write {PAGE_FILE} failed: {e}");
    }
}

fn main() {
    let mut button = OpenOptions::new().read(true).open(BUTTON_DEV)
        .unwrap_or_else(|e| panic!("open {BUTTON_DEV}: {e}"));
    let grabbed = unsafe { ioctl(button.as_raw_fd(), EVIOCGRAB, 1i32) };
    if grabbed != 0 { panic!("EVIOCGRAB {BUTTON_DEV} failed: {}", std::io::Error::last_os_error()); }
    eprintln!("fb_button: exclusively controlling {BUTTON_DEV}; event0 reset remains unchanged");

    let mut last_press: Option<Instant> = None;
    let mut event = [0u8; 24];
    loop {
        // Immediate response on key-down: toggle_page() fires instantly on
        // initial button press (with 150ms debounce), eliminating the
        // artificial release-lag and debounce tax.
        let mut fds = PollFd { fd: button.as_raw_fd(), events: 1, revents: 0 };
        let ready = unsafe { poll(&mut fds, 1, -1) };
        if ready < 0 || button.read_exact(&mut event).is_err() { continue; }
        let typ = u16::from_ne_bytes([event[16], event[17]]);
        let value = i32::from_ne_bytes([event[20], event[21], event[22], event[23]]);
        if typ != EV_KEY { continue; }
        if value == 1 {
            let now = Instant::now();
            if last_press.map(|t| now.duration_since(t) > Duration::from_millis(150)).unwrap_or(true) {
                last_press = Some(now);
                toggle_page();
            }
        }
    }
}
